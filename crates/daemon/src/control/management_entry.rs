//! Foreground enterprise management role. PostgreSQL work runs on its control runtime.

use std::{sync::Arc, time::Duration};

use hiroute_daemon::management::{
    EnterpriseObservationPorts, ManagementProbeConfig, ManagementStartOptions, MountedFileError,
    read_deployment, read_mounted_file, start_management,
};
use hiroute_management_storage::{PgConfig, snapshot::SnapshotProtectionKey};

use hiroute_diagnostics::{
    event::{DiagnosticEvent, StartupEnd, StartupFailureCode, StartupOutcome},
    runtime::DiagnosticRuntime,
};

use super::{
    Arguments, ProtectedReader, StartupError, diagnostics_elapsed_ms, protected_inherited_reader,
};

pub(super) fn run(
    arguments: Arguments,
    diagnostics: &Arc<DiagnosticRuntime>,
) -> Result<(), StartupError> {
    let (Some(config_path), Some(workspace), Some(storage_root), Some(runtime_root), Some(assets)) = (
        arguments.management_config,
        arguments.management_workspace,
        arguments.storage_root,
        arguments.runtime_root,
        arguments.management_console_assets,
    ) else {
        super::exit_usage();
    };
    if !config_path.is_absolute() {
        return Err("management PostgreSQL configuration path must be absolute".into());
    }
    let workspace = hiroute_domain::WorkspaceId::parse(workspace)
        .map_err(|_| "management workspace is invalid")?;
    let bytes = read_mounted_file(&config_path, 64 * 1024).map_err(|error| match error {
        MountedFileError::Unavailable => "management PostgreSQL configuration is unavailable",
        MountedFileError::TooLarge => "management PostgreSQL configuration is too large",
    })?;
    let config: PgConfig = serde_json::from_slice(&bytes)
        .map_err(|_| "management PostgreSQL configuration is invalid")?;
    config.validate().map_err(|error| error.to_string())?;
    let mut shutdown = arguments
        .shutdown_fd
        .map(|fd| ProtectedReader::new(protected_inherited_reader(fd)?))
        .transpose()?;
    // Install the signal consumer before announcing readiness.
    #[cfg(unix)]
    let signals = super::standalone::shutdown_signal()?;
    #[cfg(windows)]
    let signals = super::standalone::management_shutdown_signal()?;
    let sync = arguments
        .management_sync_config
        .as_deref()
        .map(read_deployment)
        .transpose()?
        .map(|config| {
            let has_observation = arguments.management_observation_key_file.is_some();
            if !config.protection_key_file.is_absolute() {
                return Err(if has_observation {
                    "management observation key paths must be absolute"
                } else {
                    "management SyncConfig paths must be absolute"
                });
            }
            let key = SnapshotProtectionKey::read(&config.protection_key_file).map_err(|_| {
                if has_observation {
                    "management protection key unavailable"
                } else {
                    "management diagnostic protection key unavailable"
                }
            })?;
            Ok((config, key))
        })
        .transpose()?;
    let observation = match arguments.management_observation_key_file {
        Some(path) => {
            let (_, key) = sync
                .as_ref()
                .ok_or("management observation requires the SyncConfig protection key")?;
            EnterpriseObservationPorts::postgres(key.clone(), &path)?
        }
        None => EnterpriseObservationPorts::unavailable(),
    };
    let observation = if let Some(redis) = sync
        .as_ref()
        .and_then(|(config, _)| config.deletion_redis.clone())
    {
        observation.with_shared_session_deletion(redis)?
    } else {
        observation
    };
    let probe = sync
        .as_ref()
        .map(|(config, key)| ManagementProbeConfig::new(key.clone(), config.policy.clone()));
    let enable_protected_input = sync.is_some();
    let mut management = start_management(
        config,
        workspace,
        &storage_root,
        &runtime_root,
        assets,
        diagnostics.clone(),
        ManagementStartOptions {
            observation,
            probe,
            budget_read: sync
                .as_ref()
                .and_then(|(config, _)| config.budget_redis.clone()),
        },
    )?;
    let listeners = (|| {
        if let Some((config, key)) = sync {
            management.start_gateway_sync(config, key)?;
        }
        enable_protected_input
            .then(|| {
                super::standalone::ProtectedInputServer::bind_path(
                    hiroute_host_runtime::protected_input_socket(&runtime_root),
                )
            })
            .transpose()
    })();
    let protected_input = match listeners {
        Ok(input) => input,
        Err(error) => {
            management.shutdown();
            return Err(match management.join(Duration::from_secs(30)) {
                Ok(()) => error,
                Err(drain) => format!("{error} ({drain})"),
            }
            .into());
        }
    };
    diagnostics.emit(DiagnosticEvent::StartupEnd(StartupEnd {
        outcome: StartupOutcome::Success,
        elapsed_ms: diagnostics_elapsed_ms(diagnostics),
    }));
    let result = (|| {
        loop {
            if management.backup_freeze_requested() || signals.try_recv().is_ok() {
                break;
            }
            if let Some(shutdown) = shutdown.as_mut()
                && shutdown.poll_eof()?
            {
                break;
            }
            if let Some(input) = &protected_input {
                input.poll(&management)?;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })();
    drop(protected_input);
    management.shutdown();
    let joined = management.join(Duration::from_secs(30));
    result
        .and(joined)
        .map_err(|error| StartupError::new(StartupFailureCode::Internal, error))
}
