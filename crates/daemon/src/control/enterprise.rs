//! Enterprise management runs the shared application without constructing the local
//! storage set, a model listener, or a desktop/native Agent environment.
use super::runtime::enterprise_config::provider::EnterpriseProvider;
use super::runtime::{
    clock::HostClock,
    enterprise_config::{
        EnterpriseConfig,
        mutation::{EnterpriseMutation, EnterprisePublication},
    },
};
use crate::management::{ManagementStartOptions, budget::ManagementBudgetReader};
use hiroute_application::{
    ApplicationService,
    control::{
        AgentDiscoveryPort, ApplicationPorts, ControlReadError, ControlRole, DiscoveredAgentV1,
    },
};
use hiroute_application_api::{CanonicalDigest, ComputeCandidateRefV2, RevisionSetV1};
use hiroute_domain::WorkspaceId;
use hiroute_integrations::TrustedReleaseCatalog;
use hiroute_management_storage::{
    PgConfig, backup_gate::BackupParticipant, repository::PgControlRepository,
};
use hiroute_product_session::HostAuthority;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(crate) const STARTUP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct EnterpriseRuntime {
    backup: Option<BackupParticipant>,
    quota_cleanup: Option<crate::management::quota_cleanup::Cleanup>,
    observation_maintenance: Option<super::enterprise_observation::Maintenance>,
    observation_store:
        Option<Arc<hiroute_management_storage::observation_query::PgObservationStore>>,
    application: ApplicationService,
    authority: Arc<ManagementAuthority>,
    catalog: Arc<TrustedReleaseCatalog>,
}

impl EnterpriseRuntime {
    pub(crate) fn open(
        database: PgConfig,
        workspace: WorkspaceId,
        root: &Path,
        options: ManagementStartOptions,
        diagnostics: hiroute_diagnostics::runtime::DiagnosticsPort,
        executor: &tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let repository = PgControlRepository::open(database, workspace.clone())
            .map_err(|error| error.to_string())?;
        let mut backup = repository
            .backup_participant()
            .map_err(|_| "management backup admission unavailable")?;
        match Self::compose(
            repository.clone(),
            workspace,
            root,
            options,
            diagnostics,
            executor,
        ) {
            Ok(mut runtime) => {
                runtime.backup = Some(backup);
                Ok(runtime)
            }
            Err(error) => Err(startup_error_after_drain(
                error,
                drain_repository_and_boot(&repository, &mut backup, STARTUP_DRAIN_TIMEOUT),
            )),
        }
    }

    fn compose(
        repository: PgControlRepository,
        workspace: WorkspaceId,
        root: &Path,
        options: ManagementStartOptions,
        diagnostics: hiroute_diagnostics::runtime::DiagnosticsPort,
        executor: &tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let ManagementStartOptions {
            observation,
            probe,
            budget_read,
        } = options;
        let (mut observation, observation_store) = observation.resolve(&repository)?;
        let shared_deletion = observation.take_shared_deletion();
        let catalog = Arc::new(crate::release_catalog::load_production_release_catalog()?);
        let publication = Arc::new(EnterprisePublication::open(root, repository.clone())?);
        let config = Arc::new(EnterpriseConfig::new(
            repository.clone(),
            catalog.clone(),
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
        let budget_read = budget_read
            .map(|config| ManagementBudgetReader::open(config, executor))
            .transpose()?;
        let quota_target = budget_read
            .as_ref()
            .map(crate::management::quota_cleanup::Target::from);
        let provider = Some(Arc::new(EnterpriseProvider::new(
            config.clone(),
            secrets,
            budget_read,
        )));
        let mutation = Arc::new(EnterpriseMutation::new(config.clone(), provider.clone()));
        mutation.reconcile_startup_and_open()?;
        let mut ports = ApplicationPorts::new(
            config.clone(),
            Arc::new(ManagementDiscovery),
            observation.query,
            Arc::new(HostClock),
            observation.value_scope,
        )
        .with_workspace(workspace.clone())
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
        // Once the maintenance writer is launched, return its lifecycle owner.
        let observation_maintenance = observation_store
            .clone()
            .map(|store| {
                super::enterprise_observation::Maintenance::start(
                    store,
                    workspace.clone(),
                    shared_deletion,
                    executor.clone(),
                )
            })
            .transpose()?;
        let quota_cleanup = quota_target.and_then(|target| match repository.usage_pool() {
            Ok(pool) => Some(target.start(pool, workspace)),
            Err(_) => {
                eprintln!("management quota cleanup unavailable: database pool unavailable");
                None
            }
        });
        Ok(Self {
            application: ApplicationService::new(ports),
            authority: Arc::new(ManagementAuthority(repository, provider)),
            quota_cleanup,
            observation_maintenance,
            observation_store,
            backup: None,
            catalog,
        })
    }

    pub(crate) fn backup_freeze_requested(&self) -> bool {
        self.backup
            .as_ref()
            .is_some_and(|participant| participant.freeze_requested())
    }

    pub(crate) fn finish_backup_drain(&mut self, timeout: Duration) -> Result<(), String> {
        if let Some(backup) = self.backup.as_mut() {
            drain_repository_and_boot(&self.authority.0, backup, timeout)?;
            self.backup.take();
        }
        Ok(())
    }

    pub(crate) fn observation_store(
        &self,
    ) -> Option<Arc<hiroute_management_storage::observation_query::PgObservationStore>> {
        self.observation_store.clone()
    }

    pub(crate) fn model_provider(&self) -> Option<Arc<EnterpriseProvider>> {
        self.authority.1.clone()
    }

    pub(crate) fn repository(&self) -> PgControlRepository {
        self.authority.0.clone()
    }

    pub(crate) fn catalog(&self) -> &Arc<TrustedReleaseCatalog> {
        &self.catalog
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

    pub(crate) fn stop_maintenance(&mut self) {
        self.quota_cleanup.take();
        self.observation_maintenance.take();
    }
}

fn drain_repository_and_boot(
    repository: &PgControlRepository,
    backup: &mut BackupParticipant,
    timeout: Duration,
) -> Result<(), String> {
    let started = Instant::now();
    repository
        .close_and_drain(timeout)
        .map_err(|_| "management database drain incomplete")?;
    backup
        .finish_drained(timeout.saturating_sub(started.elapsed()))
        .map_err(|_| "management backup process drain unconfirmed".into())
}

pub(crate) fn startup_error_after_drain(error: String, drain: Result<(), String>) -> String {
    match drain {
        Ok(()) => error,
        Err(drain) => format!("{error} ({drain})"),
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
