//! Normalize only trusted journal authority, never caller-selected PG namespaces.
use super::*;

pub(super) fn storage_reference(
    reference: &CredentialRefV1,
    workspace: &str,
) -> PortResult<CredentialRefV1> {
    if reference.subject() != "hirouted" {
        return Err(denied());
    }
    match reference.purpose() {
        "provider-auth" if !reference.allowed_destinations().is_empty() => Ok(reference.clone()),
        "http-header"
            if reference.allowed_destinations().is_empty()
                && (reference.owner_scope() == "personal/default"
                    || reference.owner_scope() == workspace) =>
        {
            CredentialRefV1::new(
                reference.credential_id(),
                workspace,
                reference.subject(),
                reference.purpose(),
                [],
                reference.generation(),
            )
            .map_err(|_| invalid())
        }
        _ => Err(denied()),
    }
}

pub(super) fn staged_reference(
    mutation: &SecretMutationV1,
    workspace: &str,
) -> PortResult<CredentialRefV1> {
    validate_mutation(mutation)?;
    let original = storage_reference(mutation.credential(), workspace)?;
    CredentialRefV1::new(
        original.credential_id(),
        original.owner_scope(),
        original.subject(),
        original.purpose(),
        mutation
            .new_allowed_destinations()
            .unwrap_or(original.allowed_destinations())
            .clone(),
        mutation
            .expected_generation()
            .checked_add(1)
            .ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())
}

pub(super) fn restored_reference(record: &Record) -> PortResult<CredentialRefV1> {
    after_reference(
        record
            .previous
            .as_ref()
            .map_or(&record.reference, |key| &key.credential),
        record
            .reference
            .generation()
            .checked_add(1)
            .ok_or_else(invalid)?,
    )
}

