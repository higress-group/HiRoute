//! Explicit production composition for the PG-backed management RPCs.
mod usage;
pub use crate::control::runtime::enterprise_sync::{GatewaySyncPolicy, ManagementSync};
use hiroute_management_rpc::{
    AllowedServiceAccount, AuthBoundary, KubeReviewConfig, KubeTokenReviewer, ProjectedTls,
    TlsEvent,
};
use hiroute_management_storage::snapshot::SnapshotProtectionKey;
use serde::Deserialize;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
pub use usage::live::WalAuthorityReloadDeployment;

/// Every policy value is supplied by deployment calibration; no implicit listener,
/// ambient root key or cached Kubernetes authentication is enabled.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySyncDeployment {
    pub listen: SocketAddr,
    pub protection_key_file: PathBuf,
    pub tls_directory: PathBuf,
    pub tls_reload_interval_ms: u64,
    pub kube_api_server: String,
    pub kube_ca_file: PathBuf,
    pub kube_bearer_token_file: PathBuf,
    pub gateway_namespace: String,
    pub gateway_service_account: String,
    pub token_review_timeout_ms: u64,
    pub token_review_concurrency: usize,
    pub policy: GatewaySyncPolicy,
    /// Management/operator-owned mount and producer registrations. Never a
    /// Gateway-writable sidecar, report payload or inferred Pod-name grant.
    #[serde(default)]
    pub usage_authority_file: Option<PathBuf>,
    /// Opt in to a revisioned management projection and persistent rollback fence.
    #[serde(default)]
    pub usage_authority_reload: Option<WalAuthorityReloadDeployment>,
    /// Explicit optional telemetry policy, sharing this authenticated listener.
    #[serde(default)]
    pub tier2: Option<super::Tier2Deployment>,
    /// Management ACL only; it is never inherited from a Gateway deployment.
    #[serde(default)]
    pub deletion_redis: Option<super::ManagementDeletionRedisDeployment>,
    /// Separate read-only ACL for published Key execution-ledger balances.
    #[serde(default)]
    pub budget_redis: Option<super::ManagementBudgetRedisDeployment>,
}

pub fn read_deployment(path: &Path) -> Result<GatewaySyncDeployment, String> {
    let bytes = read_mount(path, 64 * 1024)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| "management SyncConfig configuration is invalid".into())
}

