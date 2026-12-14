//! A local pointer for the trusted deployment operator. It grants no RPC authority.
use std::path::PathBuf;

use hiroute_control_protocol::v1::InstanceIdentity;
use serde_json::json;
use tokio::sync::watch;

use super::UsageService;
use crate::server::core_runtime::observation::{
    GatewayObservation, wal::reporter::ReportGeneration,
};

pub(super) struct Publication {
    path: PathBuf,
    identity: InstanceIdentity,
    filename: String,
    start_ticks: u64,
    boot_id: String,
    generations: watch::Receiver<Option<ReportGeneration>>,
    published: Option<ReportGeneration>,
    failed: bool,
}

impl Publication {
    pub(super) fn from_environment(
        usage: &UsageService,
        observation: Option<&GatewayObservation>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(path) = std::env::var_os("HIROUTE_WAL_REGISTRATION_FILE").map(PathBuf::from)
        else {
            return Ok(None);
        };
        if !path.is_absolute()
            || path.file_name().is_none()
            || path == usage.wal.root()
            || path.parent() != usage.wal.root().parent()
        {
            return Err(
                "WAL registration pointer requires an absolute path beside the records directory",
            );
        }
        let filename = usage
            .wal
            .observation_registration_filename(
                observation.ok_or("WAL registration requires tier1 observation")?,
            )
            .map_err(|_| "original WAL registration unavailable")?;
        let stat = std::fs::read_to_string("/proc/self/stat")
            .map_err(|_| "WAL registration requires Linux process identity")?;
        let start_ticks = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(19)?.parse().ok())
            .ok_or("WAL registration process start time unavailable")?;
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|_| "WAL registration boot identity unavailable")?;
        Ok(Some(Self {
            path,
            identity: usage.identity.clone(),
            filename,
            start_ticks,
            boot_id: boot_id.trim().to_owned(),
            generations: usage.generations.clone(),
            published: None,
            failed: false,
        }))
    }

    pub(super) fn refresh(&mut self) {
        let Some(generation) = self.generations.borrow().clone() else {
            return;
        };
        if self.published.as_ref() == Some(&generation) {
            return;
        }
        let marker = json!({
            "schema_version": "hiroute.gateway.tier1-current-producer/v1",
            "workspace_id": generation.workspace_id,
            "control_epoch": generation.control_epoch,
            "namespace": self.identity.namespace,
            "service_account": self.identity.service_account,
            "pod_name": self.identity.pod_name,
            "pod_uid": self.identity.pod_uid,
            "process_epoch": self.identity.process_epoch,
            "pid": std::process::id(),
            "start_ticks": self.start_ticks,
            "boot_id": self.boot_id,
            "registration_file": self.filename,
        });
        if hiroute_platform::durable::write_private_atomic(
            &self.path,
            marker.to_string().as_bytes(),
        )
        .is_ok()
        {
            self.published = Some(generation);
            self.failed = false;
        } else if !self.failed {
            eprintln!("gateway WAL registration pointer publication unavailable");
            self.failed = true;
        }
    }
}
