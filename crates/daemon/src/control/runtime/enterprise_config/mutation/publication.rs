//! The PG active head is authoritative. Operation-local preparation is memory
//! only; its durable input already lives in the existing immutable PG journal.
use super::*;
use hiroute_domain::PublicationRepositoryPort;
use hiroute_management_storage::repository::PgControlRepository;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Mutex};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct OwnedRecord {
    operation_id: OperationId,
    record: PublicationRecordV1,
}

#[derive(Default)]
struct State {
    pending: Option<OwnedRecord>,
    activated: bool,
}

pub(crate) struct EnterprisePublication {
    workspace: WorkspaceId,
    repository: PgControlRepository,
    _lock: std::fs::File,
    state: Mutex<State>,
}

fn acquire_owner(root: &Path) -> Result<std::fs::File, String> {
    let directory = root.join("management-publication");
    hiroute_platform::private_fs::prepare_storage_directory(&directory)
        .map_err(|_| "management ownership directory unavailable")?;
    let path = directory.join("writer.lock");
    match hiroute_platform::durable::write_private_new(&path, b"") {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("management publication lock unavailable".into()),
    }
    let lock = hiroute_platform::private_fs::open_private_file(&path)
        .map_err(|_| "management publication lock invalid")?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .map_err(|_| "management publication is already owned")?;
    Ok(lock)
}

impl EnterprisePublication {
    pub(crate) fn open(root: &Path, repository: PgControlRepository) -> Result<Self, String> {
        Ok(Self {
            workspace: repository.workspace().clone(),
            repository,
            _lock: acquire_owner(root)?,
            state: Mutex::new(State::default()),
        })
    }

    pub(crate) fn active(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        if workspace != &self.workspace {
            return Err(invalid());
        }
        let state = self.state.lock().map_err(|_| unavailable())?;
        if state.activated
            && let Some(owned) = &state.pending
        {
            return Ok(Some(owned.record.clone()));
        }
        self.repository.active_publication(workspace)
    }

    pub(crate) fn validate_committed(&self, repository: &PgControlRepository) -> PortResult<()> {
        let active = repository.active_publication(&self.workspace)?;
        let mut published = active
            .map(|record| record.verify())
            .transpose()
            .map_err(|_| invalid())?
            .map(|p| p.plan_heads)
            .unwrap_or_default();
        let mut heads = repository.plan_heads(&self.workspace)?;
        published.sort_by(|a, b| a.reference.plan_id.cmp(&b.reference.plan_id));
        heads.sort_by(|a, b| a.reference.plan_id.cmp(&b.reference.plan_id));
        if published != heads {
            return Err(PortError::new(
                PortErrorCode::Conflict,
                "management.publication.control_heads",
            ));
        }
        Ok(())
    }

    fn owned(operation: &OperationV1, intent: &ExternalEffectIntentV1) -> PortResult<OwnedRecord> {
        if intent.kind() != OwnedEffectKind::Publication
            || intent.target() != "publication/current"
            || intent.sensitive()
            || !operation.plan.external().contains(intent)
        {
            return Err(invalid());
        }
        let record = routing_publication_record(intent)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        if record.workspace_id != operation.workspace_id {
            return Err(invalid());
        }
        record.verify().map_err(|_| invalid())?;
        record.gateway_snapshot().map_err(|_| invalid())?;
        Ok(OwnedRecord {
            operation_id: operation.operation_id.clone(),
            record,
        })
    }

    fn effect(
        operation: &OperationV1,
        intent: &ExternalEffectIntentV1,
    ) -> PortResult<OwnedEffectV1> {
        let owned = Self::owned(operation, intent)?;
        Ok(OwnedEffectV1 {
            effect_id: intent.effect_id().to_owned(),
            kind: OwnedEffectKind::Publication,
            target: intent.target().to_owned(),
            before_fingerprint: intent.before_fingerprint().cloned(),
            after_fingerprint: Some(owned.record.digest.clone()),
            compensation: serde_json::to_value(owned).map_err(|_| invalid())?.into(),
        })
    }

