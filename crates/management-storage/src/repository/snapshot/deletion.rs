use super::*;
use hiroute_control_protocol::v1::{DeletionBarrier, DeletionCursor, DeletionPage};

impl PgGatewaySnapshots {
    /// T34's committed deletion/outbox owner supplies its stable operation ID.
    /// This log never claims that Redis or every mirror has already been cleared.
    pub fn append_deletion(
        &self,
        control_epoch: &str,
        session_id: &str,
        session_generation: u64,
        operation_id: &str,
    ) -> PortResult<DeletionCursor> {
        if session_id.is_empty() || operation_id.is_empty() || session_generation == 0 {
            return Err(invalid("snapshot.deletion.input"));
        }
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        let control_epoch = control_epoch.to_owned();
        let session_id = session_id.to_owned();
        let operation_id = operation_id.to_owned();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(acquire_error)?;let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            let state=state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            if state.epoch != control_epoch {
                return Err(conflict("snapshot.deletion.stale_epoch"));
            }
            let ready = tx.query_one(&format!("SELECT recovery_ready FROM \"{schema}\".gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2"), &[&workspace, &control_epoch]).await.map_err(database)?;
            if !field::<bool>(&ready, 0)? {
                return Err(unavailable("snapshot.recovery.not_fenced"));
            }
            let previous=tx.query_opt(&format!("SELECT sequence::text,session_id,session_generation::text FROM \"{schema}\".gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2 AND operation_id=$3"),&[&workspace,&state.epoch,&operation_id]).await.map_err(database)?;
            if let Some(row)=previous{
                if field::<String>(&row,1)?!=session_id || number(field(&row,2)?)?!=session_generation{return Err(conflict("snapshot.deletion.operation_identity"));}
                let sequence=number(field(&row,0)?)?;tx.commit().await.map_err(database)?;return Ok(DeletionCursor{control_epoch:state.epoch,sequence});
            }
            let sequence=state.deletion_head.checked_add(1).ok_or_else(||invalid("snapshot.deletion.exhausted"))?;
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_deletion_barriers(workspace_id,control_epoch,sequence,session_id,session_generation,operation_id) VALUES($1,$2,$3::text::numeric,$4,$5::text::numeric,$6)"),&[&workspace,&state.epoch,&sequence.to_string(),&session_id,&session_generation.to_string(),&operation_id]).await.map_err(database)?;
            tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET deletion_head=$2::text::numeric WHERE workspace_id=$1"),&[&workspace,&sequence.to_string()]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;Ok(DeletionCursor{control_epoch:state.epoch,sequence})
        })
    }

    /// Explicit retention advances a floor; old clients receive a whole-mirror
    /// reset rather than a successful page with silently omitted history.
    pub fn compact_deletions_through(&self, cursor: &DeletionCursor) -> PortResult<()> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        let cursor = cursor.clone();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(acquire_error)?;let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            let state=state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            if cursor.control_epoch!=state.epoch || cursor.sequence>state.deletion_head{return Err(conflict("snapshot.deletion.retention_cursor"));}
            if cursor.sequence>state.deletion_floor{
                tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET deletion_floor=$2::text::numeric WHERE workspace_id=$1"),&[&workspace,&cursor.sequence.to_string()]).await.map_err(database)?;
                // Keep the operation identity for idempotency across compaction;
                // payload retention is bounded separately by the business owner.
            }
            tx.commit().await.map_err(database)
        })
    }
}

pub(super) struct PageRequest<'a> {
    pub cursor: Option<&'a DeletionCursor>,
    pub delivered: u64,
    pub fresh: bool,
    pub force_reset: bool,
    pub page_size: u32,
}

pub(super) async fn page(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    state: &state::State,
    request: PageRequest<'_>,
) -> PortResult<DeletionPage> {
    let PageRequest {
        cursor: requested,
        delivered,
        fresh,
        force_reset,
        page_size,
    } = request;
    let sequence = requested.map_or(0, |cursor| cursor.sequence);
    let reset = force_reset
        || requested.is_some_and(|cursor| {
            cursor.control_epoch != state.epoch || cursor.sequence < state.deletion_floor
        })
        || (fresh && sequence > 0)
        || (requested.is_none() && state.deletion_floor > 0);
    if reset {
        return Ok(DeletionPage {
            after: requested.cloned(),
            barriers: vec![],
            next: Some(DeletionCursor {
                control_epoch: state.epoch.clone(),
                sequence: state.deletion_head,
            }),
            has_more: false,
            reset_required: true,
        });
    }
    if sequence > state.deletion_head || sequence > delivered {
        return Err(conflict("snapshot.deletion.unoffered_cursor"));
    }
    if sequence == state.deletion_head {
        return Ok(DeletionPage {
            after: requested.cloned(),
            barriers: Vec::new(),
            next: Some(DeletionCursor {
                control_epoch: state.epoch.clone(),
                sequence,
            }),
            has_more: false,
            reset_required: false,
        });
    }
    let stmt = db
        .prepare_cached(&format!(
            "SELECT sequence::text,session_id,session_generation::text,operation_id \
             FROM \"{schema}\".gateway_deletion_barriers \
             WHERE workspace_id=$1 AND control_epoch=$2 AND sequence>$3::text::numeric \
               AND sequence<=$4::text::numeric ORDER BY sequence LIMIT $5"
        ))
        .await
        .map_err(database)?;
    let rows = db
        .query(
            &stmt,
            &[
                &workspace,
                &state.epoch,
                &sequence.to_string(),
                &state.deletion_head.to_string(),
                &(i64::from(page_size) + 1),
            ],
        )
        .await
        .map_err(database)?;
    let has_more = rows.len() > page_size as usize;
    let mut barriers = Vec::new();
    let mut expected = sequence;
    for row in rows.iter().take(page_size as usize) {
        expected = expected
            .checked_add(1)
            .ok_or_else(|| corrupt("snapshot.deletion.sequence"))?;
        if number(field(row, 0)?)? != expected {
            return Err(corrupt("snapshot.deletion.missing_page"));
        }
        barriers.push(DeletionBarrier {
            sequence: expected,
            workspace_id: workspace.into(),
            session_id: field(row, 1)?,
            session_generation: number(field(row, 2)?)?,
            operation_id: field(row, 3)?,
        });
    }
    if !has_more && expected != state.deletion_head {
        return Err(corrupt("snapshot.deletion.missing_tail"));
    }
    Ok(DeletionPage {
        after: requested.cloned(),
        barriers,
        next: Some(DeletionCursor {
            control_epoch: state.epoch.clone(),
            sequence: expected,
        }),
        has_more,
        reset_required: false,
    })
}
