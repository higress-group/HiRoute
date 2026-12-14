//! Shared management transport. Every RPC reopens projected credential paths.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use tokio::sync::Mutex;
use tonic::Request;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use zeroize::Zeroizing;

use super::ControlPlaneOrigin;

/// Clones share one connection, including with other management RPC producers.
/// Call `prepare` immediately before each RPC and retain its client for that call.
#[derive(Clone)]
pub struct ManagementChannel {
    inner: Arc<ManagementTransport>,
}

struct ManagementTransport {
    origin: ControlPlaneOrigin,
    service_dns: String,
    ca_path: PathBuf,
    token_path: PathBuf,
    timeout: Duration,
    connection: Mutex<Option<TrustedConnection>>,
}

struct TrustedConnection {
    ca_bundle: Vec<u8>,
    channel: Channel,
}

/// Bounded diagnostics omit credential contents and transport error payloads.
#[derive(Debug, thiserror::Error)]
pub enum ManagementChannelError {
    #[error("management origin must name an HTTPS Service DNS host")]
    ServiceDns,
    #[error("management RPC timeout must be nonzero")]
    TimeoutConfiguration,
    #[error("management CA bundle could not be read")]
    TrustBundleRead,
    #[error("management CA bundle is invalid")]
    TrustBundleInvalid,
    #[error("management projected token could not be read")]
    TokenRead,
    #[error("management projected token is invalid")]
    TokenInvalid,
    #[error("management TLS connection failed")]
    Connect,
    #[error("management transport preparation timed out")]
    Timeout,
}

impl ManagementChannel {
    pub fn new(
        origin: ControlPlaneOrigin,
        ca_path: PathBuf,
        token_path: PathBuf,
        timeout: Duration,
    ) -> Result<Self, ManagementChannelError> {
        let service_dns = origin
            .as_uri()
            .host()
            .ok_or(ManagementChannelError::ServiceDns)?
            .trim_end_matches('.')
            .to_owned();
        if service_dns.parse::<IpAddr>().is_ok()
            || !matches!(
                ServerName::try_from(service_dns.as_str()),
                Ok(ServerName::DnsName(_))
            )
        {
            return Err(ManagementChannelError::ServiceDns);
        }
        if timeout.is_zero() {
            return Err(ManagementChannelError::TimeoutConfiguration);
        }
        Ok(Self {
            inner: Arc::new(ManagementTransport {
                origin,
                service_dns,
                ca_path,
                token_path,
                timeout,
                connection: Mutex::new(None),
            }),
        })
    }

    /// Reopens both files so projected-volume symlink replacement is visible.
    /// The entire CA bundle replaces the previous trust set on any byte change.
    pub async fn prepare<T>(
        &self,
        message: T,
    ) -> Result<(GatewayControlClient<Channel>, Request<T>), ManagementChannelError> {
        let (channel, request) = self.prepare_rpc(message).await?;
        Ok((control_client(channel), request))
    }

    /// Internal service clients reuse this exact projected trust/token path and connection.
    pub(crate) async fn prepare_rpc<T>(
        &self,
        message: T,
    ) -> Result<(Channel, Request<T>), ManagementChannelError> {
        tokio::time::timeout(self.inner.timeout, self.prepare_inner(message))
            .await
            .map_err(|_| ManagementChannelError::Timeout)?
    }

    async fn prepare_inner<T>(
        &self,
        message: T,
    ) -> Result<(Channel, Request<T>), ManagementChannelError> {
        // Serialize file reads with replacement of the cached channel. A delayed
        // concurrent reader must never restore an earlier trust generation.
        let mut connection = self.inner.connection.lock().await;
        let ca_bundle = match tokio::fs::read(&self.inner.ca_path).await {
            Ok(ca_bundle) => ca_bundle,
            Err(_) => {
                *connection = None;
                return Err(ManagementChannelError::TrustBundleRead);
            }
        };
        let trust_changed = connection
            .as_ref()
            .is_none_or(|cached| cached.ca_bundle != ca_bundle);
        if trust_changed {
            // Retiring old roots also retires their live HTTP/2 connection before
            // validating the replacement, including an invalid replacement.
            *connection = None;
            let channel = self
                .endpoint(&ca_bundle)?
                .connect()
                .await
                .map_err(|_| ManagementChannelError::Connect)?;
            *connection = Some(TrustedConnection { ca_bundle, channel });
        }
        let token = Zeroizing::new(
            tokio::fs::read_to_string(&self.inner.token_path)
                .await
                .map_err(|_| ManagementChannelError::TokenRead)?,
        );
        let authorization = token_metadata(&token)?;
        let channel = connection
            .as_ref()
            .expect("connected above")
            .channel
            .clone();
        drop(connection);
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", authorization);
        request.set_timeout(self.inner.timeout);
        Ok((channel, request))
    }

