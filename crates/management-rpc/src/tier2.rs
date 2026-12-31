//! Tier2 business adapter for a fresh T09-reviewed caller. Its separate optional
//! wire service never returns Tier1 accounting watermarks.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use hiroute_control_protocol::v1::InstanceIdentity;
use hiroute_management_storage::observation_query::tier2::{
    IngestOutcome, PgTier2Store, Tier2Channel, Tier2HolderGrant, Tier2Record,
};
use tokio::sync::Semaphore;
use tonic::Status;

use crate::{WorkloadIdentity, review::ProcessEpochValidation};
pub mod wire;

/// All limits are explicit deployment inputs; no production calibration is
/// inferred from the Tier1 receiver or the optional-content sender's queue.
pub struct Tier2ReceiverLimits {
    pub max_batch_records: usize,
    pub max_batch_bytes: usize,
    pub max_in_flight: usize,
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid Tier2 receiver configuration")]
pub struct InvalidTier2Configuration;

/// Multi-workspace Tier 2 store resolver. Implementations share a single PG pool
/// and snapshot protection key and return `PermissionDenied` for archived/missing workspaces.
#[tonic::async_trait]
pub trait Tier2StoreResolver: Send + Sync + 'static {
    async fn resolve_store(
        &self,
        workspace_id: &str,
    ) -> Result<(Arc<PgTier2Store>, String), Status>;
}

#[derive(Clone)]
enum Tier2Backend {
    Static {
        store: Arc<PgTier2Store>,
        authority: Arc<Authority>,
    },
    Dynamic {
        resolver: Arc<dyn Tier2StoreResolver>,
    },
}

#[derive(Clone)]
pub struct Tier2Receiver {
    backend: Tier2Backend,
    limits: Arc<Limits>,
    direct_grants: Arc<Mutex<DirectGrantCache>>,
}

const MAX_CACHED_DIRECT_GRANTS: usize = 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct DirectGrantKey {
    workspace_id: String,
    binding_generation: u64,
    namespace: String,
    service_account: String,
    pod_name: String,
    pod_uid: String,
    channel: Tier2Channel,
}

impl DirectGrantKey {
    fn from_instance(
        workspace_id: &str,
        binding_generation: u64,
        instance: &InstanceIdentity,
        channel: Tier2Channel,
    ) -> Self {
        Self {
            workspace_id: workspace_id.to_owned(),
            binding_generation,
            namespace: instance.namespace.clone(),
            service_account: instance.service_account.clone(),
            pod_name: instance.pod_name.clone(),
            pod_uid: instance.pod_uid.clone(),
            channel,
        }
    }
}

#[derive(Default)]
struct DirectGrantCache {
    entries: HashMap<DirectGrantKey, Tier2HolderGrant>,
    order: VecDeque<DirectGrantKey>,
}

impl DirectGrantCache {
    fn get(&self, key: &DirectGrantKey) -> Option<Tier2HolderGrant> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: DirectGrantKey, grant: Tier2HolderGrant) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = grant;
            return;
        }
        while self.entries.len() >= MAX_CACHED_DIRECT_GRANTS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, grant);
    }

    fn remove(&mut self, key: &DirectGrantKey) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }
}

struct Limits {
    records: usize,
    bytes: usize,
    timeout: Duration,
    permits: Semaphore,
}

#[derive(Clone)]
struct Authority {
    workspace: String,
    epoch: String,
}
impl Tier2Receiver {
    fn validate_limits(limits: &Tier2ReceiverLimits) -> Result<(), InvalidTier2Configuration> {
        if limits.max_batch_records == 0
            || limits.max_batch_bytes == 0
            || limits.max_in_flight == 0
            || limits.max_in_flight > Semaphore::MAX_PERMITS
            || limits.timeout.is_zero()
            || Instant::now().checked_add(limits.timeout).is_none()
        {
            return Err(InvalidTier2Configuration);
        }
        Ok(())
    }