    fn intent<'a>(
        operation: &'a OperationV1,
        effect: &OwnedEffectV1,
    ) -> PortResult<&'a ExternalEffectIntentV1> {
        let intent = operation
            .plan
            .external()
            .iter()
            .find(|intent| intent.effect_id() == effect.effect_id)
            .ok_or_else(invalid)?;
        if Self::effect(operation, intent)? != *effect {
            return Err(invalid());
        }
        Ok(intent)
    }

    pub(crate) fn reconcile(&self, repository: &PgControlRepository) -> Result<(), String> {
        if let Some(record) = repository
            .active_publication(&self.workspace)
            .map_err(|e| e.to_string())?
        {
            record
                .verify()
                .map_err(|_| "management PG active publication is invalid")?;
            record
                .gateway_snapshot()
                .map_err(|_| "management PG active projection is invalid")?;
        }
        if let Some(prepared) = repository
            .prepared_publication(&self.workspace)
            .map_err(|e| e.to_string())?
        {
            let operations = repository
                .recoverable_operations()
                .map_err(|e| e.to_string())?;
            if !operations.iter().any(|op| {
                op.plan
                    .external()
                    .iter()
                    .filter(|intent| intent.kind() == OwnedEffectKind::Publication)
                    .any(|intent| {
                        Self::owned(op, intent).is_ok_and(|owned| owned.record == prepared)
                    })
            }) {
                return Err("management PG prepared publication has no recoverable owner".into());
            }
        }
        Ok(())
    }

    fn finish(&self, operation: &OperationV1) -> PortResult<()> {
        if !self.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        let intents = operation
            .plan
            .external()
            .iter()
            .filter(|intent| intent.kind() == OwnedEffectKind::Publication)
            .collect::<Vec<_>>();
        if operation.state == OperationState::Succeeded {
            for intent in intents {
                let owned = Self::owned(operation, intent)?;
                let active = self.repository.active_publication(&self.workspace)?;
                if active.as_ref() != Some(&owned.record)
                    && active.as_ref().map(|value| &value.digest) != intent.before_fingerprint()
                {
                    return Err(PortError::new(
                        PortErrorCode::Conflict,
                        "management.publication.finalization_owner",
                    ));
                }
                // Only terminal successful operations enter immutable PG history.
                // Earlier failures never consume the next publication revision.
                self.repository.prepare_publication(
                    &owned.record,
                    active.as_ref().map(|record| record.publication_revision),
                )?;
                self.repository.mark_publication_active(
                    &self.workspace,
                    owned.record.publication_revision,
                    &owned.record.digest,
                )?;
            }
        }
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation.operation_id)
        {
            state.pending = None;
            state.activated = false;
        }
        Ok(())
    }
}

