//! Durable loss evidence is separate from ordinary usage and its contiguous ACK.
use serde::Serialize;

use super::{Alert, Declaration, Identity, LossError, wal};
use crate::PgError;

/// These identities come from management's authenticated, unambiguous PVC assignment.
#[derive(Clone, Debug, Serialize)]
pub struct EvidenceScope {
    pub workspace: String,
    pub control_epoch: String,
    pub claim_uid: String,
    pub identities: Vec<Identity>,
}

#[derive(Debug, Serialize)]
pub struct StreamSnapshot {
    pub identity: Identity,
    pub declarations: Vec<Declaration>,
    pub alerts: Vec<Alert>,
    /// Ordinary durability only. None means no durable stream row exists.
    pub through_sequence: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct LossSnapshot {
    pub registration_id: i64,
    pub scope: EvidenceScope,
    pub registration: Vec<u8>,
    pub declaration_records: Vec<Vec<u8>>,
    pub streams: Vec<StreamSnapshot>,
}

#[derive(Debug, thiserror::Error)]
pub enum StorageLossError {
    #[error(transparent)]
    Evidence(#[from] LossError),
    #[error("loss evidence belongs to a different accounting scope")]
    WrongScope,
    #[error("loss evidence conflicts with retained ownership or ordinary records")]
    Conflict,
    #[error(transparent)]
    Storage(#[from] PgError),
}

impl From<tokio_postgres::Error> for StorageLossError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Storage(PgError::database(error))
    }
}

impl EvidenceScope {
    pub(super) fn checked_identities(
        &self,
        registration: &[u8],
    ) -> Result<Vec<Identity>, StorageLossError> {
        if [&self.workspace, &self.control_epoch, &self.claim_uid]
            .iter()
            .any(|field| field.trim().is_empty())
        {
            return Err(StorageLossError::WrongScope);
        }
        let mut trusted = self.identities.clone();
        trusted.sort();
        let mut registered = wal::registration(registration)?.to_vec();
        registered.sort();
        if trusted != registered {
            return Err(StorageLossError::WrongScope);
        }
        Ok(registered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_requires_exact_trusted_cohort_and_nonempty_scope() {
        let capture = include_str!("../../../tests/fixtures/tier1-loss/registration-only.jsonl");
        let registrations: Vec<serde_json::Value> = serde_json::from_str(capture).unwrap();
        let registration = serde_json::to_vec(&registrations[0]).unwrap();
        let mut scope = EvidenceScope {
            workspace: "workspace".into(),
            control_epoch: "epoch".into(),
            claim_uid: "pvc".into(),
            identities: wal::registration(&registration).unwrap().to_vec(),
        };
        scope.identities.reverse();
        assert!(scope.checked_identities(&registration).is_ok());
        scope.identities[0].producer_id = "unassigned".into();
        assert!(matches!(
            scope.checked_identities(&registration),
            Err(StorageLossError::WrongScope)
        ));
        scope.identities = wal::registration(&registration).unwrap().to_vec();
        scope.claim_uid.clear();
        assert!(matches!(
            scope.checked_identities(&registration),
            Err(StorageLossError::WrongScope)
        ));
    }
}