    pub fn new_direct_managed(
        store: Arc<PgTier2Store>,
        limits: Tier2ReceiverLimits,
    ) -> Result<Self, InvalidTier2Configuration> {
        Self::validate_limits(&limits)?;
        let authority = Authority::new(store.workspace().as_str(), store.control_epoch())?;
        Ok(Self {
            backend: Tier2Backend::Static {
                store,
                authority: Arc::new(authority),
            },
            limits: Arc::new(Limits {
                records: limits.max_batch_records,
                bytes: limits.max_batch_bytes,
                timeout: limits.timeout,
                permits: Semaphore::new(limits.max_in_flight),
            }),
            direct_grants: Arc::new(Mutex::new(DirectGrantCache::default())),
        })
    }

    pub fn new_multi_workspace(
        resolver: Arc<dyn Tier2StoreResolver>,
        limits: Tier2ReceiverLimits,
    ) -> Result<Self, InvalidTier2Configuration> {
        Self::validate_limits(&limits)?;
        Ok(Self {
            backend: Tier2Backend::Dynamic { resolver },
            limits: Arc::new(Limits {
                records: limits.max_batch_records,
                bytes: limits.max_batch_bytes,
                timeout: limits.timeout,
                permits: Semaphore::new(limits.max_in_flight),
            }),
            direct_grants: Arc::new(Mutex::new(DirectGrantCache::default())),
        })
    }

    async fn resolve_backend(
        &self,
        caller: &WorkloadIdentity,
    ) -> Result<(Arc<PgTier2Store>, Authority, bool), Status> {
        match &self.backend {
            Tier2Backend::Static { store, authority } => {
                if caller
                    .workspace_id
                    .as_deref()
                    .is_some_and(|bound| bound != authority.workspace)
                {
                    return Err(Status::permission_denied("Tier2 workspace mismatch"));
                }
                Ok((Arc::clone(store), (**authority).clone(), false))
            }
            Tier2Backend::Dynamic { resolver } => {
                let bound = caller
                    .workspace_id
                    .as_deref()
                    .ok_or_else(|| Status::permission_denied("missing bound workspace"))?;
                let (store, epoch) = resolver.resolve_store(bound).await?;
                let authority = Authority::new(bound, &epoch)
                    .map_err(|_| Status::unavailable("Tier2 workspace epoch invalid"))?;
                Ok((store, authority, true))
            }
        }
    }

