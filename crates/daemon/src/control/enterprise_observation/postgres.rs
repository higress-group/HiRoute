//! One management-owned PG query adapter and bounded maintenance lifecycle.
use crate::management::{MountedFileError, read_mounted_file};
use hiroute_domain::{ObservationCapabilityV1, ObservationPrincipalV1, WorkspaceId};
use hiroute_management_storage::{
    observation_query::PgObservationStore,
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
    workspace_directory::{PgWorkspaceDirectory, WorkspaceStatus},
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, mpsc},
    thread::JoinHandle,
    time::Duration,
};

mod retention_schedule;

pub(super) struct Keys {
    protection: SnapshotProtectionKey,
    cursor: Arc<hiroute_observation::DigestAuthority>,
}

impl Keys {
    pub(super) fn read(protection: SnapshotProtectionKey, cursor: &Path) -> Result<Self, String> {
        if !cursor.is_absolute() {
            return Err("management observation key paths must be absolute".into());
        }
        let bytes = read_mounted_file(cursor, 32).map_err(|error| match error {
            MountedFileError::Unavailable => "management observation cursor key unavailable",
            MountedFileError::TooLarge => "management observation cursor key must contain 32 bytes",
        })?;
        let key = zeroize::Zeroizing::new(
            <[u8; 32]>::try_from(bytes.as_slice())
                .map_err(|_| "management observation cursor key must contain 32 bytes")?,
        );
        if key.iter().all(|value| *value == 0) {
            return Err("management observation cursor key invalid".into());
        }
        Ok(Self {
            protection,
            cursor: Arc::new(hiroute_observation::DigestAuthority::new(*key)),
        })
    }

    pub(super) fn protection_key(&self) -> SnapshotProtectionKey {
        self.protection.clone()
    }

    pub(super) fn open(
        self,
        repository: &PgControlRepository,
    ) -> Result<PgObservationStore, String> {
        let snapshots = PgGatewaySnapshots::open(repository.clone(), self.protection)
            .map_err(|_| "management observation epoch unavailable")?;
        let epoch = snapshots
            .initialize_workspace()
            .map_err(|_| "management observation epoch unavailable")?;
        let pool = repository
            .usage_pool()
            .map_err(|_| "management observation database unavailable")?;
        let mut store = PgObservationStore::from_pool(pool, epoch, self.cursor)
            .map_err(|_| "management observation schema unavailable")?;
        store
            .bind_authority(repository.workspace())
            .map_err(|_| "management observation cursor key mismatch")?;
        store
            .enable_distributed_deletions(repository.workspace())
            .map_err(|_| "management deletion compensation schema unavailable")?;
        Ok(store)
    }
}

