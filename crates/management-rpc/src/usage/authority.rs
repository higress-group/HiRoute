use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use hiroute_control_protocol::loss::v1::ReportLossEvidenceRequest;
use hiroute_control_protocol::v1::{ReportUsageBatchRequest, UsageRecord, UsageStream};
use hiroute_management_storage::{
    PgPool,
    tier1::loss::{EvidenceScope, registration_identities},
};
use serde::Deserialize;
use tonic::Status;

use crate::WorkloadIdentity;

/// Management's attachment decision for one retained PVC, including original
/// startup registrations from earlier processes that used the same volume.
pub struct WalClaim {
    pub claim_uid: String,
    pub holder: WorkloadIdentity,
    pub producers: Vec<WalProducer>,
}

pub struct WalProducer {
    pub producer_epoch: String,
    pub stream: UsageStream,
    pub producer_id: String,
    pub stream_id: String,
}

/// Built solely from trusted management inputs, never from report or SyncConfig claims.
pub struct UsageAuthority {
    pub(super) workspace: String,
    pub(super) control_epoch: String,
    by_stream: HashMap<UsageStream, HashMap<String, RegisteredProducer>>,
    sessions: Option<HashMap<String, String>>,
}

struct RegisteredProducer {
    holder: Arc<WorkloadIdentity>,
    claim_uid: String,
    producer_id: String,
    stream_id: String,
}

#[derive(Debug, thiserror::Error)]
#[error("incomplete or ambiguous management WAL assignment")]
pub struct InvalidAssignment;

impl UsageAuthority {
    pub fn new(
        workspace: String,
        control_epoch: String,
        claims: Vec<WalClaim>,
    ) -> Result<Self, InvalidAssignment> {
        if workspace.is_empty() || control_epoch.is_empty() {
            return Err(InvalidAssignment);
        }
        let mut seen_claims = HashSet::new();
        let mut by_stream = HashMap::<_, HashMap<_, _>>::new();
        for claim in claims {
            if claim.claim_uid.is_empty() || !seen_claims.insert(claim.claim_uid.clone()) {
                return Err(InvalidAssignment);
            }
            let holder = Arc::new(claim.holder);
            if [
                &holder.namespace,
                &holder.service_account,
                &holder.pod_name,
                &holder.pod_uid,
            ]
            .iter()
            .any(|field| field.is_empty())
            {
                return Err(InvalidAssignment);
            }
            for producer in claim.producers {
                if producer.stream == UsageStream::Unspecified
                    || producer.producer_epoch.is_empty()
                    || producer.producer_id.is_empty()
                    || producer.stream_id.is_empty()
                {
                    return Err(InvalidAssignment);
                }
                let registration = RegisteredProducer {
                    holder: Arc::clone(&holder),
                    claim_uid: claim.claim_uid.clone(),
                    producer_id: producer.producer_id,
                    stream_id: producer.stream_id,
                };
                if by_stream
                    .entry(producer.stream)
                    .or_default()
                    .insert(producer.producer_epoch, registration)
                    .is_some()
                {
                    return Err(InvalidAssignment);
                }
            }
        }
        Ok(Self {
            workspace,
            control_epoch,
            by_stream,
            sessions: None,
        })
    }

