//! Operator-bound historical reads keep original epoch coordinates and current deletion fences.
use super::*;
use hiroute_domain::{LogicalRequestId, ObservationReaderContext, WorkspaceId};
use std::collections::BTreeSet;
use tokio_postgres::{GenericClient, Transaction};

mod list;
pub(super) use list::{ListParameters, ListScope};
pub mod qualification;

pub(super) struct Target {
    pub epoch: String,
    pub current_visibility: Option<i64>,
    pub sensitive_fields_deleted: bool,
}

pub(super) async fn epochs<C: GenericClient + Sync>(
    db: &C,
    workspace: &WorkspaceId,
    current: &str,
) -> Result<Vec<String>, Error> {
    let row = db
        .query_opt(
            "SELECT e.recovery_id,e.recovery_ready FROM gateway_sync_workspaces w \
             JOIN gateway_control_epochs e USING(workspace_id,control_epoch) \
             WHERE w.workspace_id=$1 AND w.control_epoch=$2",
            &[&workspace.as_str(), &current],
        )
        .await
        .map_err(storage)?
        .ok_or(Error::Unavailable)?;
    if !row.try_get::<_, bool>(1).map_err(storage)? {
        return Err(Error::Unavailable);
    }
    let Some(recovery) = row.try_get::<_, Option<String>>(0).map_err(storage)? else {
        return Ok(vec![current.to_owned()]);
    };
    bound_epochs(db, workspace, current, &recovery).await
}

// The runtime readiness check above remains mandatory for every ordinary read.
// The same binding kernel can be qualified on a fenced target without changing
// its admission state or granting the runtime mutation rights on the witness.
async fn bound_epochs<C: GenericClient + Sync>(
    db: &C,
    workspace: &WorkspaceId,
    current: &str,
    recovery: &str,
) -> Result<Vec<String>, Error> {
    let writable: bool = db
        .query_one(
            "SELECT has_table_privilege(current_user,'observation_recovery_lineage',\
             'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')",
            &[],
        )
        .await
        .map_err(storage)?
        .try_get(0)
        .map_err(storage)?;
    if writable {
        return Err(Error::Unauthorized);
    }
    let row = db
        .query_opt(
            "SELECT l.checkpoint_control_epoch,l.read_epochs \
             FROM observation_recovery_lineage l \
             WHERE l.workspace=$1 AND l.control_epoch=$2 AND l.recovery_id=$3 \
               AND l.checkpoint_inventory_sha256 ~ '^[0-9a-f]{64}$' \
               AND NOT EXISTS(SELECT 1 FROM unnest(l.read_epochs) epoch \
                 WHERE NOT EXISTS(SELECT 1 FROM gateway_control_epochs e \
                   WHERE e.workspace_id=l.workspace AND e.control_epoch=epoch))",
            &[&workspace.as_str(), &current, &recovery],
        )
        .await
        .map_err(storage)?
        .ok_or(Error::Unavailable)?;
    let checkpoint: String = row.try_get(0).map_err(storage)?;
    let epochs: Vec<String> = row.try_get(1).map_err(storage)?;
    validate(&epochs, current, &checkpoint)?;
    Ok(epochs)
}

fn validate(epochs: &[String], current: &str, checkpoint: &str) -> Result<(), Error> {
    if epochs.len() < 2
        || epochs.last().map(String::as_str) != Some(current)
        || epochs.get(epochs.len() - 2).map(String::as_str) != Some(checkpoint)
        || epochs.iter().collect::<BTreeSet<_>>().len() != epochs.len()
        || epochs.iter().any(|epoch| {
            epoch.is_empty() || epoch.len() > 256 || epoch.chars().any(char::is_control)
        })
    {
        return Err(Error::Corrupt);
    }
    Ok(())
}

