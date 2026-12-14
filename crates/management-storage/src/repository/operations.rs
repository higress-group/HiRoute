use super::{PgControlRepository, effects, records, sql::*};
use hiroute_domain::*;

pub(super) async fn durable_transaction(
    client: &mut deadpool_postgres::Client,
) -> PortResult<deadpool_postgres::Transaction<'_>> {
    let tx = client.transaction().await.map_err(database)?;
    // Acknowledged control writes must be durable before dependent effects run.
    tx.batch_execute("SET LOCAL synchronous_commit = on")
        .await
        .map_err(database)?;
    Ok(tx)
}

impl ControlRepositoryPort for PgControlRepository {
    fn current_revisions(&self, workspace: &WorkspaceId) -> PortResult<RevisionSetV1> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.to_string();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let result = records::revisions(&tx, &schema, &workspace).await?;
            tx.commit().await.map_err(database)?;
            Ok(result)
        })
    }
    fn operation_for_idempotency(
        &self,
        workspace: &WorkspaceId,
        scope: &IdempotencyScopeV1,
    ) -> PortResult<Option<OperationV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.to_string();
        let scope = scope.clone();
        self.run(move|pool|async move {
            let client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            client.query_opt(&format!("SELECT {} FROM \"{schema}\".operations WHERE workspace_id=$1 AND principal=$2 AND operation_kind=$3 AND idempotency_key=$4",records::OPERATION_COLUMNS),&[&workspace,&scope.principal,&scope.operation_kind,&scope.key]).await.map_err(database)?.as_ref().map(records::operation).transpose()
        })
    }
    fn verify_apply_authorization(
        &self,
        capability: &ProtectedApplyCapability,
        workspace: &WorkspaceId,
        principal: &str,
        kind: &str,
        accepted: &CanonicalDigest,
        expected: &RevisionSetV1,
    ) -> PortResult<VerifiedApplyAuthorizationV1> {
        self.verify_capability(capability, workspace, principal, kind, accepted, expected)
    }
    fn begin_operation(
        &self,
        value: &OperationV1,
        authorization: &VerifiedApplyAuthorizationV1,
    ) -> PortResult<BeginOperationOutcome> {
        self.admit(value, authorization)
    }
    fn operation_is_current(&self, value: &OperationV1) -> PortResult<bool> {
        self.check_workspace(&value.workspace_id)?;
        let schema = self.schema().to_owned();
        let value = value.clone();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            records::current(&client, &schema, &value).await
        })
    }
    fn load_operation(&self, id: &OperationId) -> PortResult<Option<OperationV1>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        let id = id.to_string();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            records::load(&client, &schema, &workspace, &id).await
        })
    }
    fn recoverable_operations(&self) -> PortResult<Vec<OperationV1>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        self.run(move|pool|async move {
            let client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            client.query(&format!("SELECT {} FROM \"{schema}\".operations WHERE workspace_id=$1 AND (state NOT IN ('succeeded','rolled_back') OR finalization_pending) ORDER BY created_at,operation_id",records::OPERATION_COLUMNS),&[&workspace]).await.map_err(database)?.iter().map(records::operation).collect()
        })
    }
    fn writer_recovery_required(&self) -> PortResult<bool> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        self.run(move|pool|async move {let client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;let row=client.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1) OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending)"),&[&workspace]).await.map_err(database)?;field(&row,0)})
    }
    fn save_operation(&self, value: &mut OperationV1) -> PortResult<()> {
        self.check_workspace(&value.workspace_id)?;
        let schema = self.schema().to_owned();
        let owned = value.clone();
        let generation = self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            records::lock_workspace(&tx, &schema, owned.workspace_id.as_str()).await?;
            records::writer(
                &tx,
                &schema,
                owned.workspace_id.as_str(),
                owned.operation_id.as_str(),
            )
            .await?;
            let generation = records::save(&tx, &schema, &owned).await?;
            tx.commit().await.map_err(database)?;
            Ok(generation)
        })?;
        value.acknowledge_journal_commit(generation);
        Ok(())
    }
    fn apply_control(
        &self,
        id: &OperationId,
        workspace: &WorkspaceId,
        expected: u64,
        desired: &serde_json::Value,
    ) -> PortResult<OwnedEffectV1> {
        effects::stage(self, id, workspace, expected, desired)
    }
    fn observe_control(
        &self,
        id: &OperationId,
        workspace: &WorkspaceId,
    ) -> PortResult<EffectReconciliation> {
        effects::observe(self, id, workspace)
    }
    fn activate_control(&self, effect: &OwnedEffectV1) -> PortResult<OwnedEffectV1> {
        effects::activate(self, effect)
    }
    fn compensate_control(&self, effect: &OwnedEffectV1) -> PortResult<CompensationOutcome> {
        effects::compensate(self, effect)
    }
    fn reconcile_compute_compensation(
        &self,
        operation: &OperationV1,
        references: &[CredentialRefV1],
    ) -> PortResult<()> {
        self.check_workspace(&operation.workspace_id)?;
        if references.is_empty() {
            return Ok(());
        }
        let schema = self.schema().to_owned();
        let operation = operation.clone();
        let references = references.to_vec();
        self.run(move |pool| async move {
            let ordinary = operation
                .plan
                .control()
                .get("compute_management_mutation")
                .is_some();
            let mut client = pool.get().await.map_err(|_| {
                unavailable(if ordinary {
                    "compute.pg.acquire"
                } else {
                    "decision.pg.acquire"
                })
            })?;
            let tx = durable_transaction(&mut client).await?;
            let head =
                records::lock_workspace(&tx, &schema, operation.workspace_id.as_str()).await?;
            records::writer(
                &tx,
                &schema,
                operation.workspace_id.as_str(),
                operation.operation_id.as_str(),
            )
            .await?;
            if !records::current(&tx, &schema, &operation).await? {
                return Err(conflict(if ordinary {
                    "compute.pg.compensation_journal"
                } else {
                    "decision.pg.compensation_journal"
                }));
            }
            if ordinary {
                super::compute::compensation::reconcile(
                    &tx,
                    &schema,
                    &operation,
                    &references,
                    head,
                )
                .await?;
            } else {
                super::decisions::compensation::reconcile(&tx, &schema, &operation, &references)
                    .await?;
            }
            tx.commit().await.map_err(database)
        })
    }
    fn finish_operation(&self, value: &mut OperationV1) -> PortResult<u64> {
        self.check_workspace(&value.workspace_id)?;
        if !value.state.is_terminal() {
            return Err(invalid("control.pg.finish_nonterminal"));
        }
        let schema = self.schema().to_owned();
        let owned = value.clone();
        let (generation, revision) = self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            let (generation, revision) = finish_operation_in(&tx, &schema, &owned).await?;
            tx.commit().await.map_err(database)?;
            Ok((generation, revision))
        })?;
        value.acknowledge_journal_commit(generation);
        Ok(revision)
    }
    fn operation_finalization_pending(&self, value: &OperationV1) -> PortResult<bool> {
        self.check_workspace(&value.workspace_id)?;
        let schema = self.schema().to_owned();
        let value = value.clone();
        self.run(move|pool|async move {
            let client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            if !records::current(&client,&schema,&value).await?{return Err(conflict("control.pg.finalization_journal"));}
            let row=client.query_one(&format!("SELECT finalization_pending FROM \"{schema}\".operations WHERE workspace_id=$1 AND operation_id=$2"),&[&value.workspace_id.as_str(),&value.operation_id.as_str()]).await.map_err(database)?;field(&row,0)
        })
    }
    fn complete_operation_finalization(&self, value: &OperationV1) -> PortResult<()> {
        self.check_workspace(&value.workspace_id)?;
        if !matches!(
            value.state,
            OperationState::Succeeded | OperationState::RolledBack
        ) {
            return Err(invalid("control.pg.finalization_state"));
        }
        let schema = self.schema().to_owned();
        let value = value.clone();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            finalize_operation_in(&tx, &schema, &value).await?;
            tx.commit().await.map_err(database)
        })
    }
    fn save_operation_tail(&self, value: &mut OperationV1) -> PortResult<()> {
        self.check_workspace(&value.workspace_id)?;
        if value.state.is_terminal() {
            return Err(invalid("control.pg.tail_terminal"));
        }
        let schema = self.schema().to_owned();
        let owned = value.clone();
        let generation=self.run(move|pool|async move {
            let mut client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            records::lock_workspace(&tx,&schema,owned.workspace_id.as_str()).await?;records::writer(&tx,&schema,owned.workspace_id.as_str(),owned.operation_id.as_str()).await?;
            let generation=records::save(&tx,&schema,&owned).await?;
            tx.execute(&format!("DELETE FROM \"{schema}\".writer_claim WHERE workspace_id=$1 AND operation_id=$2"),&[&owned.workspace_id.as_str(),&owned.operation_id.as_str()]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;Ok(generation)
        })?;
        value.acknowledge_journal_commit(generation);
        Ok(())
    }
    fn reclaim_operation_writer(&self, id: &OperationId) -> PortResult<()> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        let id = id.to_string();
        self.run(move|pool|async move {
            let mut client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            records::lock_workspace(&tx,&schema,&workspace).await?;
            let value=records::load(&tx,&schema,&workspace,&id).await?.ok_or_else(||error(PortErrorCode::NotFound,"control.pg.operation"))?;
            if matches!(value.state,OperationState::Succeeded|OperationState::RolledBack){return Err(conflict("control.pg.reclaim_terminal"));}
            let row=tx.query_opt(&format!("SELECT operation_id FROM \"{schema}\".writer_claim WHERE workspace_id=$1"),&[&workspace]).await.map_err(database)?;
            if let Some(row)=row {if field::<String>(&row,0)?!=id{return Err(conflict("control.pg.writer_busy"));}}
            else{tx.execute(&format!("INSERT INTO \"{schema}\".writer_claim(workspace_id,operation_id) VALUES($1,$2)"),&[&workspace,&id]).await.map_err(database)?;}
            tx.commit().await.map_err(database)
        })
    }
    fn save_agent_surface_check(
        &self,
        _workspace: &WorkspaceId,
        _record: &AgentSurfaceCheckRecordV1,
    ) -> PortResult<bool> {
        Err(unavailable("control.pg.local_agent_checks_unsupported"))
    }
    fn agent_surface_checks(
        &self,
        _workspace: &WorkspaceId,
        _context: &str,
    ) -> PortResult<Vec<AgentSurfaceCheckRecordV1>> {
        Err(unavailable("control.pg.local_agent_checks_unsupported"))
    }
}

