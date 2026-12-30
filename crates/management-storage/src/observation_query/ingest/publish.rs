//! Only shared state and request IDs need a single commit order. In particular,
//! never allocate an ID ahead of the metadata lock: request cursors freeze a
//! maximum ID, and request changes enqueue numeric work for cross-request turns.
use super::ReportError;
use crate::observation_query::content_state;
use deadpool_postgres::Transaction;

pub(super) struct Request<'a> {
    pub request: &'a str,
    pub session: String,
    pub updated: i64,
    pub outcome: Option<String>,
    pub model: Option<String>,
    pub json: String,
    pub value: String,
    pub billed: String,
    pub traffic: &'static str,
    pub finished_at_ms: Option<i64>,
    pub accepted_ordinal: Option<i32>,
    pub timeline_facts: String,
    pub facts_completeness: String,
    /// Absent for accounting after a content-only erasure. That update must
    /// never repopulate the receipt, content or quality fields.
    pub detail: Option<Detail>,
}

pub(super) struct Detail {
    pub started: i64,
    pub plan: Option<String>,
    pub quality: String,
    pub correlation: String,
    pub session_scope: String,
    pub plan_revision: Option<i64>,
    pub turn_id: String,
    pub receipt_id: Option<String>,
    pub receipt_json: Option<String>,
    pub capture_policy: Option<bool>,
    pub new_request: bool,
}

#[derive(Default)]
pub(super) struct Batch<'a> {
    rows: Vec<Request<'a>>,
    bytes: usize,
    locked: bool,
}

impl<'a> Batch<'a> {
    pub(super) async fn push(
        &mut self,
        tx: &Transaction<'_>,
        ws: &str,
        epoch: &str,
        row: Request<'a>,
    ) -> Result<(), ReportError> {
        // A large history or backfill may require an earlier flush. The same
        // transaction keeps its lock and accepts even a single larger request.
        self.bytes +=
            row.json.len() + row.value.len() + row.billed.len() + row.timeline_facts.len();
        if let Some(detail) = &row.detail {
            self.bytes +=
                detail.quality.len() + detail.receipt_json.as_ref().map_or(0, String::len);
        }
        self.rows.push(row);
        if self.rows.len() >= 32 || self.bytes >= 4 * 1024 * 1024 {
            self.flush(tx, ws, epoch).await?;
        }
        Ok(())
    }

    pub(super) async fn flush(
        &mut self,
        tx: &Transaction<'_>,
        ws: &str,
        epoch: &str,
    ) -> Result<(), ReportError> {
        // Relation-only or native-only batches also publish a revision.
        if !self.locked {
            let lock = tx.prepare_cached(
                "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR NO KEY UPDATE"
            ).await?;
            tx.query_one(&lock, &[&ws, &epoch]).await?;
            self.locked = true;
        }
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut requests = Vec::new();
        let mut sessions = Vec::new();
        for row in &self.rows {
            if let Some(detail) = &row.detail {
                row.write(tx, ws, epoch, detail).await?;
                requests.push(row.request);
            } else {
                row.update_retained(tx, ws, epoch).await?;
            }
            sessions.push(row.session.as_str());
        }
        content_state::refresh_direct(tx, ws, epoch, &requests, &sessions)
            .await
            .map_err(|_| ReportError::DataLoss)?;
        self.rows.clear();
        self.bytes = 0;
        Ok(())
    }
}

impl Request<'_> {
    async fn write(
        &self,
        tx: &Transaction<'_>,
        ws: &str,
        epoch: &str,
        d: &Detail,
    ) -> Result<(), ReportError> {
        let statement = tx.prepare_cached(include_str!("publish.sql")).await?;
        let changed = tx
            .execute(
                &statement,
                &[
                    &ws,
                    &epoch,
                    &self.request,
                    &self.session,
                    &d.started,
                    &self.updated,
                    &d.plan,
                    &self.outcome,
                    &self.model,
                    &self.json,
                    &self.value,
                    &self.billed,
                    &d.quality,
                    &self.traffic,
                    &d.correlation,
                    &d.session_scope,
                    &d.plan_revision,
                    &self.finished_at_ms,
                    &self.accepted_ordinal,
                    &self.timeline_facts,
                    &d.turn_id,
                    &d.receipt_id,
                    &d.receipt_json,
                    &self.facts_completeness,
                    &d.capture_policy,
                    &d.new_request,
                ],
            )
            .await?;
        // A conflicting, already-proven session correlation aborts both writes.
        if changed != 1 {
            return Err(ReportError::DataLoss);
        }
        Ok(())
    }

    async fn update_retained(
        &self,
        tx: &Transaction<'_>,
        ws: &str,
        epoch: &str,
    ) -> Result<(), ReportError> {
        let stmt = tx
            .prepare_cached(
                "UPDATE observation_query_request
             SET updated_at_ms=GREATEST(updated_at_ms,$4), outcome=$5, native_model=$6,
                 summary=$7, valuation=$8, billing=$9, traffic_kind=$10,
                 finished_at_ms=$11, accepted_ordinal=$12, timeline_facts=$13,
                 facts_completeness=$14
             WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
            )
            .await?;
        tx.execute(
            &stmt,
            &[
                &ws,
                &epoch,
                &self.request,
                &self.updated,
                &self.outcome,
                &self.model,
                &self.json,
                &self.value,
                &self.billed,
                &self.traffic,
                &self.finished_at_ms,
                &self.accepted_ordinal,
                &self.timeline_facts,
                &self.facts_completeness,
            ],
        )
        .await?;
        let session_stmt = tx
            .prepare_cached(
                "UPDATE observation_query_legacy_session SET updated_at_ms=GREATEST(updated_at_ms,$4)
             WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
            )
            .await?;
        tx.execute(&session_stmt, &[&ws, &epoch, &self.session, &self.updated])
            .await?;
        Ok(())
    }
}
