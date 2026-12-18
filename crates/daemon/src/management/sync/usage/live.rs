//! Reload the management-owned projection while preserving its accepted lineage.
use std::{
    collections::{HashMap, HashSet},
    io::{self, Read},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures::FutureExt;
use hiroute_diagnostics::files::{ExclusiveFileLock, PrivateDir};
use hiroute_management_rpc::{
    tier2::Tier2Receiver,
    usage::{UsageAuthority, UsageReceiver, registration::WalMount},
};
use hiroute_platform::{durable, private_fs};
use serde::Deserialize;

use super::{RegistrationFile, Stream, authority, compile, mounts};

const SCHEMA: &str = "hiroute.management-wal-registrations/v2";
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalAuthorityReloadDeployment {
    pub interval_ms: u64,
    pub checkpoint_file: PathBuf,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    schema: String,
    revision: u64,
    registrations: RegistrationFile,
    sessions: Vec<Session>,
    revoked_producers: Vec<ProducerKey>,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Session {
    claim_uid: String,
    // An explicit null retires the claim for this generation.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    process_epoch: Option<String>,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Key<'a>(Stream, &'a str);

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct ProducerKey {
    stream: Stream,
    producer_epoch: String,
}

impl Snapshot {
    fn check_history(&self, previous: &Self) -> Result<(), &'static str> {
        if self.revision < previous.revision {
            return Err("WAL registration revision rolled back");
        }
        if self.revision == previous.revision {
            return if self == previous {
                Ok(())
            } else {
                Err("WAL registration revision reused")
            };
        }
        let sessions: HashMap<_, _> = self
            .sessions
            .iter()
            .map(|s| (&s.claim_uid, &s.process_epoch))
            .collect();
        if previous.sessions.iter().any(|prior| {
            prior.process_epoch.is_none()
                && !sessions
                    .get(&prior.claim_uid)
                    .is_some_and(|session| session.is_none())
        }) {
            return Err("WAL registration would restore a revoked claim");
        }
        let holders: HashMap<_, _> = self
            .registrations
            .mounts
            .iter()
            .map(|m| (&m.volume.claim_uid, &m.holder))
            .collect();
        let previous_sessions: HashMap<_, _> = previous
            .sessions
            .iter()
            .map(|session| (&session.claim_uid, &session.process_epoch))
            .collect();
        if previous.registrations.mounts.iter().any(|old| {
            holders.get(&old.volume.claim_uid).is_none_or(|holder| {
                holder.namespace != old.holder.namespace
                    || holder.service_account != old.holder.service_account
                    || holder.pod_name != old.holder.pod_name
                    || (holder.pod_uid != old.holder.pod_uid
                        && previous_sessions.get(&old.volume.claim_uid)
                            == sessions.get(&old.volume.claim_uid))
            })
        }) {
            return Err("WAL registration changed claim lineage");
        }
        let bindings: HashMap<_, _> = self
            .registrations
            .producers
            .iter()
            .map(|b| (Key(b.producer.stream, &b.producer.producer_epoch), b))
            .collect();
        if previous.registrations.producers.iter().any(|old| {
            bindings.get(&Key(old.producer.stream, &old.producer.producer_epoch)) != Some(&old)
        }) {
            return Err("WAL registration changed original producer bindings");
        }
        let revoked: HashSet<_> = self
            .revoked_producers
            .iter()
            .map(|key| Key(key.stream, &key.producer_epoch))
            .collect();
        if previous
            .revoked_producers
            .iter()
            .any(|k| !revoked.contains(&Key(k.stream, &k.producer_epoch)))
        {
            return Err("WAL registration would restore a revoked producer");
        }
        Ok(())
    }

    fn compile(&self, scope: &Scope) -> Result<(UsageAuthority, Vec<WalMount>), String> {
        if self.schema != SCHEMA || self.revision == 0 {
            return Err("invalid live WAL registration schema or revision".into());
        }
        let original = &self.registrations;
        // Validate all origins, including revoked entries, before dropping them from admission.
        authority(
            original.clone(),
            &scope.workspace,
            &scope.epoch,
            &scope.namespace,
            &scope.service_account,
        )?;
        let claims: HashSet<_> = original
            .mounts
            .iter()
            .map(|mount| &mount.volume.claim_uid)
            .collect();
        let names: HashSet<_> = original
            .mounts
            .iter()
            .map(|mount| &mount.holder.pod_name)
            .collect();
        let holder_uids: HashSet<_> = original
            .mounts
            .iter()
            .map(|mount| &mount.holder.pod_uid)
            .collect();
        let mut seen = HashSet::new();
        if names.len() != claims.len()
            || holder_uids.len() != claims.len()
            || claims.len() != self.sessions.len()
            || self.sessions.iter().any(|session| {
                !claims.contains(&session.claim_uid)
                    || !seen.insert(&session.claim_uid)
                    || session.process_epoch.as_ref().is_some_and(String::is_empty)
            })
        {
            return Err("invalid live WAL claim sessions".into());
        }
        let keys: HashSet<_> = original
            .producers
            .iter()
            .map(|b| Key(b.producer.stream, &b.producer.producer_epoch))
            .collect();
        let mut revoked = HashSet::new();
        if self.revoked_producers.iter().any(|entry| {
            let key = Key(entry.stream, &entry.producer_epoch);
            !keys.contains(&key) || !revoked.insert(key)
        }) {
            return Err("invalid WAL producer revocations".into());
        }
        let sessions: HashMap<_, _> = self
            .sessions
            .iter()
            .filter_map(|session| Some((session.claim_uid.clone(), session.process_epoch.clone()?)))
            .collect();
        let mut active = original.clone();
        active
            .mounts
            .retain(|mount| sessions.contains_key(&mount.volume.claim_uid));
        active.producers.retain(|binding| {
            sessions.contains_key(&binding.volume.claim_uid)
                && !revoked.contains(&Key(
                    binding.producer.stream,
                    &binding.producer.producer_epoch,
                ))
        });
        let mounted = mounts(active.mounts.clone());
        let usage = compile(
            active,
            &scope.workspace,
            &scope.epoch,
            &scope.namespace,
            &scope.service_account,
            Some(sessions),
        )?;
        Ok((usage, mounted))
    }
}

pub(in crate::management) struct Scope {
    pub workspace: String,
    pub epoch: String,
    pub namespace: String,
    pub service_account: String,
}

pub(in crate::management) struct Refresh {
    path: PathBuf,
    checkpoint: PathBuf,
    directory: PrivateDir,
    lock: Arc<ExclusiveFileLock>,
    interval: Duration,
    scope: Scope,
    applied_bytes: Option<Vec<u8>>,
    accepted: Option<Snapshot>,
}

impl Refresh {
    pub(in crate::management) fn open(
        config: WalAuthorityReloadDeployment,
        path: PathBuf,
        scope: Scope,
    ) -> Result<(Self, UsageAuthority, Vec<WalMount>), String> {
        let interval = Duration::from_millis(config.interval_ms);
        let checkpoint = config.checkpoint_file;
        let parent = checkpoint
            .parent()
            .filter(|dir| {
                checkpoint.is_absolute()
                    && std::fs::canonicalize(dir).is_ok_and(|resolved| resolved == *dir)
            })
            .ok_or("WAL registration checkpoint requires a canonical private directory")?;
        if !path.is_absolute()
            || checkpoint.file_name().is_none()
            || checkpoint
                .file_name()
                .is_some_and(|name| name == "wal-authority-reload.lock")
            || checkpoint == path
            || std::fs::canonicalize(&path).is_ok_and(|target| target == checkpoint)
            || interval.is_zero()
            || std::time::Instant::now().checked_add(interval).is_none()
        {
            return Err("invalid WAL registration reload deployment".into());
        }
        let directory = PrivateDir::open_existing(parent)
            .map_err(|_| "WAL registration checkpoint directory unavailable")?;
        let lock = directory
            .open_lock("wal-authority-reload.lock")
            .map_err(|_| "WAL registration reload lock unavailable")?;
        let lock = ExclusiveFileLock::acquire(lock)
            .map_err(|_| "WAL registration reload already owned")?;
        let mut owner = Self {
            path,
            checkpoint,
            directory,
            lock: Arc::new(lock),
            interval,
            scope,
            applied_bytes: None,
            accepted: None,
        };
        let (authority, mounts, revision) =
            owner.refresh()?.ok_or("missing initial WAL registration")?;
        eprintln!(
            "management WAL authority loaded revision={revision} mounts={}",
            mounts.len()
        );
        Ok((owner, authority, mounts))
    }

    fn refresh(&mut self) -> Result<Option<(UsageAuthority, Vec<WalMount>, u64)>, String> {
        let projected = std::fs::canonicalize(&self.path)
            .map_err(|_| "WAL registration projection unavailable")?;
        if self.checkpoint == projected {
            return Err("WAL registration projection aliases its checkpoint".into());
        }
        let bytes =
            read(&projected).map_err(|_| "WAL registration projection unavailable or oversized")?;
        self.directory
            .recheck_identity()
            .map_err(|_| "WAL registration checkpoint directory changed")?;
        if self.applied_bytes.as_ref() == Some(&bytes) {
            if std::fs::symlink_metadata(&self.checkpoint).is_ok_and(|metadata| metadata.is_file())
            {
                return Ok(None);
            }
            return Err("WAL registration checkpoint unavailable".into());
        }
        let snapshot = decode(&bytes)?;
        let (authority, mounts) = snapshot.compile(&self.scope)?;
        if let Some(accepted) = &self.accepted {
            snapshot.check_history(accepted)?;
        }
        match read(&self.checkpoint) {
            Ok(previous) => {
                let previous = decode(&previous)?;
                if previous.registrations.workspace_id != self.scope.workspace
                    || previous.registrations.control_epoch != self.scope.epoch
                {
                    return Err(
                        "WAL registration checkpoint belongs to another accounting epoch".into(),
                    );
                }
                if let Some(accepted) = &self.accepted {
                    previous.check_history(accepted)?;
                }
                snapshot.check_history(&previous)?;
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && self.accepted.is_none()
                    && snapshot.revision == 1 => {}
            Err(_) => return Err("WAL registration checkpoint unavailable".into()),
        }
        durable::write_private_atomic(&self.checkpoint, &bytes)
            .and_then(|_| durable::directory_barrier(self.directory.path()))
            .map_err(|_| "WAL registration checkpoint could not be committed")?;
        self.applied_bytes = Some(bytes);
        let revision = snapshot.revision;
        self.accepted = Some(snapshot);
        Ok(Some((authority, mounts, revision)))
    }

    pub(in crate::management) async fn run(
        self,
        receiver: UsageReceiver,
        tier2: Option<Tier2Receiver>,
    ) {
        // Retain ownership until both receivers have drained and fenced,
        // even if a panic drops the refresh state on another thread.
        let _lock = Arc::clone(&self.lock);
        let _ = AssertUnwindSafe(self.poll(&receiver, tier2.as_ref()))
            .catch_unwind()
            .await;
        tokio::join!(receiver.fence(), async {
            if let Some(tier2) = &tier2 {
                tier2.fence().await;
            }
        });
        eprintln!("management WAL authority reload worker failed; receivers fenced");
    }

    async fn poll(mut self, receiver: &UsageReceiver, tier2: Option<&Tier2Receiver>) {
        let mut last_failure = None;
        loop {
            tokio::time::sleep(self.interval).await;
            let Ok((owner, result)) = tokio::task::spawn_blocking(move || {
                let result = self.refresh();
                (self, result)
            })
            .await
            else {
                return;
            };
            self = owner;
            let result = match result {
                Ok(Some((authority, mounts, revision))) => {
                    apply_receivers(receiver, tier2, authority, &mounts)
                        .await
                        .map(|()| Some((revision, mounts.len())))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            match result {
                Ok(Some((revision, mounts))) => {
                    eprintln!(
                        "management WAL authority applied revision={revision} mounts={mounts}"
                    );
                    last_failure = None;
                }
                Ok(None) => {}
                Err(error) => {
                    // Retain the durable floor. Revalidate even identical bytes when projection recovers.
                    self.applied_bytes = None;
                    pause_receivers(receiver, tier2).await;
                    if last_failure.as_ref() != Some(&error) {
                        eprintln!("management WAL authority fenced: {error}");
                        last_failure = Some(error);
                    }
                }
            }
        }
    }
}

async fn pause_receivers(receiver: &UsageReceiver, tier2: Option<&Tier2Receiver>) {
    tokio::join!(receiver.refresh_authority(None), async {
        if let Some(tier2) = tier2 {
            // A terminally fenced receiver is already paused for this purpose.
            let _ = tier2.refresh_managed(None).await;
        }
    });
}

async fn apply_receivers(
    receiver: &UsageReceiver,
    tier2: Option<&Tier2Receiver>,
    authority: UsageAuthority,
    mounts: &[WalMount],
) -> Result<(), String> {
    if let Some(tier2) = tier2 {
        pause_receivers(receiver, Some(tier2)).await;
        tier2
            .refresh_managed(Some(mounts))
            .await
            .map_err(|_| "Tier2 WAL holder policy could not be installed")?;
    }
    receiver.refresh_authority(Some(authority)).await;
    Ok(())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = private_fs::open_regular_file(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(
            "WAL authority input exceeds projection limit",
        ));
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Snapshot, &'static str> {
    serde_json::from_slice(bytes).map_err(|_| "invalid live WAL registration snapshot")
}

#[cfg(test)]
mod tests;
