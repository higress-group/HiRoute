//! Enterprise management runs the shared application without constructing the local
//! storage set, a model listener, or a desktop/native Agent environment.
use super::enterprise_observation::EnterpriseObservationPorts;
use super::runtime::enterprise_config::provider::EnterpriseProvider;
use super::runtime::{
    clock::HostClock,
    enterprise_config::{
        EnterpriseConfig,
        mutation::{EnterpriseMutation, EnterprisePublication},
    },
};
use hiroute_application::{
    ApplicationService,
    control::{
        AgentDiscoveryPort, ApplicationPorts, ControlReadError, ControlRole, DiscoveredAgentV1,
    },
};
use hiroute_application_api::{CanonicalDigest, ComputeCandidateRefV2, RevisionSetV1};
use hiroute_domain::WorkspaceId;
use hiroute_management_storage::{PgConfig, repository::PgControlRepository};
use hiroute_product_session::HostAuthority;
use std::{path::Path, sync::Arc};
use zeroize::Zeroizing;

pub(crate) struct EnterpriseRuntime {
    backup: Option<hiroute_management_storage::backup_gate::BackupParticipant>,
    observation_maintenance: Option<super::enterprise_observation::Maintenance>,
    observation_store:
        Option<Arc<hiroute_management_storage::observation_query::PgObservationStore>>,
    application: ApplicationService,
    authority: Arc<ManagementAuthority>,
}

impl EnterpriseRuntime {
    pub(crate) fn open(
        database: PgConfig,
        workspace: WorkspaceId,
        root: &Path,
        observation: EnterpriseObservationPorts,
        probe: Option<crate::management::ManagementProbeConfig>,
        diagnostics: hiroute_diagnostics::runtime::DiagnosticsPort,
        budget_read: Option<crate::management::ManagementBudgetRedisDeployment>,
    ) -> Result<Self, String> {
        let repository = PgControlRepository::open(database, workspace.clone())
            .map_err(|error| error.to_string())?;
        let backup = repository
            .backup_participant()
            .map_err(|_| "management backup admission unavailable")?;
        let (mut observation, observation_store) = observation.resolve(&repository)?;
        let shared_deletion = observation.take_shared_deletion();
        let catalog = crate::release_catalog::load_production_release_catalog()?;
        let publication = Arc::new(EnterprisePublication::open(root, repository.clone())?);
        let config = Arc::new(EnterpriseConfig::new(
            repository.clone(),
            catalog,
            publication,
        ));
        let secrets = probe
            .as_ref()
            .map(|probe| {
                hiroute_management_storage::provider_secrets::PgProviderSecrets::open(
                    repository.clone(),
                    probe.provider_protection(),
                )
                .map_err(|e| e.to_string())
            })
            .transpose()?;
        let budget_read = budget_read.map(|config| config.open()).transpose()?;
        let provider = Some(Arc::new(EnterpriseProvider::new(
            config.clone(),
            secrets,
            budget_read,
        )));
        let mutation = Arc::new(EnterpriseMutation::new(config.clone(), provider.clone()));
        mutation.reconcile_startup_and_open()?;
        let observation_maintenance = observation_store
            .clone()
            .map(|store| {
                super::enterprise_observation::Maintenance::start(
                    store,
                    workspace.clone(),
                    shared_deletion,
                )
            })
            .transpose()?;
        let mut ports = ApplicationPorts::new(
            config.clone(),
            Arc::new(ManagementDiscovery),
            observation.query,
            Arc::new(HostClock),
            observation.value_scope,
        )
        .with_workspace(workspace)
        .with_mutation(mutation)
        .with_client_access(config.clone())
        .with_prices(config.clone())
        .with_model_feed(config.clone())
        .with_compute_routing(config);
        if let Some(provider) = provider.clone() {
            ports = ports.with_compute_management(provider);
        }
        if let Some(probe) = probe {
            ports = ports.with_classifier_diagnostic(probe.open(
                repository.clone(),
                root,
                diagnostics,
            )?);
        }
        ports.role = ControlRole::Management;
        Ok(Self {
            application: ApplicationService::new(ports),
            authority: Arc::new(ManagementAuthority(repository, provider)),
            observation_maintenance,
            observation_store,
            backup: Some(backup),
        })
    }

