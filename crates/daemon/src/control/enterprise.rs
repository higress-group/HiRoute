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
use crate::management::{
    ManagementProbeConfig, ManagementStartOptions, budget::ManagementBudgetReader,
    workload_auth::WorkloadBindingCache,
};
use hiroute_application::{
    ApplicationService,
    control::{
        AgentDiscoveryPort, ApplicationPorts, ControlReadError, ControlRole, DiscoveredAgentV1,
        ValueScopePort,
    },
};
use hiroute_application_api::{CanonicalDigest, ComputeCandidateRefV2, RevisionSetV1};
use hiroute_diagnostics::runtime::DiagnosticsPort;
use hiroute_domain::{ObservationQueryPort, WorkspaceId};
use hiroute_integrations::TrustedReleaseCatalog;
use hiroute_management_storage::{
    PgConfig,
    backup_gate::BackupParticipant,
    observation_query::PgObservationStore,
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
    workspace_directory::PgWorkspaceDirectory,
};
use hiroute_product_session::HostAuthority;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(crate) const STARTUP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct WorkspaceContext {
    pub(crate) repository: PgControlRepository,
    pub(crate) application: ApplicationService,
    pub(crate) authority: Arc<ManagementAuthority>,
    pub(crate) provider: Option<Arc<EnterpriseProvider>>,
    pub(crate) observation_store: Option<Arc<PgObservationStore>>,
}

type WorkspaceSlot = Arc<Mutex<Option<Arc<WorkspaceContext>>>>;

pub(crate) struct EnterpriseWorkspaceRegistry {
    default_workspace: WorkspaceId,
    default_context: Arc<WorkspaceContext>,
    workspaces: Mutex<HashMap<WorkspaceId, WorkspaceSlot>>,
    root: PathBuf,
    catalog: Arc<TrustedReleaseCatalog>,
    probe: Option<ManagementProbeConfig>,
    budget_read: Option<Arc<ManagementBudgetReader>>,
    diagnostics: DiagnosticsPort,
    observation_template: Option<Arc<PgObservationStore>>,
    fallback_observation_query: Arc<dyn ObservationQueryPort>,
    value_scope: Arc<dyn ValueScopePort>,
    protection_key: OnceLock<SnapshotProtectionKey>,
    workload_auth_cache: OnceLock<Arc<WorkloadBindingCache>>,
}

impl EnterpriseWorkspaceRegistry {
    pub(crate) fn default_workspace(&self) -> &WorkspaceId {
        &self.default_workspace
    }

    pub(crate) fn repository(&self) -> PgControlRepository {
        self.default_context.repository.clone()
    }

    pub(crate) fn directory(&self) -> PgWorkspaceDirectory {
        PgWorkspaceDirectory::new(self.default_context.repository.clone())
    }

    pub(crate) fn catalog(&self) -> &Arc<TrustedReleaseCatalog> {
        &self.catalog
    }

    pub(crate) fn set_protection_key(&self, key: SnapshotProtectionKey) {
        let _ = self.protection_key.set(key);
    }

    pub(crate) fn attach_workload_cache(&self, cache: Arc<WorkloadBindingCache>) {
        let _ = self.workload_auth_cache.set(cache);
    }

    pub(crate) fn invalidate_workload_pair(&self, namespace: &str, service_account: &str) {
        if let Some(cache) = self.workload_auth_cache.get() {
            cache.invalidate_pair(namespace, service_account);
        }
    }

    pub(crate) fn invalidate_workload_all(&self) {
        if let Some(cache) = self.workload_auth_cache.get() {
            cache.invalidate_all();
        }
    }

