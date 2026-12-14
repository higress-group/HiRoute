//! Management-only, best-effort Tier2 ingestion. This is independent of Tier1
//! WAL/accounting ACKs and exposes no new public network endpoint.
use super::*;
use crate::snapshot::{PgGatewaySnapshots, Tier2ContentAuthority};
use hiroute_domain::*;
use std::time::Instant;
use tokio_postgres::Transaction;
pub(super) mod announce;
mod capacity;
mod content;
mod coverage;
mod publish;
mod receipt;
pub(super) mod receive;
mod record;
mod registration;
mod tail;
#[cfg(test)]
mod tests;
pub use hiroute_domain::{
    Tier2Channel, Tier2CoverageReportV1, Tier2GapRangeV1, Tier2StreamCoverageV1, Tier2TailCause,
};
pub use hiroute_observation::writer::IngestOutcome;
pub(crate) use publish::{read_verified_legacy, textual, verify_live_chunk};
pub(super) use receipt::compact_receipts;
pub use record::Tier2Record;
pub use registration::Tier2HolderGrant;
pub use tail::Tier2TailNotice;

// The SQL counter owns the shared staging/wire capacity under its row lock.
// Surface this optional-content limit without disguising unrelated DB failures.
pub(super) fn retained_capacity_error(error: tokio_postgres::Error) -> Error {
    if is_retained_capacity(&error) {
        Error::ScopeTooLarge
    } else {
        storage(error)
    }
}

fn is_retained_capacity(error: &tokio_postgres::Error) -> bool {
    error.as_db_error().is_some_and(|error| {
        error.code() == &tokio_postgres::error::SqlState::CHECK_VIOLATION
            && error.constraint() == Some("observation_tier2_retained_capacity")
    })
}

pub(crate) const TABLES: &[(&str, &[&str])] = &[
    (
        "observation_tier2_revoked",
        &["workspace", "control_epoch", "authorization_id"],
    ),
    (
        "observation_tier2_grant",
        &[
            "workspace",
            "control_epoch",
            "authorization_id",
            "channel",
            "claim_uid",
            "namespace",
            "service_account",
            "pod_name",
            "pod_uid",
            "grant_digest",
            "revoked",
        ],
    ),
    (
        "observation_tier2_binding",
        &[
            "workspace",
            "control_epoch",
            "authorization_id",
            "channel",
            "process_epoch",
            "producer_id",
            "producer_epoch",
            "stream_id",
        ],
    ),
    (
        "observation_tier2_tail",
        &[
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "cause",
        ],
    ),
    ("observation_tier2_version", &["singleton", "version"]),
    (
        "observation_tier2_stream",
        &[
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "contiguous",
            "accounted",
            "received",
        ],
    ),
    (
        "observation_tier2_event",
        &[
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "sequence",
            "event_id",
            "digest",
            "bundle",
            "request_id",
            "session_id",
            "feedback",
            "data_record",
        ],
    ),
    (
        "observation_tier2_receipt_stream",
        &[
            "id",
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
        ],
    ),
    (
        "observation_tier2_receipt",
        &[
            "receipt_stream_id",
            "sequence",
            "event_id",
            "digest",
            "bundle",
            "contiguous",
            "content_ack",
            "data_record",
        ],
    ),
    (
        "observation_tier2_receipt_compaction",
        &[
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "sequence",
            "moved",
            "drained",
        ],
    ),
    (
        "observation_tier2_capacity_rejection",
        &[
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "sequence",
        ],
    ),
    (
        "observation_tier2_gap",
        &[
            "workspace",
            "control_epoch",
            "channel",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "first_sequence",
            "last_sequence",
            "known_loss",
            "session_id",
            "reason",
        ],
    ),
    (
        "observation_tier2_capture",
        &[
            "workspace",
            "control_epoch",
            "request_id",
            "direction",
            "fork_id",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "begin_sequence",
            "terminal_sequence",
            "metadata",
            "bundle",
            "next_chunk",
            "state",
            "partial",
            "active_content",
            "expires_at_ms",
        ],
    ),
    (
        "observation_tier2_part",
        &[
            "workspace",
            "control_epoch",
            "request_id",
            "content_id",
            "metadata",
            "byte_count",
            "body_sha256",
            "published",
            "expires_at_ms",
        ],
    ),
    (
        "observation_tier2_chunk",
        &[
            "workspace",
            "control_epoch",
            "request_id",
            "content_id",
            "ordinal",
            "body",
            "sha256",
        ],
    ),
    (
        "observation_tier2_usage",
        &["workspace", "control_epoch", "retained_bytes"],
    ),
    (
        "observation_tier2_integrity",
        &[
            "workspace",
            "control_epoch",
            "request_id",
            "content_id",
            "body_sha256",
            "source_bundle",
            "key_epoch",
        ],
    ),
    (
        "observation_tier2_live_chunk",
        &[
            "workspace",
            "control_epoch",
            "request_id",
            "content_id",
            "ordinal",
            "sha256",
        ],
    ),
    (
        "observation_tier2_context_owner",
        &["workspace", "control_epoch", "session_id", "request_id"],
    ),
    (
        "observation_tier2_lifecycle",
        &[
            "workspace",
            "control_epoch",
            "request_id",
            "producer_id",
            "producer_epoch",
            "stream_id",
            "event_id",
            "envelope",
        ],
    ),
];

