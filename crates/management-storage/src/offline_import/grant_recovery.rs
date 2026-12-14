//! Resume only an original Operation's authenticated Agent grant. Prepared
//! references are non-secret; actual active publication remains the use boundary.
use super::*;
use hiroute_domain::{
    AgentAccessGrantRefV1, EffectReconciliation, GatewayPublicationRevision, OperationId,
    OperationStepKind, OperationV1, OwnedEffectV1, PublicationRecordV1,
};
use serde::Deserialize;

#[derive(Clone, Serialize)]
pub struct PreparedImportedGrant {
    pub operation_id: OperationId,
    pub reference: AgentAccessGrantRefV1,
    pub effect: OwnedEffectV1,
    pub source_id: String,
    pub immutable_input: CanonicalDigest,
    pub accepted_digest: CanonicalDigest,
}
#[derive(Debug, Serialize)]
pub struct GrantRecoveryPending {
    pub grant_id: String,
    pub reason: &'static str,
}
#[derive(Debug, Serialize)]
pub struct GrantRecoveryReport {
    pub recovered: Vec<String>,
    pub pending: Vec<GrantRecoveryPending>,
}
#[derive(Deserialize, Serialize)]
struct Receipt {
    source_id: String,
    grant_id: String,
    prepared_digest: String,
    publication_revision: u64,
    publication_digest: String,
}

impl OfflineImportTarget {
    /// Supplies the original observed non-secret effect to a recovery executor.
    /// It does not apply a grant, change a journal or release bearer material.
    pub fn prepared_agent_grant(
        &self,
        source: &OfflineImportSource,
        id: &OperationId,
        connection: &str,
    ) -> Result<Option<PreparedImportedGrant>, ImportError> {
        self.begin(source.manifest())?;
        let original = source.pending_operation(id)?;
        let Some(mutation) = original
            .plan
            .agent_access_grants()
            .iter()
            .find(|m| m.connection_id() == connection)
        else {
            return Ok(None);
        };
        if mutation.kind() != hiroute_domain::AgentAccessGrantMutationKindV1::Ensure {
            return Ok(None);
        }
        let observed = source.observe_pending_grant(id, mutation)?;
        let EffectReconciliation::Applied(effect) = observed else {
            return Ok(None);
        };
        let reference = AgentAccessGrantRefV1::from_ensure_effect(&effect, mutation)
            .map_err(|_| ImportError::Mapping)?;
        Ok(Some(PreparedImportedGrant {
            operation_id: id.clone(),
            reference,
            effect,
            source_id: source.manifest().source_id.clone(),
            immutable_input: original
                .stable_input_digest()
                .map_err(|_| ImportError::Mapping)?,
            accepted_digest: original.accepted_digest.clone(),
        }))
    }