    async fn resolve_direct_grant(
        &self,
        store: &PgTier2Store,
        workspace_id: &str,
        binding_generation: u64,
        instance: &InstanceIdentity,
        channel: Tier2Channel,
        bypass_cache: bool,
    ) -> Result<Tier2HolderGrant, Status> {
        let key =
            DirectGrantKey::from_instance(workspace_id, binding_generation, instance, channel);
        if !bypass_cache
            && let Some(cached) = self
                .direct_grants
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key)
        {
            return Ok(cached);
        }
        let created = store
            .ensure_direct_holder_grant(instance, channel)
            .await
            .map_err(|_| Status::unavailable("Tier2 direct holder admission unconfirmed"))?;
        self.direct_grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, created.clone());
        Ok(created)
    }

    fn invalidate_direct_grants(
        &self,
        workspace_id: &str,
        binding_generation: u64,
        instance: &InstanceIdentity,
        channels: &[Tier2Channel],
    ) {
        let mut cache = self
            .direct_grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for &channel in channels {
            cache.remove(&DirectGrantKey::from_instance(
                workspace_id,
                binding_generation,
                instance,
                channel,
            ));
        }
    }

    /// A future transport can forward its original inbound deadline. Admission
    /// and the actual PG commit consume the same budget. Overload
    /// rejects immediately instead of retaining unbounded waiting batch bodies.
    pub async fn receive_before(
        &self,
        caller: WorkloadIdentity,
        instance: InstanceIdentity,
        records: Vec<Tier2Record>,
        inbound_deadline: Instant,
    ) -> Result<Vec<IngestOutcome>, Status> {
        let deadline = inbound_deadline.min(
            Instant::now()
                .checked_add(self.limits.timeout)
                .ok_or_else(deadline_elapsed)?,
        );
        check_deadline(deadline)?;
        check_instance(&caller, &instance)?;
        if records.is_empty() {
            return Err(Status::invalid_argument("empty Tier2 batch"));
        }
        if records.len() > self.limits.records {
            return Err(Status::resource_exhausted(
                "Tier2 batch record budget exceeded",
            ));
        }
        let mut bytes = 0usize;
        for record in &records {
            check_deadline(deadline)?;
            bytes = bytes
                .checked_add(record.encoded_bytes())
                .ok_or_else(batch_bytes_exceeded)?;
            if bytes > self.limits.bytes {
                return Err(batch_bytes_exceeded());
            }
        }
        let admitted = async {
            let _permit = self
                .limits
                .permits
                .try_acquire()
                .map_err(|error| match error {
                    tokio::sync::TryAcquireError::NoPermits => {
                        Status::resource_exhausted("Tier2 receiver busy")
                    }
                    tokio::sync::TryAcquireError::Closed => {
                        eprintln!("management Tier2 receive: stage=permit_closed");
                        Status::unavailable("Tier2 receiver unavailable")
                    }
                })?;
            check_deadline(deadline)?;
            let (store, authority, deny_workspace_mismatch) = self.resolve_backend(&caller).await?;
            authority.validate_direct_records_with_mode(
                &records,
                deadline,
                deny_workspace_mismatch,
            )?;
            let mut by_channel: HashMap<Tier2Channel, Tier2HolderGrant> = HashMap::new();
            let mut grants = Vec::with_capacity(records.len());
            for record in &records {
                let channel = record.channel();
                let grant = match by_channel.get(&channel) {
                    Some(existing) => existing.clone(),
                    None => {
                        let resolved = self
                            .resolve_direct_grant(
                                &store,
                                &authority.workspace,
                                caller.binding_generation,
                                &instance,
                                channel,
                                false,
                            )
                            .await?;
                        by_channel.insert(channel, resolved.clone());
                        resolved
                    }
                };
                grants.push(Some(grant));
            }
            let receive_result = match store
                .receive_for_instance(&records, &instance, &grants, deadline)
                .await
            {
                Err(hiroute_management_storage::observation_query::Error::Unauthorized) => {
                    let channels: Vec<Tier2Channel> = by_channel.keys().copied().collect();
                    self.invalidate_direct_grants(
                        &authority.workspace,
                        caller.binding_generation,
                        &instance,
                        &channels,
                    );
                    by_channel.clear();
                    grants.clear();
                    for record in &records {
                        let channel = record.channel();
                        let grant = match by_channel.get(&channel) {
                            Some(existing) => existing.clone(),
                            None => {
                                let resolved = self
                                    .resolve_direct_grant(
                                        &store,
                                        &authority.workspace,
                                        caller.binding_generation,
                                        &instance,
                                        channel,
                                        true,
                                    )
                                    .await?;
                                by_channel.insert(channel, resolved.clone());
                                resolved
                            }
                        };
                        grants.push(Some(grant));
                    }
                    store
                        .receive_for_instance(&records, &instance, &grants, deadline)
                        .await
                }
                other => other,
            };
            receive_result.map_err(|error| {
                use hiroute_management_storage::observation_query::Error as ObservationQueryError;
                let category = match error {
                    ObservationQueryError::ScopeTooLarge => "scope_too_large",
                    ObservationQueryError::Unauthorized => "unauthorized",
                    ObservationQueryError::NotFound => "not_found",
                    ObservationQueryError::InvalidQuery => "invalid_query",
                    ObservationQueryError::Unavailable => "unavailable",
                    ObservationQueryError::ReadTimeout => "read_timeout",
                    ObservationQueryError::ReaderBusy => "reader_busy",
                    ObservationQueryError::IndexUnavailable => "index_unavailable",
                    ObservationQueryError::Corrupt => "corrupt",
                    ObservationQueryError::StalePreview => "stale_preview",
                    ObservationQueryError::RevisionConflict => "revision_conflict",
                };
                eprintln!("management Tier2 receive: stage=store_receive error={category}");
                Status::unavailable("Tier2 commit unconfirmed")
            })
        };
        let result = tokio::time::timeout_at(deadline.into(), admitted)
            .await
            .map_err(|_| deadline_elapsed())?;
        // The future and timer may both become ready during one poll. Never
        // publish a late ACK; exact-record replay resolves an unknown commit.
        check_deadline(deadline)?;
        result
    }
}
impl Authority {
    fn new(workspace: &str, epoch: &str) -> Result<Self, InvalidTier2Configuration> {
        if !portable(workspace) || !portable(epoch) {
            return Err(InvalidTier2Configuration);
        }
        Ok(Self {
            workspace: workspace.into(),
            epoch: epoch.into(),
        })
    }
    #[cfg(test)]
    fn validate_direct_records(
        &self,
        records: &[Tier2Record],
        deadline: Instant,
    ) -> Result<(), Status> {
        self.validate_direct_records_with_mode(records, deadline, false)
    }

