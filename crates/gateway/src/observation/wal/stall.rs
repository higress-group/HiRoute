//! Unix debug/e2e-only gate for the actual background durable WAL write.
//! Each explicitly private root is nonce-marked, WAL-bound and single-owner.
use super::{WalError, invalid};
use hiroute_diagnostics::files::{PrivateDir, VerifiedFile, WRITER_LOCK_FILE};
use hiroute_platform::private_fs;
use serde::Deserialize;
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const OWNER: &str = "t13-owned-wal-stall-1";
const SWITCH: &str = "HIROUTE_E2E_WAL_STALL_ROOT";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    owner: String,
    wal_directory: PathBuf,
    nonce: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    hold: bool,
}

pub(super) struct Gate {
    root: PathBuf,
    identity: [u64; 2],
    directory: PrivateDir,
    _writer: VerifiedFile,
    nonce_sha256: String,
    wal_directory: PathBuf,
    entered: AtomicBool,
}
impl Gate {
    pub(super) fn from_environment(wal: &Path) -> Result<Option<Self>, WalError> {
        std::env::var_os(SWITCH)
            .map(|root| Self::open(Path::new(&root), wal))
            .transpose()
    }
    fn open(root: &Path, wal: &Path) -> Result<Self, WalError> {
        if !wal.is_absolute() || fs::canonicalize(wal)? != wal {
            return Err(invalid());
        }
        if !root.is_absolute()
            || fs::canonicalize(root)? != root
            || root.starts_with(wal)
            || wal.starts_with(root)
        {
            return Err(invalid());
        }
        let metadata = fs::metadata(root)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(invalid());
        }
        let directory = PrivateDir::open_existing(root).map_err(|_| invalid())?;
        let owner: Owner = read(root, "owner.json", 4096)?;
        if owner.owner != OWNER
            || owner.wal_directory != wal
            || owner.nonce.len() != 64
            || !owner.nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(invalid());
        }
        let _: Control = read(root, "control.json", 128)?;
        // A new process must preserve and retire its predecessor's QA witness
        // explicitly instead of treating an old marker as fresh evidence.
        if directory
            .open_read("entered.json")
            .map_err(|_| invalid())?
            .is_some()
        {
            return Err(invalid());
        }
        let writer = directory
            .open_lock(WRITER_LOCK_FILE)
            .map_err(|_| invalid())?;
        writer.try_lock_exclusive().map_err(|_| invalid())?;
        Ok(Self {
            root: root.to_owned(),
            identity: private_fs::directory_identity(root)?,
            directory,
            _writer: writer,
            nonce_sha256: super::model::digest(owner.nonce.as_bytes()),
            wal_directory: wal.to_owned(),
            entered: AtomicBool::new(false),
        })
    }
    pub(super) fn wait(&self) -> Result<(), WalError> {
        loop {
            self.directory.recheck_identity().map_err(|_| invalid())?;
            if private_fs::directory_identity(&self.root)? != self.identity {
                return Err(invalid());
            }
            let metadata = fs::metadata(&self.root)?;
            let owner: Owner = read(&self.root, "owner.json", 4096)?;
            if metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.permissions().mode() & 0o077 != 0
                || owner.owner != OWNER
                || owner.wal_directory != self.wal_directory
                || super::model::digest(owner.nonce.as_bytes()) != self.nonce_sha256
            {
                return Err(invalid());
            }
            let control: Control = read(&self.root, "control.json", 128)?;
            if !control.hold {
                return Ok(());
            }
            if !self.entered.swap(true, Ordering::AcqRel) {
                let payload=serde_json::to_vec(&serde_json::json!({
                    "phase":"before_tier1_wal_write", "pid":std::process::id(),
                    "thread":std::thread::current().name(),
                    "owner_nonce_sha256":self.nonce_sha256,
                    "at_unix_ns":SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_|invalid())?.as_nanos(),
                })).map_err(|_|invalid())?;
                let mut marker = self
                    .directory
                    .create_new("entered.json")
                    .map_err(|_| invalid())?;
                marker.append(&payload).map_err(|_| invalid())?;
                marker.sync().map_err(|_| invalid())?;
                self.directory.sync().map_err(|_| invalid())?;
            }
            // This runs on the existing synchronous sink worker, never a model
            // task or a Tokio executor. All ordinary queue capacities stay set.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
fn read<T: serde::de::DeserializeOwned>(root: &Path, name: &str, max: u64) -> Result<T, WalError> {
    let file = private_fs::open_regular_file(&root.join(name))?;
    let metadata = file.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.nlink() != 1
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > max
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::super::tests::PrivateWalRoot;
    use super::*;
    use std::sync::Arc;
    fn fixture() -> (PrivateWalRoot, PathBuf, PathBuf) {
        let temp = PrivateWalRoot::new();
        let root = temp.path().canonicalize().unwrap();
        let wal = root.join("wal");
        let gate = root.join("gate");
        fs::create_dir(&wal).unwrap();
        fs::create_dir(&gate).unwrap();
        fs::set_permissions(&gate, fs::Permissions::from_mode(0o700)).unwrap();
        private_fs::prepare_storage_directory(&wal).unwrap();
        hiroute_platform::durable::write_private_atomic(
            &gate.join("owner.json"),
            &serde_json::to_vec(
                &serde_json::json!({"owner":OWNER,"wal_directory":wal,"nonce":"a".repeat(64)}),
            )
            .unwrap(),
        )
        .unwrap();
        control(&gate, false);
        (temp, wal, gate)
    }
    fn control(root: &Path, hold: bool) {
        hiroute_platform::durable::write_private_atomic(
            &root.join("control.json"),
            &serde_json::to_vec(&serde_json::json!({"hold":hold})).unwrap(),
        )
        .unwrap();
    }
    #[test]
    fn private_gate_pauses_only_the_worker_and_resumes_the_same_call() {
        let (_temp, wal, root) = fixture();
        let gate = Arc::new(Gate::open(&root, &wal).unwrap());
        gate.wait().unwrap();
        assert!(!root.join("entered.json").exists());
        control(&root, true);
        let worker = Arc::clone(&gate);
        let thread = std::thread::spawn(move || worker.wait());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !root.join("entered.json").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let entered = root.join("entered.json").exists();
        let held = !thread.is_finished();
        control(&root, false);
        thread.join().unwrap().unwrap();
        assert!(entered);
        assert!(held);
        let marker: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("entered.json")).unwrap()).unwrap();
        assert_eq!(marker["phase"], "before_tier1_wal_write");
        assert_eq!(marker["pid"], std::process::id());
        assert!(Gate::open(&root, &wal).is_err());
    }
    #[test]
    fn foreign_wal_missing_owner_and_shared_control_are_rejected() {
        let (_temp, wal, root) = fixture();
        assert!(Gate::open(&root, &wal.with_file_name("foreign")).is_err());
        fs::set_permissions(root.join("control.json"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Gate::open(&root, &wal).is_err());
        fs::set_permissions(root.join("control.json"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(root.join("owner.json")).unwrap();
        assert!(Gate::open(&root, &wal).is_err());
    }
    #[test]
    fn wal_alias_and_physical_nesting_are_rejected() {
        let (_temp, wal, root) = fixture();
        let alias = wal.join("..").join("wal");
        hiroute_platform::durable::write_private_atomic(
            &root.join("owner.json"),
            &serde_json::to_vec(&serde_json::json!({
                "owner":OWNER,"wal_directory":alias,"nonce":"a".repeat(64),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(Gate::open(&root, &alias).is_err());
        let nested = wal.join("nested-gate");
        fs::create_dir(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
        hiroute_platform::durable::write_private_atomic(
            &nested.join("owner.json"),
            &serde_json::to_vec(&serde_json::json!({
                "owner":OWNER,"wal_directory":wal,"nonce":"b".repeat(64),
            }))
            .unwrap(),
        )
        .unwrap();
        control(&nested, false);
        assert!(Gate::open(&nested, &wal).is_err());
    }
    #[test]
    fn changed_owner_binding_cannot_redirect_an_open_gate() {
        let (_temp, wal, root) = fixture();
        let gate = Gate::open(&root, &wal).unwrap();
        hiroute_platform::durable::write_private_atomic(
            &root.join("owner.json"),
            &serde_json::to_vec(&serde_json::json!({
                "owner": OWNER, "wal_directory": wal.with_file_name("foreign"), "nonce":"a".repeat(64),
            })).unwrap(),
        ).unwrap();
        assert!(gate.wait().is_err());
        assert!(!root.join("entered.json").exists());
    }
    #[test]
    fn symlink_control_and_two_active_owners_are_rejected() {
        let (_temp, wal, root) = fixture();
        let gate = Gate::open(&root, &wal).unwrap();
        assert!(Gate::open(&root, &wal).is_err());
        drop(gate);
        fs::rename(root.join("control.json"), root.join("actual-control.json")).unwrap();
        std::os::unix::fs::symlink("actual-control.json", root.join("control.json")).unwrap();
        assert!(Gate::open(&root, &wal).is_err());
    }
}
