//! PostgreSQL erasure is one durable local transaction. Redis compensation and
//! replica clearance are deliberately owned by T34, not this storage adapter.
use super::*;
use crate::tier1::ReportError;
use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

pub(super) mod deletion;
mod maintenance;

fn failure(stage: &'static str, error: Error) -> Error {
    if error != Error::ReaderBusy {
        eprintln!("observation_retention_failed stage={stage} code={error:?}");
    }
    error
}

fn database_failure(stage: &'static str, error: tokio_postgres::Error) -> Error {
    use std::error::Error as _;
    let kind = if error
        .source()
        .is_some_and(|source| source.is::<tokio_postgres::types::WrongType>())
    {
        "parameter_type"
    } else if error.code().is_some() {
        "database"
    } else {
        "client"
    };
    let code = error.code().map_or("none", |code| code.code());
    eprintln!("observation_retention_storage_failed stage={stage} kind={kind} sqlstate={code}");
    storage(error)
}

async fn scrub_reports(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    id: &str,
) -> Result<(), Error> {
    tx.execute(
        "UPDATE tier1_event e
         SET retired_digest = sha256(e.record), record = ''::bytea
         FROM tier1_stream s
         WHERE s.id = e.stream_id
           AND s.workspace = $1 AND s.control_epoch = $2
           AND e.request_id = $3 AND octet_length(e.record) > 0",
        &[&workspace, &epoch, &id],
    )
    .await
    .map_err(storage)?;
    Ok(())
}
/// A session tombstone also fences a request first observed in a late usage batch.
pub(crate) async fn retire_deleted_session(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    record: &UsageRecord,
) -> Result<bool, ReportError> {
    if record.stream != UsageStream::ExecutionFact as i32 {
        return Ok(false);
    }
    let fact = project_execution_payload(&record.envelope)
        .map_err(|_| crate::tier1::ReportError::InvalidRecord)?;
    let session = fact.correlation.conversation_id.as_str();
    let occurred = fact.occurred_at_ms().map_err(|_| ReportError::DataLoss)?;
    let Some(tombstone) = tx
        .query_opt(
            "SELECT content_only,delete_rollups,deleted_at_ms
         FROM observation_query_session_tombstone
         WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND through_ms>=$4",
            &[&ws, &epoch, &session, &occurred],
        )
        .await?
    else {
        return Ok(false);
    };
    let inserted = tx.execute(
        "INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
        &[&ws,&epoch,&record.request_id,&session,&tombstone.get::<_, bool>(0),
          &tombstone.get::<_, bool>(1),&tombstone.get::<_, i64>(2)],
    ).await?;
    if inserted > 0 {
        scrub_reports(tx, ws, epoch, &record.request_id)
            .await
            .map_err(|_| ReportError::Storage(PgError::Database))?;
        tx.execute("DELETE FROM observation_query_relation WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&record.request_id]).await?;
        if !tombstone.get::<_, bool>(0) {
            crate::tier1::shadow::scrub_request(tx, ws, epoch, &record.request_id).await?;
        }
    }
    Ok(inserted > 0)
}

#[allow(clippy::too_many_arguments)] // One transaction owns the explicit deletion scope and policy.
pub(super) async fn erase_request(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    id: &str,
    session: &str,
    content_only: bool,
    delete_rollups: bool,
    now: i64,
) -> Result<(), Error> {
    tx.execute("INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace,control_epoch,request_id) DO UPDATE SET content_only=observation_query_tombstone.content_only AND excluded.content_only,delete_rollups=observation_query_tombstone.delete_rollups OR excluded.delete_rollups",&[&workspace,&epoch,&id,&session,&content_only,&delete_rollups,&now]).await.map_err(storage)?;
    scrub_reports(tx, workspace, epoch, id).await?;
    if !content_only {
        crate::tier1::shadow::scrub_request(tx, workspace, epoch, id)
            .await
            .map_err(storage)?;
    }
    super::analysis::reasons::erase_request(tx, workspace, epoch, id, content_only).await?;
    super::tier2::purge_request(tx, workspace, epoch, id).await?;
    tx.execute("DELETE FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    tx.execute("DELETE FROM observation_query_transcript WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    tx.execute("UPDATE observation_query_request SET receipt=NULL WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    if content_only {
        let scrub_reasons = |raw: Option<String>| -> Result<Option<String>, Error> {
            raw.map(|body| decode::<Vec<ExecutionFactEnvelopeV1>>(&body))
                .transpose()?
                .map(|mut facts| {
                    for fact in &mut facts {
                        match &mut fact.fact {
                            ExecutionFactV1::BranchAssessmentRecorded { reason, .. } => {
                                *reason = None
                            }
                            ExecutionFactV1::StageAssessmentRecorded(a) => a.reason = None,
                            _ => {}
                        }
                    }
                    encode(&facts)
                })
                .transpose()
        };
        if let Some(row) = tx
            .query_opt(
                "SELECT quality,timeline_facts FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                &[&workspace, &epoch, &id],
            )
            .await
            .map_err(storage)?
        {
            let quality = scrub_reasons(row.try_get::<_, Option<String>>(0).map_err(storage)?)?;
            let timeline = scrub_reasons(row.try_get::<_, Option<String>>(1).map_err(storage)?)?;
            tx.execute(
                "UPDATE observation_query_request SET timeline_facts=$4,quality=$5 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                &[&workspace, &epoch, &id, &timeline, &quality],
            )
            .await
            .map_err(storage)?;
        }
        let fact_rows = tx
            .query(
                "SELECT id,safe_fact FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                &[&workspace, &epoch, &id],
            )
            .await
            .map_err(storage)?;
        if !fact_rows.is_empty() {
            let mut fact_ids = Vec::with_capacity(fact_rows.len());
            let mut fact_bodies = Vec::with_capacity(fact_rows.len());
            for row in fact_rows {
                let mut safe: ObservationSafeFactV2 =
                    decode(&row.try_get::<_, String>(1).map_err(storage)?)?;
                safe.sensitive_fields_deleted = true;
                fact_ids.push(row.try_get::<_, i64>(0).map_err(storage)?);
                fact_bodies.push(encode(&safe)?);
            }
            tx.execute(
                "UPDATE observation_query_fact f SET safe_fact=u.safe_fact
                 FROM unnest($1::bigint[],$2::text[]) AS u(id,safe_fact)
                 WHERE f.id=u.id",
                &[&fact_ids, &fact_bodies],
            )
            .await
            .map_err(storage)?;
        }
    } else {
        for table in [
            "observation_query_fact",
            "observation_query_request",
            "observation_query_relation",
            "observation_query_attempt_model",
            "observation_query_quality_member",
            "observation_query_turn_member",
        ] {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3"
                ),
                &[&workspace, &epoch, &id],
            )
            .await
            .map_err(storage)?;
        }
    }
    super::content_state::request(tx, workspace, epoch, id).await?;
    super::content_state::session_facts(tx, workspace, epoch, session).await?;
    if !content_only {
        super::analysis::native::expire_session(
            tx,
            workspace,
            epoch,
            session,
            now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS),
        )
        .await?;
    }
    tx.execute("UPDATE observation_query_legacy_session s SET content_completeness='expired',facts_completeness='unknown',tombstone_reason='retention_expired',agent_id='',correlation='unproven' WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=s.workspace AND r.control_epoch=s.control_epoch AND r.session_id=s.session_id)",&[&workspace,&epoch,&session]).await.map_err(storage)?;
    Ok(())
}
async fn archive(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    rows: &[tokio_postgres::Row],
) -> Result<(), Error> {
    let mut groups: BTreeMap<(String, i64, Option<String>), super::value::ValueAggregate> =
        BTreeMap::new();
    for row in rows {
        let session: String = row.try_get(1).map_err(storage)?;
        let day = row
            .try_get::<_, i64>(2)
            .map_err(storage)?
            .div_euclid(86_400_000);
        let plan: Option<String> = row.try_get(3).map_err(storage)?;
        let value: ObservationValuationSummaryV2 =
            decode(&row.try_get::<_, String>(4).map_err(storage)?)?;
        let billing: Vec<crate::tier1::BilledAttempt> =
            decode(&row.try_get::<_, String>(5).map_err(storage)?)?;
        let aggregate = groups.entry((session, day, plan)).or_default();
        aggregate.add_request(
            &value,
            &billing,
            &row.try_get::<_, String>(6).map_err(storage)?,
        )?;
    }
    if !groups.is_empty() {
        let mut sessions = Vec::with_capacity(groups.len());
        let mut days = Vec::with_capacity(groups.len());
        let mut plans = Vec::with_capacity(groups.len());
        let mut aggregates = Vec::with_capacity(groups.len());
        for ((session, day, plan), aggregate) in groups {
            sessions.push(session);
            days.push(day);
            plans.push(plan);
            aggregates.push(encode(&aggregate)?);
        }
        tx.execute(
            "INSERT INTO observation_query_archive(workspace,control_epoch,session_id,day,plan_id,aggregate)
             SELECT $1,$2,u.session_id,u.day,u.plan_id,u.aggregate
             FROM unnest($3::text[],$4::bigint[],$5::text[],$6::text[]) AS u(session_id,day,plan_id,aggregate)",
            &[&workspace, &epoch, &sessions, &days, &plans, &aggregates],
        )
        .await
        .map_err(storage)?;
    }
    Ok(())
}
const REQUESTS: &str = "SELECT request_id,session_id,started_at_ms,plan_id,valuation,billing,traffic_kind FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2";
fn authorize(
    principal: &ObservationPrincipalV1,
    spec: &SessionDeletionSpecV1,
) -> Result<(), Error> {
    if principal.workspace_id != spec.workspace_id
        || !principal.allows(ObservationCapabilityV1::ManageRetention)
    {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
pub(crate) async fn erase_session_in(
    tx: &Transaction<'_>,
    spec: &SessionDeletionSpecV1,
    epoch: &str,
    through: i64,
    now: i64,
) -> Result<SessionDeletionOutcomeV2, Error> {
    let rows = tx
        .query(
            &format!("{REQUESTS} AND session_id=$3"),
            &[
                &spec.workspace_id.as_str(),
                &epoch,
                &spec.session_id.as_str(),
            ],
        )
        .await
        .map_err(storage)?;
    let content_only = spec.data_class == DeletionDataClass::ContentOnly;
    if !content_only {
        crate::tier1::shadow::scrub_session(
            tx,
            spec.workspace_id.as_str(),
            epoch,
            spec.session_id.as_str(),
            through,
        )
        .await
        .map_err(storage)?;
        super::analysis::native::full_delete(
            tx,
            spec.workspace_id.as_str(),
            epoch,
            spec.session_id.as_str(),
            through,
        )
        .await?;
    }
    if !content_only && !spec.delete_rollups {
        archive(tx, spec.workspace_id.as_str(), epoch, &rows).await?;
    }
    if spec.delete_rollups {
        tx.execute("DELETE FROM observation_query_archive WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&spec.workspace_id.as_str(),&epoch,&spec.session_id.as_str()]).await.map_err(storage)?;
    }
    tx.execute("INSERT INTO observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET through_ms=greatest(observation_query_session_tombstone.through_ms,excluded.through_ms),content_only=observation_query_session_tombstone.content_only AND excluded.content_only,delete_rollups=observation_query_session_tombstone.delete_rollups OR excluded.delete_rollups",&[&spec.workspace_id.as_str(),&epoch,&spec.session_id.as_str(),&content_only,&spec.delete_rollups,&now,&through]).await.map_err(storage)?;
    for row in rows {
        erase_request(
            tx,
            spec.workspace_id.as_str(),
            epoch,
            &row.try_get::<_, String>(0).map_err(storage)?,
            spec.session_id.as_str(),
            content_only,
            spec.delete_rollups,
            now,
        )
        .await?;
    }
    if !content_only {
        tx.execute("DELETE FROM observation_query_quality_owner WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&spec.workspace_id.as_str(),&epoch,&spec.session_id.as_str()]).await.map_err(storage)?;
    }
    if !content_only && spec.delete_rollups {
        tx.execute("DELETE FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&spec.workspace_id.as_str(),&epoch,&spec.session_id.as_str()]).await.map_err(storage)?;
    } else {
        tx.execute("UPDATE observation_query_legacy_session SET content_completeness='deleted',tombstone_reason=CASE WHEN $4 THEN NULL ELSE 'user_deleted' END,facts_completeness=CASE WHEN $5 THEN facts_completeness ELSE 'unknown' END,agent_id=CASE WHEN $5 THEN agent_id ELSE '' END,correlation=CASE WHEN $5 THEN correlation ELSE 'unproven' END,updated_at_ms=greatest(updated_at_ms,$6) WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&spec.workspace_id.as_str(),&epoch,&spec.session_id.as_str(),&spec.delete_rollups,&content_only,&now]).await.map_err(storage)?;
    }
    let new_revision:i64=tx.query_one("UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1,quality_revision=quality_revision+1 WHERE workspace=$1 AND control_epoch=$2 RETURNING revision",&[&spec.workspace_id.as_str(),&epoch]).await.map_err(storage)?.get(0);
    let outcome = SessionDeletionOutcomeV2 {
        session: SessionDeletionOutcomeV1 {
            new_store_revision: u64::try_from(new_revision).map_err(storage)?,
            tombstone_reason: (!spec.delete_rollups).then_some(TombstoneReason::UserDeleted),
            garbage_collected_blobs: 0,
        },
        managed_native_cleanup_pending: false,
        managed_object_cleanup_pending: false,
        object_cleanup_pending: false,
        distributed_cleanup: None,
    };
    Ok(outcome)
}

impl PgObservationStore {
    /// One bounded maintenance pass. Detail and body expiry never retire a whole
    /// still-active session, and never change its shared Gateway state.
    pub fn run_retention(
        &self,
        principal: &ObservationPrincipalV1,
        now: i64,
    ) -> Result<u64, Error> {
        self.retention_pass(principal, now, false)
    }

    /// Scheduled maintenance yields to current writers. A caller must retry a
    /// busy pass and eventually use `run_retention` to prevent starvation.
    pub fn try_run_retention(
        &self,
        principal: &ObservationPrincipalV1,
        now: i64,
    ) -> Result<u64, Error> {
        self.retention_pass(principal, now, true)
    }

    fn retention_pass(
        &self,
        principal: &ObservationPrincipalV1,
        now: i64,
        try_only: bool,
    ) -> Result<u64, Error> {
        if now < 0 {
            return Err(Error::InvalidQuery);
        }
        self.check_workspace(&principal.workspace_id)?;
        if !principal.allows(ObservationCapabilityV1::ManageRetention) {
            return Err(Error::Unauthorized);
        }
        use std::sync::atomic::{AtomicBool, Ordering};
        if self
            .maintenance_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(Error::ReaderBusy);
        }
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _running = Running(&self.maintenance_running);
        let ws = principal.workspace_id.to_string();
        let epoch = self.epoch.clone();
        let result=self.bridge.run(None,move|pool|async move{
            let mut db=pool.get_fast().await.map_err(storage)?;let tx=db.transaction().await.map_err(|error| database_failure("current_query",error))?;
            // Read-only discovery happens before the deletion fence. Every
            // mutation reselects its work after obtaining the existing locks.
            if !maintenance::pending(&tx,&ws,&epoch,now).await? {
                tx.commit().await.map_err(|error| database_failure("current_query",error))?;
                return Ok(0);
            }
            maintenance::lock(&tx,&ws,&epoch,try_only).await?;
            // Both scheduled and manual capture expiry use the same bounded pass.
            // Full request retirement below has its own accounting deadline.
            super::capture_storage::cleanup(&tx,&ws,&epoch,now,false).await?;
            let cutoff=now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS);
            let rows=tx.query(&format!("{REQUESTS} AND started_at_ms<=$3 ORDER BY started_at_ms,request_id LIMIT 64"),&[&ws,&epoch,&cutoff]).await.map_err(|error| database_failure("current_query",error))?;
            let leases=super::analysis::lifecycle::expire(&tx,&ws,&epoch,now).await.map_err(|error|failure("current_analysis_expire",error))?;
            super::analysis::numeric::release(&tx,&ws,&epoch,leases.minimum_live_numeric).await.map_err(|error|failure("current_numeric_release",error))?;
            archive(&tx,&ws,&epoch,&rows).await.map_err(|error|failure("current_archive",error))?;let count=rows.len() as u64;
            for row in rows {erase_request(&tx,&ws,&epoch,&row.try_get::<_,String>(0).map_err(storage)?,&row.try_get::<_,String>(1).map_err(storage)?,false,false,now).await?;}
            super::analysis::numeric::reconcile(&tx,&ws,&epoch,200,now).await.map_err(|error|failure("current_numeric_reconcile",error))?;
            if count>0 {tx.execute("UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1,quality_revision=quality_revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&ws,&epoch]).await.map_err(|error| database_failure("current_query",error))?;}
            tx.commit().await.map_err(|error| database_failure("current_query",error))?;Ok(count)
        });
        let result = result.map_err(|error| failure("current_pass", error));
        if result
            .as_ref()
            .is_err_and(|error| *error != Error::ReaderBusy)
        {
            self.maintenance_errors.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}

#[cfg(test)]
mod shadow_tests;