    fn validate_direct_records_with_mode(
        &self,
        records: &[Tier2Record],
        deadline: Instant,
        deny_workspace_mismatch: bool,
    ) -> Result<(), Status> {
        for record in records {
            check_deadline(deadline)?;
            let source = record.source();
            if source.workspace_id != self.workspace {
                return Err(if deny_workspace_mismatch {
                    Status::permission_denied("Tier2 record workspace mismatch")
                } else {
                    quarantined()
                });
            }
            if source.control_epoch != self.epoch {
                return Err(quarantined());
            }
            if source.bundle_revision == 0 || source.bundle_sha256.len() != 32 {
                return Err(Status::invalid_argument("invalid Tier2 source version"));
            }
            let stream = record.stream();
            check_producer_coordinates(
                stream.producer_id.as_str(),
                stream.producer_epoch.as_str(),
                stream.stream_id.as_str(),
            )?;
        }
        Ok(())
    }
}
fn check_instance(caller: &WorkloadIdentity, instance: &InstanceIdentity) -> Result<(), Status> {
    if !caller.matches_instance(instance, ProcessEpochValidation::Portable) {
        return Err(Status::permission_denied(
            "Tier2 workload identity mismatch",
        ));
    }
    Ok(())
}

fn portable(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

fn check_deadline(deadline: Instant) -> Result<(), Status> {
    if Instant::now() >= deadline {
        Err(deadline_elapsed())
    } else {
        Ok(())
    }
}

fn deadline_elapsed() -> Status {
    Status::deadline_exceeded("Tier2 receiver deadline elapsed")
}
fn batch_bytes_exceeded() -> Status {
    Status::resource_exhausted("Tier2 batch byte budget exceeded")
}
fn quarantined() -> Status {
    Status::failed_precondition("Tier2 accounting generation quarantined")
}

#[cfg(test)]
mod tests;
impl Tier2Receiver {
    /// Bind fresh workload-authenticated channel identities to the current process.
    pub async fn announce_before(
        &self,
        caller: WorkloadIdentity,
        instance: InstanceIdentity,
        anchor: hiroute_control_protocol::v1::BundleVersion,
        streams: Vec<hiroute_control_protocol::tier2::v1::Tier2Stream>,
        uncertain_tail: bool,
        inbound_deadline: Instant,
    ) -> Result<(), Status> {
        let deadline = inbound_deadline.min(
            Instant::now()
                .checked_add(self.limits.timeout)
                .ok_or_else(deadline_elapsed)?,
        );
        check_deadline(deadline)?;
        check_instance(&caller, &instance)?;
        // A generation has at most the existing content/lifecycle stream pair.
        if streams.is_empty() || streams.len() > 2 {
            return Err(Status::invalid_argument("invalid Tier2 announcement"));
        }
        let admitted = async {
            let _permit = self
                .limits
                .permits
                .try_acquire()
                .map_err(|_| Status::resource_exhausted("Tier2 receiver busy"))?;
            let (store, authority, deny_workspace_mismatch) = self.resolve_backend(&caller).await?;
            if anchor.workspace_id != authority.workspace {
                return Err(if deny_workspace_mismatch {
                    Status::permission_denied("Tier2 announcement workspace mismatch")
                } else {
                    quarantined()
                });
            }
            if anchor.control_epoch != authority.epoch {
                return Err(quarantined());
            }
            let mut notices = Vec::with_capacity(streams.len());
            let mut grants = Vec::with_capacity(streams.len());
            let mut channels = std::collections::HashSet::new();
            for stream in streams {
                let channel = match stream.channel.as_str() {
                    "conversation_content" => Tier2Channel::ConversationContent,
                    "lifecycle" => Tier2Channel::Lifecycle,
                    _ => return Err(Status::invalid_argument("invalid Tier2 channel")),
                };
                if !channels.insert(channel) {
                    return Err(Status::invalid_argument("duplicate Tier2 channel"));
                }
                let grant = {
                    check_producer_coordinates(
                        &stream.producer_id,
                        &stream.producer_epoch,
                        &stream.stream_id,
                    )?;
                    Some(
                        self.resolve_direct_grant(
                            &store,
                            &authority.workspace,
                            caller.binding_generation,
                            &instance,
                            channel,
                            false,
                        )
                        .await?,
                    )
                };
                grants.push(grant);
                notices.push(hiroute_management_storage::observation_query::tier2::Tier2TailNotice {
                    channel, producer_id: stream.producer_id, producer_epoch: stream.producer_epoch,
                    stream_id: stream.stream_id,
                    cause: hiroute_management_storage::observation_query::tier2::Tier2TailCause::ProducerReplaced,
                });
            }
            let announce_result = match store
                .announce(
                    &instance,
                    &anchor,
                    &notices,
                    &grants,
                    uncertain_tail,
                    deadline,
                )
                .await
            {
                Err(hiroute_management_storage::observation_query::Error::Unauthorized) => {
                    let channel_list: Vec<Tier2Channel> = channels.iter().copied().collect();
                    self.invalidate_direct_grants(
                        &authority.workspace,
                        caller.binding_generation,
                        &instance,
                        &channel_list,
                    );
                    let mut refreshed = Vec::with_capacity(notices.len());
                    for notice in &notices {
                        refreshed.push(Some(
                            self.resolve_direct_grant(
                                &store,
                                &authority.workspace,
                                caller.binding_generation,
                                &instance,
                                notice.channel,
                                true,
                            )
                            .await?,
                        ));
                    }
                    store
                        .announce(
                            &instance,
                            &anchor,
                            &notices,
                            &refreshed,
                            uncertain_tail,
                            deadline,
                        )
                        .await
                }
                other => other,
            };
            announce_result.map_err(|_| Status::unavailable("Tier2 announcement unconfirmed"))?;
            Ok(())
        };
        tokio::time::timeout_at(deadline.into(), admitted)
            .await
            .map_err(|_| deadline_elapsed())??;
        check_deadline(deadline)
    }
}
fn check_producer_coordinates(
    producer_id: &str,
    producer_epoch: &str,
    stream_id: &str,
) -> Result<(), Status> {
    if [producer_id, producer_epoch, stream_id]
        .into_iter()
        .any(|value| !portable(value))
    {
        return Err(Status::invalid_argument(
            "invalid Tier2 producer coordinates",
        ));
    }
    Ok(())
}
