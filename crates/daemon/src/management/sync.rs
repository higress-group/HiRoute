//! Explicit production composition for the PG-backed management RPCs.
use super::{MountedFileError, read_mounted_file};
pub use crate::control::runtime::enterprise_sync::{GatewaySyncPolicy, ManagementSync};
use hiroute_gateway::server::remote::bundle::SystemBundleClock;
use hiroute_management_rpc::{
    AuthBoundary, ProjectedTls, TlsEvent, usage::PgWorkspaceEpochResolver,
};
use hiroute_management_storage::{
    snapshot::SnapshotProtectionKey, workspace_directory::PgWorkspaceDirectory,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io::Write,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Production composition requires an explicit listener and protected input paths.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySyncDeployment {
    pub listen: SocketAddr,
    pub protection_key_file: PathBuf,
    pub tls_directory: PathBuf,
    pub tls_reload_interval_ms: u64,
    /// Dedicated client certificate issuer, separate from the server TLS identity.
    pub node_ca_cert_file: PathBuf,
    pub node_ca_key_file: PathBuf,
    pub policy: GatewaySyncPolicy,
    /// Explicit optional telemetry policy, sharing this authenticated listener.
    #[serde(default)]
    pub tier2: Option<super::Tier2Deployment>,
    /// Management ACL only; it is never inherited from a Gateway deployment.
    #[serde(default)]
    pub deletion_redis: Option<super::ManagementRedisDeployment>,
    /// Management connection for budget reads and retired reservation maintenance.
    #[serde(default)]
    pub budget_redis: Option<super::ManagementRedisDeployment>,
    /// Explicit workspace allowlist. Absence leaves Direct completely unchanged.
    #[serde(default)]
    pub billing_shadow: Option<super::BillingShadowDeployment>,
    /// Optional per-workspace internal Gateway HTTP origins for Console online model testing.
    #[serde(default)]
    pub test_gateway_origins: BTreeMap<String, String>,
}

pub fn read_deployment(path: &Path) -> Result<GatewaySyncDeployment, String> {
    let bytes = read_mount(path, 64 * 1024)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| "management SyncConfig configuration is invalid".into())
}

fn read_mount(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    if !path.is_absolute() {
        return Err("management SyncConfig paths must be absolute".into());
    }
    let mut bytes = read_mounted_file(path, limit).map_err(|error| match error {
        MountedFileError::Unavailable => "management SyncConfig input unavailable",
        MountedFileError::TooLarge => "management SyncConfig input is too large",
    })?;
    Ok(std::mem::take(&mut *bytes))
}

