//! Optional exact upstream wire bodies. These are not conversation transcripts.
use super::*;
use crate::snapshot::PgGatewaySnapshots;
use hiroute_control_protocol::{
    tier2::v1::CompactWireBodyV1,
    upstream_capture::{
        LEGACY_BODY_BYTES, LEGACY_UPLOAD_SCHEMA, MAX_BODY_BYTES, UpstreamCaptureLimits,
        decode_compact_upload,
    },
    v1::{BundleVersion, InstanceIdentity, UsageRecord},
};
use prost::Message;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Instant};
use tokio::sync::Semaphore;

mod codec;
mod read;

pub use read::{UpstreamWireCapturePage, UpstreamWireCaptureRecord};

pub use hiroute_control_protocol::upstream_capture::MAX_UPLOAD_BYTES as MAX_PAYLOAD_BYTES;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    schema_version: String,
    request_id: String,
    attempt_ordinal: u32,
    upstream_protocol: String,
    profile_digest: String,
    streaming: bool,
    request: Body,
    response: Body,
    #[serde(default, skip_serializing_if = "ResponseStatus::is_missing")]
    response_status: ResponseStatus,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Body {
    bytes: Vec<u8>,
    observed_bytes: u64,
    complete: bool,
    truncated: bool,
}

// v1 accepted both an absent status and an explicit null. Keep their read shape.
#[derive(Default)]
enum ResponseStatus {
    #[default]
    Missing,
    Present(Option<u16>),
}

impl ResponseStatus {
    fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

impl<'de> Deserialize<'de> for ResponseStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::deserialize(deserializer).map(Self::Present)
    }
}

impl Serialize for ResponseStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Missing => serializer.serialize_none(),
            Self::Present(value) => value.serialize(serializer),
        }
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}
impl Capture {
    fn from_upload(payload: &[u8]) -> Result<Self, Error> {
        let Some(compact) = decode_compact_upload(payload) else {
            let capture: Self = serde_json::from_slice(payload).map_err(|_| Error::InvalidQuery)?;
            capture.require_limits(UpstreamCaptureLimits::default())?;
            return Ok(capture);
        };
        let compact = compact.map_err(|_| Error::InvalidQuery)?;
        let body = |value: Option<CompactWireBodyV1>| {
            let value = value.ok_or(Error::InvalidQuery)?;
            Ok(Body {
                bytes: value.bytes,
                observed_bytes: value.observed_bytes,
                complete: value.complete,
                truncated: value.truncated,
            })
        };
        Ok(Self {
            schema_version: LEGACY_UPLOAD_SCHEMA.into(),
            request_id: compact.request_id,
            attempt_ordinal: compact.attempt_ordinal,
            upstream_protocol: compact.upstream_protocol,
            profile_digest: compact.profile_digest,
            streaming: compact.streaming,
            request: body(compact.request)?,
            response: body(compact.response)?,
            response_status: ResponseStatus::Present(
                compact
                    .response_status
                    .map(u16::try_from)
                    .transpose()
                    .map_err(|_| Error::InvalidQuery)?,
            ),
        })
    }

