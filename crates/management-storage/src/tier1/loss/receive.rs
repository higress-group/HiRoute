//! Accept only the incoming evidence on the synchronous receive path.
use sha2::{Digest, Sha256};

use super::super::admission::{SessionFence, require_instance};
use super::{EvidenceScope, LossError, StorageLossError, stream_number, wal};
use crate::PgPool;

impl PgPool {
    /// Match the Gateway WAL loss reporter's declaration chunk size to bound transaction work.
    pub const MAX_TIER1_LOSS_DECLARATIONS: usize = 32;
    /// Match the Gateway WAL reader's byte limit for one three-stream registration file.
    pub const MAX_TIER1_LOSS_REGISTRATION_BYTES: usize = 64 * 1024;

    /// Persist one authenticated startup cohort and its raw gap records atomically.
    /// A successful response acknowledges this evidence only, never ordinary WAL reclamation.
    pub async fn commit_tier1_loss(
        &self,
        scope: &EvidenceScope,
        registration: &[u8],
        declarations: &[Vec<u8>],
    ) -> Result<(), StorageLossError> {
        self.commit_tier1_loss_in(scope, registration, declarations, None)
            .await
    }

    /// Production composition holds the current recovery admission through the
    /// evidence COMMIT; evidence acceptance never grants usage checkpoints.
    pub async fn commit_managed_tier1_loss(
        &self,
        scope: &EvidenceScope,
        registration: &[u8],
        declarations: &[Vec<u8>],
        instance: &hiroute_control_protocol::v1::InstanceIdentity,
    ) -> Result<(), StorageLossError> {
        self.commit_tier1_loss_in(
            scope,
            registration,
            declarations,
            Some((instance, SessionFence::RecoveryOnly)),
        )
        .await
    }

    pub async fn commit_session_bound_tier1_loss(
        &self,
        scope: &EvidenceScope,
        registration: &[u8],
        declarations: &[Vec<u8>],
        instance: &hiroute_control_protocol::v1::InstanceIdentity,
    ) -> Result<(), StorageLossError> {
        self.commit_tier1_loss_in(
            scope,
            registration,
            declarations,
            Some((instance, SessionFence::Required)),
        )
        .await
    }

    async fn commit_tier1_loss_in(
        &self,
        scope: &EvidenceScope,
        registration: &[u8],
        declarations: &[Vec<u8>],
        managed_instance: Option<(
            &hiroute_control_protocol::v1::InstanceIdentity,
            SessionFence,
        )>,
    ) -> Result<(), StorageLossError> {
        if declarations.len() > Self::MAX_TIER1_LOSS_DECLARATIONS {
            return Err(LossError::Declaration.into());
        }
        if registration.len() > Self::MAX_TIER1_LOSS_REGISTRATION_BYTES {
            return Err(LossError::Registration.into());
        }
        let identities = scope.checked_identities(registration)?;
        let key = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&identities).map_err(|_| StorageLossError::Conflict)?
            )
        );
        let mut db = self.get().await?;
        let tx = db.transaction().await?;
        tx.batch_execute("SET LOCAL synchronous_commit = on")
            .await?;
        if let Some((instance, session_fence)) = managed_instance {
            require_instance(
                &tx,
                &self.config.schema,
                &scope.workspace,
                &scope.control_epoch,
                Some(instance),
                session_fence,
            )
            .await
            .map_err(|error| match error {
                super::super::ReportError::Storage(error) => StorageLossError::Storage(error),
                _ => StorageLossError::WrongScope,
            })?;
        }
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&format!(
                "tier1-loss:{}:{}:{key}",
                scope.workspace, scope.control_epoch
            )],
        )
        .await?;
        tx.execute(
            "INSERT INTO tier1_loss_cohort(workspace,control_epoch,registration_key,claim_uid,registration) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
            &[&scope.workspace, &scope.control_epoch, &key, &scope.claim_uid, &registration],
        ).await?;
        let row = tx.query_one(
            "SELECT id,claim_uid,registration FROM tier1_loss_cohort WHERE workspace=$1 AND control_epoch=$2 AND registration_key=$3 FOR UPDATE",
            &[&scope.workspace, &scope.control_epoch, &key],
        ).await?;
        let id: i64 = row.get(0);
        if row.get::<_, String>(1) != scope.claim_uid {
            return Err(StorageLossError::Conflict);
        }
        let original: Vec<u8> = row.get(2);
        if scope.checked_identities(&original)? != identities {
            return Err(StorageLossError::Conflict);
        }
        for identity in &identities {
            // T94 keys ordinary streams by epoch and channel. Persist the unique
            // management assignment before using that key to recover coordinates.
            tx.execute(
                "INSERT INTO tier1_loss_identity(cohort_id,workspace,control_epoch,channel,producer_epoch,producer_id,stream_id) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
                &[&id,&scope.workspace,&scope.control_epoch,&identity.channel,&identity.producer_epoch,&identity.producer_id,&identity.stream_id],
            ).await?;
            let owner = tx.query_one(
                "SELECT cohort_id,producer_id,stream_id FROM tier1_loss_identity WHERE workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_epoch=$4",
                &[&scope.workspace,&scope.control_epoch,&identity.channel,&identity.producer_epoch],
            ).await?;
            if owner.get::<_, i64>(0) != id
                || owner.get::<_, String>(1) != identity.producer_id
                || owner.get::<_, String>(2) != identity.stream_id
            {
                return Err(StorageLossError::Conflict);
            }
        }
        for bytes in declarations {
            let (identity, declaration) = wal::declaration(bytes)?;
            if !identities.contains(&identity) {
                return Err(LossError::Unregistered.into());
            }
            // Equality reads are bounded by the incoming records. Historic declarations
            // and ordinary interval recovery are rebuilt only by the read API.
            let collision = tx.query_one(
                "SELECT EXISTS(SELECT 1 FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.producer_epoch=$3 AND s.stream=$4 AND e.event_id=$5)",
                &[&scope.workspace,&scope.control_epoch,&identity.producer_epoch,&stream_number(&identity.channel)?,&declaration.event_id],
            ).await?.get::<_,bool>(0);
            if collision {
                return Err(LossError::Conflict.into());
            }
            let previous = tx.query_opt(
                "SELECT record FROM tier1_loss_declaration WHERE cohort_id=$1 AND channel=$2 AND event_id=$3",
                &[&id,&identity.channel,&declaration.event_id],
            ).await?;
            if let Some(previous) = previous {
                let retained = wal::declaration(previous.get::<_, &[u8]>(0))?;
                if retained != (identity, declaration) {
                    return Err(LossError::Conflict.into());
                }
                continue;
            }
            tx.execute(
                "INSERT INTO tier1_loss_declaration(cohort_id,channel,event_id,record) VALUES($1,$2,$3,$4)",
                &[&id,&identity.channel,&declaration.event_id,&bytes],
            ).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
