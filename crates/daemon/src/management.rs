//! Explicit enterprise composition with the existing Local Control and console transports.

use std::{path::Path, path::PathBuf, sync::Arc, time::Duration};

use hiroute_diagnostics::runtime::DiagnosticRuntime;
use hiroute_domain::WorkspaceId;
use hiroute_host_runtime::StandaloneLayout;
use hiroute_management_storage::PgConfig;

use crate::{
    console::ConsoleService,
    control::{
        ManagedControlHandle,
        enterprise::{EnterpriseRuntime, STARTUP_DRAIN_TIMEOUT, startup_error_after_drain},
    },
};

mod billing;
pub use billing::BillingShadowDeployment;
pub(crate) mod budget;
pub(crate) mod deletion;
mod mounted_file;
pub(crate) mod probe;
pub(crate) mod quota_cleanup;
mod redis;
mod rpc;
mod runtime;
mod sync;
mod tier2;
pub(crate) mod tier2_resolver;
pub use mounted_file::{MountedFileError, read_mounted_file};
pub use redis::ManagementRedisDeployment;
pub use sync::{GatewaySyncDeployment, GatewaySyncPolicy, ManagementSync, read_deployment};
pub use tier2::Tier2Deployment;
pub type ManagementBudgetRedisDeployment = ManagementRedisDeployment;
pub type ManagementDeletionRedisDeployment = ManagementRedisDeployment;
#[cfg(test)]
mod backup_lifecycle_tests;
#[cfg(test)]
mod retained_deletion_tests;

pub struct ManagementHandle {
    console: Option<ConsoleService>,
    control: ManagedControlHandle,
    rpc: Option<rpc::Handle>,
    billing: Option<billing::Consumer>,
    stopped: bool,
    _runtime: EnterpriseRuntime,
    executor: runtime::ManagementRuntime,
}

impl ManagementHandle {
    pub fn register_manual_protected_input(
        &self,
        candidate: hiroute_application_api::ComputeCandidateRefV2,
        secret: hiroute_domain::ProtectedSecret,
    ) -> Result<(), String> {
        self._runtime.register_provider_input(candidate, secret)
    }
    pub fn release_manual_protected_input(&self, id: &str) -> Result<(), String> {
        self._runtime.release_provider_input(id)
    }
    pub fn control_endpoint(&self) -> &crate::ControlEndpoint {
        self.control.endpoint()
    }

    /// A durable freeze or lost coordinator connection is fail-closed. The
    /// foreground owner stops real transports before acknowledging this boot.
    pub fn backup_freeze_requested(&self) -> bool {
        self._runtime.backup_freeze_requested()
    }

    pub fn shutdown(&mut self) {
        self.stopped = true;
        self.control.freeze_admission();
        self._runtime.stop_maintenance();
        if let Some(billing) = &self.billing {
            billing.stop();
        }
        let backup_drain = self.backup_freeze_requested();
        if let Some(rpc) = &mut self.rpc {
            if backup_drain {
                rpc.drain();
            } else {
                rpc.shutdown();
            }
        }
        if let Some(mut console) = self.console.take() {
            console.shutdown();
        }
        self.control.shutdown();
    }

    pub fn join(&mut self, timeout: Duration) -> Result<(), String> {
        if !self.stopped {
            return Err("management shutdown must be requested before join".into());
        }
        let started = std::time::Instant::now();
        let rpc = self.rpc.as_mut().map_or(Ok(()), |rpc| rpc.join(timeout));
        let control = self
            .control
            .join(timeout.saturating_sub(started.elapsed()))
            .map_err(|error| error.to_string());
        rpc.and(control)?;
        if let Some(billing) = &mut self.billing {
            billing.join(timeout.saturating_sub(started.elapsed()))?;
        }
        while !self.control.admitted_calls_drained() {
            if started.elapsed() >= timeout {
                return Err("management admitted console/control calls still draining".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.executor
            .join(timeout.saturating_sub(started.elapsed()))?;
        self._runtime
            .finish_backup_drain(timeout.saturating_sub(started.elapsed()))
    }
}

impl Drop for ManagementHandle {
    fn drop(&mut self) {
        self.shutdown();
        let _ = self.join(Duration::from_secs(10));
    }
}

pub use crate::classifier_diagnostic::classifier_diagnostic;
pub use crate::control::enterprise_observation::EnterpriseObservationPorts;
pub use probe::ManagementProbeConfig;

pub struct ManagementStartOptions {
    pub observation: EnterpriseObservationPorts,
    pub probe: Option<ManagementProbeConfig>,
    /// The budget connection also owns scheduled retired-period cleanup.
    pub budget_read: Option<ManagementRedisDeployment>,
}

impl Default for ManagementStartOptions {
    fn default() -> Self {
        Self {
            observation: EnterpriseObservationPorts::unavailable(),
            probe: None,
            budget_read: None,
        }
    }
}

pub fn start_management(
    config: PgConfig,
    workspace: WorkspaceId,
    storage_root: &Path,
    runtime_root: &Path,
    assets: PathBuf,
    diagnostics: Arc<DiagnosticRuntime>,
    options: ManagementStartOptions,
) -> Result<ManagementHandle, String> {
    if !storage_root.is_absolute() || !runtime_root.is_absolute() || !assets.is_absolute() {
        return Err("management roots and console assets must be absolute".into());
    }
    let mut executor = runtime::ManagementRuntime::start()?;
    let mut runtime = EnterpriseRuntime::open(
        config,
        workspace,
        storage_root,
        options,
        diagnostics.port(),
        executor.handle(),
    )?;
    let control_start = (|| {
        let mut layout = StandaloneLayout::from_environment().map_err(|error| error.to_string())?;
        layout.runtime_root = runtime_root.to_path_buf();
        let console_control = Arc::new(
            crate::console::control::ConsoleControl::open(&layout.data_root)
                .map_err(|error| error.code().to_owned())?,
        );
        let control = crate::control::start_management_control(
            runtime.application(),
            runtime_root,
            diagnostics.handle().clone(),
        )
        .map_err(|error| error.to_string())?;
        Ok((layout, console_control, control))
    })();
    let (layout, console_control, control) = match control_start {
        Ok(parts) => parts,
        Err(error) => {
            runtime.stop_maintenance();
            let started = std::time::Instant::now();
            return Err(startup_error_after_drain(
                error,
                executor.join(STARTUP_DRAIN_TIMEOUT).and_then(|()| {
                    runtime.finish_backup_drain(
                        STARTUP_DRAIN_TIMEOUT.saturating_sub(started.elapsed()),
                    )
                }),
            ));
        }
    };
    let mut handle = ManagementHandle {
        console: None,
        control,
        rpc: None,
        billing: None,
        stopped: false,
        _runtime: runtime,
        executor,
    };
    let console_start = (|| {
        handle
            .control
            .daemon
            .console
            .set(console_control.clone())
            .map_err(|_| "management console control is already installed")?;
        ConsoleService::start_management(
            crate::control::InProcessControl {
                daemon: handle.control.daemon.clone(),
                budgets: handle.control.budgets.clone(),
            },
            &handle._runtime,
            console_control,
            layout,
            assets,
            Some(diagnostics),
        )
    })();
    let console = match console_start {
        Ok(console) => console,
        Err(error) => {
            handle.shutdown();
            return Err(startup_error_after_drain(
                error,
                handle.join(STARTUP_DRAIN_TIMEOUT),
            ));
        }
    };
    if let Some(store) = handle._runtime.observation_store() {
        console.attach_upstream_captures(store);
    }
    handle.console = Some(console);
    Ok(handle)
}
