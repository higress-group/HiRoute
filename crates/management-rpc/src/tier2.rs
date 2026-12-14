//! Tier2 business adapter for a fresh T09-reviewed caller. Its separate optional
//! wire service never returns Tier1 accounting watermarks.
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use hiroute_control_protocol::v1::InstanceIdentity;
use hiroute_management_storage::observation_query::tier2::{
    IngestOutcome, PgTier2Store, Tier2Channel, Tier2HolderGrant, Tier2Record,
};
use tokio::sync::{RwLock, Semaphore};
use tonic::Status;

use crate::WorkloadIdentity;
pub mod wire;

/// Management-owned admission, not a declaration supplied in a content batch.
pub struct Tier2ProducerAssignment {
    pub channel: Tier2Channel,
    pub producer_id: String,
    pub producer_epoch: String,
    pub stream_id: String,
    pub holder: WorkloadIdentity,
}

/// All limits are explicit deployment inputs; no production calibration is
/// inferred from the Tier1 receiver or the optional-content sender's queue.
pub struct Tier2ReceiverLimits {
    pub max_batch_records: usize,
    pub max_batch_bytes: usize,
    pub max_in_flight: usize,
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid Tier2 receiver configuration or producer assignment")]
pub struct InvalidTier2Configuration;

#[derive(Clone)]
pub struct Tier2Receiver {
    store: Arc<PgTier2Store>,
    admission: Arc<RwLock<Option<Authority>>>,
    limits: Arc<Limits>,
}

struct Limits {
    records: usize,
    bytes: usize,
    timeout: Duration,
    capacity: usize,
    permits: Semaphore,
}

type StreamKey = (Tier2Channel, String, String, String);
type HolderKey = (String, String, String, String, Tier2Channel);

struct Authority {
    workspace: String,
    epoch: String,
    assignments: HashMap<StreamKey, WorkloadIdentity>,
    holders: HashMap<HolderKey, Tier2HolderGrant>,
}

impl Tier2Receiver {
    pub fn new(
        store: Arc<PgTier2Store>,
        assignments: Vec<Tier2ProducerAssignment>,
        limits: Tier2ReceiverLimits,
    ) -> Result<Self, InvalidTier2Configuration> {
        if limits.max_batch_records == 0
            || limits.max_batch_bytes == 0
            || limits.max_in_flight == 0
            || limits.max_in_flight > Semaphore::MAX_PERMITS
            || limits.timeout.is_zero()
            || Instant::now().checked_add(limits.timeout).is_none()
        {
            return Err(InvalidTier2Configuration);
        }
        let authority = Authority::new(
            store.workspace().as_str(),
            store.control_epoch(),
            assignments,
        )?;
        Ok(Self {
            store,
            admission: Arc::new(RwLock::new(Some(authority))),
            limits: Arc::new(Limits {
                records: limits.max_batch_records,
                bytes: limits.max_batch_bytes,
                timeout: limits.timeout,
                capacity: limits.max_in_flight,
                permits: Semaphore::new(limits.max_in_flight),
            }),
        })
    }

    /// Withdraw all local clones and wait for their admitted commits to finish.
    /// Recovery must also fence other processes before replacing the PG epoch.
    pub async fn fence(&self) {
        *self.admission.write().await = None;
    }

    pub fn in_flight(&self) -> usize {
        self.limits.capacity - self.limits.permits.available_permits()
    }

    /// `caller` must be the fresh result of T09 TokenReview for this invocation.
    /// The adapter has producer assignments, not an authentication-result cache.
    pub async fn receive(
        &self,
        caller: WorkloadIdentity,
        instance: InstanceIdentity,
        records: Vec<Tier2Record>,
    ) -> Result<Vec<IngestOutcome>, Status> {
        let deadline = Instant::now()
            .checked_add(self.limits.timeout)
            .ok_or_else(deadline_elapsed)?;
        self.receive_before(caller, instance, records, deadline)
            .await
    }

