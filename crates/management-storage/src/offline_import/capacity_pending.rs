//! Transfer committed logical retirement, never a fresh capacity selection.
use super::rows::{integer, text};
use super::*;
use hiroute_domain::{ContentBlobDigest, LogicalRequestId, SessionId, WorkspaceId};

pub(super) struct CapacityRequest {
    pub workspace: String,
    pub request: String,
    pub session: String,
    pub step: i64,
    pub deleted: i64,
}

#[cfg(test)]
#[path = "capacity_pending_tests.rs"]
mod tests;
impl OfflineImportTarget {
    pub(super) fn capacity_source_requests(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<Vec<CapacityRequest>, ImportError> {
        let mut result = Vec::new();
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "observation_capacity_pending_v5",
            |row| {
                let workspace = text(&row, "workspace")?;
                let request = text(&row, "request")?;
                let session = text(&row, "session")?;
                let step = integer(&row, "step")?;
                WorkspaceId::parse(workspace).map_err(|_| ImportError::Mapping)?;
                LogicalRequestId::parse(request).map_err(|_| ImportError::Mapping)?;
                SessionId::parse(session).map_err(|_| ImportError::Mapping)?;
                if !hiroute_observation::LocalObservationStore::capacity_retirement_stage_is_known(
                    step,
                ) {
                    return Err(ImportError::Mapping);
                }
                self.table(
                    tx,
                    m,
                    DatabaseRole::Observation,
                    "logical_requests",
                    |live| {
                        if text(&live, "workspace_id")? == workspace
                            && text(&live, "request_id")? == request
                        {
                            return Err(ImportError::Reconciliation);
                        }
                        Ok(())
                    },
                )?;
                let mut deleted = None;
                self.table(
                    tx,
                    m,
                    DatabaseRole::Observation,
                    "observation_request_tombstones_v2",
                    |barrier| {
                        if text(&barrier, "workspace_id")? == workspace
                            && text(&barrier, "request_id")? == request
                        {
                            if deleted.is_some() {
                                return Err(ImportError::Reconciliation);
                            }
                            deleted = Some(integer(&barrier, "deleted_ms")?);
                        }
                        Ok(())
                    },
                )?;
                let deleted = deleted
                    .filter(|value| *value >= 0)
                    .ok_or(ImportError::Reconciliation)?;
                let mut session_exists = false;
                self.table(tx, m, DatabaseRole::Observation, "sessions", |owner| {
                    if text(&owner, "workspace_id")? == workspace
                        && text(&owner, "session_id")? == session
                    {
                        session_exists = true;
                    }
                    Ok(())
                })?;
                if !session_exists {
                    return Err(ImportError::Reconciliation);
                }
                result.push(CapacityRequest {
                    workspace: workspace.into(),
                    request: request.into(),
                    session: session.into(),
                    step,
                    deleted,
                });
                Ok(())
            },
        )?;
        Ok(result)
    }
    pub(super) fn map_capacity_pending(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        for work in self.capacity_source_requests(tx, m)? {
            let epoch = self.epoch(tx, &work.workspace)?;
            self.runtime
                .block_on(crate::observation_query::capacity_import::request_barrier(
                    tx,
                    &work.workspace,
                    &epoch,
                    &work.request,
                    &work.session,
                    work.deleted,
                ))
                .map_err(|_| ImportError::Reconciliation)?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_capacity_request(source_id,workspace,control_epoch,request_id,session_id,source_step,deleted_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING", &[&m.source_id,&work.workspace,&epoch,&work.request,&work.session,&work.step,&work.deleted]))?;
        }
        self.table(tx,m,DatabaseRole::Observation,"observation_capacity_blobs_v5", |row| {
            let workspace = text(&row,"workspace")?;
            let digest = text(&row,"digest")?;
            WorkspaceId::parse(workspace).map_err(|_| ImportError::Mapping)?;
            ContentBlobDigest::parse(digest).map_err(|_| ImportError::Mapping)?;
            let epoch = self.epoch(tx,workspace)?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_capacity_blob(source_id,workspace,control_epoch,digest) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING", &[&m.source_id,&workspace,&epoch,&digest]))?;
            Ok(())
        })?;
        self.reconcile_capacity_pending(tx, m)
    }
    pub(super) fn reconcile_capacity_pending(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let expected = self.capacity_source_requests(tx, m)?;
        for work in &expected {
            let epoch = self.epoch(tx, &work.workspace)?;
            let row = self.runtime.block_on(tx.query_one("SELECT session_id,source_step,deleted_at_ms,target_step,completed FROM observation_query_capacity_request WHERE source_id=$1 AND workspace=$2 AND control_epoch=$3 AND request_id=$4", &[&m.source_id,&work.workspace,&epoch,&work.request]))?;
            let target_step: i64 = row.get(3);
            if row.get::<_, String>(0) != work.session
                || row.get::<_, i64>(1) != work.step
                || row.get::<_, i64>(2) != work.deleted
                || usize::try_from(target_step).map_or(true, |step| {
                    step > crate::observation_query::capacity_import::REQUEST_TABLES.len()
                })
            {
                return Err(ImportError::Reconciliation);
            }
            self.runtime
                .block_on(crate::observation_query::capacity_import::request_barrier(
                    tx,
                    &work.workspace,
                    &epoch,
                    &work.request,
                    &work.session,
                    work.deleted,
                ))
                .map_err(|_| ImportError::Reconciliation)?;
            if row.get::<_, bool>(4)
                && (target_step as usize
                    != crate::observation_query::capacity_import::REQUEST_TABLES.len()
                    || !self
                        .runtime
                        .block_on(crate::observation_query::capacity_import::request_clean(
                            tx,
                            &work.workspace,
                            &epoch,
                            &work.request,
                        ))
                        .map_err(|_| ImportError::Reconciliation)?)
            {
                return Err(ImportError::Reconciliation);
            }
        }
        let actual: i64 = self
            .runtime
            .block_on(tx.query_one(
                "SELECT count(*) FROM observation_query_capacity_request",
                &[],
            ))?
            .get(0);
        if usize::try_from(actual).ok() != Some(expected.len()) {
            return Err(ImportError::Reconciliation);
        }
        let mut count = 0_i64;
        self.table(tx,m,DatabaseRole::Observation,"observation_capacity_blobs_v5", |row| {
            let workspace = text(&row,"workspace")?; let digest = text(&row,"digest")?;
            ContentBlobDigest::parse(digest).map_err(|_| ImportError::Mapping)?;
            let epoch = self.epoch(tx,workspace)?;
            let completed: bool = self.runtime.block_on(tx.query_one("SELECT completed FROM observation_query_capacity_blob WHERE source_id=$1 AND workspace=$2 AND control_epoch=$3 AND digest=$4", &[&m.source_id,&workspace,&epoch,&digest]))?.get(0);
            if completed && !self.runtime.block_on(crate::observation_query::capacity_import::blob_clean(tx,workspace,&epoch,digest)).map_err(|_| ImportError::Reconciliation)? { return Err(ImportError::Reconciliation); }
            count = count.checked_add(1).ok_or(ImportError::Mapping)?;
            Ok(())
        })?;
        let actual: i64 = self
            .runtime
            .block_on(tx.query_one("SELECT count(*) FROM observation_query_capacity_blob", &[]))?
            .get(0);
        if actual != count {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
}