/// Finalization retains the original idempotency journal and generation. It is
/// shared with offline terminal-tail recovery; it never executes a fresh plan.
pub(super) async fn finalize_operation_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    value: &OperationV1,
) -> PortResult<()> {
    if !matches!(
        value.state,
        OperationState::Succeeded | OperationState::RolledBack
    ) {
        return Err(invalid("control.pg.finalization_state"));
    }
    records::lock_workspace(tx, schema, value.workspace_id.as_str()).await?;
    if !records::current(tx, schema, value).await? {
        return Err(conflict("control.pg.finalization_journal"));
    }
    tx.execute(&format!("UPDATE \"{schema}\".operations SET finalization_pending=false WHERE workspace_id=$1 AND operation_id=$2"),&[&value.workspace_id.as_str(),&value.operation_id.as_str()]).await.map_err(database)?;
    Ok(())
}

#[cfg(feature = "offline-import")]
pub(super) async fn admitted_terminal_tail(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    id: &str,
) -> PortResult<OperationV1> {
    let row = tx
        .query_one(
            &format!(
                "SELECT {} FROM \"{schema}\".operations WHERE operation_id=$1",
                records::OPERATION_COLUMNS
            ),
            &[&id],
        )
        .await
        .map_err(database)?;
    let operation = records::operation(&row)?;
    if !matches!(
        operation.state,
        OperationState::Succeeded | OperationState::RolledBack
    ) || !operation.plan.external().is_empty()
        || operation
            .steps
            .iter()
            .flat_map(|step| &step.effects)
            .any(|effect| effect.kind != OwnedEffectKind::Control)
        || !operation.plan.secrets().is_empty()
        || !operation.plan.agent_access_grants().is_empty()
        || !operation.plan.runtime().is_empty()
        || operation
            .plan
            .plan_content_control()
            .map_err(|_| invalid("control.pg.import.content"))?
            .is_some()
        || operation
            .plan
            .plan_draft_change()
            .map_err(|_| invalid("control.pg.import.draft"))?
            .is_some()
    {
        return Err(unavailable("control.pg.import.external_recovery_required"));
    }
    // A terminal tail cannot own a live writer or a prepared publication.
    let occupied:bool=tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE operation_id=$1) OR EXISTS(SELECT 1 FROM \"{schema}\".publication_heads WHERE workspace_id=$2 AND prepared_revision IS NOT NULL)"),&[&operation.operation_id.as_str(),&operation.workspace_id.as_str()]).await.map_err(database)?.get(0);
    if occupied {
        return Err(conflict("control.pg.import.pending_owner"));
    }
    if !records::current(tx, schema, &operation).await? {
        return Err(conflict("control.pg.import.journal_current"));
    }
    Ok(operation)
}

