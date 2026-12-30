//! Shared management transport with metadata-validated projected credentials.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hiroute_control_protocol::bundles::MAX_CONTROL_RESPONSE_BYTES;
use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use tokio::sync::RwLock;
use tonic::Request;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use zeroize::Zeroizing;

use super::ControlPlaneOrigin;

mod credentials;
use credentials::{CachedToken, CredentialStamp};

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
    connection: RwLock<Option<TrustedConnection>>,
}

struct TrustedConnection {
    ca_bundle: Vec<u8>,
    channel: Channel,
    ca_stamp: Option<CredentialStamp>,
    token: Option<CachedToken>,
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
                connection: RwLock::new(None),
            }),
        })
    }

    /// Preparation and the RPC each have their own timeout budget.
    pub(super) fn sync_timeout_budget(&self) -> Duration {
        self.inner.timeout.saturating_mul(2)
    }

    /// Checks both paths so projected-volume symlink replacement is visible.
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
        let (ca_stamp, token_stamp) = tokio::join!(
            CredentialStamp::read(&self.inner.ca_path),
            CredentialStamp::read(&self.inner.token_path),
        );
        if let (Ok(ca_stamp), Ok(token_stamp)) = (&ca_stamp, &token_stamp) {
            let connection = self.inner.connection.read().await;
            if let Some(cached) = connection.as_ref()
                && cached.ca_stamp.as_ref() == Some(ca_stamp)
                && let Some(token) = cached.token.as_ref()
                && token.stamp == *token_stamp
            {
                return Ok((
                    cached.channel.clone(),
                    self.request(message, token.authorization.clone()),
                ));
            }
        }

        // Only a changed credential needs exclusive access. Recheck metadata
        // after acquiring it so a delayed reader cannot restore older trust.
        let mut connection = self.inner.connection.write().await;
        let ca_stamp = match CredentialStamp::read(&self.inner.ca_path).await {
            Ok(stamp) => stamp,
            Err(_) => {
                *connection = None;
                return Err(ManagementChannelError::TrustBundleRead);
            }
        };
        if connection
            .as_ref()
            .is_none_or(|cached| cached.ca_stamp.as_ref() != Some(&ca_stamp))
        {
            let ca_bundle = match tokio::fs::read(&self.inner.ca_path).await {
                Ok(bytes) => bytes,
                Err(_) => {
                    *connection = None;
                    return Err(ManagementChannelError::TrustBundleRead);
                }
            };
            if connection
                .as_ref()
                .is_none_or(|cached| cached.ca_bundle != ca_bundle)
            {
                // Retire the old connection before validating replacement roots.
                *connection = None;
                let channel = self
                    .endpoint(&ca_bundle)?
                    .connect()
                    .await
                    .map_err(|_| ManagementChannelError::Connect)?;
                *connection = Some(TrustedConnection {
                    ca_bundle,
                    channel,
                    ca_stamp: None,
                    token: None,
                });
            }
            connection.as_mut().expect("connected above").ca_stamp = Some(ca_stamp);
        }
        let cached = connection.as_mut().expect("connected above");
        let token_stamp = CredentialStamp::read(&self.inner.token_path)
            .await
            .map_err(|_| ManagementChannelError::TokenRead)?;
        if cached
            .token
            .as_ref()
            .is_none_or(|token| token.stamp != token_stamp)
        {
            let bytes = Zeroizing::new(
                tokio::fs::read_to_string(&self.inner.token_path)
                    .await
                    .map_err(|_| ManagementChannelError::TokenRead)?,
            );
            let authorization = token_metadata(&bytes)?;
            cached.token = Some(CachedToken {
                stamp: token_stamp,
                authorization,
            });
        }
        let authorization = cached
            .token
            .as_ref()
            .expect("loaded above")
            .authorization
            .clone();
        Ok((cached.channel.clone(), self.request(message, authorization)))
    }

    fn request<T>(&self, message: T, authorization: MetadataValue<Ascii>) -> Request<T> {
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", authorization);
        request.set_timeout(self.inner.timeout);
        request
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
    GatewayControlClient::new(channel).max_decoding_message_size(MAX_CONTROL_RESPONSE_BYTES)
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
mod cache_tests;

#[cfg(test)]
mod tests {
    use super::*;

    use std::future::{Ready, ready};
    use std::io;
    use std::task::{Context, Poll};

    use hiroute_control_protocol::v1::gateway_control_server::{
        GatewayControl, GatewayControlServer,
    };
    use hiroute_control_protocol::v1::{
        BundleManifest, ReportUsageBatchRequest, ReportUsageBatchResponse, SnapshotComponent,
        SyncConfigRequest, SyncConfigResponse, sync_config_response::Configuration,
    };
    use hyper_util::rt::TokioIo;
    use tokio::io::DuplexStream;
    use tokio_stream::StreamExt;
    use tonic::codegen::Service;
    use tonic::transport::Server;
    use tonic::{Code, Response, Status};

    const ROOT: &[u8] = include_bytes!("channel/fixtures/root.pem");
    const OTHER_ROOT: &[u8] = include_bytes!("channel/fixtures/other-root.pem");

    struct BundlePeer(usize);

    #[tonic::async_trait]
    impl GatewayControl for BundlePeer {
        async fn sync_config(
            &self,
            _: Request<SyncConfigRequest>,
        ) -> Result<Response<SyncConfigResponse>, Status> {
            Ok(Response::new(SyncConfigResponse {
                configuration: Some(Configuration::FullBundle(BundleManifest {
                    publication: Some(SnapshotComponent {
                        payload: vec![b'x'; self.0],
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
                ..Default::default()
            }))
        }

        async fn report_usage_batch(
            &self,
            _: Request<ReportUsageBatchRequest>,
        ) -> Result<Response<ReportUsageBatchResponse>, Status> {
            Err(Status::unimplemented("fixture serves only SyncConfig"))
        }
    }

    struct MemoryConnector(Option<DuplexStream>);

    impl Service<http::Uri> for MemoryConnector {
        type Response = TokioIo<DuplexStream>;
        type Error = io::Error;
        type Future = Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: http::Uri) -> Self::Future {
            ready(
                self.0
                    .take()
                    .map(TokioIo::new)
                    .ok_or_else(|| io::Error::other("memory connection already used")),
            )
        }
    }

    async fn sync_response(payload_bytes: usize) -> Result<SyncConfigResponse, Status> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let incoming =
            tokio_stream::once(Ok::<_, io::Error>(server)).chain(tokio_stream::pending());
        let server = tokio::spawn(
            Server::builder()
                .add_service(GatewayControlServer::new(BundlePeer(payload_bytes)))
                .serve_with_incoming(incoming),
        );
        let deadline = Duration::from_secs(15);
        let channel = Endpoint::from_static("http://management.test")
            .connect_timeout(deadline)
            .connect_with_connector(MemoryConnector(Some(client)))
            .await
            .unwrap();
        let mut client = control_client(channel);
        let response =
            tokio::time::timeout(deadline, client.sync_config(SyncConfigRequest::default())).await;
        server.abort();
        response
            .expect("SyncConfig response timed out")
            .map(Response::into_inner)
    }

    #[tokio::test]
    async fn accepts_sync_response_above_tonics_default_decode_limit() {
        const PAYLOAD_BYTES: usize = 5 * 1024 * 1024;
        let response = sync_response(PAYLOAD_BYTES).await.unwrap();
        let Some(Configuration::FullBundle(bundle)) = response.configuration else {
            panic!("expected a full bundle");
        };
        let payload = bundle.publication.unwrap().payload;
        assert_eq!(payload.len(), PAYLOAD_BYTES);
        assert!(payload.iter().all(|&byte| byte == b'x'));
    }

    #[tokio::test]
    async fn rejects_sync_response_above_gateway_decode_limit() {
        // The protobuf envelope puts this response over the per-message limit.
        let Err(status) = sync_response(MAX_CONTROL_RESPONSE_BYTES).await else {
            panic!("oversized response decoded successfully");
        };
        assert_eq!(status.code(), Code::OutOfRange);
        assert!(
            status
                .message()
                .contains("decoded message length too large")
        );
    }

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
