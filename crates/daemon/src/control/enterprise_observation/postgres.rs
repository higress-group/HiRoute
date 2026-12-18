//! One management-owned PG query adapter and bounded maintenance lifecycle.
use hiroute_domain::{ObservationCapabilityV1, ObservationPrincipalV1, WorkspaceId};
use hiroute_management_storage::{
    observation_query::PgObservationStore,
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use std::{
    io::Read,
    path::Path,
    sync::{Arc, mpsc},
    thread::JoinHandle,
    time::Duration,
};

pub(super) struct Keys {
    protection: SnapshotProtectionKey,
    cursor: Arc<hiroute_observation::DigestAuthority>,
}

impl Keys {
    pub(super) fn read(protection: &Path, cursor: &Path) -> Result<Self, String> {
        if !cursor.is_absolute() || !protection.is_absolute() {
            return Err("management observation key paths must be absolute".into());
        }
        let file = std::fs::canonicalize(cursor)
            .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
            .map_err(|_| "management observation cursor key unavailable")?;
        let mut bytes = zeroize::Zeroizing::new(Vec::new());
        file.take(33)
            .read_to_end(&mut bytes)
            .map_err(|_| "management observation cursor key unavailable")?;
        let key = zeroize::Zeroizing::new(
            <[u8; 32]>::try_from(bytes.as_slice())
                .map_err(|_| "management observation cursor key must contain 32 bytes")?,
        );
        if key.iter().all(|value| *value == 0) {
            return Err("management observation cursor key invalid".into());
        }
        Ok(Self {
            protection: SnapshotProtectionKey::read(protection)
                .map_err(|_| "management protection key unavailable")?,
            cursor: Arc::new(hiroute_observation::DigestAuthority::new(*key)),
        })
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
            .bind_recovery_reads(repository.workspace())
            .map_err(|_| "management observation recovery lineage unavailable")?;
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

impl Maintenance {
    pub(crate) fn start(
        store: Arc<PgObservationStore>,
        workspace: WorkspaceId,
        shared_deletion: Option<crate::management::deletion::SharedDeletion>,
    ) -> Result<Self, String> {
        let principal = ObservationPrincipalV1 {
            workspace_id: workspace,
            capabilities: [ObservationCapabilityV1::ManageRetention]
                .into_iter()
                .collect(),
        };
        let runtime = if shared_deletion.is_some() {
            Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "management deletion runtime unavailable")?,
            )
        } else {
            None
        };
        let cancellation = tokio_util::sync::CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let (stop, receiver) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("hiroute-management-observation".into())
            .spawn(move || {
                let normal = Duration::from_secs(1);
                let mut interval = normal;
                let mut deletion_after = 0;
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
                    let retention_ok = store.run_retention(&principal, now).is_ok();
                    let shared_ok = match (shared_deletion.as_ref(), runtime.as_ref()) {
                        (Some(shared), Some(runtime)) => super::deletion_worker::step(
                            runtime,
                            &store,
                            &principal,
                            shared,
                            &worker_cancellation,
                            &mut deletion_after,
                        ),
                        (None, _) => true,
                        _ => false,
                    };
                    interval = if retention_ok && shared_ok {
                        normal
                    } else {
                        interval.saturating_mul(2).min(Duration::from_secs(60))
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
        let protection = root.path().join("protection");
        let cursor = root.path().join("cursor");
        std::fs::write(&protection, [7; 32]).unwrap();
        std::fs::write(&cursor, [23; 32]).unwrap();
        assert!(Keys::read(&protection, &cursor).is_ok());
        for bytes in [vec![], vec![23; 31], vec![23; 33], vec![0; 32]] {
            std::fs::write(&cursor, bytes).unwrap();
            assert!(Keys::read(&protection, &cursor).is_err());
        }
        assert!(Keys::read(&protection, Path::new("relative-key")).is_err());
        assert!(Keys::read(Path::new("relative-key"), &cursor).is_err());
        assert!(Keys::read(&protection, root.path()).is_err());
    }
}