    fn require_limits(&self, limits: UpstreamCaptureLimits) -> Result<(), Error> {
        if self.request.bytes.len() > limits.request_bytes()
            || self.response.bytes.len() > limits.response_bytes()
        {
            return Err(Error::InvalidQuery);
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), Error> {
        if self.schema_version != LEGACY_UPLOAD_SCHEMA
            || !identifier(&self.request_id)
            || !identifier(&self.profile_digest)
            || !matches!(
                self.upstream_protocol.as_str(),
                "responses" | "chat_completions" | "messages"
            )
            || matches!(self.response_status, ResponseStatus::Present(Some(n)) if !(100..=599).contains(&n))
        {
            return Err(Error::InvalidQuery);
        }
        for body in [&self.request, &self.response] {
            if body.bytes.len() > MAX_BODY_BYTES
                || body.observed_bytes < body.bytes.len() as u64
                || (!body.truncated && body.observed_bytes != body.bytes.len() as u64)
            {
                return Err(Error::InvalidQuery);
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct PgUpstreamWireStore {
    pool: PgPool,
    snapshots: PgGatewaySnapshots,
    encoders: Arc<Semaphore>,
    workspace: String,
    epoch: String,
}
impl PgUpstreamWireStore {
    pub fn new(snapshots: PgGatewaySnapshots) -> Result<Self, Error> {
        Ok(Self {
            pool: snapshots
                .control_repository()
                .usage_pool()
                .map_err(storage)?,
            workspace: snapshots.workspace().to_string(),
            epoch: snapshots.initialize_workspace().map_err(storage)?,
            snapshots,
            encoders: Arc::new(Semaphore::new(4)),
        })
    }

    /// Construct a workspace-bound upstream wire store reusing an already-resolved
    /// control epoch, shared PG pool, and shared encoder concurrency semaphore.
    pub fn for_workspace(
        &self,
        workspace: hiroute_domain::WorkspaceId,
        epoch: String,
    ) -> Result<Self, Error> {
        if epoch.is_empty() || epoch.len() > 256 {
            return Err(Error::InvalidQuery);
        }
        Ok(Self {
            pool: self.pool.clone(),
            workspace: workspace.to_string(),
            snapshots: self.snapshots.for_workspace(workspace),
            encoders: Arc::clone(&self.encoders),
            epoch,
        })
    }

    /// A successful result confirms durable storage; true means exact replay.
    pub async fn receive(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        capture_id: &str,
        payload: &[u8],
        deadline: Instant,
        authorize_origin: &(dyn Fn(&UsageRecord) -> bool + Send + Sync),
    ) -> Result<bool, Error> {
        if !identifier(capture_id)
            || payload.len() > MAX_PAYLOAD_BYTES
            || source.workspace_id != self.workspace
            || source.control_epoch != self.epoch
        {
            return Err(Error::InvalidQuery);
        }
        let capture = Capture::from_upload(payload)?;
        capture.validate()?;
        let authority = match self.snapshots.cached_tier2_authority(source, false, true) {
            Some(cached) => cached,
            None => {
                let snapshots = self.snapshots.clone();
                let version = source.clone();
                tokio::task::spawn_blocking(move || {
                    snapshots.resolve_cached_tier2_authority(&version, false, true)
                })
                .await
                .map_err(storage)?
                .map_err(storage)?
            }
        }
        .ok_or(Error::Unauthorized)?;
        capture.require_limits(authority.upstream_limits())?;
        let digest = hiroute_domain::CanonicalDigest::of_bytes(payload).to_string();
        let upload_len = payload.len();
        let request_id = capture.request_id.clone();
        let ordinal = i64::from(capture.attempt_ordinal);
        let profile_digest = capture.profile_digest.clone();
        let upstream_protocol = capture.upstream_protocol.clone();
        let checksum_digest = digest.clone();
        // A timed-out blocking encode can finish after its RPC is cancelled.
        // Hold a separate owned permit through actual encoder completion.
        let encode_permit = self
            .encoders
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::ReaderBusy)?;
        let body = tokio::time::timeout_at(
            deadline.into(),
            tokio::task::spawn_blocking(move || {
                let _permit = encode_permit;
                codec::encode(capture, upload_len, &checksum_digest)
            }),
        )
        .await
        .map_err(|_| Error::ReadTimeout)?
        .map_err(storage)??;
        let result = tokio::time::timeout_at(deadline.into(), async {
            let mut db = self.pool.get_fast().await.map_err(storage)?;
            let tx = db.transaction().await.map_err(storage)?;
            // Match managed Tier1 lock order: epoch, process session, observation.
            super::tier2::receive::admit_source(&tx, &self.pool.config.schema, &self.workspace, &self.epoch, source)
                .await
                .inspect_err(|_| self.snapshots.invalidate_tier2_authority(source))?;
            let enabled_stmt = tx
                .prepare_cached(&format!(
                    "SELECT COALESCE(upstream_capture_epoch=control_epoch,false) FROM \"{}\".gateway_sync_workspaces WHERE workspace_id=$1 AND control_epoch=$2",
                    self.pool.config.schema
                ))
                .await
                .map_err(storage)?;
            let enabled: bool = tx.query_one(&enabled_stmt, &[&self.workspace,&self.epoch]).await.map_err(storage)?.get(0);
            if !enabled { return Err(Error::Unauthorized); }
            super::tier2::receive::admit_authority(&tx, &self.pool.config.schema, &self.workspace, &self.epoch, &authority)
                .await
                .inspect_err(|_| self.snapshots.invalidate_tier2_authority(source))?;
            super::tier2::announce::require_session(&tx, &self.pool.config.schema, &self.workspace, &self.epoch, instance).await?;
            super::ingest::lock(&tx, &self.workspace, &self.epoch).await.map_err(storage)?;
            super::fence::content_write_fenced(&tx, &self.workspace, &self.epoch, &request_id).await?;
            // Authorize the persisted producer rather than caller-supplied receipt
            // coordinates, under the same transaction and live holder fence.
            let origin_stmt = tx
                .prepare_cached(
                    "SELECT e.record FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.stream=1 AND e.request_id=$3 AND e.sequence<=s.through_sequence AND octet_length(e.record)>0 ORDER BY e.stream_id,e.sequence LIMIT 1",
                )
                .await
                .map_err(storage)?;
            let origin = tx.query_opt(&origin_stmt, &[&self.workspace,&self.epoch,&request_id]).await.map_err(storage)?.ok_or(Error::NotFound)?;
            let raw: Vec<u8> = origin.get(0);
            let record = UsageRecord::decode(raw.as_slice()).map_err(|_|Error::Corrupt)?;
            if record.bundle_version.as_ref().is_none_or(|v| !hiroute_control_protocol::bundles::same_version(v,source)) || !authorize_origin(&record) { return Err(Error::Unauthorized); }
            let request_stmt = tx
                .prepare_cached(
                    "SELECT r.started_at_ms,
                            EXISTS(
                                SELECT 1 FROM jsonb_array_elements(r.timeline_facts::jsonb) f
                                WHERE f->'fact'->>'kind'='attempt_started'
                                  AND f->'fact'->>'ordinal'=$4
                                  AND f->'fact'->>'profile_digest'=$5
                                  AND f->'fact'->>'upstream_protocol'=$6
                            )
                     FROM observation_query_request r
                     WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3",
                )
                .await
                .map_err(storage)?;
            let req_row = tx
                .query_one(
                    &request_stmt,
                    &[&self.workspace,&self.epoch,&request_id,&ordinal.to_string(),&profile_digest,&upstream_protocol],
                )
                .await
                .map_err(storage)?;
            if !req_row.get::<_, bool>(1) { return Err(Error::NotFound); }
            let started: i64 = req_row.get(0);
            let now = now_ms()?;
            let (retention_ms, cutoff) = super::capture_storage::retention_and_cutoff(&tx, &self.workspace, &self.epoch, now).await?;
            let expires = started.checked_add(retention_ms).ok_or(Error::Corrupt)?;
            if expires <= now || started <= cutoff { return Err(Error::StalePreview); }
            if super::capture_storage::wire_expired(&tx, &self.workspace, &self.epoch, &request_id, ordinal, capture_id).await? {
                return Err(Error::StalePreview);
            }
            let source_bytes = source.encode_to_vec();
            let existing_stmt = tx
                .prepare_cached(
                    "SELECT capture_id,digest,source_bundle,request_id,attempt_ordinal,expires_at_ms FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2 AND (capture_id=$3 OR (request_id=$4 AND attempt_ordinal=$5))",
                )
                .await
                .map_err(storage)?;
            let existing = tx.query(&existing_stmt, &[&self.workspace,&self.epoch,&capture_id,&request_id,&ordinal]).await.map_err(storage)?;
            if existing.len() > 1 { return Err(Error::RevisionConflict); }
            if let Some(row) = existing.first() {
                if row.get::<_,String>(0) != capture_id || row.get::<_,String>(1) != digest || row.get::<_,Vec<u8>>(2) != source_bytes || row.get::<_,String>(3) != request_id || row.get::<_,i64>(4) != ordinal { return Err(Error::RevisionConflict); }
                if row.get::<_, i64>(5) <= now { return Err(Error::StalePreview); }
                tx.commit().await.map_err(storage)?;
                return Ok(true);
            }
            let insert_stmt = tx
                .prepare_cached(
                    "INSERT INTO observation_upstream_wire(workspace,control_epoch,request_id,attempt_ordinal,capture_id,digest,source_bundle,body,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
                )
                .await
                .map_err(storage)?;
            tx.execute(&insert_stmt, &[&self.workspace,&self.epoch,&request_id,&ordinal,&capture_id,&digest,&source_bytes,&body,&expires]).await.map_err(super::tier2::retained_capacity_error)?;
            tx.commit().await.map_err(storage)?;
            Ok(false)
        }).await.map_err(|_| Error::ReadTimeout)?;
        if matches!(result, Err(Error::ScopeTooLarge)) {
            super::capture_storage::rejected(
                &self.pool,
                &self.workspace,
                &self.epoch,
                body.len() as u64,
            )
            .await;
        }
        result
    }
}

fn now_ms() -> Result<i64, Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|n| i64::try_from(n.as_millis()).ok())
        .ok_or(Error::Unavailable)
}

pub(crate) async fn purge_request(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
) -> Result<(), Error> {
    tx.execute("DELETE FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&workspace,&epoch,&request]).await.map_err(storage)?;
    Ok(())
}

pub(super) async fn validate_schema(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
    allow_absent: bool,
) -> Result<(), PgError> {
    let rows = client.query("SELECT c.relkind::text,a.attname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace LEFT JOIN pg_attribute a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped WHERE n.nspname=$1 AND c.relname='observation_upstream_wire'", &[&schema]).await.map_err(PgError::database)?;
    if rows.is_empty() && allow_absent {
        return Ok(());
    }
    let required = [
        "workspace",
        "control_epoch",
        "request_id",
        "attempt_ordinal",
        "capture_id",
        "digest",
        "source_bundle",
        "body",
        "expires_at_ms",
    ];
    if rows.iter().any(|r| r.get::<_, String>(0) != "r")
        || required.iter().any(|column| {
            !rows
                .iter()
                .any(|r| r.get::<_, Option<String>>(1).as_deref() == Some(column))
        })
    {
        return Err(PgError::Schema);
    }
    Ok(())
}