pub(super) fn authorize_mutation(
    operation: &OperationV1,
    mutation: &SecretMutationV1,
    workspace: &str,
    phase: Phase,
) -> PortResult<Option<ComputeManagedCredentialV2>> {
    validate_mutation(mutation)?;
    if operation.workspace_id.as_str() != workspace || !operation.plan.secrets().contains(mutation)
    {
        return Err(denied());
    }
    let reference = mutation.credential();
    storage_reference(reference, workspace)?;
    if reference.purpose() == "http-header" {
        // The canonical journal retains its existing local logical scope.
        if reference.owner_scope() != "personal/default"
            || mutation.kind() != SecretMutationKind::Upsert
        {
            return Err(denied());
        }
        if let Some(decision) =
            DecisionServiceOperationState::from_control(operation.plan.control())
                .map_err(|_| denied())?
        {
            let header = decision
                .input
                .change
                .service
                .as_ref()
                .and_then(DecisionServiceRecord::auth_header)
                .ok_or_else(denied)?;
            return if header.value_secret_ref == reference.credential_id()
                && decision.input.input_slot.as_deref() == mutation.input_slot()
            {
                Ok(None)
            } else {
                Err(denied())
            };
        }
        if let Some(change) = operation.plan.control().get("decision_service_change") {
            let change: DecisionServiceChangeV1 = decode(&encode(change)?)?;
            let header = change
                .service
                .as_ref()
                .and_then(|service| service.connection.transport().2)
                .ok_or_else(denied)?;
            return if header.value_secret_ref == reference.credential_id()
                && change.input_slot.as_deref() == mutation.input_slot()
            {
                Ok(None)
            } else {
                Err(denied())
            };
        }
        // The registered standalone header command has already been validated
        // by the domain plan reader and bound to this same mutation.
        return if operation.plan.spec().command_id == "routing.classifier.secret.apply"
            && operation.plan.control()["classifier_header_secret"] == reference.credential_id()
        {
            Ok(None)
        } else {
            Err(denied())
        };
    }
    let after = staged_reference(mutation, workspace)?;
    if let Some(value) = operation.plan.control().get("compute_management_mutation") {
        let managed: ComputeManagementMutation =
            serde_json::from_value(value.clone()).map_err(|_| denied())?;
        let source = managed.desired().ok_or_else(denied)?;
        if !source.provenance.is_native()
            || reference.owner_scope() != format!("source/{}", source.source_id)
            || source.native_destinations().map_err(|_| denied())? != *after.allowed_destinations()
            || !has_after(source, &after, mutation)
        {
            return Err(denied());
        }
        if mutation.expected_generation() == 0 {
            return Ok(None);
        }
        let before = managed.expected().ok_or_else(denied)?;
        if !before.provenance.is_native()
            || before.source_id != source.source_id
            || before.lineage_digest != source.lineage_digest
        {
            return Err(denied());
        }
        // Upsert carries the desired destinations and input fingerprint. The
        // admitted source before-image owns the exact previous authority.
        let previous = before
            .credentials
            .iter()
            .find(|key| {
                key.key_id == reference.credential_id()
                    && key.credential.credential_id() == reference.credential_id()
                    && key.credential.owner_scope() == reference.owner_scope()
                    && key.credential.subject() == reference.subject()
                    && key.credential.purpose() == reference.purpose()
                    && key.credential.generation() == mutation.expected_generation()
            })
            .ok_or_else(denied)?;
        if mutation.kind() == SecretMutationKind::Rebind {
            if previous.credential != *reference
                || Some(&previous.fingerprint) != mutation.fingerprint()
            {
                return Err(denied());
            }
            // A previously staged effect can still be observed and rolled back
            // if its destinations no longer qualify for activation.
            if matches!(phase, Phase::Apply | Phase::Activate)
                && (!after
                    .allowed_destinations()
                    .is_subset(previous.credential.allowed_destinations())
                    || !retains_native_authentication(before, source)?)
            {
                return Err(denied());
            }
        }
        return Ok(Some(previous.clone()));
    }
    let decision = DecisionServiceOperationState::from_control(operation.plan.control())
        .map_err(|_| denied())?
        .ok_or_else(denied)?;
    if mutation.kind() != SecretMutationKind::Rebind {
        return Err(denied());
    }
    decision
        .sources
        .iter()
        .filter(|source| {
            reference.owner_scope() == format!("source/{}", source.before.source_id)
                && source.before.provenance.is_native()
                && source.after.provenance.is_native()
                && has_after(&source.after, &after, mutation)
        })
        .find_map(|source| {
            source.before.credentials.iter().find(|key| {
                key.credential == *reference && Some(&key.fingerprint) == mutation.fingerprint()
            })
        })
        .cloned()
        .map(Some)
        .ok_or_else(denied)
}

fn has_after(
    source: &ComputeManagementSourceV2,
    reference: &CredentialRefV1,
    mutation: &SecretMutationV1,
) -> bool {
    source.credentials.iter().any(|key| {
        key.key_id == reference.credential_id()
            && key.credential == *reference
            && Some(&key.fingerprint) == mutation.fingerprint()
    })
}

// An ordinary Native edit can narrow existing authority. Only the separate
// decision journal can widen its own bindings without fresh protected input.
fn retains_native_authentication(
    before: &ComputeManagementSourceV2,
    after: &ComputeManagementSourceV2,
) -> PortResult<bool> {
    if before
        .target
        .credential_destination()
        .map_err(|_| denied())?
        != after
            .target
            .credential_destination()
            .map_err(|_| denied())?
        || before.authentication != after.authentication
    {
        return Ok(false);
    }
    for endpoint in &after.additional_native_endpoints {
        let destination = endpoint
            .target
            .credential_destination()
            .map_err(|_| denied())?;
        if !before.additional_native_endpoints.iter().any(|old| {
            old.authentication == endpoint.authentication
                && old
                    .target
                    .credential_destination()
                    .is_ok_and(|id| id == destination)
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}