impl ExternalEffectPort for EnterpriseMutation {
    fn install_source_price_snapshot(
        &self,
        operation: &OperationV1,
    ) -> PortResult<PriceGenerationRefV1> {
        self.config.committed_price_generation(operation)
    }
    fn validate_external_admission(&self, intent: &ExternalEffectIntentV1) -> PortResult<()> {
        self.config
            .publication
            .validate_committed(&self.config.repository)?;
        if intent.kind() != OwnedEffectKind::Publication
            || intent.target() != "publication/current"
            || intent.sensitive()
        {
            return Err(unavailable());
        }
        let record = routing_publication_record(intent)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        if record.workspace_id != *self.config.repository.workspace() {
            return Err(invalid());
        }
        record.verify().map_err(|_| invalid())?;
        record.gateway_snapshot().map_err(|_| invalid())?;
        Ok(())
    }
    fn current_external_fingerprint(&self, target: &str) -> PortResult<Option<CanonicalDigest>> {
        if target != "publication/current" {
            return Err(unavailable());
        }
        Ok(self
            .config
            .publication
            .active(self.config.repository.workspace())?
            .map(|record| record.digest))
    }
    fn apply_external(
        &self,
        operation: &OperationV1,
        intent: &ExternalEffectIntentV1,
    ) -> PortResult<OwnedEffectV1> {
        if !self.config.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        let publication = &self.config.publication;
        let owned = EnterprisePublication::owned(operation, intent)?;
        let active = publication
            .repository
            .active_publication(&publication.workspace)?;
        if active.as_ref() != Some(&owned.record)
            && active.as_ref().map(|record| &record.digest) != intent.before_fingerprint()
        {
            return Err(invalid());
        }
        if let Some(active) = active.as_ref().filter(|record| **record != owned.record) {
            owned
                .record
                .verify()
                .map_err(|_| invalid())?
                .validate_transition_from(&active.verify().map_err(|_| invalid())?)
                .map_err(|_| invalid())?;
        }
        let mut state = publication.state.lock().map_err(|_| unavailable())?;
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending != &owned)
        {
            return Err(invalid());
        }
        state.pending = Some(owned);
        EnterprisePublication::effect(operation, intent)
    }
    fn observe_external(
        &self,
        operation: &OperationV1,
        intent: &ExternalEffectIntentV1,
    ) -> PortResult<EffectReconciliation> {
        if !self.config.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        if operation.step(OperationStepKind::CompilePublication).status
            == OperationStepStatus::Compensated
        {
            return Ok(EffectReconciliation::Missing);
        }
        let publication = &self.config.publication;
        let owned = EnterprisePublication::owned(operation, intent)?;
        let effect = EnterprisePublication::effect(operation, intent)?;
        let active = publication
            .repository
            .active_publication(&publication.workspace)?;
        if active.as_ref() == Some(&owned.record) {
            return Ok(EffectReconciliation::Applied(effect));
        }
        let state = publication.state.lock().map_err(|_| unavailable())?;
        if state.pending.as_ref() == Some(&owned) {
            return Ok(if state.activated {
                EffectReconciliation::Applied(effect)
            } else {
                EffectReconciliation::Staged(effect)
            });
        }
        if active.as_ref().map(|record| &record.digest) == intent.before_fingerprint() {
            Ok(EffectReconciliation::Missing)
        } else {
            Ok(EffectReconciliation::OwnershipLost(effect))
        }
    }
    fn activate_external(
        &self,
        operation: &OperationV1,
        effect: &OwnedEffectV1,
    ) -> PortResult<OwnedEffectV1> {
        if !self.config.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        let intent = EnterprisePublication::intent(operation, effect)?;
        self.apply_external(operation, intent)?;
        let publication = &self.config.publication;
        let mut state = publication.state.lock().map_err(|_| unavailable())?;
        state.activated = true;
        Ok(effect.clone())
    }
    fn prepare_publication_rollback(
        &self,
        operation: &OperationV1,
        effect: &OwnedEffectV1,
    ) -> PortResult<OwnedEffectV1> {
        if !self.config.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        let intent = EnterprisePublication::intent(operation, effect)?;
        let owned = EnterprisePublication::owned(operation, intent)?;
        if self
            .config
            .repository
            .active_publication(&operation.workspace_id)?
            .as_ref()
            == Some(&owned.record)
        {
            return Err(unavailable());
        }
        Ok(effect.clone())
    }
    fn compensate_external(
        &self,
        operation: &OperationV1,
        effect: &OwnedEffectV1,
    ) -> PortResult<CompensationOutcome> {
        if !self.config.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        let intent = EnterprisePublication::intent(operation, effect)?;
        let owned = EnterprisePublication::owned(operation, intent)?;
        let active = self
            .config
            .repository
            .active_publication(&operation.workspace_id)?;
        if active.as_ref() == Some(&owned.record)
            || active.as_ref().map(|record| &record.digest) != intent.before_fingerprint()
        {
            return Ok(CompensationOutcome::OwnershipLost);
        }
        let mut state = self
            .config
            .publication
            .state
            .lock()
            .map_err(|_| unavailable())?;
        if state.pending.as_ref() == Some(&owned) {
            state.pending = None;
            state.activated = false;
        }
        Ok(CompensationOutcome::Compensated)
    }
    fn finish_publication_activation(&self, operation: &OperationV1) -> PortResult<()> {
        self.config.publication.finish(operation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn management_owner_lock_is_exclusive_without_adopting_local_snapshot_bytes() {
        let root = tempfile::tempdir().unwrap();
        let first = acquire_owner(root.path()).unwrap();
        assert!(acquire_owner(root.path()).is_err());
        let legacy = root.path().join("management-publication/records.json");
        std::fs::write(&legacy, b"legacy evidence remains untouched").unwrap();
        drop(first);
        let _second = acquire_owner(root.path()).unwrap();
        assert_eq!(
            std::fs::read(legacy).unwrap(),
            b"legacy evidence remains untouched"
        );
    }
}