fn tls_alerts() -> Arc<dyn Fn(TlsEvent) + Send + Sync> {
    let last_handshake_rejected = Mutex::new(None::<Instant>);
    let last_reload_rejected = Mutex::new(None::<Instant>);
    Arc::new(move |event| {
        let (name, last) = match event {
            TlsEvent::Reloaded { .. } => ("reloaded", None),
            TlsEvent::ReloadRejected => ("reload_rejected", Some(&last_reload_rejected)),
            TlsEvent::CertificateExpired => ("certificate_expired", None),
            TlsEvent::HandshakeRejected => ("handshake_rejected", Some(&last_handshake_rejected)),
        };
        if let Some(last) = last {
            let Ok(mut last) = last.lock() else { return };
            if last.is_some_and(|time| time.elapsed() < Duration::from_secs(60)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let _ = writeln!(std::io::stderr().lock(), "management RPC TLS event={name}");
    })
}

impl super::ManagementHandle {
    /// Open T07 against this exact management workspace/repository. T12 composes
    /// this service's sync_config method with its durable usage receiver.
    pub fn gateway_sync(
        &self,
        key: SnapshotProtectionKey,
        policy: GatewaySyncPolicy,
    ) -> Result<ManagementSync, String> {
        if self.stopped {
            return Err("management is stopped".into());
        }
        ManagementSync::open_with_catalog(
            self._runtime.repository(),
            key,
            policy,
            Arc::new(SystemBundleClock),
            self._runtime.catalog().clone(),
        )
        .map_err(|error| error.to_string())
    }

    /// Attach workload-authenticated configuration and direct usage RPCs.
    pub fn start_gateway_sync(
        &mut self,
        config: GatewaySyncDeployment,
        key: SnapshotProtectionKey,
    ) -> Result<SocketAddr, String> {
        if self.stopped || self.rpc.is_some() {
            return Err("management RPC already attached or stopped".into());
        }
        for path in [
            &config.protection_key_file,
            &config.tls_directory,
            &config.node_ca_cert_file,
            &config.node_ca_key_file,
        ] {
            if !path.is_absolute() {
                return Err("management SyncConfig paths must be absolute".into());
            }
        }
        let directory = PgWorkspaceDirectory::new(self._runtime.repository());
        directory
            .require_schema()
            .map_err(|_| "management workspace schema requires bootstrap-gateway-sync")?;
        self._runtime.set_protection_key(key.clone());
        let service = self.gateway_sync(key.clone(), config.policy)?;
        let tls = ProjectedTls::load(&config.tls_directory, tls_alerts())
            .map_err(|_| "management RPC TLS unavailable")?;
        let ca_pem = read_mount(&config.node_ca_cert_file, 64 * 1024)?;
        let ca_key = zeroize::Zeroizing::new(read_mount(&config.node_ca_key_file, 64 * 1024)?);
        let _epoch = service
            .snapshots()
            .initialize_workspace()
            .map_err(|_| "management usage epoch unavailable")?;
        let now_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| "management system clock unavailable")?
                .as_millis(),
        )
        .map_err(|_| "management system clock overflow")?;
        let default_ws = service.snapshots().workspace();
        directory
            .ensure_default_workspace(default_ws, default_ws.as_str(), now_ms)
            .map_err(|_| "management workspace directory bootstrap failed")?;
        let pool = service
            .snapshots()
            .control_repository()
            .usage_pool()
            .map_err(|_| "management usage database unavailable")?;
        let auth = AuthBoundary::new(pool.clone(), &ca_pem, &ca_key)
            .map_err(|_| "management node certificate authority unavailable")?;
        drop(ca_key);
        let receiver = hiroute_management_rpc::usage::UsageReceiver::new_multi_workspace(
            pool.clone(),
            Arc::new(PgWorkspaceEpochResolver::new(pool.clone())),
        );
        let billing = config
            .billing_shadow
            .map(|config| super::billing::Billing::new(config, key))
            .transpose()?;
        let receiver = match &billing {
            Some(writer) => receiver.with_billing(writer.clone()),
            None => receiver,
        };
        let tier2 = config
            .tier2
            .as_ref()
            .map(|policy| {
                super::tier2::read_multi_workspace_receiver(
                    policy,
                    pool.clone(),
                    service.snapshots().clone(),
                )
            })
            .transpose()?;
        let managed_capture = tier2.is_some();
        let upstream_wire = if managed_capture {
            Some(
                hiroute_management_rpc::upstream_wire::UpstreamWireReceiver::new_multi_workspace(
                    hiroute_management_storage::observation_query::upstream_wire::PgUpstreamWireStore::new(
                        service.snapshots().clone(),
                    )
                    .map_err(|_| "management upstream capture storage unavailable")?,
                    receiver.clone(),
                ),
            )
        } else {
            None
        };
        let listener =
            TcpListener::bind(config.listen).map_err(|_| "management RPC bind failed")?;
        let address = self.start_rpc_with_internal(
            listener,
            tls,
            Duration::from_millis(config.tls_reload_interval_ms),
            auth,
            receiver.with_sync_config(move |caller, request| {
                let service = service.clone();
                async move { service.sync_config(caller, request).await }
            }),
            hiroute_management_rpc::InternalServices {
                tier2,
                upstream_wire,
            },
        )?;
        if let Some(billing) = billing {
            self.billing = Some(billing.start(self.executor.handle(), pool));
        }
        if let Some(console) = &self.console {
            if !config.test_gateway_origins.is_empty() {
                console.merge_test_gateway_origins(&config.test_gateway_origins);
            }
            if managed_capture && let Some(rpc) = &self.rpc {
                console.attach_managed_capture(rpc.lifetime());
            }
        }
        Ok(address)
    }
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;
