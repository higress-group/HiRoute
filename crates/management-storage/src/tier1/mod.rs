//! Durable ordinary Tier 1 reports. The RPC caller supplies its verified workspace and
//! active accounting epoch. Producer ownership and recovery quarantine belong to the receiver.
mod admission;
mod billing;
pub mod loss;
pub use billing::BilledAttempt;
pub(crate) use billing::bill_records;
use std::collections::{BTreeMap, BTreeSet};

use hiroute_control_protocol::v1::{
    DurableWatermark, ReportUsageBatchRequest, ReportUsageBatchResponse, UsageRecord, UsageStream,
};
use prost::Message;
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

use crate::{PgError, PgPool, observation_projection::validate_record};

#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("invalid usage batch")]
    InvalidRecord,
    #[error("usage record belongs to a different accounting scope")]
    WrongScope,
    #[error("a durable event conflicts with replayed input")]
    DataLoss,
    #[error(transparent)]
    Storage(#[from] PgError),
}

impl From<tokio_postgres::Error> for ReportError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Storage(PgError::database(error))
    }
}

impl PgPool {
    /// Provision through the migration pool after management bootstrap. Default
    /// privileges installed by bootstrap grant table/sequence access to runtime.
    pub async fn install_tier1_schema(&self) -> Result<(), PgError> {
        let mut db = self.migration_session().await?;
        let tx = db.begin(&self.config.schema).await?;
        self.check_migration_prerequisites(&tx).await?;
        tx.batch_execute(&format!(
            "SET LOCAL search_path = \"{}\", pg_catalog",
            self.config.schema
        ))
        .await
        .map_err(PgError::database)?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.commit().await.map_err(PgError::database)
    }

