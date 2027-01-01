use super::{PgControlRepository, operations::durable_transaction, records, sql::*};
use hiroute_domain::*;

impl PgControlRepository {
    #[allow(clippy::too_many_arguments)]
    pub fn grant_apply_capability(
        &self,
        capability_digest: &CanonicalDigest,
        principal: &str,
        operation_kind: &str,
        accepted_digest: &CanonicalDigest,
        expected_revisions: &RevisionSetV1,
        expires_at: i64,
    ) -> PortResult<()> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        let capability = capability_digest.to_string();
        let principal = principal.to_owned();
        let kind = operation_kind.to_owned();
        let accepted = accepted_digest.to_string();
        let expected = CanonicalDigest::of(expected_revisions)
            .map_err(|_| invalid("control.pg.revisions_digest"))?
            .to_string();
        self.run(move|pool|async move {
            let mut client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            tx.execute(&format!("INSERT INTO \"{schema}\".apply_capabilities(capability_digest,workspace_id,principal,operation_kind,accepted_digest,expected_revisions_digest,capability_scope,expires_at) VALUES($1,$2,$3,$4,$5,$6,'apply:one-shot',$7)"),&[&capability,&workspace,&principal,&kind,&accepted,&expected,&expires_at]).await.map_err(database)?;
            tx.commit().await.map_err(database)
        })
    }

    pub(super) fn verify_capability(
        &self,
        capability: &ProtectedApplyCapability,
        workspace: &WorkspaceId,
        principal: &str,
        kind: &str,
        accepted: &CanonicalDigest,
        expected: &RevisionSetV1,
    ) -> PortResult<VerifiedApplyAuthorizationV1> {
        self.check_workspace(workspace)?;
        let capability = CanonicalDigest::of_bytes(capability.expose());
        let principal = principal.to_owned();
        let kind = kind.to_owned();
        let accepted = accepted.clone();
        let expected =
            CanonicalDigest::of(expected).map_err(|_| invalid("control.pg.revisions_digest"))?;
        let ws = workspace.clone();
        let schema = self.schema().to_owned();
        self.run(move|pool|async move {
            let client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            let row=client.query_opt(&format!("SELECT expires_at FROM \"{schema}\".apply_capabilities WHERE capability_digest=$1 AND workspace_id=$2 AND principal=$3 AND operation_kind=$4 AND accepted_digest=$5 AND expected_revisions_digest=$6 AND capability_scope='apply:one-shot' AND NOT revoked AND consumed_operation_id IS NULL AND expires_at>floor(extract(epoch FROM clock_timestamp()))::bigint"),&[&capability.as_str(),&ws.as_str(),&principal,&kind,&accepted.as_str(),&expected.as_str()]).await.map_err(database)?
                .ok_or_else(||error(PortErrorCode::PermissionDenied,"control.pg.capability"))?;
            VerifiedApplyAuthorizationV1::from_capability_verifier(capability,principal,ws,kind,accepted,expected,"apply:one-shot",field(&row,0)?).map_err(|_|invalid("control.pg.authorization"))
        })
    }

    pub(super) fn admit(
        &self,
        value: &OperationV1,
        authorization: &VerifiedApplyAuthorizationV1,
    ) -> PortResult<BeginOperationOutcome> {
        self.check_workspace(&value.workspace_id)?;
        if OperationId::derive(
            &value.workspace_id,
            &value.idempotency,
            &value.request_digest,
        ) != value.operation_id
        {
            return Err(invalid("control.pg.operation_identity"));
        }

        if !authorization.matches_operation(value) || authorization.scope() != "apply:one-shot" {
            return Err(error(
                PortErrorCode::PermissionDenied,
                "control.pg.authorization",
            ));
        }
        let value = value.clone();
        let authorization = authorization.clone();
        let schema = self.schema().to_owned();
        self.run(move|pool|async move {
            let mut client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
            let tx = durable_transaction(&mut client).await?;
            records::lock_workspace(&tx,&schema,value.workspace_id.as_str()).await?;
            let existing=tx.query_opt(&format!("SELECT {} FROM \"{schema}\".operations WHERE workspace_id=$1 AND principal=$2 AND operation_kind=$3 AND idempotency_key=$4",records::OPERATION_COLUMNS),&[&value.workspace_id.as_str(),&value.idempotency.principal,&value.idempotency.operation_kind,&value.idempotency.key]).await.map_err(database)?;
            if let Some(row)=existing {let existing=records::operation(&row)?;return Ok(if existing.accepted_digest==value.accepted_digest {BeginOperationOutcome::ExistingSame(Box::new(existing))}else{BeginOperationOutcome::ExistingDifferent});}
            let current=records::revisions(&tx,&schema,value.workspace_id.as_str()).await?;
            if current.target!=value.expected_revisions.target{return Ok(BeginOperationOutcome::RevisionChanged(RevisionMismatch::Target));}
            if current.dependencies!=value.expected_revisions.dependencies{return Ok(BeginOperationOutcome::RevisionChanged(RevisionMismatch::Dependencies));}
            let blocked=tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1) OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending)"),&[&value.workspace_id.as_str()]).await.map_err(database)?;if field::<bool>(&blocked,0)?{return Err(conflict("control.pg.writer_busy"));}
            let consumed=tx.execute(&format!("UPDATE \"{schema}\".apply_capabilities SET consumed_operation_id=$1 WHERE capability_digest=$2 AND workspace_id=$3 AND principal=$4 AND operation_kind=$5 AND accepted_digest=$6 AND expected_revisions_digest=$7 AND capability_scope='apply:one-shot' AND expires_at>floor(extract(epoch FROM clock_timestamp()))::bigint AND NOT revoked AND consumed_operation_id IS NULL"),&[&value.operation_id.as_str(),&authorization.capability_digest().as_str(),&value.workspace_id.as_str(),&authorization.principal(),&authorization.operation_kind(),&authorization.accepted_digest().as_str(),&authorization.expected_revisions_digest().as_str()]).await.map_err(database)?;
            if consumed!=1{return Err(error(PortErrorCode::PermissionDenied,"control.pg.capability_consumed"));}
            let update=value.journal_update().map_err(|_|invalid("control.pg.operation_input"))?;let steps=encode(&value.steps)?;let expected=encode(&value.expected_revisions)?;let version=i32::from(value.schema_version);
            if value.state!=OperationState::Accepted||value.generation!=0{return Err(invalid("control.pg.operation_initial_state"));}
            tx.execute(&format!("INSERT INTO \"{schema}\".operations(operation_id,workspace_id,principal,operation_kind,idempotency_key,request_digest,accepted_change_digest,expected_revisions_json,schema_version,plan_json,state,generation,steps_json,safe_error_code) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,0,$12,$13)"),&[&value.operation_id.as_str(),&value.workspace_id.as_str(),&value.idempotency.principal,&value.idempotency.operation_kind,&value.idempotency.key,&value.request_digest.as_str(),&value.accepted_digest.as_str(),&expected,&version,&update.plan_json,&value.state.as_str(),&steps,&value.safe_error_code]).await.map_err(database)?;
            tx.execute(&format!("INSERT INTO \"{schema}\".writer_claim(workspace_id,operation_id) VALUES($1,$2)"),&[&value.workspace_id.as_str(),&value.operation_id.as_str()]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;Ok(BeginOperationOutcome::Created)
        })
    }
}