    /// A future transport can forward its original inbound deadline. Fence
    /// admission and the actual PG commit consume the same budget. Overload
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
            // Tokio's writer-preferring lock prevents new batches barging past
            // a queued generation withdrawal. Keep this read guard through commit.
            let guard = self.admission.read().await;
            let authority = guard.as_ref().ok_or_else(quarantined)?;
            let grants = authority.authorize_managed(&caller, &records, deadline)?;
            let result = self
                .store
                .receive_for_instance(&records, &instance, &grants, deadline)
                .await
                .map_err(|error| {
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
                });
            drop(guard);
            result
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
    fn new(
        workspace: &str,
        epoch: &str,
        assignments: Vec<Tier2ProducerAssignment>,
    ) -> Result<Self, InvalidTier2Configuration> {
        if !portable(workspace) || !portable(epoch) {
            return Err(InvalidTier2Configuration);
        }
        let mut by_stream = HashMap::with_capacity(assignments.len());
        for assignment in assignments {
            if [
                &assignment.producer_id,
                &assignment.producer_epoch,
                &assignment.stream_id,
                &assignment.holder.namespace,
                &assignment.holder.service_account,
                &assignment.holder.pod_name,
                &assignment.holder.pod_uid,
            ]
            .into_iter()
            .any(|value| !portable(value))
            {
                return Err(InvalidTier2Configuration);
            }
            let key = (
                assignment.channel,
                assignment.producer_id,
                assignment.producer_epoch,
                assignment.stream_id,
            );
            if by_stream.insert(key, assignment.holder).is_some() {
                return Err(InvalidTier2Configuration);
            }
        }
        Ok(Self {
            workspace: workspace.into(),
            epoch: epoch.into(),
            assignments: by_stream,
            holders: HashMap::new(),
        })
    }

