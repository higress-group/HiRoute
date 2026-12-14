//! Preserve native evidence, scope barriers and completed deletion identities.
use super::rows::{integer, json, text};
use super::*;
use hiroute_domain::*;
use serde_json::Value;

impl OfflineImportTarget {
    pub(super) fn hydrate_observation(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        kind: &str,
        digest: &str,
        stored: &str,
    ) -> Result<Option<String>, ImportError> {
        let value: Value = serde_json::from_str(stored).map_err(|_| ImportError::Mapping)?;
        let Some(reference) = value.get("managed_sensitive_ref").and_then(Value::as_str) else {
            return Ok(Some(stored.to_owned()));
        };
        if reference != format!("{kind}:{digest}") {
            return Err(ImportError::Reconciliation);
        }
        let mut found = None;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "observation_sensitive_payloads_v2",
            |row| {
                if text(&row, "id")? == reference {
                    if found.is_some() {
                        return Err(ImportError::Reconciliation);
                    }
                    found = Some(text(&row, "body_json")?.to_owned())
                }
                Ok(())
            },
        )?;
        Ok(found)
    }
    pub(super) fn map_observation_state(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let capacity = self.capacity_source_requests(tx, m)?;
        self.table(tx,m,DatabaseRole::Observation,"observation_safe_facts_v2",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;let request=text(&row,"request_id")?;
            let body=text(&row,"body_json")?;let safe:ObservationSafeFactV2=serde_json::from_str(body).map_err(|_|ImportError::Mapping)?;
            if safe.original_digest!=text(&row,"original_digest")?{return Err(ImportError::Reconciliation)}
            let replaced=self.runtime.block_on(tx.execute("UPDATE observation_query_fact SET safe_fact=$5 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND safe_fact::jsonb->>'original_digest'=$4",&[&workspace,&epoch,&request,&safe.original_digest,&body]))?;
            if replaced==0 {
                let identity=CanonicalDigest::of(&(workspace,request,&safe.original_digest)).map_err(|_|ImportError::Mapping)?.to_string();
                let stream:i64=self.runtime.block_on(tx.query_one(&format!("INSERT INTO {}.offline_import_fact_stream(source_id,identity) VALUES($1,$2) RETURNING id",self.quoted_schema()),&[&m.source_id,&identity]))?.get(0);
                self.runtime.block_on(tx.execute("INSERT INTO observation_query_fact(workspace,control_epoch,request_id,stream_id,sequence,safe_fact) VALUES($1,$2,$3,$4,$5::text::numeric,$6)",&[&workspace,&epoch,&request,&(-stream),&safe.sequence.to_string(),&body]))?;
            }Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"observation_run_links",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;
            let link:RunObservationLink=serde_json::from_value(json(&row,"body_json")?).map_err(|_|ImportError::Mapping)?;
            let scope=CanonicalDigest::of(&(&link.task_id,&link.run_id,&link.plan_id,&link.plan_revision,&link.publication_ref,&link.harness_id,&link.protocol_kind,&link.native_session_id,&link.native_turn_id,&link.parent_context_ref,&link.continued_from_run_id)).map_err(|_|ImportError::Mapping)?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_relation(workspace,control_epoch,request_id,body,scope_digest,run_id,conflicted) VALUES($1,$2,$3,$4,$5,$6,$7)",&[&workspace,&epoch,&text(&row,"request_id")?,&text(&row,"body_json")?,&scope.as_str(),&link.run_id,&(integer(&row,"conflicted")?!=0)]))?;Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"observation_session_barriers_v2",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;
            let through=integer(&row,"through_ms")?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms) VALUES($1,$2,$3,false,true,$4,$4) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET through_ms=excluded.through_ms",&[&workspace,&epoch,&text(&row,"session_id")?,&through]))?;Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"observation_request_tombstones_v2",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;let request=text(&row,"request_id")?;
            let retired = capacity.iter().find(|work| work.workspace == workspace && work.request == request);
            let session=self.runtime.block_on(tx.query_opt("SELECT session_id FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&request]))?.map_or_else(|| retired.map_or_else(String::new, |work| work.session.clone()),|row|row.get::<_,String>(0));
            let scope=self.runtime.block_on(tx.query_opt("SELECT content_only,delete_rollups FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&workspace,&epoch,&session]))?;
            let content_only=retired.is_none() && scope.as_ref().is_some_and(|row|row.get::<_,bool>(0));let delete_rollups=scope.as_ref().map_or(retired.is_none(),|row|row.get::<_,bool>(1));
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace,control_epoch,request_id) DO NOTHING",&[&workspace,&epoch,&request,&session,&content_only,&delete_rollups,&integer(&row,"deleted_ms")?]))?;Ok(())
        })?;
        // Native starts/cuts retain their local causal boundaries before events replay.
        self.table(tx,m,DatabaseRole::Observation,"observation_native_origins_v1",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_native_origin(workspace,control_epoch,session_id,not_before_ms) VALUES($1,$2,$3,$4)",&[&workspace,&epoch,&text(&row,"session_id")?,&integer(&row,"not_before_ms")?]))?;Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"observation_analysis_cuts_v1",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_native_cut(workspace,control_epoch,session_id,through_ms) VALUES($1,$2,$3,$4) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET through_ms=GREATEST(observation_query_native_cut.through_ms,excluded.through_ms)",&[&workspace,&epoch,&text(&row,"session_id")?,&integer(&row,"through_ms")?]))?;Ok(())
        })?;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "observation_native_events_v1",
            |row| {
                let workspace = text(&row, "workspace_id")?;
                let epoch = self.epoch(tx, workspace)?;
                let event: NativeContinuationEvidenceV1 =
                    serde_json::from_value(json(&row, "body")?)
                        .map_err(|_| ImportError::Mapping)?;
                if event.workspace_id != workspace || event.event_id != text(&row, "event_id")? {
                    return Err(ImportError::Reconciliation);
                }
                self.runtime
                    .block_on(crate::observation_query::analysis::native::project(
                        tx, workspace, &epoch, &event,
                    ))
                    .map_err(|_| ImportError::Mapping)?;
                Ok(())
            },
        )?;
        Ok(())
    }
}