pub(crate) struct Maintenance {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
    cancellation: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
struct WorkspaceMaintenanceState {
    deletion_sweep: super::deletion_worker::Sweep,
    retention_schedule: retention_schedule::RetentionSchedule,
    scoped_store: Option<(String, Arc<PgObservationStore>)>,
}

impl Maintenance {
    pub(crate) fn start(
        store: Arc<PgObservationStore>,
        repository: PgControlRepository,
        default_workspace: WorkspaceId,
        shared_deletion: Option<crate::management::deletion::SharedDeletion>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let directory = PgWorkspaceDirectory::new(repository.clone());
        let usage_pool = repository.usage_pool().ok();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let (stop, receiver) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("hiroute-management-observation".into())
            .spawn(move || {
                let normal = Duration::from_secs(1);
                let mut interval = normal;
                let mut states: HashMap<WorkspaceId, WorkspaceMaintenanceState> = HashMap::new();
                while matches!(
                    receiver.recv_timeout(interval),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let Some(now) = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .and_then(|time| i64::try_from(time.as_millis()).ok())
                    else {
                        continue;
                    };
                    let mut workspaces = directory
                        .list_active_workspace_ids()
                        .ok()
                        .filter(|list| !list.is_empty())
                        .unwrap_or_else(|| vec![default_workspace.clone()]);
                    if !workspaces.contains(&default_workspace) {
                        workspaces.push(default_workspace.clone());
                    }
                    let active_set: HashSet<WorkspaceId> = workspaces.iter().cloned().collect();
                    states.retain(|ws, _| active_set.contains(ws));

                    let mut all_ok = true;
                    let mut all_idle = true;
                    for workspace in workspaces {
                        if worker_cancellation.is_cancelled() {
                            break;
                        }
                        let state = states.entry(workspace.clone()).or_default();
                        let ws_store = if workspace == default_workspace {
                            Arc::clone(&store)
                        } else {
                            let Some(pool) = &usage_pool else {
                                continue;
                            };
                            let epoch = match runtime
                                .block_on(pool.active_workspace_epoch(workspace.as_str()))
                            {
                                Ok(Some((WorkspaceStatus::Active, Some(epoch)))) => epoch,
                                Ok(_) => continue,
                                Err(_) => {
                                    all_ok = false;
                                    continue;
                                }
                            };
                            match &state.scoped_store {
                                Some((cached_epoch, cached)) if *cached_epoch == epoch => {
                                    Arc::clone(cached)
                                }
                                _ => match store.for_workspace(
                                    workspace.clone(),
                                    epoch.clone(),
                                    store.distributed_deletions_enabled(),
                                ) {
                                    Ok(scoped) => {
                                        let scoped = Arc::new(scoped);
                                        state.scoped_store = Some((epoch, Arc::clone(&scoped)));
                                        scoped
                                    }
                                    Err(_) => {
                                        all_ok = false;
                                        continue;
                                    }
                                },
                            }
                        };
                        let principal = ObservationPrincipalV1 {
                            workspace_id: workspace,
                            capabilities: [ObservationCapabilityV1::ManageRetention]
                                .into_iter()
                                .collect(),
                        };
                        let retention = if state
                            .retention_schedule
                            .must_wait(std::time::Instant::now())
                        {
                            ws_store.run_retention(&principal, now)
                        } else {
                            ws_store.try_run_retention(&principal, now)
                        };
                        let busy = matches!(
                            retention,
                            Err(hiroute_domain::ObservationQueryError::ReaderBusy)
                        );
                        state
                            .retention_schedule
                            .observe(busy, std::time::Instant::now());
                        if !matches!(retention, Ok(0)) {
                            all_idle = false;
                        }
                        if !(retention.is_ok() || busy) {
                            all_ok = false;
                        }
                        let shared_ok = shared_deletion.as_ref().is_none_or(|shared| {
                            super::deletion_worker::step(
                                &runtime,
                                &ws_store,
                                &principal,
                                shared,
                                &worker_cancellation,
                                &mut state.deletion_sweep,
                            )
                        });
                        if !shared_ok {
                            all_ok = false;
                        }
                    }
                    let idle_cap = if shared_deletion.is_some() {
                        Duration::from_secs(5)
                    } else {
                        Duration::from_secs(15)
                    };
                    interval = if !all_ok {
                        interval.saturating_mul(2).min(Duration::from_secs(60))
                    } else if all_idle {
                        interval.saturating_mul(2).min(idle_cap)
                    } else {
                        normal
                    };
                }
            })
            .map_err(|_| "management observation maintenance unavailable")?;
        Ok(Self {
            stop,
            worker: Some(worker),
            cancellation,
        })
    }
}

impl Drop for Maintenance {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_key_requires_an_explicit_complete_regular_secret() {
        let root = tempfile::tempdir().unwrap();
        let protection =
            SnapshotProtectionKey::new(hiroute_domain::ProtectedSecret::new(vec![7; 32]).unwrap())
                .unwrap();
        let cursor = root.path().join("cursor");
        std::fs::write(&cursor, [23; 32]).unwrap();
        assert!(Keys::read(protection.clone(), &cursor).is_ok());
        for bytes in [vec![], vec![23; 31], vec![23; 33], vec![0; 32]] {
            std::fs::write(&cursor, bytes).unwrap();
            assert!(Keys::read(protection.clone(), &cursor).is_err());
        }
        assert!(Keys::read(protection.clone(), Path::new("relative-key")).is_err());
        assert!(Keys::read(protection.clone(), root.path()).is_err());
    }
}
