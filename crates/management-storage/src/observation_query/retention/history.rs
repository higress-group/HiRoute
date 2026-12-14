//! Bounded checkpoint detail and capture expiry keep original accounting coordinates.
use super::super::capture_storage;
use super::*;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

impl PgObservationStore {
    pub(super) fn expire_recovered_observations(
        &self,
        workspace: &WorkspaceId,
        now: i64,
    ) -> Result<u64, Error> {
        let Some(bound) = self.read_workspace.as_ref() else {
            return Ok(0);
        };
        if bound != workspace {
            return Err(Error::Unauthorized);
        }
        let workspace = workspace.clone();
        let current = self.epoch.clone();
        let authority = self.authority.clone();
        let capture_scan = self.historical_capture_scan.clone();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.transaction().await.map_err(|error| database_failure("historical_query", error))?;
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(|error| database_failure("historical_query", error))?;
            let mut historical = super::super::recovery::epochs(&*tx, &workspace, &current).await?;
            if historical.pop().as_deref() != Some(current.as_str()) {
                return Err(Error::Corrupt);
            }
            if historical.is_empty() {
                return Ok(0);
            }
            // Give one historical epoch a capture batch per pass, independent of
            // the full-detail budget. Rotate even if the epoch has no work
            // or a full batch remains, so a backlog cannot starve later epochs.
            let capture_epoch = &historical[capture_scan.fetch_add(1, Ordering::Relaxed) % historical.len()];
            let capture_due = capture_storage::pending(&tx, workspace.as_str(), capture_epoch, now)
                .await.map_err(|error| failure("historical_capture_pending", error))?;
            let cutoff = now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS);
            let requests = tx.query(
                "SELECT control_epoch,request_id FROM observation_query_request \
                 WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND started_at_ms<=$3 \
                 ORDER BY started_at_ms,control_epoch,request_id LIMIT 64",
                &[&workspace.as_str(), &historical, &cutoff],
            ).await.map_err(|error| database_failure("historical_query", error))?;
            let mut selected = BTreeSet::new();
            for row in &requests {
                selected.insert(row.try_get::<_, String>(0).map_err(storage)?);
            }
            if capture_due {
                selected.insert(capture_epoch.clone());
            }
            if selected.is_empty() {
                return Ok(0);
            }
            // Match the explicit deletion lock order. The current namespace is
            // last, and co-versioning makes every historical mutation visible
            // to current management previews and composed reader cursors.
            for epoch in historical.iter().filter(|epoch| selected.contains(*epoch)) {
                ingest::lock(&tx, workspace.as_str(), epoch).await.map_err(|error| database_failure("historical_query", error))?;
            }
            ingest::lock(&tx, workspace.as_str(), &current).await.map_err(|error| database_failure("historical_query", error))?;
            let mut expected = historical.clone();
            expected.push(current.clone());
            if super::super::recovery::epochs(&*tx, &workspace, &current).await? != expected {
                return Err(Error::Unavailable);
            }
            let mut retired = 0u64;
            let mut any_change = false;
            for epoch in historical.iter().filter(|epoch| selected.contains(*epoch)) {
                let ids = requests.iter()
                    .filter(|row| row.get::<_, String>(0) == *epoch)
                    .map(|row| row.get::<_, String>(1))
                    .collect::<Vec<_>>();
                let rows = if ids.is_empty() {
                    Vec::new()
                } else {
                    tx.query(
                        &format!("{REQUESTS} AND request_id=ANY($3::text[]) AND started_at_ms<=$4"),
                        &[&workspace.as_str(), &epoch, &ids, &cutoff],
                    ).await.map_err(|error| database_failure("historical_query", error))?
                };
                if !rows.is_empty() {
                    archive(&tx, workspace.as_str(), epoch, &rows, Some(&authority))
                        .await.map_err(|error| failure("historical_archive", error))?;
                }
                let count = rows.len() as u64;
                for row in rows {
                    erase_request(&tx, workspace.as_str(), epoch,
                        &row.try_get::<_, String>(0).map_err(storage)?,
                        &row.try_get::<_, String>(1).map_err(storage)?, false, false, now,
                    ).await.map_err(|error|failure("historical_request_erasure",error))?;
                }
                let mut changed = count > 0;
                if changed {
                    tx.execute(
                        "UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1,quality_revision=quality_revision+1 \
                         WHERE workspace=$1 AND control_epoch=$2",
                        &[&workspace.as_str(), &epoch],
                    ).await.map_err(|error| database_failure("historical_query", error))?;
                }
                if capture_due && epoch == capture_epoch {
                    changed |= expire_captures(&tx, workspace.as_str(), epoch, now).await?;
                }
                any_change |= changed;
                retired = retired.checked_add(count).ok_or(Error::Corrupt)?;
            }
            if any_change {
                tx.execute(
                    "UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1,quality_revision=quality_revision+1 \
                     WHERE workspace=$1 AND control_epoch=$2",
                    &[&workspace.as_str(), &current],
                ).await.map_err(|error| database_failure("historical_query", error))?;
            }
            tx.commit().await.map_err(|error| database_failure("historical_query", error))?;
            Ok(retired)
        })
    }
}

async fn expire_captures(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<bool, Error> {
    // Explicit deletion or full-detail expiry may have already settled the
    // work. Recheck under the epoch fence before cleanup can initialize usage.
    if !capture_storage::pending(tx, workspace, epoch, now)
        .await
        .map_err(|error| failure("historical_capture_pending", error))?
    {
        return Ok(false);
    }
    let before = visibility(tx, workspace, epoch).await?;
    capture_storage::cleanup(tx, workspace, epoch, now, false)
        .await
        .map_err(|error| failure("historical_capture_expiry", error))?;
    Ok(visibility(tx, workspace, epoch).await? != before)
}