/// One production terminal journal transaction, shared with proof-driven import
/// recovery. The caller retains commit and the original writer claim.
pub(super) async fn finish_operation_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<(u64, u64)> {
    if !operation.state.is_terminal() {
        return Err(invalid("control.pg.finish_nonterminal"));
    }
    records::lock_workspace(tx, schema, operation.workspace_id.as_str()).await?;
    records::writer(
        tx,
        schema,
        operation.workspace_id.as_str(),
        operation.operation_id.as_str(),
    )
    .await?;
    super::queries::finish_operation_in(tx, schema, operation).await?;
    let generation = records::save(tx, schema, operation).await?;
    tx.execute(&format!("UPDATE \"{schema}\".operations SET finalization_pending=true WHERE operation_id=$1 AND workspace_id=$2"),&[&operation.operation_id.as_str(),&operation.workspace_id.as_str()]).await.map_err(database)?;
    if operation.state != OperationState::NeedsAttention {
        tx.execute(
            &format!(
                "DELETE FROM \"{schema}\".writer_claim WHERE workspace_id=$1 AND operation_id=$2"
            ),
            &[
                &operation.workspace_id.as_str(),
                &operation.operation_id.as_str(),
            ],
        )
        .await
        .map_err(database)?;
    }
    let revision = records::revisions(tx, schema, operation.workspace_id.as_str())
        .await?
        .target;
    Ok((generation, revision))
}