    pub(crate) fn workspace_context(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Arc<WorkspaceContext>, String> {
        if workspace == &self.default_workspace {
            return Ok(Arc::clone(&self.default_context));
        }
        // Composition takes an exclusive publication file lock. Serialize only
        // first use of this workspace and let a failed initialization retry.
        let slot = self
            .workspaces
            .lock()
            .map_err(|_| "management workspace registry unavailable".to_owned())?
            .entry(workspace.clone())
            .or_default()
            .clone();
        let mut context = slot
            .lock()
            .map_err(|_| "management workspace initialization unavailable".to_owned())?;
        if let Some(existing) = context.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let composed = Arc::new(self.compose_workspace(workspace)?);
        *context = Some(Arc::clone(&composed));
        Ok(composed)
    }

    pub(crate) fn initialize_new_workspace(&self, workspace: &WorkspaceId) -> Result<(), String> {
        if workspace == &self.default_workspace {
            return Ok(());
        }
        let repo = self
            .default_context
            .repository
            .for_workspace(workspace.clone());
        if let Some(key) = self.protection_key.get() {
            let snapshots =
                PgGatewaySnapshots::open(repo, key.clone()).map_err(|error| error.to_string())?;
            snapshots
                .initialize_workspace()
                .map_err(|error| error.to_string())?;
        }
        let _ = self.workspace_context(workspace)?;
        Ok(())
    }

    fn compose_workspace(&self, workspace: &WorkspaceId) -> Result<WorkspaceContext, String> {
        let repository = self
            .default_context
            .repository
            .for_workspace(workspace.clone());
        let ws_root = workspace_storage_root(&self.root, workspace);
        std::fs::create_dir_all(&ws_root).map_err(|error| error.to_string())?;

        let (observation_query, observation_store): (
            Arc<dyn ObservationQueryPort>,
            Option<Arc<PgObservationStore>>,
        ) = if let Some(base_store) = &self.observation_template {
            let epoch = self.ensure_workspace_epoch(&repository)?;
            let mut store = base_store
                .for_workspace(
                    workspace.clone(),
                    epoch,
                    base_store.distributed_deletions_enabled(),
                )
                .map_err(|_| "management observation schema unavailable".to_owned())?;
            store
                .bind_authority(workspace)
                .map_err(|_| "management observation cursor key mismatch".to_owned())?;
            if base_store.distributed_deletions_enabled() {
                store.enable_distributed_deletions(workspace).map_err(|_| {
                    "management deletion compensation schema unavailable".to_owned()
                })?;
            }
            let store = Arc::new(store);
            (store.clone(), Some(store))
        } else {
            (Arc::clone(&self.fallback_observation_query), None)
        };

        compose_workspace_context(
            repository,
            workspace.clone(),
            &ws_root,
            Arc::clone(&self.catalog),
            self.probe.clone(),
            self.budget_read.clone(),
            observation_query,
            observation_store,
            Arc::clone(&self.value_scope),
            self.diagnostics.clone(),
        )
    }

    fn ensure_workspace_epoch(&self, repository: &PgControlRepository) -> Result<String, String> {
        if let Some(key) = self.protection_key.get() {
            let snapshots = PgGatewaySnapshots::open(repository.clone(), key.clone())
                .map_err(|_| "management observation epoch unavailable".to_owned())?;
            return snapshots
                .initialize_workspace()
                .map_err(|_| "management observation epoch unavailable".to_owned());
        }
        Err("management snapshot protection key unavailable".to_owned())
    }
}

fn workspace_storage_root(base: &Path, workspace: &WorkspaceId) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(workspace.as_str().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    base.join("management-workspaces").join(hex)
}

#[allow(clippy::too_many_arguments)]
fn compose_workspace_context(
    repository: PgControlRepository,
    workspace: WorkspaceId,
    root: &Path,
    catalog: Arc<TrustedReleaseCatalog>,
    probe: Option<ManagementProbeConfig>,
    budget_read: Option<Arc<ManagementBudgetReader>>,
    observation_query: Arc<dyn ObservationQueryPort>,
    observation_store: Option<Arc<PgObservationStore>>,
    value_scope: Arc<dyn ValueScopePort>,
    diagnostics: DiagnosticsPort,
) -> Result<WorkspaceContext, String> {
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
        observation_query,
        Arc::new(HostClock),
        value_scope,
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
        ports =
            ports.with_classifier_diagnostic(probe.open(repository.clone(), root, diagnostics)?);
    }
    ports.role = ControlRole::Management;
    let authority = Arc::new(ManagementAuthority(repository.clone(), provider.clone()));
    Ok(WorkspaceContext {
        repository,
        application: ApplicationService::new(ports),
        authority,
        provider,
        observation_store,
    })
}

pub(crate) struct EnterpriseRuntime {
    backup: Option<BackupParticipant>,
    quota_cleanup: Option<crate::management::quota_cleanup::Cleanup>,
    observation_maintenance: Option<super::enterprise_observation::Maintenance>,
    registry: Arc<EnterpriseWorkspaceRegistry>,
}