    pub(super) fn bind_sessions(mut self, sessions: HashMap<String, String>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    pub(super) fn session_bound(&self) -> bool {
        self.sessions.is_some()
    }

    fn allows_session(&self, claim_uid: &str, process_epoch: &str) -> bool {
        self.sessions.as_ref().is_none_or(|sessions| {
            sessions
                .get(claim_uid)
                .is_some_and(|epoch| epoch == process_epoch)
        })
    }

    pub(super) fn authorize(
        &self,
        caller: &WorkloadIdentity,
        batch: &ReportUsageBatchRequest,
    ) -> Result<(), Status> {
        let instance = batch
            .instance
            .as_ref()
            .ok_or_else(|| Status::unauthenticated("missing workload identity"))?;
        if instance.namespace != caller.namespace
            || instance.service_account != caller.service_account
            || instance.pod_name != caller.pod_name
            || instance.pod_uid != caller.pod_uid
        {
            return Err(Status::permission_denied("workload identity mismatch"));
        }
        if batch.batch_id.is_empty()
            || batch.records.is_empty()
            || batch.control_epoch.is_empty()
            || instance.process_epoch.is_empty()
        {
            return Err(invalid());
        }
        if batch.control_epoch != self.control_epoch {
            return Err(quarantined());
        }
        for record in &batch.records {
            let version = record.bundle_version.as_ref().ok_or_else(invalid)?;
            if version.workspace_id != self.workspace {
                return Err(Status::permission_denied("workspace mismatch"));
            }
            if version.control_epoch != self.control_epoch {
                return Err(quarantined());
            }
            let stream = UsageStream::try_from(record.stream).map_err(|_| invalid())?;
            if stream == UsageStream::Unspecified || record.producer_epoch.is_empty() {
                return Err(invalid());
            }
            let producer = self
                .by_stream
                .get(&stream)
                .and_then(|registrations| registrations.get(&record.producer_epoch))
                .filter(|registration| {
                    registration.holder.as_ref() == caller
                        && self.allows_session(&registration.claim_uid, &instance.process_epoch)
                })
                .ok_or_else(denied)?;
            producer.check_envelope(stream, record)?;
        }
        Ok(())
    }

    /// A diagnostic upload must own the original committed execution producer,
    /// including replay after an explicitly authorized PVC-holder replacement.
    pub(crate) fn authorize_wire_origin(
        &self,
        caller: &WorkloadIdentity,
        instance: &hiroute_control_protocol::v1::InstanceIdentity,
        record: &UsageRecord,
    ) -> Result<(), Status> {
        if record.stream != UsageStream::ExecutionFact as i32 {
            return Err(denied());
        }
        self.authorize(
            caller,
            &ReportUsageBatchRequest {
                instance: Some(instance.clone()),
                control_epoch: self.control_epoch.clone(),
                batch_id: "upstream-wire-origin".into(),
                records: vec![record.clone()],
            },
        )
    }

    /// The request scope is a guard against the trusted registry snapshot. A
    /// registration has no BundleVersion from which its accounting epoch can be inferred.
    pub(super) fn authorize_loss(
        &self,
        caller: &WorkloadIdentity,
        request: &ReportLossEvidenceRequest,
    ) -> Result<EvidenceScope, Status> {
        let instance = request
            .instance
            .as_ref()
            .ok_or_else(|| Status::unauthenticated("missing workload identity"))?;
        if instance.namespace != caller.namespace
            || instance.service_account != caller.service_account
            || instance.pod_name != caller.pod_name
            || instance.pod_uid != caller.pod_uid
        {
            return Err(Status::permission_denied("workload identity mismatch"));
        }
        if instance.process_epoch.is_empty()
            || request.batch_id.is_empty()
            || request.registration.is_empty()
        {
            return Err(Status::invalid_argument("invalid Tier 1 loss evidence"));
        }
        if request.workspace_id != self.workspace {
            return Err(Status::permission_denied("workspace mismatch"));
        }
        if request.control_epoch != self.control_epoch {
            return Err(quarantined());
        }
        if request.declarations.len() > PgPool::MAX_TIER1_LOSS_DECLARATIONS {
            return Err(Status::invalid_argument(
                "too many Tier 1 loss declarations",
            ));
        }
        if request.registration.len() > PgPool::MAX_TIER1_LOSS_REGISTRATION_BYTES {
            return Err(Status::invalid_argument(
                "Tier 1 loss registration exceeds the byte limit",
            ));
        }
        let identities = registration_identities(&request.registration)
            .map_err(|_| Status::invalid_argument("invalid Tier 1 producer registration"))?;
        let mut claim_uid = None;
        for identity in &identities {
            let stream = match identity.channel.as_str() {
                "execution_fact" => UsageStream::ExecutionFact,
                "run_relation" => UsageStream::RunRelation,
                "native_continuation" => UsageStream::NativeContinuation,
                _ => return Err(Status::invalid_argument("invalid Tier 1 loss stream")),
            };
            let producer = self
                .by_stream
                .get(&stream)
                .and_then(|registrations| registrations.get(&identity.producer_epoch))
                .filter(|producer| {
                    producer.holder.as_ref() == caller
                        && producer.producer_id == identity.producer_id
                        && producer.stream_id == identity.stream_id
                        && self.allows_session(&producer.claim_uid, &instance.process_epoch)
                })
                // An unresolved generation remains isolated with its original WAL.
                .ok_or_else(quarantined)?;
            if claim_uid
                .as_ref()
                .is_some_and(|claim| claim != &producer.claim_uid)
            {
                return Err(quarantined());
            }
            claim_uid = Some(producer.claim_uid.clone());
        }
        Ok(EvidenceScope {
            workspace: self.workspace.clone(),
            control_epoch: self.control_epoch.clone(),
            claim_uid: claim_uid.ok_or_else(quarantined)?,
            identities: identities.into(),
        })
    }
}

impl RegisteredProducer {
    fn check_envelope(&self, stream: UsageStream, record: &UsageRecord) -> Result<(), Status> {
        // Only extract the WAL registration fields carried inside these two envelopes.
        // T94 owns the full business projection and binds the inner epoch/event to the row.
        #[derive(Deserialize)]
        struct Origin {
            producer_id: String,
            stream_id: String,
        }
        #[derive(Deserialize)]
        struct Execution {
            producer: Origin,
        }
        let origin: Origin = match stream {
            UsageStream::ExecutionFact => {
                serde_json::from_slice::<Execution>(&record.envelope)
                    .map_err(|_| invalid())?
                    .producer
            }
            UsageStream::NativeContinuation => {
                serde_json::from_slice(&record.envelope).map_err(|_| invalid())?
            }
            // The original run link carries only the epoch; the stream identity is in
            // its T13 WAL sidecar, bound above by the unique (stream, epoch) assignment.
            UsageStream::RunRelation => return Ok(()),
            UsageStream::Unspecified => return Err(invalid()),
        };
        if origin.producer_id != self.producer_id || origin.stream_id != self.stream_id {
            return Err(denied());
        }
        Ok(())
    }
}

fn invalid() -> Status {
    Status::invalid_argument("invalid Tier 1 report")
}

fn denied() -> Status {
    Status::permission_denied("WAL producer is not assigned to this Pod")
}

pub(super) fn quarantined() -> Status {
    Status::failed_precondition("accounting epoch is fenced; retain the original WAL")
}