    pub(crate) fn backup_freeze_requested(&self) -> bool {
        self.backup
            .as_ref()
            .is_some_and(|participant| participant.freeze_requested())
    }

    pub(crate) fn finish_backup_drain(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        let started = std::time::Instant::now();
        self.repository()
            .close_and_drain(timeout)
            .map_err(|_| "management database drain incomplete")?;
        if let Some(mut participant) = self.backup.take() {
            participant
                .finish_drained(timeout.saturating_sub(started.elapsed()))
                .map_err(|_| "management backup process drain unconfirmed")?;
        }
        Ok(())
    }

    pub(crate) fn observation_store(
        &self,
    ) -> Option<Arc<hiroute_management_storage::observation_query::PgObservationStore>> {
        self.observation_store.clone()
    }

    pub(crate) fn repository(&self) -> PgControlRepository {
        self.authority.0.clone()
    }

    pub(crate) fn application(&self) -> ApplicationService {
        self.application.clone()
    }

    pub(crate) fn authority(&self) -> Arc<dyn HostAuthority> {
        self.authority.clone()
    }
    pub(crate) fn register_provider_input(
        &self,
        c: hiroute_application_api::ComputeCandidateRefV2,
        s: hiroute_domain::ProtectedSecret,
    ) -> Result<(), String> {
        self.authority
            .1
            .as_ref()
            .ok_or("management provider input unavailable")?
            .register_input(c, s)
    }
    pub(crate) fn release_provider_input(&self, id: &str) -> Result<(), String> {
        self.authority
            .1
            .as_ref()
            .ok_or("management provider input unavailable")?
            .release_input(id)
    }

    pub(crate) fn stop_observation_maintenance(&mut self) {
        self.observation_maintenance.take();
    }
}

/// This role owns no workstation Agent installations.
struct ManagementDiscovery;
impl AgentDiscoveryPort for ManagementDiscovery {
    fn discover(&self) -> Result<Vec<DiscoveredAgentV1>, ControlReadError> {
        Ok(Vec::new())
    }
}

/// Tokens are minted only for the authenticated in-process console. The workspace
/// bound repository checks digest, principal, revision, expiry and consumption.
struct ManagementAuthority(PgControlRepository, Option<Arc<EnterpriseProvider>>);

impl HostAuthority for ManagementAuthority {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn workspace_id(&self) -> WorkspaceId {
        self.0.workspace().clone()
    }
    fn has_authority(&self) -> bool {
        true
    }

    fn register_operation(
        &self,
        digest: &CanonicalDigest,
        revisions: &RevisionSetV1,
        operation: &'static str,
    ) -> Result<Zeroizing<String>, String> {
        let (secret, expiry) = crate::console::authority::new_grant()?;
        self.0
            .grant_apply_capability(
                &CanonicalDigest::of_bytes(secret.as_bytes()),
                "desktop",
                operation,
                digest,
                revisions,
                expiry,
            )
            .map_err(|_| "CAPABILITY_UNAVAILABLE")?;
        Ok(secret)
    }
    fn register_input(
        &self,
        candidate: &ComputeCandidateRefV2,
        secret: Zeroizing<String>,
    ) -> Result<(), String> {
        self.1
            .as_ref()
            .ok_or("PROTECTED_INPUT_UNAVAILABLE")?
            .register_input(
                candidate.clone(),
                hiroute_domain::ProtectedSecret::new(secret.as_bytes().to_vec())
                    .map_err(|_| "PROTECTED_INPUT_INVALID")?,
            )
    }
    fn release_model_input(&self, candidate: &ComputeCandidateRefV2) -> Result<(), String> {
        self.1
            .as_ref()
            .ok_or("PROTECTED_INPUT_UNAVAILABLE")?
            .release_input(&candidate.candidate_ref)
    }
}