    #[cfg(test)]
    fn authorize(
        &self,
        caller: &WorkloadIdentity,
        records: &[Tier2Record],
        deadline: Instant,
    ) -> Result<(), Status> {
        for record in records {
            check_deadline(deadline)?;
            let source = record.source();
            if source.workspace_id != self.workspace || source.control_epoch != self.epoch {
                return Err(quarantined());
            }
            if source.bundle_revision == 0 || source.bundle_sha256.len() != 32 {
                return Err(Status::invalid_argument("invalid Tier2 source version"));
            }
            let stream = record.stream();
            self.authorize_stream(
                caller,
                record.channel(),
                stream.producer_id.as_str(),
                stream.producer_epoch.as_str(),
                stream.stream_id.as_str(),
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn authorize_stream(
        &self,
        caller: &WorkloadIdentity,
        channel: Tier2Channel,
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
        let key = (
            channel,
            producer_id.to_owned(),
            producer_epoch.to_owned(),
            stream_id.to_owned(),
        );
        if self.assignments.get(&key) != Some(caller) {
            return Err(Status::permission_denied(
                "unassigned Tier2 producer stream",
            ));
        }
        Ok(())
    }
}

fn check_instance(caller: &WorkloadIdentity, instance: &InstanceIdentity) -> Result<(), Status> {
    if !portable(&instance.process_epoch)
        || instance.namespace != caller.namespace
        || instance.service_account != caller.service_account
        || instance.pod_name != caller.pod_name
        || instance.pod_uid != caller.pod_uid
    {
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
    /// An announcement uses an exact existing assignment or an independently
    /// granted holder/channel. First tuple binding is persisted with the live
    /// process fence; incoming coordinates never create the underlying grant.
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
            let guard = self.admission.read().await;
            let authority = guard.as_ref().ok_or_else(quarantined)?;
            if anchor.workspace_id != authority.workspace || anchor.control_epoch != authority.epoch
            {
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
                grants.push(
                    authority
                        .authorize_or_holder(
                            &caller,
                            channel,
                            &stream.producer_id,
                            &stream.producer_epoch,
                            &stream.stream_id,
                        )?
                        .cloned(),
                );
                notices.push(hiroute_management_storage::observation_query::tier2::Tier2TailNotice {
                    channel, producer_id: stream.producer_id, producer_epoch: stream.producer_epoch,
                    stream_id: stream.stream_id,
                    cause: hiroute_management_storage::observation_query::tier2::Tier2TailCause::ProducerReplaced,
                });
            }
            self.store
                .announce(
                    &instance,
                    &anchor,
                    &notices,
                    &grants,
                    uncertain_tail,
                    deadline,
                )
                .await
                .map_err(|_| Status::unavailable("Tier2 announcement unconfirmed"))?;
            drop(guard);
            Ok(())
        };
        tokio::time::timeout_at(deadline.into(), admitted)
            .await
            .map_err(|_| deadline_elapsed())??;
        check_deadline(deadline)
    }
}

impl Tier2Receiver {
    pub fn new_managed(
        store: Arc<PgTier2Store>,
        mounts: &[crate::usage::registration::WalMount],
        limits: Tier2ReceiverLimits,
    ) -> Result<Self, InvalidTier2Configuration> {
        let grants = mounts
            .iter()
            .map(|mount| {
                if mount.volume.workspace_id != store.workspace().as_str()
                    || mount.volume.control_epoch != store.control_epoch()
                {
                    return Err(InvalidTier2Configuration);
                }
                let holder = &mount.holder;
                let digest = hiroute_domain::CanonicalDigest::of(&(
                    &mount.volume.claim_uid,
                    &holder.namespace,
                    &holder.service_account,
                    &holder.pod_name,
                    &holder.pod_uid,
                ))
                .map_err(|_| InvalidTier2Configuration)?;
                Ok(Tier2HolderGrant {
                    authorization_id: format!("managed-wal:{digest}"),
                    claim_uid: mount.volume.claim_uid.clone(),
                    namespace: holder.namespace.clone(),
                    service_account: holder.service_account.clone(),
                    pod_name: holder.pod_name.clone(),
                    pod_uid: holder.pod_uid.clone(),
                    channels: vec![Tier2Channel::ConversationContent, Tier2Channel::Lifecycle],
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new_with_holder_grants(store, Vec::new(), grants, Vec::new(), limits)
    }

    /// The policy and its volume/holder join come only from management. The
    /// first announced process/tuple is fixed in PG. Static grants require an
    /// explicit revocation and a distinct ID when the process changes.
    pub fn new_with_holder_grants(
        store: Arc<PgTier2Store>,
        assignments: Vec<Tier2ProducerAssignment>,
        grants: Vec<Tier2HolderGrant>,
        revoked: Vec<String>,
        limits: Tier2ReceiverLimits,
    ) -> Result<Self, InvalidTier2Configuration> {
        let receiver = Self::new(store, assignments, limits)?;
        let mut holders = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for grant in &grants {
            if [
                &grant.authorization_id,
                &grant.claim_uid,
                &grant.namespace,
                &grant.service_account,
                &grant.pod_name,
                &grant.pod_uid,
            ]
            .into_iter()
            .any(|value| !portable(value))
                || !ids.insert(grant.authorization_id.clone())
                || grant.channels.is_empty()
                || grant.channels.len() > 2
            {
                return Err(InvalidTier2Configuration);
            }
            for channel in &grant.channels {
                if !holders.insert((
                    grant.namespace.clone(),
                    grant.service_account.clone(),
                    grant.pod_name.clone(),
                    grant.pod_uid.clone(),
                    *channel,
                )) {
                    return Err(InvalidTier2Configuration);
                }
            }
        }
        if revoked.iter().any(|id| !portable(id)) {
            return Err(InvalidTier2Configuration);
        }
        receiver
            .store
            .install_holder_grants_blocking(grants.clone(), revoked)
            .map_err(|_| InvalidTier2Configuration)?;
        receiver
            .admission
            .try_write()
            .map_err(|_| InvalidTier2Configuration)?
            .as_mut()
            .ok_or(InvalidTier2Configuration)?
            .holders = grants
            .into_iter()
            .flat_map(|grant| {
                grant.channels.clone().into_iter().map(move |channel| {
                    (
                        (
                            grant.namespace.clone(),
                            grant.service_account.clone(),
                            grant.pod_name.clone(),
                            grant.pod_uid.clone(),
                            channel,
                        ),
                        grant.clone(),
                    )
                })
            })
            .collect();
        Ok(receiver)
    }
}

impl Authority {
    fn authorize_or_holder(
        &self,
        caller: &WorkloadIdentity,
        channel: Tier2Channel,
        producer_id: &str,
        producer_epoch: &str,
        stream_id: &str,
    ) -> Result<Option<&Tier2HolderGrant>, Status> {
        if [producer_id, producer_epoch, stream_id]
            .into_iter()
            .any(|value| !portable(value))
        {
            return Err(Status::invalid_argument(
                "invalid Tier2 producer coordinates",
            ));
        }
        let key = (
            channel,
            producer_id.to_owned(),
            producer_epoch.to_owned(),
            stream_id.to_owned(),
        );
        if let Some(assigned) = self.assignments.get(&key) {
            return if assigned == caller {
                Ok(None)
            } else {
                Err(Status::permission_denied(
                    "Tier2 stream belongs to another holder",
                ))
            };
        }
        self.holders
            .get(&(
                caller.namespace.clone(),
                caller.service_account.clone(),
                caller.pod_name.clone(),
                caller.pod_uid.clone(),
                channel,
            ))
            .map(Some)
            .ok_or_else(|| Status::permission_denied("unassigned Tier2 producer holder"))
    }
    fn authorize_managed(
        &self,
        caller: &WorkloadIdentity,
        records: &[Tier2Record],
        deadline: Instant,
    ) -> Result<Vec<Option<Tier2HolderGrant>>, Status> {
        records
            .iter()
            .map(|record| {
                check_deadline(deadline)?;
                let source = record.source();
                if source.workspace_id != self.workspace || source.control_epoch != self.epoch {
                    return Err(quarantined());
                }
                let stream = record.stream();
                self.authorize_or_holder(
                    caller,
                    record.channel(),
                    stream.producer_id.as_str(),
                    stream.producer_epoch.as_str(),
                    stream.stream_id.as_str(),
                )
                .map(|grant| grant.cloned())
            })
            .collect()
    }
}