    pub fn recover_unpublished_grants(
        &self,
        source: &OfflineImportSource,
    ) -> Result<GrantRecoveryReport, ImportError> {
        self.begin(source.manifest())?;
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped" {
            return Err(ImportError::Reconciliation);
        }
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let mut report = GrantRecoveryReport {
            recovered: Vec::new(),
            pending: Vec::new(),
        };
        for id in &source.manifest().evidence.unpublished_grant_ids {
            match self.closed_imported_grant(&tx, source, id)? {
                Ok(receipt) => {
                    let body = serde_json::to_string(&receipt).map_err(|_| ImportError::Mapping)?;
                    let prior=self.runtime.block_on(tx.query_opt(&format!("SELECT body FROM {}.offline_import_grant_recovery WHERE source_id=$1 AND grant_id=$2",self.quoted_schema()),&[&receipt.source_id,&id]))?;
                    if let Some(prior) = prior {
                        if prior.get::<_, String>(0) != body {
                            return Err(ImportError::Reconciliation);
                        }
                    } else {
                        self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_grant_recovery(source_id,grant_id,body) VALUES($1,$2,$3)",self.quoted_schema()),&[&receipt.source_id,&id,&body]))?;
                    }
                    report.recovered.push(id.clone());
                }
                Err(reason) => report.pending.push(GrantRecoveryPending {
                    grant_id: id.clone(),
                    reason,
                }),
            }
        }
        self.runtime.block_on(tx.commit())?;
        Ok(report)
    }

    pub(super) fn unpublished_grants_unresolved(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
    ) -> Result<bool, ImportError> {
        for id in &source.manifest().evidence.unpublished_grant_ids {
            let Ok(receipt) = self.closed_imported_grant(tx, source, id)? else {
                return Ok(true);
            };
            let Some(row)=self.runtime.block_on(tx.query_opt(&format!("SELECT body FROM {}.offline_import_grant_recovery WHERE source_id=$1 AND grant_id=$2",self.quoted_schema()),&[&receipt.source_id,&id]))? else{return Ok(true);};
            if row.get::<_, String>(0)
                != serde_json::to_string(&receipt).map_err(|_| ImportError::Reconciliation)?
            {
                return Err(ImportError::Reconciliation);
            }
        }
        Ok(false)
    }

    fn closed_imported_grant(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
        grant_id: &str,
    ) -> Result<Result<Receipt, &'static str>, ImportError> {
        let m = source.manifest();
        for operation in &m.evidence.pending_operation_ids {
            let id = OperationId::parse(operation.clone()).map_err(|_| ImportError::Mapping)?;
            let original = source.pending_operation(&id)?;
            for mutation in original.plan.agent_access_grants() {
                let Some(prepared) =
                    self.prepared_agent_grant(source, &id, mutation.connection_id())?
                else {
                    continue;
                };
                if prepared.reference.grant_id() != grant_id {
                    continue;
                }
                let target = self
                    .runtime
                    .block_on(crate::repository::load_imported_operation_in(
                        tx,
                        &self.schema,
                        operation,
                    ))
                    .map_err(|_| ImportError::Reconciliation)?;
                if target.workspace_id != original.workspace_id
                    || target.operation_id != id
                    || target.accepted_digest != prepared.accepted_digest
                    || target
                        .stable_input_digest()
                        .map_err(|_| ImportError::Mapping)?
                        != prepared.immutable_input
                {
                    return Err(ImportError::Identity);
                }
                if !target
                    .step(OperationStepKind::ApplySecrets)
                    .effects
                    .contains(&prepared.effect)
                {
                    return Ok(Err("grant_effect_not_durable"));
                }
                if !matches!(
                    target.state,
                    hiroute_domain::OperationState::Activating
                        | hiroute_domain::OperationState::Succeeded
                ) {
                    return Ok(Err("grant_operation_not_activating"));
                }
                let Some(active) =
                    self.active_grant_publication(tx, &target.workspace_id.to_string())?
                else {
                    return Ok(Err("active_publication_missing"));
                };
                let publication = active.verify().map_err(|_| ImportError::Mapping)?;
                if !publication.grants.iter().any(|g| {
                    g.grant_id == prepared.reference.grant_id()
                        && g.generation == prepared.reference.generation()
                        && g.bearer_token_sha256 == *prepared.reference.material_sha256()
                        && g.model_grant == *prepared.reference.scope().model_grant()
                }) {
                    return Ok(Err("original_grant_not_published"));
                }
                if !self.registered_grant_publication(tx, &target, &prepared.effect, &active)? {
                    return Ok(Err("original_publication_intent_unproven"));
                }
                if !target
                    .step(OperationStepKind::CompilePublication)
                    .effects
                    .iter()
                    .any(|effect| {
                        effect.kind == hiroute_domain::OwnedEffectKind::Publication
                            && effect.after_fingerprint.as_ref() == Some(&active.digest)
                            && effect.compensation["publication_revision"].as_u64()
                                == Some(active.publication_revision.get())
                    })
                {
                    return Ok(Err("publication_effect_not_durable"));
                }
                // The same authenticated PG material read used by the published
                // handoff is required; imported bytes alone are not authority.
                let material = self
                    .runtime
                    .block_on(crate::snapshot::read_agent_grant_in(
                        tx,
                        &self.schema,
                        prepared.reference.owner_scope(),
                        &self.key,
                        &prepared.reference,
                    ))
                    .map_err(|_| ImportError::Protection)?;
                if CanonicalDigest::of_bytes(material.expose())
                    != *prepared.reference.material_sha256()
                {
                    return Err(ImportError::Protection);
                }
                return Ok(Ok(Receipt {
                    source_id: m.source_id.clone(),
                    grant_id: grant_id.into(),
                    prepared_digest: CanonicalDigest::of(&prepared)
                        .map_err(|_| ImportError::Mapping)?
                        .to_string(),
                    publication_revision: active.publication_revision.get(),
                    publication_digest: active.digest.to_string(),
                }));
            }
        }
        Ok(Err("original_grant_effect_or_owner_unavailable"))
    }

    fn active_grant_publication(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        workspace: &str,
    ) -> Result<Option<PublicationRecordV1>, ImportError> {
        let s = self.quoted_schema();
        let row=self.runtime.block_on(tx.query_opt(&format!("SELECT p.publication_revision::text,p.digest,p.publication_bytes FROM {s}.publication_heads h JOIN {s}.gateway_publications p ON p.workspace_id=h.workspace_id AND p.publication_revision=h.active_revision WHERE h.workspace_id=$1"),&[&workspace]))?;
        row.map(|row| record(workspace, &row)).transpose()
    }
    fn registered_grant_publication(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        operation: &OperationV1,
        effect: &OwnedEffectV1,
        active: &PublicationRecordV1,
    ) -> Result<bool, ImportError> {
        for intent in operation.plan.external() {
            let Some(before) = intent.before_fingerprint() else {
                continue;
            };
            let base=self.runtime.block_on(tx.query_opt(&format!("SELECT publication_revision::text,digest,publication_bytes FROM {}.gateway_publications WHERE workspace_id=$1 AND digest=$2",self.quoted_schema()),&[&operation.workspace_id.as_str(),&before.as_str()]))?;
            let Some(base) = base else {
                continue;
            };
            let base = record(operation.workspace_id.as_str(), &base)?;
            let candidate = if hiroute_domain::is_settings_publication(intent) {
                hiroute_domain::settings_model_publication_record(operation, intent, &base, effect)
                    .ok()
            } else {
                hiroute_domain::agent_connection_publication_record(
                    operation, intent, &base, effect,
                )
                .ok()
                .flatten()
            };
            if candidate.as_ref() == Some(active) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
fn record(workspace: &str, row: &tokio_postgres::Row) -> Result<PublicationRecordV1, ImportError> {
    let revision = row
        .get::<_, String>(0)
        .parse::<u64>()
        .map_err(|_| ImportError::Mapping)?;
    PublicationRecordV1::from_parts(
        hiroute_domain::WorkspaceId::parse(workspace).map_err(|_| ImportError::Mapping)?,
        GatewayPublicationRevision::new(revision).map_err(|_| ImportError::Mapping)?,
        CanonicalDigest::parse(row.get::<_, String>(1)).map_err(|_| ImportError::Mapping)?,
        row.get::<_, Vec<u8>>(2),
    )
    .map_err(|_| ImportError::Mapping)
}
