//! Foreground enterprise management role. PostgreSQL work runs on its control runtime.

use std::{io::Read, sync::Arc, time::Duration};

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
    // Kubernetes configuration volumes may atomically replace a symlink. Hold the
    // resolved regular file for this read, as the PG driver does for mounted credentials.
    let file = std::fs::canonicalize(config_path)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| "management PostgreSQL configuration is unavailable")?;
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "management PostgreSQL configuration is unavailable")?;
    if bytes.len() > 64 * 1024 {
        return Err("management PostgreSQL configuration is too large".into());
    }
    let config: hiroute_management_storage::PgConfig = serde_json::from_slice(&bytes)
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
        .map(hiroute_daemon::management::read_deployment)
        .transpose()?;
    let observation = match arguments.management_observation_key_file {
        Some(path) => {
            let sync = sync
                .as_ref()
                .ok_or("management observation requires the SyncConfig protection key")?;
            hiroute_daemon::management::EnterpriseObservationPorts::postgres(
                &sync.protection_key_file,
                &path,
            )?
        }
        None => hiroute_daemon::management::EnterpriseObservationPorts::unavailable(),
    };
    let observation = if let Some(redis) = sync
        .as_ref()
        .and_then(|config| config.deletion_redis.clone())
    {
        observation.with_shared_session_deletion(redis)?
    } else {
        observation
    };
    let probe = sync
        .as_ref()
        .map(|sync| {
            let protection = hiroute_management_storage::snapshot::SnapshotProtectionKey::read(
                &sync.protection_key_file,
            )
            .map_err(|_| "management diagnostic protection key unavailable")?;
            Ok::<_, &'static str>(hiroute_daemon::management::ManagementProbeConfig::new(
                protection,
                sync.policy.clone(),
            ))
        })
        .transpose()?;
    let enable_protected_input = sync.is_some();
    let mut management = hiroute_daemon::management::start_management_with_budget_read(
        config,
        workspace,
        &storage_root,
        &runtime_root,
        assets,
        diagnostics.clone(),
        observation,
        probe,
        sync.as_ref().and_then(|config| config.budget_redis.clone()),
    )?;
    if let Some(config) = sync {
        management.start_gateway_sync(config)?;
    }
    let protected_input = if enable_protected_input {
        Some(super::standalone::ProtectedInputServer::bind_path(
            hiroute_host_runtime::protected_input_socket(&runtime_root),
        )?)
    } else {
        None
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
    management.shutdown();
    let joined = management.join(Duration::from_secs(30));
    result
        .and(joined)
        .map_err(|error| StartupError::new(StartupFailureCode::Internal, error))
}