    fn endpoint(&self, ca_bundle: &[u8]) -> Result<Endpoint, ManagementChannelError> {
        validate_ca_bundle(ca_bundle)?;
        let tls = ClientTlsConfig::new()
            .domain_name(&self.inner.service_dns)
            .ca_certificate(Certificate::from_pem(ca_bundle))
            .timeout(self.inner.timeout);
        Endpoint::from(self.inner.origin.as_uri().clone())
            .connect_timeout(self.inner.timeout)
            .timeout(self.inner.timeout)
            .tls_config(tls)
            .map_err(|_| ManagementChannelError::TrustBundleInvalid)
    }
}

fn control_client(channel: Channel) -> GatewayControlClient<Channel> {
    // The protocol has no 4 MiB bundle ceiling. Full snapshots must remain
    // installable as published configuration grows beyond tonic's default.
    GatewayControlClient::new(channel).max_decoding_message_size(usize::MAX)
}

fn validate_ca_bundle(bundle: &[u8]) -> Result<(), ManagementChannelError> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(bundle) {
        roots
            .add(certificate.map_err(|_| ManagementChannelError::TrustBundleInvalid)?)
            .map_err(|_| ManagementChannelError::TrustBundleInvalid)?;
    }
    if roots.is_empty() {
        return Err(ManagementChannelError::TrustBundleInvalid);
    }
    Ok(())
}

#[cfg(all(test, feature = "e2e-test-control"))]
mod tls_tests;

fn token_metadata(token: &str) -> Result<MetadataValue<Ascii>, ManagementChannelError> {
    let token = token.trim_end_matches(['\r', '\n']);
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ManagementChannelError::TokenInvalid);
    }
    let bearer = Zeroizing::new(format!("Bearer {token}"));
    let mut metadata = bearer
        .parse::<MetadataValue<Ascii>>()
        .map_err(|_| ManagementChannelError::TokenInvalid)?;
    metadata.set_sensitive(true);
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &[u8] = include_bytes!("channel/fixtures/root.pem");
    const OTHER_ROOT: &[u8] = include_bytes!("channel/fixtures/other-root.pem");

    #[test]
    fn checks_every_root_and_rejects_an_empty_or_damaged_trust_bundle() {
        validate_ca_bundle(ROOT).unwrap();
        let mut both = ROOT.to_vec();
        both.extend_from_slice(OTHER_ROOT);
        validate_ca_bundle(&both).unwrap();
        both.extend_from_slice(b"\n-----BEGIN CERTIFICATE-----\ninvalid\n");
        assert!(validate_ca_bundle(&both).is_err());
        assert!(validate_ca_bundle(b"").is_err());
        assert!(validate_ca_bundle(b"not a certificate").is_err());
        assert!(
            validate_ca_bundle(b"-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----")
                .is_err()
        );
    }

    #[test]
    fn rejects_non_dns_targets_and_zero_deadlines() {
        for origin in ["https://127.0.0.1", "https://[::1]"] {
            assert!(
                ManagementChannel::new(
                    origin.parse().unwrap(),
                    "ca.pem".into(),
                    "token".into(),
                    Duration::from_secs(5),
                )
                .is_err()
            );
        }
        assert!(
            ManagementChannel::new(
                "https://management.ns.svc".parse().unwrap(),
                "ca.pem".into(),
                "token".into(),
                Duration::ZERO,
            )
            .is_err()
        );
    }

    #[test]
    fn token_metadata_accepts_projected_newline_and_rejects_malformed_values() {
        let value = token_metadata("short.lived.token\n").unwrap();
        assert_eq!(value.to_str().unwrap(), "Bearer short.lived.token");
        assert!(value.is_sensitive());
        for token in ["", "\n", "with spaces", "line\nbreak", "\0", "非ASCII"] {
            assert!(token_metadata(token).is_err());
        }
    }
}
