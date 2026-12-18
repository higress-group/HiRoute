//! Explicit enterprise composition with the existing Local Control and console transports.

use std::{path::Path, path::PathBuf, sync::Arc, time::Duration};

use hiroute_diagnostics::runtime::DiagnosticRuntime;
use hiroute_domain::WorkspaceId;
use hiroute_host_runtime::StandaloneLayout;
use hiroute_management_storage::PgConfig;

use crate::{console::ConsoleService, control::ManagedControlHandle};

pub(crate) mod budget;
pub use budget::ManagementBudgetRedisDeployment;
pub(crate) mod deletion;
pub(crate) mod probe;
mod rpc;
pub use deletion::ManagementDeletionRedisDeployment;
mod sync;
mod tier2;
pub use sync::{
    GatewaySyncDeployment, GatewaySyncPolicy, ManagementSync, WalAuthorityReloadDeployment,
    read_deployment,
};
pub use tier2::Tier2Deployment;
#[cfg(test)]
mod retained_deletion_tests;

pub struct ManagementHandle {
    console: Option<ConsoleService>,
    control: ManagedControlHandle,
    rpc: Option<rpc::Handle>,
    stopped: bool,
    _runtime: crate::control::enterprise::EnterpriseRuntime,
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
        self._runtime.stop_observation_maintenance();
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
        let started = std::time::Instant::now();
        let rpc = self.rpc.as_mut().map_or(Ok(()), |rpc| rpc.join(timeout));
        let control = self
            .control
            .join(timeout.saturating_sub(started.elapsed()))
            .map_err(|error| error.to_string());
        rpc.and(control)?;
        while !self.control.admitted_calls_drained() {
            if started.elapsed() >= timeout {
                return Err("management admitted console/control calls still draining".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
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

pub fn start_management(
    config: PgConfig,
    workspace: WorkspaceId,
    storage_root: &Path,
    runtime_root: &Path,
    assets: PathBuf,
    diagnostics: Arc<DiagnosticRuntime>,
) -> Result<ManagementHandle, String> {
    start_management_with_observation(
        config,
        workspace,
        storage_root,
        runtime_root,
        assets,
        diagnostics,
        EnterpriseObservationPorts::unavailable(),
    )
}

pub use crate::classifier_diagnostic::classifier_diagnostic;
pub use crate::control::enterprise_observation::EnterpriseObservationPorts;
pub use probe::ManagementProbeConfig;

pub fn start_management_with_observation(
    config: PgConfig,
    workspace: WorkspaceId,
    storage_root: &Path,
    runtime_root: &Path,
    assets: PathBuf,
    diagnostics: Arc<DiagnosticRuntime>,
    observation: EnterpriseObservationPorts,
) -> Result<ManagementHandle, String> {
    start_management_with_probe(
        config,
        workspace,
        storage_root,
        runtime_root,
        assets,
        diagnostics,
        observation,
        None,
    )
}

/// Explicit startup composition; role-all and callers without trusted T07 material
/// retain their existing diagnostic authority.
#[allow(clippy::too_many_arguments)]
pub fn start_management_with_probe(
    config: PgConfig,
    workspace: WorkspaceId,
    storage_root: &Path,
    runtime_root: &Path,
    assets: PathBuf,
    diagnostics: Arc<DiagnosticRuntime>,
    observation: EnterpriseObservationPorts,
    probe: Option<ManagementProbeConfig>,
) -> Result<ManagementHandle, String> {
    start_management_with_budget_read(
        config,
        workspace,
        storage_root,
        runtime_root,
        assets,
        diagnostics,
        observation,
        probe,
        None,
    )
}

/// Adds only the separately deployed read-only execution-ledger ACL.
#[allow(clippy::too_many_arguments)]
pub fn start_management_with_budget_read(
    config: PgConfig,
    workspace: WorkspaceId,
    storage_root: &Path,
    runtime_root: &Path,
    assets: PathBuf,
    diagnostics: Arc<DiagnosticRuntime>,
    observation: EnterpriseObservationPorts,
    probe: Option<ManagementProbeConfig>,
    budget_read: Option<ManagementBudgetRedisDeployment>,
) -> Result<ManagementHandle, String> {
    if !storage_root.is_absolute() || !runtime_root.is_absolute() || !assets.is_absolute() {
        return Err("management roots and console assets must be absolute".into());
    }
    let runtime = crate::control::enterprise::EnterpriseRuntime::open(
        config,
        workspace,
        storage_root,
        observation,
        probe,
        diagnostics.port(),
        budget_read,
    )?;
    let mut layout = StandaloneLayout::from_environment().map_err(|error| error.to_string())?;
    layout.runtime_root = runtime_root.to_path_buf();
    let console_control = Arc::new(
        crate::console::control::ConsoleControl::open(&layout.data_root)
            .map_err(|error| error.code().to_owned())?,
    );
    let mut control = crate::control::start_management_control(
        runtime.application(),
        runtime_root,
        diagnostics.handle().clone(),
    )
    .map_err(|error| error.to_string())?;
    control
        .daemon
        .console
        .set(console_control.clone())
        .map_err(|_| "management console control is already installed")?;
    let client = hiroute_client_core::Client::in_process(
        "console",
        Arc::new(crate::control::InProcessControl {
            daemon: control.daemon.clone(),
            budgets: control.budgets.clone(),
        }),
    );
    let console = match ConsoleService::start_management(
        client,
        runtime.authority(),
        console_control,
        layout,
        assets,
        Some(diagnostics),
        runtime.repository(),
    ) {
        Ok(console) => console,
        Err(error) => {
            control.shutdown();
            let _ = control.join(Duration::from_secs(10));
            return Err(error);
        }
    };
    if let Some(store) = runtime.observation_store() {
        console.attach_upstream_captures(store);
    }
    Ok(ManagementHandle {
        console: Some(console),
        control,
        rpc: None,
        stopped: false,
        _runtime: runtime,
    })
}
