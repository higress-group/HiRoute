//! Checkpoint-owned floors are installed by the fenced T18 restore transaction.
//! Runtime may read these proofs, never write them or the private owner journal.
use super::*;

mod qualification;
pub(crate) use qualification::qualify_restored_obligations;

pub(crate) struct Floor {
    pub component_head: i64,
    pub session_generation: i64,
}

/// The caller holds the same workspace row as normal deletion and already
/// required the actual current recovery-ready epoch. A fresh deployment needs
/// no recovery tables; a recovered epoch must supply its exact bound proof.
/// Ordinary allocation retains that readiness prerequisite. A fenced operator
/// may qualify these SELECT-only proofs under its closed-target read-only gate.
pub(crate) async fn floor(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    session: &str,
) -> Result<Floor, Error> {
    let recovery: Option<String> = tx
        .query_one(
            "SELECT recovery_id FROM gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2",
            &[&scope.workspace, &scope.control_epoch],
        )
        .await?
        .try_get(0)?;
    let Some(recovery) = recovery else {
        return Ok(Floor {
            component_head: 0,
            session_generation: 0,
        });
    };
    // Also fail closed if a deployment accidentally granted inherited table
    // DML. These rows authorize a bound, rather than service-owned state.
    let writable: bool = tx
        .query_one(
            "SELECT has_table_privilege(current_user,'deletion_recovery_frontier','INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER') OR has_table_privilege(current_user,'deletion_recovery_generation_floor','INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')",
            &[],
        )
        .await?
        .try_get(0)?;
    if writable {
        return Err(Error::Invalid);
    }
    let row = tx
        .query_opt(
            "SELECT f.component_head,coalesce(g.generation,0)::text FROM deletion_recovery_frontier f JOIN gateway_control_epochs e ON e.workspace_id=f.workspace AND e.control_epoch=f.control_epoch AND e.recovery_id=f.recovery_id JOIN gateway_control_epochs source_epoch ON source_epoch.workspace_id=f.workspace AND source_epoch.control_epoch=f.checkpoint_control_epoch LEFT JOIN deletion_recovery_generation_floor g ON g.workspace=f.workspace AND g.control_epoch=f.control_epoch AND g.session_id=$4 WHERE f.workspace=$1 AND f.control_epoch=$2 AND f.recovery_id=$3 AND f.checkpoint_inventory_sha256 ~ '^[0-9a-f]{64}$'",
            &[&scope.workspace, &scope.control_epoch, &recovery, &session],
        )
        .await?
        .ok_or(Error::RecoveryPending)?;
    let component_head = row.try_get(0)?;
    let session_generation = row
        .try_get::<_, String>(1)?
        .parse::<i64>()
        .map_err(|_| Error::Invalid)?;
    if component_head < 0 || session_generation < 0 {
        return Err(Error::Invalid);
    }
    Ok(Floor {
        component_head,
        session_generation,
    })
}