impl OfflineImportTarget {
    pub(super) fn map_delete_receipts(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let jobs = m
            .databases
            .iter()
            .find(|db| db.role == DatabaseRole::Observation)
            .and_then(|db| {
                db.tables
                    .iter()
                    .find(|t| t.name == "observation_delete_jobs_v2")
            })
            .ok_or(ImportError::Mapping)?;
        if jobs.row_count == 0 {
            return Ok(());
        }
        let rows = self.runtime.block_on(tx.query(
            &format!(
                "SELECT workspace_id,control_epoch FROM {}.gateway_sync_workspaces",
                self.quoted_schema()
            ),
            &[],
        ))?;
        // The local receipt table predates workspace columns. Never guess the
        // owner of a receipt when the source contains more than one scope.
        if rows.len() != 1 {
            return Ok(());
        }
        let workspace: String = rows[0].get(0);
        let epoch: String = rows[0].get(1);
        let pending = m.evidence.pending_work.iter().any(|t| {
            t.database == "observation"
                && matches!(
                    t.table.as_str(),
                    "managed_text_delete_jobs" | "observation_capacity_blobs_v5"
                )
                && t.row_count > 0
        });
        self.table(tx,m,DatabaseRole::Observation,"observation_delete_jobs_v2",|row|{
            let local:SessionDeletionOutcomeV1=serde_json::from_str(text(&row,"outcome_json")?).map_err(|_|ImportError::Mapping)?;
            let outcome=SessionDeletionOutcomeV2{session:local,managed_native_cleanup_pending:pending,managed_object_cleanup_pending:pending,object_cleanup_pending:m.observation_assets.iter().any(|a|a.availability==AssetAvailability::PendingGc),distributed_cleanup:None};
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_delete_job(workspace,control_epoch,change_digest,outcome) VALUES($1,$2,$3,$4)",&[&workspace,&epoch,&text(&row,"digest")?,&serde_json::to_string(&outcome).map_err(|_|ImportError::Mapping)?]))?;Ok(())
        })?;
        Ok(())
    }
}