#[derive(Clone)]
pub struct PgTier2Store {
    pool: PgPool,
    snapshots: PgGatewaySnapshots,
    workspace: WorkspaceId,
    epoch: String,
    content_enabled: bool,
    managed_capture: bool,
}
impl PgTier2Store {
    pub fn new(snapshots: PgGatewaySnapshots, content_enabled: bool) -> Result<Self, Error> {
        let workspace = snapshots.workspace().clone();
        let epoch = snapshots.initialize_workspace().map_err(storage)?;
        let pool = snapshots
            .control_repository()
            .usage_pool()
            .map_err(storage)?;
        Ok(Self {
            pool,
            snapshots,
            workspace,
            epoch,
            content_enabled,
            managed_capture: false,
        })
    }
    pub fn new_managed(snapshots: PgGatewaySnapshots) -> Result<Self, Error> {
        let mut store = Self::new(snapshots, true)?;
        store.managed_capture = true;
        Ok(store)
    }
    pub fn workspace(&self) -> &WorkspaceId {
        &self.workspace
    }
    pub fn control_epoch(&self) -> &str {
        &self.epoch
    }
    pub async fn receive(
        &self,
        records: &[Tier2Record],
        deadline: Instant,
    ) -> Result<Vec<IngestOutcome>, Error> {
        tokio::time::timeout_at(
            deadline.into(),
            self.receive_inner(records, None, &[], deadline),
        )
        .await
        .map_err(|_| Error::ReadTimeout)?
    }
    /// Production calls retain the live T12 process-session fence through commit.
    pub async fn receive_for_instance(
        &self,
        records: &[Tier2Record],
        instance: &hiroute_control_protocol::v1::InstanceIdentity,
        grants: &[Option<Tier2HolderGrant>],
        deadline: Instant,
    ) -> Result<Vec<IngestOutcome>, Error> {
        tokio::time::timeout_at(
            deadline.into(),
            self.receive_inner(records, Some(instance), grants, deadline),
        )
        .await
        .map_err(|_| Error::ReadTimeout)?
    }
}

pub(crate) async fn install(tx: &deadpool_postgres::Transaction<'_>) -> Result<(), PgError> {
    tx.batch_execute(include_str!("schema.sql"))
        .await
        .map_err(PgError::database)
}

/// Invoked in the original deletion/retention transaction; a staged body must
/// disappear even when it never reached the public content tables.
pub(crate) async fn purge_request(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
) -> Result<(), Error> {
    super::upstream_wire::purge_request(tx, workspace, epoch, request).await?;
    tx.execute("DELETE FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&request]).await.map_err(storage)?;
    tx.execute("DELETE FROM observation_tier2_capture WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&request]).await.map_err(storage)?;
    Ok(())
}

fn numeric(value: &str) -> Result<u64, Error> {
    value.parse().map_err(|_| Error::Corrupt)
}
fn identity(record: &Tier2Record) -> ObservationFeedbackIdentityV1 {
    let s = record.stream();
    ObservationFeedbackIdentityV1 {
        channel: record.channel().as_str().into(),
        producer_id: s.producer_id.to_string(),
        producer_epoch: s.producer_epoch.to_string(),
        stream_id: s.stream_id.to_string(),
    }
}
fn nack(
    record: &Tier2Record,
    expected: u64,
    retryable: bool,
    detail: ObservationNackDetailV1,
) -> IngestOutcome {
    IngestOutcome::Nack(ObservationNackV1 {
        schema_version: OBSERVATION_NACK_SCHEMA_V1.into(),
        identity: identity(record),
        rejected_sequence: record.sequence(),
        expected_sequence: expected,
        retryable,
        detail,
    })
}