impl PgObservationStore {
    /// Bind the normal management adapter to the current epoch's operator-owned
    /// restore proof. Ordinary component stores retain their single-epoch scope.
    pub fn bind_recovery_reads(&mut self, workspace: &WorkspaceId) -> Result<(), Error> {
        let bound = workspace.clone();
        let current = self.epoch.clone();
        self.bridge.run(None, move |pool| async move {
            let db = pool.get().await.map_err(storage)?;
            epochs(&**db, &bound, &current).await?;
            Ok(())
        })?;
        self.read_workspace = Some(workspace.clone());
        Ok(())
    }
}

pub(super) async fn target(
    tx: &Transaction<'_>,
    bound: Option<&WorkspaceId>,
    reader: &ObservationReaderContext,
    current: &str,
    request: &LogicalRequestId,
    content: bool,
) -> Result<Target, Error> {
    let Some(bound) = bound else {
        return Ok(Target {
            epoch: current.to_owned(),
            current_visibility: None,
            sensitive_fields_deleted: false,
        });
    };
    if bound != reader.workspace() {
        return Err(Error::Unauthorized);
    }
    let allowed = epochs(tx, bound, current).await?;
    if allowed.len() == 1 {
        return Ok(Target {
            epoch: current.to_owned(),
            current_visibility: None,
            sensitive_fields_deleted: false,
        });
    }
    let rows = tx
        .query(
            "SELECT control_epoch,session_id,started_at_ms FROM observation_query_request \
             WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND request_id=$3 LIMIT 2",
            &[&bound.as_str(), &allowed, &request.as_str()],
        )
        .await
        .map_err(storage)?;
    if rows.len() > 1 {
        // A public request ID alone cannot disambiguate two accounting epochs.
        return Err(Error::Corrupt);
    }
    let Some(row) = rows.first() else {
        return Ok(Target {
            epoch: current.to_owned(),
            current_visibility: Some(visibility(tx, bound.as_str(), current).await?),
            sensitive_fields_deleted: false,
        });
    };
    let selected: String = row.try_get(0).map_err(storage)?;
    let mut sensitive_fields_deleted = false;
    if selected != current {
        let session: String = row.try_get(1).map_err(storage)?;
        let started: i64 = row.try_get(2).map_err(storage)?;
        let tombstones = tx
            .query(
                "SELECT content_only FROM observation_query_session_tombstone \
                 WHERE workspace=$1 AND control_epoch=ANY($2::text[]) \
                   AND session_id=$3 AND through_ms>=$4 \
                 UNION ALL SELECT content_only FROM observation_query_tombstone \
                 WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND request_id=$5",
                &[
                    &bound.as_str(),
                    &allowed,
                    &session,
                    &started,
                    &request.as_str(),
                ],
            )
            .await
            .map_err(storage)?;
        for tombstone in tombstones {
            if content || !tombstone.try_get::<_, bool>(0).map_err(storage)? {
                return Err(Error::NotFound);
            }
            sensitive_fields_deleted = true;
        }
    }
    Ok(Target {
        epoch: selected,
        current_visibility: Some(visibility(tx, bound.as_str(), current).await?),
        sensitive_fields_deleted,
    })
}

pub(super) async fn check(
    db: &tokio_postgres::Client,
    workspace: &WorkspaceId,
    current: &str,
    target: &Target,
) -> Result<(), Error> {
    if let Some(expected) = target.current_visibility {
        epochs(db, workspace, current).await?;
        check_visibility(db, workspace.as_str(), current, expected).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineage_is_ordered_unique_and_bound_to_checkpoint_and_current() {
        let valid = vec!["old".into(), "checkpoint".into(), "current".into()];
        assert!(validate(&valid, "current", "checkpoint").is_ok());
        for invalid in [
            vec!["current".into()],
            vec!["checkpoint".into(), "current".into(), "checkpoint".into()],
            vec!["checkpoint".into(), "current".into(), "current".into()],
            vec!["checkpoint".into(), "current\n".into()],
        ] {
            assert!(validate(&invalid, "current", "checkpoint").is_err());
        }
        assert!(validate(&valid, "another", "checkpoint").is_err());
        assert!(validate(&valid, "current", "old").is_err());
    }
}
