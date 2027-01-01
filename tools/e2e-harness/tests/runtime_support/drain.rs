//! Native drain controls for an owned, isolated Gateway process.
use super::*;
use sha2::{Digest, Sha256};
use std::process::ExitStatus;

impl RuntimeFixture {
    pub fn export_drain_evidence(&self, timeline: serde_json::Value) -> PathBuf {
        let directory = tempfile::Builder::new()
            .prefix("gateway-drain-evidence-")
            .tempdir()
            .unwrap()
            .keep();
        let executable = exact_hirouted_binary();
        std::fs::write(
            directory.join("drain-executable.json"),
            serde_json::to_vec_pretty(&json!({
                "gateway_executable": executable,
                "gateway_sha256": format!("{:x}", Sha256::digest(std::fs::read(&executable).unwrap())),
                "source_revision": std::env::var("HIROUTE_E2E_SUT_REVISION").ok(),
            })).unwrap(),
        ).unwrap();
        std::fs::write(
            directory.join("drain-timeline.json"),
            serde_json::to_vec_pretty(&timeline).unwrap(),
        )
        .unwrap();
        let stderr = std::fs::read_to_string(&self.process.stderr_path).unwrap();
        let receipts = stderr
            .lines()
            .filter(|line| line.starts_with("gateway drain:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(directory.join("drain-receipts.log"), receipts).unwrap();
        directory
    }
}

impl Hirouted {
    pub fn terminate(&mut self) {
        let child = self.child.as_mut().expect("running Gateway");
        assert!(child.try_wait().unwrap().is_none());
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        // The live Child owns this positive PID until wait, so it cannot be reused.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    }

    pub fn drain_exit_status(&mut self) -> Option<ExitStatus> {
        let status = self
            .child
            .as_mut()
            .expect("Gateway child")
            .try_wait()
            .unwrap();
        if status.is_some() {
            self.child.take();
        }
        status
    }

    pub fn drain_stderr(&self) -> &Path {
        &self.stderr_path
    }
}