    pub async fn commit_tier1_batch(
        &self,
        workspace: &str,
        control_epoch: &str,
        batch: &ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportError> {
        self.commit_tier1_batch_in(workspace, control_epoch, batch, None)
            .await
    }

    /// Composed management admission is checked under the same transaction as the
    /// durable report. The receiver has already authenticated the batch instance.
    pub async fn commit_managed_tier1_batch(
        &self,
        workspace: &str,
        control_epoch: &str,
        batch: &ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportError> {
        self.commit_tier1_batch_in(
            workspace,
            control_epoch,
            batch,
            Some(admission::SessionFence::RecoveryOnly),
        )
        .await
    }

    /// A live WAL assignment always requires a current confirmed process, including
    /// in an accounting epoch that has never been restored.
    pub async fn commit_session_bound_tier1_batch(
        &self,
        workspace: &str,
        control_epoch: &str,
        batch: &ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportError> {
        self.commit_tier1_batch_in(
            workspace,
            control_epoch,
            batch,
            Some(admission::SessionFence::Required),
        )
        .await
    }

    async fn commit_tier1_batch_in(
        &self,
        workspace: &str,
        control_epoch: &str,
        batch: &ReportUsageBatchRequest,
        session_fence: Option<admission::SessionFence>,
    ) -> Result<ReportUsageBatchResponse, ReportError> {
        if workspace.is_empty() || control_epoch.is_empty() || batch.control_epoch != control_epoch
        {
            return Err(ReportError::WrongScope);
        }
        if batch.batch_id.is_empty() || batch.records.is_empty() {
            return Err(ReportError::InvalidRecord);
        }
        // All overlapping multi-stream batches take their per-stream locks in the same order.
        let mut streams = BTreeMap::new();
        for record in &batch.records {
            let bundle = record
                .bundle_version
                .as_ref()
                .ok_or(ReportError::WrongScope)?;
            if bundle.workspace_id != workspace || bundle.control_epoch != control_epoch {
                return Err(ReportError::WrongScope);
            }
            if record.sequence == 0
                || record.event_id.is_empty()
                || record.producer_epoch.is_empty()
                || record.request_id.is_empty()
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
            validate_record(record)?;
            streams
                .entry((&record.producer_epoch, record.stream))
                .or_insert_with(Vec::new)
                .push(record);
        }
        let mut db = self.get().await?;
        let tx = db.transaction().await?;
        // A pool role may use asynchronous commits for other work. A remote
        // watermark authorizes WAL reclamation, so this transaction must flush.
        tx.batch_execute("SET LOCAL synchronous_commit = on")
            .await?;
        if let Some(session_fence) = session_fence {
            admission::require_instance(
                &tx,
                &self.config.schema,
                workspace,
                control_epoch,
                batch.instance.as_ref(),
                session_fence,
            )
            .await?;
        }
        let query_enabled =
            crate::observation_query::ingest::enabled(&tx, &self.config.schema).await?;
        if query_enabled {
            crate::observation_query::ingest::lock(&tx, workspace, control_epoch).await?;
        }
        let mut affected = BTreeSet::new();
        let mut native_ready = Vec::new();
        let mut committed = Vec::with_capacity(streams.len());
        for ((epoch, stream), records) in streams {
            let key: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
                &[&workspace, &control_epoch, epoch, &stream];
            tx.execute("INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream) VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",key).await?;
            let head = tx.query_one("SELECT id, through_sequence::text FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2 AND producer_epoch=$3 AND stream=$4 FOR UPDATE",key).await?;
            let id: i64 = head.get(0);
            let previous: String = head.get(1);
            for record in records {
                insert_event(&tx, id, record, query_enabled, workspace, control_epoch).await?;
            }
            // Walk only the newly reachable contiguous tail; a sparse high sequence cannot skip a hole.
            let row = tx
                .query_one(
                    "WITH RECURSIVE prefix(n) AS (
                    SELECT $2::text::numeric
                    UNION ALL
                    SELECT p.n + 1 FROM prefix p
                    JOIN tier1_event e ON e.stream_id=$1 AND e.sequence=p.n+1
                 )
                 UPDATE tier1_stream SET through_sequence=(SELECT max(n) FROM prefix)
                 WHERE id=$1 RETURNING through_sequence::text",
                    &[&id, &previous],
                )
                .await?;
            let through_sequence: u64 = row
                .get::<_, String>(0)
                .parse()
                .map_err(|_| ReportError::DataLoss)?;
            if query_enabled {
                for row in tx.query("SELECT DISTINCT request_id FROM tier1_event WHERE stream_id=$1 AND sequence>$2::text::numeric AND sequence<=$3::text::numeric",&[&id,&previous,&through_sequence.to_string()]).await? {affected.insert(row.get(0));}
            }
            if query_enabled && stream == UsageStream::ExecutionFact as i32 {
                tx.execute("INSERT INTO observation_query_execution_delivery(workspace,control_epoch,producer_epoch,sequence,stream_id,event_id,digest) SELECT s.workspace,s.control_epoch,s.producer_epoch,e.sequence,e.stream_id,e.event_id,sha256(e.record) FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE e.stream_id=$1 AND e.sequence>$2::text::numeric AND e.sequence<=$3::text::numeric AND octet_length(e.record)>0 ORDER BY e.sequence ON CONFLICT DO NOTHING",&[&id,&previous,&through_sequence.to_string()]).await?;
            }
            if query_enabled && stream == UsageStream::NativeContinuation as i32 {
                for row in tx.query("SELECT record FROM tier1_event WHERE stream_id=$1 AND sequence>$2::text::numeric AND sequence<=$3::text::numeric AND octet_length(record)>0 ORDER BY sequence",&[&id,&previous,&through_sequence.to_string()]).await?{
                    let record=UsageRecord::decode(row.get::<_,&[u8]>(0)).map_err(|_|ReportError::DataLoss)?;native_ready.push((id,record));
                }
            }
            committed.push(DurableWatermark {
                producer_epoch: epoch.clone(),
                stream,
                through_sequence,
            });
        }
        if query_enabled {
            crate::observation_query::ingest::refresh(&tx, workspace, control_epoch, &affected)
                .await?;
            for (stream_id, record) in native_ready {
                crate::observation_query::analysis::project_native_record(
                    &tx,
                    workspace,
                    control_epoch,
                    stream_id,
                    &record,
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

    /// Original request-pinned records for the management valuation path.
    pub async fn tier1_request_records(
        &self,
        workspace: &str,
        control_epoch: &str,
        request_id: &str,
    ) -> Result<Vec<UsageRecord>, ReportError> {
        let db = self.get().await?;
        let rows = db.query("SELECT e.record FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3 AND octet_length(e.record)>0 ORDER BY s.producer_epoch,s.stream,e.sequence",&[&workspace,&control_epoch,&request_id]).await?;
        rows.into_iter()
            .map(|row| {
                UsageRecord::decode(row.get::<_, &[u8]>(0)).map_err(|_| ReportError::DataLoss)
            })
            .collect()
    }
}

async fn insert_event(
    tx: &Transaction<'_>,
    id: i64,
    record: &UsageRecord,
    query_enabled: bool,
    workspace: &str,
    epoch: &str,
) -> Result<(), ReportError> {
    let seq = record.sequence.to_string();
    let bytes = record.encode_to_vec();
    if query_enabled {
        crate::observation_query::ingest::retire_deleted_session(tx, workspace, epoch, record)
            .await?;
    }
    let digest = Sha256::digest(&bytes).to_vec();
    let erased = query_enabled
        && crate::observation_query::ingest::retired(tx, workspace, epoch, &record.request_id)
            .await?;
    let stored = if erased { Vec::new() } else { bytes.clone() };
    let inserted = if query_enabled {
        let retired = erased.then_some(digest.clone());
        tx.execute("INSERT INTO tier1_event(stream_id,sequence,event_id,request_id,record,retired_digest) VALUES($1,$2::text::numeric,$3,$4,$5,$6) ON CONFLICT DO NOTHING",&[&id,&seq,&record.event_id,&record.request_id,&stored,&retired]).await?
    } else {
        tx.execute("INSERT INTO tier1_event(stream_id,sequence,event_id,request_id,record) VALUES($1,$2::text::numeric,$3,$4,$5) ON CONFLICT DO NOTHING",&[&id,&seq,&record.event_id,&record.request_id,&stored]).await?
    };
    if inserted == 0 {
        let sql = if query_enabled {
            "SELECT event_id=$4 AND request_id=$5 AND (record=$3 OR COALESCE(retired_digest=$6,FALSE)) FROM tier1_event WHERE stream_id=$1 AND sequence=$2::text::numeric"
        } else {
            "SELECT event_id=$4 AND request_id=$5 AND record=$3 FROM tier1_event WHERE stream_id=$1 AND sequence=$2::text::numeric"
        };
        let same = if query_enabled {
            tx.query_opt(
                sql,
                &[
                    &id,
                    &seq,
                    &bytes,
                    &record.event_id,
                    &record.request_id,
                    &digest,
                ],
            )
            .await?
        } else {
            tx.query_opt(
                sql,
                &[&id, &seq, &bytes, &record.event_id, &record.request_id],
            )
            .await?
        };
        if !same.is_some_and(|r| r.get::<_, bool>(0)) {
            return Err(ReportError::DataLoss);
        }
    }

    Ok(())
}