impl EnterpriseRuntime {
    pub(crate) fn open(
        database: PgConfig,
        workspace: WorkspaceId,
        root: &Path,
        options: ManagementStartOptions,
        diagnostics: DiagnosticsPort,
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
        diagnostics: DiagnosticsPort,
        executor: &tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let ManagementStartOptions {
            observation,
            probe,
            budget_read,
        } = options;
        let (mut observation, observation_store, observation_protection) =
            observation.resolve(&repository)?;
        let shared_deletion = observation.take_shared_deletion();
        let catalog = Arc::new(crate::release_catalog::load_production_release_catalog()?);
        let budget_read = budget_read
            .map(|config| ManagementBudgetReader::open(config, executor).map(Arc::new))
            .transpose()?;
        let quota_target = budget_read
            .as_deref()
            .map(crate::management::quota_cleanup::Target::from);

        let default_context = Arc::new(compose_workspace_context(
            repository.clone(),
            workspace.clone(),
            root,
            Arc::clone(&catalog),
            probe.clone(),
            budget_read.clone(),
            Arc::clone(&observation.query),
            observation_store.clone(),
            Arc::clone(&observation.value_scope),
            diagnostics.clone(),
        )?);

        // Once the maintenance writer is launched, return its lifecycle owner.
        let observation_maintenance = observation_store
            .clone()
            .map(|store| {
                super::enterprise_observation::Maintenance::start(
                    store,
                    repository.clone(),
                    workspace.clone(),
                    shared_deletion,
                    executor.clone(),
                )
            })
            .transpose()?;
        let quota_cleanup = quota_target.and_then(|target| match repository.usage_pool() {
            Ok(pool) => Some(target.start(pool, workspace.clone())),
            Err(_) => {
                eprintln!("management quota cleanup unavailable: database pool unavailable");
                None
            }
        });

        let protection_key = OnceLock::new();
        if let Some(key) =
            observation_protection.or_else(|| probe.as_ref().map(|p| p.provider_protection()))
        {
            let _ = protection_key.set(key);
        }
        let registry = Arc::new(EnterpriseWorkspaceRegistry {
            default_workspace: workspace,
            default_context,
            workspaces: Mutex::new(HashMap::new()),
            root: root.to_path_buf(),
            catalog,
            probe,
            budget_read,
            diagnostics,
            observation_template: observation_store,
            fallback_observation_query: observation.query,
            value_scope: observation.value_scope,
            protection_key,
            workload_auth_cache: OnceLock::new(),
        });

        Ok(Self {
            quota_cleanup,
            observation_maintenance,
            backup: None,
            registry,
        })
    }

    pub(crate) fn registry(&self) -> Arc<EnterpriseWorkspaceRegistry> {
        Arc::clone(&self.registry)
    }

    pub(crate) fn set_protection_key(&self, key: SnapshotProtectionKey) {
        self.registry.set_protection_key(key);
    }

    pub(crate) fn attach_workload_cache(&self, cache: Arc<WorkloadBindingCache>) {
        self.registry.attach_workload_cache(cache);
    }

    pub(crate) fn backup_freeze_requested(&self) -> bool {
        self.backup
            .as_ref()
            .is_some_and(|participant| participant.freeze_requested())
    }

    pub(crate) fn finish_backup_drain(&mut self, timeout: Duration) -> Result<(), String> {
        if let Some(backup) = self.backup.as_mut() {
            drain_repository_and_boot(&self.registry.default_context.repository, backup, timeout)?;
            self.backup.take();
        }
        Ok(())
    }

    pub(crate) fn observation_store(&self) -> Option<Arc<PgObservationStore>> {
        self.registry.default_context.observation_store.clone()
    }

    pub(crate) fn model_provider(&self) -> Option<Arc<EnterpriseProvider>> {
        self.registry.default_context.provider.clone()
    }

    pub(crate) fn repository(&self) -> PgControlRepository {
        self.registry.repository()
    }

    pub(crate) fn catalog(&self) -> &Arc<TrustedReleaseCatalog> {
        self.registry.catalog()
    }

    pub(crate) fn application(&self) -> ApplicationService {
        self.registry.default_context.application.clone()
    }

    pub(crate) fn authority(&self) -> Arc<dyn HostAuthority> {
        self.registry.default_context.authority.clone()
    }

    pub(crate) fn register_provider_input(
        &self,
        c: hiroute_application_api::ComputeCandidateRefV2,
        s: hiroute_domain::ProtectedSecret,
    ) -> Result<(), String> {
        self.registry
            .default_context
            .provider
            .as_ref()
            .ok_or("management provider input unavailable")?
            .register_input(c, s)
    }

    pub(crate) fn release_provider_input(&self, id: &str) -> Result<(), String> {
        self.registry
            .default_context
            .provider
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
pub(crate) struct ManagementAuthority(PgControlRepository, Option<Arc<EnterpriseProvider>>);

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
