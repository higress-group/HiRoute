//! One PG transaction binds local erasure, replay tombstones, compensation and
//! the exact T07 page cursor. Redis is a post-commit management concern.
use super::*;
use crate::compensation::{self, Deletion, OperationScope, Replica, Scope, production};
use hiroute_domain::*;

fn map_compensation(error: compensation::Error) -> Error {
    match error {
        compensation::Error::WrongScope => Error::Unauthorized,
        compensation::Error::Invalid => Error::Corrupt,
        compensation::Error::Conflict => Error::StalePreview,
        compensation::Error::RetryTransaction => Error::RevisionConflict,
        compensation::Error::RecoveryPending | compensation::Error::Storage(_) => {
            Error::Unavailable
        }
    }
}
fn progress(value: compensation::Progress) -> Result<DistributedSessionDeletionProgressV1, Error> {
    let shared = value.barrier_generation.is_some();
    let pending = u64::try_from(value.replicas_pending).map_err(storage)?;
    Ok(DistributedSessionDeletionProgressV1 {
        control_epoch: value.job.control_epoch,
        operation_id: value.job.operation_id,
        deletion_sequence: u64::try_from(value.job.sequence).map_err(storage)?,
        session_generation: u64::try_from(value.job.session_generation).map_err(storage)?,
        local_committed: true,
        shared_cleanup_complete: shared,
        replica_cleanup_pending: pending,
        all_cleanup_complete: shared && pending == 0,
    })
}
impl PgObservationStore {
    /// Enterprise startup opts in only after migrations have installed the
    /// complete compensation layout and T07 has supplied the real current epoch.
    pub fn enable_distributed_deletions(&mut self, workspace: &WorkspaceId) -> Result<(), Error> {
        let ws = workspace.to_string();
        let epoch = self.epoch.clone();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(storage)?;
            if !production::installed_for_pool(&tx, &pool)
                .await
                .map_err(map_compensation)?
            {
                return Err(Error::Unavailable);
            }
            production::current_epoch(
                &tx,
                Scope {
                    workspace: &ws,
                    control_epoch: &epoch,
                },
            )
            .await
            .map_err(map_compensation)?;
            tx.commit().await.map_err(storage)
        })?;
        self.deletion_workspace = Some(workspace.clone());
        Ok(())
    }

    pub(super) fn apply_distributed_deletion(
        &self,
        p: &ObservationPrincipalV1,
        preview: &SessionDeletionPreviewV2,
        now: i64,
    ) -> Result<SessionDeletionOutcomeV2, Error> {
        if self.deletion_workspace.as_ref() != Some(&p.workspace_id) {
            return Err(Error::Unauthorized);
        }
        let spec = preview.session.spec.clone();
        let epoch = self.epoch.clone();
        let preview = preview.clone();
        let through = preview.through_ms;
        let accepted = preview.change_digest.clone();
        let change_digest = accepted.to_string();
        let operation = accepted
            .as_str()
            .strip_prefix("sha256:")
            .ok_or(Error::InvalidQuery)?
            .to_owned();
        self.bridge.run(None,move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::ReadCommitted).start().await.map_err(storage)?;
            let scope=Scope{workspace:spec.workspace_id.as_str(),control_epoch:&epoch};
            production::lock_workspace(&tx,scope).await.map_err(map_compensation)?;
            let deletion=Deletion{scope:OperationScope{control_epoch:epoch.clone(),operation_id:operation.clone()},spec:spec.clone(),through_ms:through,accepted_change_digest:accepted};
            let (component_head,existing)=compensation::lock_operation(&tx,scope,&deletion).await.map_err(map_compensation)?;
            let global_head:String=tx.query_one("SELECT deletion_head::text FROM gateway_sync_workspaces WHERE workspace_id=$1 AND control_epoch=$2",&[&scope.workspace,&epoch]).await.map_err(storage)?.try_get(0).map_err(storage)?;
            let global_head=global_head.parse::<i64>().map_err(storage)?;
            let maximum:i64=tx.query_one("SELECT coalesce(max(sequence),0) FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2",&[&scope.workspace,&epoch]).await.map_err(storage)?.try_get(0).map_err(storage)?;
            if component_head>global_head || component_head!=maximum {return Err(Error::Corrupt);}
            super::retention::deletion::admit(&tx,&epoch,&preview).await?;
            let local=tx.query_opt("SELECT outcome FROM observation_query_delete_job WHERE workspace=$1 AND control_epoch=$2 AND change_digest=$3",&[&scope.workspace,&epoch,&change_digest]).await.map_err(storage)?;
            let mut outcome=match local{
                Some(row)=>decode::<SessionDeletionOutcomeV2>(&row.get::<_,String>(0))?,
                None=>{
                    if existing.is_some(){return Err(Error::Corrupt);}
                    super::retention::deletion::verify_snapshot(&tx,&epoch,&preview).await?;
                    let value=super::retention::erase_session_in(&tx,&spec,&epoch,through,now).await?;
                    tx.execute("INSERT INTO observation_query_delete_job(workspace,control_epoch,change_digest,outcome) VALUES($1,$2,$3,$4)",&[&scope.workspace,&epoch,&change_digest,&encode(&value)?]).await.map_err(storage)?;value
                }
            };
            let recorded=if let Some(recorded)=existing{recorded}else{
                // Include every known process in this epoch, also offline and
                // superseded entries. Neither silence nor replacement proves
                // that an old in-memory mirror has actually disappeared.
                let rows=tx.query("SELECT DISTINCT pod_uid,process_epoch FROM gateway_sync_sessions WHERE workspace_id=$1 AND control_epoch=$2 ORDER BY pod_uid,process_epoch",&[&scope.workspace,&epoch]).await.map_err(storage)?;
                let replicas=rows.iter().map(|row|Ok(Replica{node_id:row.try_get(0).map_err(storage)?,process_epoch:row.try_get(1).map_err(storage)?})).collect::<Result<Vec<_>,Error>>()?;
                let sequence=global_head.checked_add(1).ok_or(Error::Corrupt)?;
                let generation:String=tx.query_one("SELECT greatest(coalesce((SELECT max(session_generation) FROM gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2 AND session_id=$3),0),coalesce((SELECT max(session_generation) FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3),0))::text",&[&scope.workspace,&epoch,&spec.session_id.as_str()]).await.map_err(storage)?.try_get(0).map_err(storage)?;
                let generation=generation.parse::<i64>().map_err(storage)?.checked_add(1).ok_or(Error::Corrupt)?;
                let recorded=compensation::record_at(&tx,scope,&deletion,sequence,Some(generation),&replicas).await.map_err(map_compensation)?;
                tx.execute("INSERT INTO gateway_deletion_barriers(workspace_id,control_epoch,sequence,session_id,session_generation,operation_id) VALUES($1,$2,$3::text::numeric,$4,$5::text::numeric,$6)",&[&scope.workspace,&epoch,&sequence.to_string(),&spec.session_id.as_str(),&recorded.session_generation.to_string(),&operation]).await.map_err(storage)?;
                tx.execute("UPDATE gateway_sync_workspaces SET deletion_head=$3::text::numeric WHERE workspace_id=$1 AND control_epoch=$2",&[&scope.workspace,&epoch,&sequence.to_string()]).await.map_err(storage)?;
                recorded
            };
            let barrier=tx.query_opt("SELECT session_id,session_generation::text FROM gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2 AND operation_id=$3 AND sequence=$4::text::numeric",&[&scope.workspace,&epoch,&operation,&recorded.sequence.to_string()]).await.map_err(storage)?.ok_or(Error::Corrupt)?;
            if barrier.get::<_,String>(0)!=spec.session_id.as_str() || barrier.get::<_,String>(1)!=recorded.session_generation.to_string(){return Err(Error::Corrupt);}
            let state=compensation::progress(&tx,scope,&operation).await.map_err(map_compensation)?.ok_or(Error::Corrupt)?;
            production::validate_job(&tx,scope,&state.job).await.map_err(map_compensation)?;
            outcome.distributed_cleanup=Some(progress(state)?);
            tx.commit().await.map_err(storage)?;Ok(outcome)
        })
    }

    fn deletion_principal(&self, p: &ObservationPrincipalV1) -> Result<(), Error> {
        if !p.allows(ObservationCapabilityV1::ManageRetention)
            || self.deletion_workspace.as_ref() != Some(&p.workspace_id)
        {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }
    /// Reauthorize every replay/read; progress never implies a Redis receipt or
    /// destroys an obligation based on a registry timeout.
    pub fn session_deletion_progress(
        &self,
        p: &ObservationPrincipalV1,
        operation: &str,
    ) -> Result<Option<DistributedSessionDeletionProgressV1>, Error> {
        self.deletion_principal(p)?;
        let ws = p.workspace_id.to_string();
        let epoch = self.epoch.clone();
        let operation = operation.to_owned();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get_fast().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(storage)?;
            production::share_workspace(
                &tx,
                Scope {
                    workspace: &ws,
                    control_epoch: &epoch,
                },
            )
            .await
            .map_err(map_compensation)?;
            let result = compensation::progress(
                &tx,
                Scope {
                    workspace: &ws,
                    control_epoch: &epoch,
                },
                &operation,
            )
            .await
            .map_err(map_compensation)?;
            let result = if let Some(value) = result {
                production::validate_job(
                    &tx,
                    Scope {
                        workspace: &ws,
                        control_epoch: &epoch,
                    },
                    &value.job,
                )
                .await
                .map_err(map_compensation)?;
                Some(progress(value)?)
            } else {
                None
            };
            tx.commit().await.map_err(storage)?;
            Ok(result)
        })
    }

    /// Keep one maintenance sweep bounded by the head observed on its first page.
    /// Later deletions cannot postpone retries of failed earlier operations forever.
    pub fn pending_shared_deletions_in_sweep(
        &self,
        p: &ObservationPrincipalV1,
        after: i64,
        through: Option<i64>,
        limit: i32,
    ) -> Result<(i64, Vec<compensation::Job>), Error> {
        if through.is_some_and(|head| head < 0 || head < after) {
            return Err(Error::InvalidQuery);
        }
        self.deletion_principal(p)?;
        let ws = p.workspace_id.to_string();
        let epoch = self.epoch.clone();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get_fast().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(storage)?;
            let scope = Scope {
                workspace: &ws,
                control_epoch: &epoch,
            };
            production::share_workspace(&tx, scope)
                .await
                .map_err(map_compensation)?;
            let head = match through {
                Some(head) => head,
                None => tx.query_one(
                    "SELECT coalesce(max(sequence),0) FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2",
                    &[&scope.workspace, &scope.control_epoch],
                ).await.map_err(storage)?.try_get(0).map_err(storage)?,
            };
            let mut result = compensation::pending_shared(&tx, scope, after, limit)
                .await
                .map_err(map_compensation)?;
            // The ordered, row-limited query may include newer work on the final
            // page. It belongs to the next sweep, with its own captured head.
            result.retain(|job| job.sequence <= head);
            for job in &result {
                production::validate_job(&tx, scope, job)
                    .await
                    .map_err(map_compensation)?;
            }
            tx.commit().await.map_err(storage)?;
            Ok((head, result))
        })
    }
    /// Trusted management adapter supplies only a successful T33 receipt's actual
    /// generation. No network request may self-confirm a shared cleanup.
    pub fn confirm_shared_deletion(
        &self,
        p: &ObservationPrincipalV1,
        job: &compensation::Job,
        generation: &str,
    ) -> Result<(), Error> {
        self.deletion_principal(p)?;
        let ws = p.workspace_id.to_string();
        let epoch = self.epoch.clone();
        let job = job.clone();
        let generation = generation.to_owned();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(storage)?;
            let scope = Scope {
                workspace: &ws,
                control_epoch: &epoch,
            };
            production::lock_workspace(&tx, scope)
                .await
                .map_err(map_compensation)?;
            production::validate_job(&tx, scope, &job)
                .await
                .map_err(map_compensation)?;
            compensation::confirm_shared(&tx, scope, &job, &generation)
                .await
                .map_err(map_compensation)?;
            tx.commit().await.map_err(storage)
        })
    }
}
