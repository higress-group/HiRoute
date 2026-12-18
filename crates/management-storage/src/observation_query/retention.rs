//! PostgreSQL erasure is one durable local transaction. Redis compensation and
//! replica clearance are deliberately owned by T34, not this storage adapter.
use super::*;
use hiroute_domain::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

mod history;
pub(super) mod recovered;

fn failure(stage: &'static str, error: Error) -> Error {
    eprintln!("observation_retention_failed stage={stage} code={error:?}");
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

pub(crate) async fn scrub_reports(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    id: &str,
) -> Result<(), Error> {
    let rows=tx.query("SELECT e.stream_id,e.sequence::text,e.record FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3 AND octet_length(e.record)>0",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    for row in rows {
        let bytes: Vec<u8> = row.try_get(2).map_err(storage)?;
        let hash = Sha256::digest(bytes).to_vec();
        tx.execute("UPDATE tier1_event SET retired_digest=$3,record=''::bytea WHERE stream_id=$1 AND sequence=$2::text::numeric",&[&row.try_get::<_,i64>(0).map_err(storage)?,&row.try_get::<_,String>(1).map_err(storage)?,&hash]).await.map_err(storage)?;
    }
    Ok(())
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
    super::analysis::reasons::erase_request(tx, workspace, epoch, id, content_only).await?;
    super::tier2::purge_request(tx, workspace, epoch, id).await?;
    tx.execute("DELETE FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    tx.execute("DELETE FROM observation_query_transcript WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    tx.execute("UPDATE observation_query_request SET receipt=NULL WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?;
    if content_only {
        if let Some(row)=tx.query_opt("SELECT quality FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)? {
            let quality=row.try_get::<_,Option<String>>(0).map_err(storage)?.map(|body|decode::<Vec<ExecutionFactEnvelopeV1>>(&body)).transpose()?.map(|mut facts|{for fact in &mut facts {match &mut fact.fact{ExecutionFactV1::BranchAssessmentRecorded{reason,..}=>*reason=None,ExecutionFactV1::StageAssessmentRecorded(a)=>a.reason=None,_=>{}}}encode(&facts)}).transpose()?;
            let timeline=tx.query_opt("SELECT timeline_facts FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)?.and_then(|r|r.get::<_,Option<String>>(0)).map(|body|decode::<Vec<ExecutionFactEnvelopeV1>>(&body)).transpose()?.map(|mut facts|{for fact in &mut facts {match &mut fact.fact{ExecutionFactV1::BranchAssessmentRecorded{reason,..}=>*reason=None,ExecutionFactV1::StageAssessmentRecorded(a)=>a.reason=None,_=>{}}}encode(&facts)}).transpose()?;
            tx.execute("UPDATE observation_query_request SET timeline_facts=$4 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id,&timeline]).await.map_err(storage)?;
            tx.execute("UPDATE observation_query_request SET quality=$4 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id,&quality]).await.map_err(storage)?;
        }
        for row in tx.query("SELECT id,safe_fact FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&id]).await.map_err(storage)? {
            let mut safe:ObservationSafeFactV2=decode(&row.try_get::<_,String>(1).map_err(storage)?)?;safe.sensitive_fields_deleted=true;
            tx.execute("UPDATE observation_query_fact SET safe_fact=$2 WHERE id=$1",&[&row.try_get::<_,i64>(0).map_err(storage)?,&encode(&safe)?]).await.map_err(storage)?;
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
    anonymous: Option<&hiroute_observation::DigestAuthority>,
) -> Result<(), Error> {
    // Complete selected frozen work before reading amounts for an expiring FK.
    let refreshed = if super::valuation_pending::settle_requests(tx, workspace, epoch, rows).await?
    {
        let ids = rows
            .iter()
            .map(|row| row.try_get::<_, String>(0).map_err(storage))
            .collect::<Result<Vec<_>, _>>()?;
        Some(
            tx.query(
                &format!("{REQUESTS} AND request_id=ANY($3::text[])"),
                &[&workspace, &epoch, &ids],
            )
            .await
            .map_err(storage)?,
        )
    } else {
        None
    };
    let rows = refreshed.as_deref().unwrap_or(rows);
    let legacy_known = super::legacy_rollup::archive(tx, workspace, epoch, rows, anonymous).await?;
    let mut groups: BTreeMap<(String, i64, Option<String>), super::value::ValueAggregate> =
        BTreeMap::new();
    for row in rows {
        let session: String = row.try_get(1).map_err(storage)?;
        let day = super::valuation_pending::archive_day(
            tx,
            workspace,
            epoch,
            &row.try_get::<_, String>(0).map_err(storage)?,
            row.try_get::<_, i64>(2)
                .map_err(storage)?
                .div_euclid(86_400_000),
        )
        .await?;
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
        if value.amounts.is_empty()
            && legacy_known.contains(&row.try_get::<_, String>(0).map_err(storage)?)
            && row.try_get::<_, String>(6).map_err(storage)? == "normal"
        {
            aggregate.legacy_valued();
        }
    }
    for ((session, day, plan), aggregate) in groups {
        tx.execute("INSERT INTO observation_query_archive(workspace,control_epoch,session_id,day,plan_id,aggregate) VALUES($1,$2,$3,$4,$5,$6)",&[&workspace,&epoch,&session,&day,&plan,&encode(&aggregate)?]).await.map_err(storage)?;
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
        archive(tx, spec.workspace_id.as_str(), epoch, &rows, None).await?;
    }
    if spec.delete_rollups {
        super::legacy_rollup::erase_session(
            tx,
            spec.workspace_id.as_str(),
            epoch,
            spec.session_id.as_str(),
        )
        .await?;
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
    pub(super) fn preview_deletion(
        &self,
        p: &ObservationPrincipalV1,
        spec: &SessionDeletionSpecV1,
        through: i64,
    ) -> Result<SessionDeletionPreviewV2, Error> {
        authorize(p, spec)?;
        if through < 0 {
            return Err(Error::InvalidQuery);
        }
        let spec = spec.clone();
        let epoch = self.epoch.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(storage)?;
            let epochs = recovered::scope(&tx, bound.as_ref(), &spec.workspace_id, &epoch).await?;
            let revision = recovered::revision(&tx, &spec.workspace_id, &epoch).await?;
            let counts = recovered::counts(&tx, &spec, &epochs).await?;
            let digest = recovered::digest(&epoch, &epochs, &spec, revision, through, &counts)?;
            Ok(SessionDeletionPreviewV2 {
                session: SessionDeletionPreviewV1 {
                    spec,
                    store_revision: revision,
                    change_digest: digest.clone(),
                    content_instances: counts.content,
                    turns: 0,
                    requests: counts.requests,
                    receipts: 0,
                    value_entries: counts.requests,
                    rollup_contributions: counts.rollups,
                    tombstones: 0,
                },
                through_ms: through,
                managed_scopes: vec![],
                change_digest: digest,
            })
        })
    }
    pub(super) fn apply_deletion(
        &self,
        p: &ObservationPrincipalV1,
        preview: &SessionDeletionPreviewV2,
        accepted: &CanonicalDigest,
        now: i64,
    ) -> Result<SessionDeletionOutcomeV2, Error> {
        let spec = &preview.session.spec;
        authorize(p, spec)?;
        if preview.through_ms < 0 || now < 0 {
            return Err(Error::InvalidQuery);
        }

        if !preview.managed_scopes.is_empty() || accepted != &preview.change_digest {
            return Err(Error::StalePreview);
        }
        if self.deletion_workspace.is_some() {
            return self.apply_distributed_deletion(p, preview, now);
        }
        let spec = spec.clone();
        let epoch = self.epoch.clone();
        let through = preview.through_ms;
        let change_digest = preview.change_digest.to_string();
        let preview = preview.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(None,move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.transaction().await.map_err(storage)?;tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(storage)?;let epochs=recovered::admit(&tx,&epoch,bound.as_ref(),&preview).await?;
            if let Some(row)=tx.query_opt("SELECT outcome FROM observation_query_delete_job WHERE workspace=$1 AND control_epoch=$2 AND change_digest=$3",&[&spec.workspace_id.as_str(),&epoch,&change_digest]).await.map_err(storage)?{return decode(&row.get::<_,String>(0))}
            recovered::verify_snapshot(&tx,&epoch,&epochs,&preview).await?;
            let outcome=recovered::erase(&tx,&epoch,&epochs,&spec,through,now).await?;
            tx.execute("INSERT INTO observation_query_delete_job(workspace,control_epoch,change_digest,outcome) VALUES($1,$2,$3,$4)",&[&spec.workspace_id.as_str(),&epoch,&change_digest,&encode(&outcome)?]).await.map_err(storage)?;tx.commit().await.map_err(storage)?;
            Ok(outcome)
        })
    }
    /// One bounded maintenance pass. Detail and body expiry never retire a whole
    /// still-active session, and never change its shared Gateway state.
    pub fn run_retention(
        &self,
        principal: &ObservationPrincipalV1,
        now: i64,
    ) -> Result<u64, Error> {
        if now < 0 {
            return Err(Error::InvalidQuery);
        }
        if !principal.allows(ObservationCapabilityV1::ManageRetention)
            || self
                .read_workspace
                .as_ref()
                .is_some_and(|bound| bound != &principal.workspace_id)
        {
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
        let archive_authority = self.authority.clone();
        let read_workspace = self.read_workspace.clone();
        let result=self.bridge.run(None,move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.transaction().await.map_err(|error| database_failure("current_query",error))?;tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(|error| database_failure("current_query",error))?;
            if let Some(workspace)=read_workspace.as_ref(){super::recovery::epochs(&*tx,workspace,&epoch).await.map_err(|error|failure("current_lineage",error))?;}
            ingest::lock(&tx,&ws,&epoch).await.map_err(|error| database_failure("current_query",error))?;
            // Both scheduled and manual capture expiry use the same bounded pass.
            // Full request retirement below has its own accounting deadline.
            super::capture_storage::cleanup(&tx,&ws,&epoch,now,false).await?;
            let settled = super::valuation_pending::reconcile(&tx,&ws,&epoch,200).await.map_err(|error|failure("current_pending_valuation",error))?;
            let cutoff=now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS);
            super::capacity_import::drain(&tx,&ws,&epoch,128).await.map_err(|error|failure("current_capacity_tail",error))?;
            let rows=tx.query(&format!("{REQUESTS} AND started_at_ms<=$3 ORDER BY started_at_ms,request_id LIMIT 64"),&[&ws,&epoch,&cutoff]).await.map_err(|error| database_failure("current_query",error))?;
            let leases=super::analysis::lifecycle::expire(&tx,&ws,&epoch,now).await.map_err(|error|failure("current_analysis_expire",error))?;
            super::analysis::numeric::release(&tx,&ws,&epoch,leases.minimum_live_numeric).await.map_err(|error|failure("current_numeric_release",error))?;
            archive(&tx,&ws,&epoch,&rows,Some(&archive_authority)).await.map_err(|error|failure("current_archive",error))?;let count=rows.len() as u64;
            for row in rows {erase_request(&tx,&ws,&epoch,&row.try_get::<_,String>(0).map_err(storage)?,&row.try_get::<_,String>(1).map_err(storage)?,false,false,now).await?;}
            super::analysis::numeric::reconcile(&tx,&ws,&epoch,200,now).await.map_err(|error|failure("current_numeric_reconcile",error))?;
            if count>0 {tx.execute("UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1,quality_revision=quality_revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&ws,&epoch]).await.map_err(|error| database_failure("current_query",error))?;}
            if settled>0 && count==0 {tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&ws,&epoch]).await.map_err(|error| database_failure("current_query",error))?;}
            tx.commit().await.map_err(|error| database_failure("current_query",error))?;super::analysis::expire_old_leases(&mut db,&ws,&epoch,now).await.map_err(|error|failure("analysis_old_leases",error))?;Ok(count)
        });
        let result = result.map_err(|error| failure("current_pass", error));
        let result = result.and_then(|count| {
            count
                .checked_add(
                    self.expire_recovered_observations(&principal.workspace_id, now)
                        .map_err(|error| failure("historical_pass", error))?,
                )
                .ok_or(Error::Corrupt)
        });
        let result = result.and_then(|count| {
            self.managed_text_recover_pending_chunks(now, 64)
                .map_err(|error| failure("managed_pending_recovery", storage(error)))?;
            self.managed_text_expire_pending(now, 64)
                .map_err(|error| failure("managed_pending_expiry", storage(error)))?;
            self.managed_text_gc(now, 200)
                .map_err(|error| failure("managed_chunk_gc", storage(error)))?;
            self.managed_text_progress_gc(now, 200)
                .map_err(|error| failure("managed_progress_gc", storage(error)))?;
            super::tier2::compact_receipts(self, &principal.workspace_id)
                .map_err(|error| failure("tier2_receipt_compaction", error))?;
            Ok(count)
        });
        if result.is_err() {
            self.maintenance_errors.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}
