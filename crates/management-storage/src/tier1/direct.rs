//! PostgreSQL receipt ingestion for direct Gateway delivery.
use super::{ReportError, UsageRecord, UsageStream};
use crate::observation_query::ingest::{self, AffectedRequests, RequestErasure};
use crate::{PgPool, observation_projection::validate_record};
use deadpool_postgres::Transaction;
use hiroute_control_protocol::v1::{
    DurableWatermark, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::atomic::Ordering};

mod insert;

/// Derive the retry identity for a sealed usage batch from its exact records.
pub fn content_addressed_batch_id(
    workspace: &str,
    control_epoch: &str,
    records: &[UsageRecord],
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"hiroute.usage.batch/v1\0");
    digest.update(workspace.as_bytes());
    digest.update([0]);
    digest.update(control_epoch.as_bytes());
    digest.update([0]);
    let mut encoded = Vec::new();
    for record in records {
        encoded.clear();
        record
            .encode(&mut encoded)
            .expect("Vec<u8> encoding never runs out of capacity");
        digest.update((encoded.len() as u64).to_be_bytes());
        digest.update(&encoded);
    }
    format!("{:x}", digest.finalize())
}

impl PgPool {
    /// Commit every received record, including out-of-order records. Retries are
    /// safe because event IDs are scoped and the complete encoded record is checked.
    pub async fn commit_direct_tier1_batch(
        &self,
        workspace: &str,
        control_epoch: &str,
        batch: &ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportError> {
        validate_batch(workspace, control_epoch, batch)?;

        let mut streams: BTreeMap<(&str, i32), Vec<&UsageRecord>> = BTreeMap::new();
        let mut first_seen = BTreeMap::<String, i64>::new();
        for record in &batch.records {
            if let Some((session, occurred)) =
                validate_record_scope(workspace, control_epoch, record)?
            {
                first_seen
                    .entry(session)
                    .and_modify(|time| *time = (*time).min(occurred))
                    .or_insert(occurred);
            }
            streams
                .entry((&record.producer_epoch, record.stream))
                .or_default()
                .push(record);
        }

        let mut db = self.get_for_direct_usage().await?;
        let tx = db.transaction().await?;
        if let Some(instance) = batch.instance.as_ref() {
            crate::node_identity::require_live_session(
                &tx,
                &self.config.schema,
                workspace,
                control_epoch,
                instance,
            )
            .await?;
        }
        // Cache only presence so a pool opened before schema setup can discover it.
        let mut query_enabled = self.observation_query_enabled.load(Ordering::Relaxed);
        if !query_enabled {
            query_enabled = ingest::enabled(&tx, &self.config.schema).await?;
            if query_enabled {
                self.observation_query_enabled
                    .store(true, Ordering::Relaxed);
            }
        }
        if query_enabled {
            // Deletion must finish before the first stream, tombstone or event write.
            // Compatible writers can stage independent batches concurrently.
            // Current Gateways seal batches at 32 records. Bound PG advisory
            // lock consumption without rejecting larger compatible reports.
            if batch.records.len() <= 32 {
                crate::observation_query::ingest::begin_direct(&tx, workspace, control_epoch)
                    .await?;
                lock_direct_identities(&tx, workspace, control_epoch, &batch.records).await?;
            } else {
                crate::observation_query::ingest::lock(&tx, workspace, control_epoch).await?;
            }
        }

        // A session tombstone can retire earlier events in this very batch.
        // Keep wire order for that rare case under the same deletion fence.
        let check_sessions = query_enabled
            && !first_seen.is_empty()
            && ingest::session_tombstones(
                &tx,
                workspace,
                control_epoch,
                &first_seen.keys().map(String::as_str).collect::<Vec<_>>(),
            )
            .await?
            .iter()
            .any(|(session, through)| {
                first_seen
                    .get(session)
                    .is_some_and(|first| first <= through)
            });
        let mut affected = AffectedRequests::new();
        let mut native_ready = Vec::new();
        let mut committed = Vec::with_capacity(streams.len());
        for ((producer_epoch, stream), records) in streams {
            let key: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
                &[&workspace, &control_epoch, &producer_epoch, &stream];
            let select_stream = tx
                .prepare_cached(
                    "SELECT id,through_sequence::text FROM tier1_stream
                     WHERE workspace=$1 AND control_epoch=$2 AND producer_epoch=$3 AND stream=$4
                     FOR UPDATE",
                )
                .await?;
            let head = match tx.query_opt(&select_stream, key).await? {
                Some(row) => row,
                None => {
                    tx.execute(
                        &tx.prepare_cached(
                            "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream)
                         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
                        )
                        .await?,
                        key,
                    )
                    .await?;
                    tx.query_one(&select_stream, key).await?
                }
            };
            let stream_id: i64 = head.get(0);
            let mut highest = head
                .get::<_, String>(1)
                .parse::<u64>()
                .map_err(|_| ReportError::DataLoss)?;

            let target = insert::Stream {
                workspace,
                epoch: control_epoch,
                id: stream_id,
                kind: stream,
                query_enabled,
            };
            let checks_cutoff = check_sessions && stream == UsageStream::ExecutionFact as i32;
            for chunk in records.chunks(if checks_cutoff { 1 } else { 32 }) {
                if checks_cutoff {
                    ingest::retire_deleted_session(&tx, workspace, control_epoch, chunk[0]).await?;
                }
                for (record, erasure) in target.insert(&tx, chunk).await? {
                    match erasure {
                        Some(RequestErasure::ContentOnly)
                            if stream == UsageStream::ExecutionFact as i32 =>
                        {
                            affected
                                .entry(record.request_id.clone())
                                .or_default()
                                .push((stream_id, record));
                        }
                        Some(_) => {}
                        None if query_enabled => {
                            affected.entry(record.request_id.clone()).or_default();
                            if stream == UsageStream::NativeContinuation as i32 {
                                native_ready.push((stream_id, record));
                            }
                        }
                        None => {}
                    }
                }
                for record in chunk {
                    highest = highest.max(record.sequence);
                }
            }
            tx.execute(
                &tx.prepare_cached("UPDATE tier1_stream SET through_sequence=GREATEST(through_sequence,$2::text::numeric)
                 WHERE id=$1").await?,
                &[&stream_id, &highest.to_string()],
            )
            .await?;
            committed.push(DurableWatermark {
                producer_epoch: producer_epoch.to_owned(),
                stream,
                through_sequence: highest,
            });
        }

        if query_enabled {
            ingest::refresh(&tx, workspace, control_epoch, &affected).await?;
            if !native_ready.is_empty() {
                let request_ids: Vec<&str> = native_ready
                    .iter()
                    .map(|(_, record)| record.request_id.as_str())
                    .collect();
                let erased = ingest::erasures(&tx, workspace, control_epoch, &request_ids).await?;
                let live_native: Vec<(i64, &UsageRecord)> = native_ready
                    .into_iter()
                    .filter(|(_, record)| !erased.contains_key(&record.request_id))
                    .collect();
                crate::observation_query::analysis::project_native_records(
                    &tx,
                    workspace,
                    control_epoch,
                    &live_native,
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok(ReportUsageBatchResponse {
            control_epoch: control_epoch.to_owned(),
            batch_id: batch.batch_id.clone(),
            committed,
        })
    }
}

/// A request can span producers and a late session tombstone can scrub its
/// earlier records. Serialize those mutations, plus conflicting event IDs,
/// before taking any stream locks. Order the actual lock keys across the
/// entire batch, independently of wire order. Collisions only reduce concurrency.
async fn lock_direct_identities(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    records: &[UsageRecord],
) -> Result<(), tokio_postgres::Error> {
    let identities: Vec<_> = records
        .iter()
        .flat_map(|record| {
            [
                format!("request/{}", record.request_id),
                format!("event/{}/{}", record.stream, record.event_id),
            ]
        })
        .collect();
    tx.query(
        &tx.prepare_cached(
            "SELECT pg_advisory_xact_lock(k) FROM (
            SELECT DISTINCT hashtextextended(jsonb_build_array(
                'hiroute.direct', $1::text, $2::text, identity)::text, 0) AS k
            FROM unnest($3::text[]) AS ids(identity) ORDER BY k
         ) AS ordered_locks",
        )
        .await?,
        &[&workspace, &epoch, &identities],
    )
    .await?;
    Ok(())
}

fn validate_batch(
    workspace: &str,
    control_epoch: &str,
    batch: &ReportUsageBatchRequest,
) -> Result<(), ReportError> {
    if workspace.is_empty()
        || control_epoch.is_empty()
        || batch.control_epoch != control_epoch
        || batch.records.is_empty()
        || batch.batch_id != content_addressed_batch_id(workspace, control_epoch, &batch.records)
    {
        return Err(ReportError::InvalidRecord);
    }
    Ok(())
}

fn validate_record_scope(
    workspace: &str,
    control_epoch: &str,
    record: &UsageRecord,
) -> Result<Option<(String, i64)>, ReportError> {
    let bundle = record
        .bundle_version
        .as_ref()
        .ok_or(ReportError::InvalidRecord)?;
    if bundle.workspace_id != workspace
        || bundle.control_epoch != control_epoch
        || record.sequence == 0
        || record.event_id.is_empty()
        || record.request_id.is_empty()
        || record.producer_epoch.is_empty()
        || record.envelope_schema.is_empty()
        || bundle.bundle_revision == 0
        || bundle.bundle_sha256.len() != 32
        || !matches!(
            UsageStream::try_from(record.stream),
            Ok(UsageStream::ExecutionFact
                | UsageStream::RunRelation
                | UsageStream::NativeContinuation)
        )
        || Sha256::digest(&record.envelope)[..] != record.envelope_sha256
    {
        return Err(ReportError::InvalidRecord);
    }
    validate_record(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(sequence: u64, event_id: &str) -> UsageRecord {
        UsageRecord {
            sequence,
            event_id: event_id.into(),
            ..UsageRecord::default()
        }
    }

    #[test]
    fn content_addressed_batch_id_is_deterministic_and_ordered() {
        let records = [record(1, "one"), record(2, "two")];
        let first = content_addressed_batch_id("workspace", "epoch", &records);
        assert_eq!(
            first,
            content_addressed_batch_id("workspace", "epoch", &records)
        );
        assert_ne!(
            first,
            content_addressed_batch_id("workspace", "epoch", &records[..1])
        );
        assert_ne!(
            first,
            content_addressed_batch_id(
                "workspace",
                "epoch",
                &[records[1].clone(), records[0].clone()]
            )
        );
    }

    #[test]
    fn content_addressed_batch_id_changes_when_payload_changes() {
        let original = [record(1, "one")];
        let mut changed = original[0].clone();
        changed.request_id = "different".into();
        assert_ne!(
            content_addressed_batch_id("workspace", "epoch", &original),
            content_addressed_batch_id("workspace", "epoch", &[changed]),
        );
    }
}