fn read_mount(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    if !path.is_absolute() {
        return Err("management SyncConfig paths must be absolute".into());
    }
    let file = std::fs::canonicalize(path)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| "management SyncConfig input unavailable")?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "management SyncConfig input unavailable")?;
    if bytes.len() as u64 > limit {
        return Err("management SyncConfig input is too large".into());
    }
    Ok(bytes)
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
        ManagementSync::open(self._runtime.repository(), key, policy)
            .map_err(|error| error.to_string())
    }

    /// Attach the frozen control RPCs and optional internal loss evidence service
    /// when trusted management WAL registrations are supplied.
    /// Omitting that explicit input preserves the existing Sync-only mode.
    pub fn start_gateway_sync(
        &mut self,
        config: GatewaySyncDeployment,
    ) -> Result<SocketAddr, String> {
        if self.stopped || self.rpc.is_some() {
            return Err("management RPC already attached or stopped".into());
        }
        for path in [
            &config.protection_key_file,
            &config.tls_directory,
            &config.kube_ca_file,
            &config.kube_bearer_token_file,
        ] {
            if !path.is_absolute() {
                return Err("management SyncConfig paths must be absolute".into());
            }
        }
        let key = SnapshotProtectionKey::read(&config.protection_key_file)
            .map_err(|_| "management protection key unavailable")?;
        let service = self.gateway_sync(key, config.policy)?;
        let tls = ProjectedTls::load(&config.tls_directory, tls_alerts())
            .map_err(|_| "management RPC TLS unavailable")?;
        let reviewer = KubeTokenReviewer::new(KubeReviewConfig {
            api_server: config.kube_api_server,
            ca_pem: read_mount(&config.kube_ca_file, 1024 * 1024)?,
            bearer_token_file: config.kube_bearer_token_file,
        })
        .map_err(|_| "management TokenReview configuration invalid")?;
        let auth = AuthBoundary::new(
            reviewer,
            AllowedServiceAccount {
                namespace: config.gateway_namespace.clone(),
                service_account: config.gateway_service_account.clone(),
            },
            Duration::from_millis(config.token_review_timeout_ms),
            config.token_review_concurrency,
        )
        .map_err(|_| "management TokenReview policy invalid")?;
        if config.usage_authority_reload.is_some() && config.usage_authority_file.is_none() {
            return Err("WAL authority reload requires usage_authority_file".into());
        }
        let receiver = config
            .usage_authority_file
            .map(|path| {
                let epoch = service
                    .snapshots()
                    .initialize_workspace()
                    .map_err(|_| "management usage epoch unavailable")?;
                let workspace = service.snapshots().workspace().as_str();
                let (authority, mounts, refresh) =
                    if let Some(reload) = config.usage_authority_reload {
                        let (refresh, authority, mounts) = usage::live::Refresh::open(
                            reload,
                            path,
                            usage::live::Scope {
                                workspace: workspace.into(),
                                epoch,
                                namespace: config.gateway_namespace.clone(),
                                service_account: config.gateway_service_account.clone(),
                            },
                        )?;
                        (authority, mounts, Some(refresh))
                    } else {
                        let (authority, mounts) = usage::read_authority_and_mounts(
                            &path,
                            workspace,
                            &epoch,
                            &config.gateway_namespace,
                            &config.gateway_service_account,
                        )?;
                        (authority, mounts, None)
                    };
                let pool = service
                    .snapshots()
                    .control_repository()
                    .usage_pool()
                    .map_err(|_| "management usage database unavailable")?;
                Ok::<_, String>((
                    hiroute_management_rpc::usage::UsageReceiver::new(pool, authority)
                        .with_management_epoch_fence(),
                    mounts,
                    refresh,
                ))
            })
            .transpose()?;
        let (receiver, mounts, refresh) = match receiver {
            Some((receiver, mounts, refresh)) => (Some(receiver), mounts, refresh),
            None => (None, Vec::new(), None),
        };
        let tier2 = config
            .tier2
            .as_ref()
            .map(|policy| {
                if policy.managed_capture && receiver.is_none() {
                    return Err(
                        "management Tier2 managed capture requires WAL registrations".into(),
                    );
                }
                super::tier2::read_receiver(
                    policy,
                    service.snapshots().clone(),
                    &config.gateway_namespace,
                    &config.gateway_service_account,
                    &mounts,
                    refresh.is_some(),
                )
            })
            .transpose()?;
        let upstream_wire = if let Some(receiver) = receiver.as_ref()
            && config
                .tier2
                .as_ref()
                .is_some_and(|policy| policy.managed_capture)
        {
            Some(hiroute_management_rpc::upstream_wire::UpstreamWireReceiver::new(
                hiroute_management_storage::observation_query::upstream_wire::PgUpstreamWireStore::new(service.snapshots().clone())
                    .map_err(|_| "management upstream capture storage unavailable")?,
                receiver.clone(),
            ))
        } else {
            None
        };
        let listener =
            TcpListener::bind(config.listen).map_err(|_| "management RPC bind failed")?;
        let reload = Duration::from_millis(config.tls_reload_interval_ms);
        let managed_capture = receiver.is_some()
            && tier2.is_some()
            && config
                .tier2
                .as_ref()
                .is_some_and(|tier2| tier2.managed_capture);
        let address = match receiver {
            Some(receiver) => {
                let refresh_tier2 = tier2.clone().filter(|_| managed_capture);
                let internal = hiroute_management_rpc::InternalServices {
                    loss: Some(Arc::new(receiver.clone())),
                    tier2,
                    upstream_wire,
                };
                let refresh_receiver = receiver.clone();
                self.start_rpc_with_background(
                    listener,
                    tls,
                    reload,
                    auth,
                    receiver.with_sync_config(move |caller, request| {
                        let service = service.clone();
                        async move { service.sync_config(caller, request).await }
                    }),
                    (internal, async move {
                        if let Some(refresh) = refresh {
                            refresh.run(refresh_receiver, refresh_tier2).await;
                        }
                        std::future::pending::<()>().await;
                    }),
                )
            }
            None => self.start_rpc_with_internal(
                listener,
                tls,
                reload,
                auth,
                service,
                hiroute_management_rpc::InternalServices {
                    loss: None,
                    tier2,
                    upstream_wire,
                },
            ),
        }?;
        if managed_capture && let (Some(console), Some(rpc)) = (&self.console, &self.rpc) {
            console.attach_managed_capture(rpc.lifetime());
        }
        Ok(address)
    }
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;
