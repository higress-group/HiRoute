//! Management-owned provider credential effects. Snapshot material remains
//! immutable; only activation makes staged bytes available to normal readers.
mod authority;
mod compensation;
mod install;
mod lifecycle;
mod material;
mod records;
#[cfg(test)]
mod tests;
use crate::{
    repository::{PgControlRepository, admitted_provider_secret_operation_in as admitted},
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use authority::*;
use hiroute_domain::*;
use records::*;

#[derive(Clone)]
pub struct PgProviderSecrets {
    repository: PgControlRepository,
    key: SnapshotProtectionKey,
}

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Observe,
    Apply,
    Activate,
    Compensate,
}

impl PgProviderSecrets {
    pub fn open(repository: PgControlRepository, key: SnapshotProtectionKey) -> PortResult<Self> {
        let schema = repository.schema().to_owned();
        repository.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable())?;
            install::require(&client, &schema)
                .await
                .map_err(|_| unavailable())
        })?;
        let snapshots = PgGatewaySnapshots::open(repository.clone(), key.clone())?;
        snapshots.initialize_workspace()?;
        Ok(Self { repository, key })
    }
    fn workspace(&self, reference: &CredentialRefV1) -> PortResult<()> {
        storage_reference(reference, self.repository.workspace().as_str()).map(|_| ())
    }
}

impl SecretStorePort for PgProviderSecrets {
    fn fingerprint(&self, secret: &ProtectedSecret) -> PortResult<CanonicalDigest> {
        self.key.fingerprint(secret)
    }
    fn generation(&self, reference: &CredentialRefV1) -> PortResult<u64> {
        self.workspace(reference)?;
        let schema = self.repository.schema().to_owned();
        let workspace = self.repository.workspace().to_string();
        let reference = storage_reference(reference, self.repository.workspace().as_str())?;
        self.repository.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable())?;
            let head = read_head(&client, &schema, &workspace, reference.credential_id()).await?;
            if let Some(head) = head {
                if !same_authority(&head.reference, &reference) {
                    return Err(denied());
                }
                return Ok(head.generation);
            }
            reject_unowned_material(&client, &schema, &workspace, reference.credential_id())
                .await?;
            Ok(0)
        })
    }
    fn resolve_secret(
        &self,
        subject: &VerifiedSecretSubjectV1,
        reference: &CredentialRefV1,
        purpose: &str,
        destination: &str,
        expected: u64,
    ) -> PortResult<ProtectedSecret> {
        self.workspace(reference)?;
        if subject.subject() != reference.subject()
            || subject.owner_scope() != reference.owner_scope()
            || purpose != reference.purpose()
            || !reference.allowed_destinations().contains(destination)
            || expected != reference.generation()
        {
            return Err(denied());
        }
        let schema = self.repository.schema().to_owned();
        let reference = storage_reference(reference, self.repository.workspace().as_str())?;
        let key = self.key.clone();
        let workspace = self.repository.workspace().to_string();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable())?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let head = read_head(&tx, &schema, &workspace, reference.credential_id())
                .await?
                .ok_or_else(missing)?;
            if !head.active || head.generation != expected || head.reference != reference {
                return Err(conflict());
            }
            let value = read_material(&tx, &schema, &workspace, &reference, &key).await?;
            tx.commit().await.map_err(database)?;
            Ok(value)
        })
    }
    fn apply_secret(
        &self,
        id: &OperationId,
        mutation: &SecretMutationV1,
        input: Option<&ProtectedSecret>,
    ) -> PortResult<OwnedEffectV1> {
        self.stage(id, mutation, input)
    }
    fn observe_secret(
        &self,
        id: &OperationId,
        mutation: &SecretMutationV1,
    ) -> PortResult<EffectReconciliation> {
        self.observe(id, mutation)
    }
    fn activate_secret(&self, effect: &OwnedEffectV1) -> PortResult<OwnedEffectV1> {
        self.activate(effect)
    }
    fn compensate_secret(&self, effect: &OwnedEffectV1) -> PortResult<CompensationOutcome> {
        self.compensate(effect)
    }
    fn compensated_secret_reference(
        &self,
        id: &OperationId,
        mutation: &SecretMutationV1,
    ) -> PortResult<Option<CredentialRefV1>> {
        self.restored(id, mutation)
    }
}

fn invalid() -> PortError {
    PortError::new(PortErrorCode::InvalidData, "provider_secret.input")
}
fn unavailable() -> PortError {
    PortError::new(PortErrorCode::Unavailable, "provider_secret.unavailable")
}
fn denied() -> PortError {
    PortError::new(PortErrorCode::PermissionDenied, "provider_secret.authority")
}
fn conflict() -> PortError {
    PortError::new(PortErrorCode::Conflict, "provider_secret.ownership")
}
fn missing() -> PortError {
    PortError::new(PortErrorCode::NotFound, "provider_secret.missing")
}
fn database(_: tokio_postgres::Error) -> PortError {
    unavailable()
}
fn encode<T: serde::Serialize + ?Sized>(value: &T) -> PortResult<String> {
    serde_json::to_value(value)
        .map(hiroute_domain::canonicalize_json)
        .map(|v| v.to_string())
        .map_err(|_| invalid())
}
fn decode<T: serde::de::DeserializeOwned>(value: &str) -> PortResult<T> {
    serde_json::from_str(value).map_err(|_| invalid())
}
fn validate_mutation(mutation: &SecretMutationV1) -> PortResult<()> {
    let reference = mutation.credential();
    let valid = match mutation.kind() {
        SecretMutationKind::Upsert => {
            mutation.expected_generation() == reference.generation()
                && (reference.generation() == 0
                    || (reference.purpose() == "provider-auth"
                        && reference.generation().checked_add(2).is_some()))
                && mutation.input_slot().is_some()
                && mutation.new_allowed_destinations().is_none()
        }
        SecretMutationKind::Rebind => {
            mutation.expected_generation() > 0
                && mutation.expected_generation() == reference.generation()
                && mutation.expected_generation().checked_add(2).is_some()
                && mutation.input_slot().is_none()
                && reference.purpose() == "provider-auth"
                && mutation
                    .new_allowed_destinations()
                    .is_some_and(|destinations| {
                        !destinations.is_empty() && destinations != reference.allowed_destinations()
                    })
        }
        SecretMutationKind::Delete => false,
    };
    if !valid || mutation.fingerprint().is_none() {
        return Err(invalid());
    }
    Ok(())
}
