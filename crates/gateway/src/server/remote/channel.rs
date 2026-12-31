//! Shared node-enrollment and mutual-TLS transport for every management producer.
use super::ControlPlaneOrigin;
use hiroute_control_protocol::{
    bundles::MAX_CONTROL_RESPONSE_BYTES,
    v1::{
        EnrollNodeRequest, NodeCertificate, RenewNodeRequest,
        gateway_control_client::GatewayControlClient, node_enrollment_client::NodeEnrollmentClient,
    },
};
use hiroute_domain::WorkspaceId;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::RwLock;
use tonic::{
    Request,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity},
};
use zeroize::Zeroizing;
mod credentials;
mod identity;
use credentials::CredentialStamp;
use identity::{IdentityDirectory, NodeKey, SavedIdentity};

#[derive(Clone)]
pub struct ManagementChannel {
    inner: Arc<ManagementTransport>,
}
struct ManagementTransport {
    origin: ControlPlaneOrigin,
    server_name: String,
    ca_path: PathBuf,
    join_token_path: PathBuf,
    identity_directory: Option<IdentityDirectory>,
    timeout: Duration,
    state: RwLock<Option<NodeConnection>>,
    expires_at_ms: AtomicU64,
    revoked: AtomicBool,
    started: std::time::Instant,
    valid_until_elapsed_ms: AtomicU64,
}
struct NodeConnection {
    key: NodeKey,
    workspace: Option<WorkspaceId>,
    certificate_pem: Option<String>,
    expires_at_ms: u64,
    renew_at_ms: u64,
    channel: Option<Channel>,
    ca_stamp: Option<CredentialStamp>,
    revoked: bool,
}

/// Readiness observes the same certificate lifetime used by all RPC producers.
#[derive(Clone)]
pub struct NodeReadiness {
    pub node_id: String,
    pub workspace_id: String,
    transport: ManagementChannel,
}
impl NodeReadiness {
    pub fn valid(&self) -> bool {
        self.transport.identity_valid()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManagementChannelError {
    #[error("management origin has an invalid TLS host")]
    ServiceDns,
    #[error("management RPC timeout must be nonzero")]
    TimeoutConfiguration,
    #[error("management CA bundle could not be read")]
    TrustBundleRead,
    #[error("management CA bundle is invalid")]
    TrustBundleInvalid,
    #[error("gateway registration credential could not be read")]
    TokenRead,
    #[error("gateway registration credential is invalid")]
    TokenInvalid,
    #[error("management TLS connection failed")]
    Connect,
    #[error("management transport preparation timed out")]
    Timeout,
    #[error("gateway node identity is invalid")]
    IdentityInvalid,
    #[error("gateway node identity directory is unavailable")]
    IdentityStorage,
    #[error("gateway node identity directory is already in use")]
    IdentityInUse,
    #[error("gateway node certificate expired; authorize this node again")]
    Expired,
    #[error("gateway node authorization was revoked")]
    Revoked,
    #[error("gateway workspace does not match its authorized identity")]
    Workspace,
    #[error("management node registration failed ({0})")]
    Enrollment(tonic::Code),
}

impl ManagementChannel {
    pub fn new(
        origin: ControlPlaneOrigin,
        ca_path: PathBuf,
        join_token_path: PathBuf,
        timeout: Duration,
    ) -> Result<Self, ManagementChannelError> {
        let server_name = origin
            .as_uri()
            .host()
            .ok_or(ManagementChannelError::ServiceDns)?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_owned();
        ServerName::try_from(server_name.as_str())
            .map_err(|_| ManagementChannelError::ServiceDns)?;
        if timeout.is_zero() {
            return Err(ManagementChannelError::TimeoutConfiguration);
        }
        Ok(Self {
            inner: Arc::new(ManagementTransport {
                origin,
                server_name,
                ca_path,
                join_token_path,
                identity_directory: None,
                timeout,
                state: RwLock::new(None),
                expires_at_ms: AtomicU64::new(0),
                revoked: AtomicBool::new(false),
                started: std::time::Instant::now(),
                valid_until_elapsed_ms: AtomicU64::new(0),
            }),
        })
    }

    pub fn with_identity_directory(
        mut self,
        path: PathBuf,
    ) -> Result<Self, ManagementChannelError> {
        Arc::get_mut(&mut self.inner)
            .ok_or(ManagementChannelError::IdentityInUse)?
            .identity_directory = Some(IdentityDirectory::open(&path)?);
        Ok(self)
    }

    /// The server response determines both node identity and workspace. The optional
    /// deployment value is only a consistency check and never grants access.
    pub async fn initialize(
        &self,
        expected_workspace: Option<&str>,
    ) -> Result<(String, WorkspaceId), ManagementChannelError> {
        if self.inner.revoked.load(Ordering::Acquire) {
            return Err(ManagementChannelError::Revoked);
        }
        if let Some(expected) = expected_workspace {
            WorkspaceId::parse(expected).map_err(|_| ManagementChannelError::Workspace)?;
        }
        for attempt in 0..3 {
            let result = tokio::time::timeout(
                self.inner.timeout.saturating_mul(3),
                self.initialize_inner(expected_workspace),
            )
            .await
            .map_err(|_| ManagementChannelError::Timeout)
            .and_then(|r| r);
            let retryable = matches!(
                &result,
                Err(ManagementChannelError::Connect | ManagementChannelError::Timeout)
                    | Err(ManagementChannelError::Enrollment(
                        tonic::Code::Unavailable
                            | tonic::Code::DeadlineExceeded
                            | tonic::Code::ResourceExhausted
                    ))
            );
            if !retryable || attempt == 2 {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(250 * (attempt + 1))).await;
        }
        unreachable!("bounded initialization retries")
    }

    async fn initialize_inner(
        &self,
        expected: Option<&str>,
    ) -> Result<(String, WorkspaceId), ManagementChannelError> {
        let mut state = self.inner.state.write().await;
        if state.is_none() {
            *state = Some(self.load_identity()?);
        }
        let node = state.as_mut().expect("identity loaded");
        if let Some(workspace) = &node.workspace {
            if expected.is_some_and(|value| value != workspace.as_str()) {
                return Err(ManagementChannelError::Workspace);
            }
            if node.expires_at_ms <= now_ms() {
                return Err(ManagementChannelError::Expired);
            }
        }
        let roots = self.read_roots().await?;
        if node.workspace.is_none() {
            // Persist the generated key before consuming a registration slot. A
            // restart can retry the same public key if the response was lost.
            self.persist(node)?;
            let token = read_join_token(&self.inner.join_token_path).await?;
            let channel = self
                .endpoint(&roots, None)?
                .connect()
                .await
                .map_err(|_| ManagementChannelError::Connect)?;
            let response = NodeEnrollmentClient::new(channel)
                .max_decoding_message_size(64 * 1024)
                .enroll(self.request(EnrollNodeRequest {
                    join_token: token.to_string(),
                    csr_der: node.key.csr_der.clone(),
                    expected_workspace: expected.unwrap_or_default().to_owned(),
                }))
                .await
                .map_err(|e| ManagementChannelError::Enrollment(e.code()))?
                .into_inner();
            accept_certificate(node, response, expected)?;
            self.persist(node)?;
        }
        let channel = self
            .endpoint(&roots, Some(node))?
            .connect()
            .await
            .map_err(|_| ManagementChannelError::Connect)?;
        node.channel = Some(channel);
        node.ca_stamp = CredentialStamp::read(&self.inner.ca_path).await.ok();
        self.accept_lifetime(node.expires_at_ms);
        Ok((
            node.key.node_id.clone(),
            node.workspace
                .clone()
                .ok_or(ManagementChannelError::IdentityInvalid)?,
        ))
    }

    pub fn readiness(&self, node_id: &str, workspace_id: &str) -> NodeReadiness {
        NodeReadiness {
            node_id: node_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            transport: self.clone(),
        }
    }

    pub(super) fn sync_timeout_budget(&self) -> Duration {
        self.inner.timeout.saturating_mul(2)
    }
    pub async fn prepare<T>(
        &self,
        message: T,
    ) -> Result<(GatewayControlClient<Channel>, Request<T>), ManagementChannelError> {
        let (channel, request) = self.prepare_rpc(message).await?;
        Ok((control_client(channel), request))
    }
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
        if self.inner.revoked.load(Ordering::Acquire) {
            return Err(ManagementChannelError::Revoked);
        }
        let stamp = CredentialStamp::read(&self.inner.ca_path)
            .await
            .map_err(|_| ManagementChannelError::TrustBundleRead)?;
        {
            let state = self.inner.state.read().await;
            if let Some(node) = state.as_ref() {
                if node.revoked {
                    return Err(ManagementChannelError::Revoked);
                }
                if node.expires_at_ms <= now_ms() || !self.identity_valid() {
                    self.inner.expires_at_ms.store(0, Ordering::Release);
                    return Err(ManagementChannelError::Expired);
                }
                if now_ms() < node.renew_at_ms
                    && node.ca_stamp.as_ref() == Some(&stamp)
                    && let Some(channel) = &node.channel
                {
                    return Ok((channel.clone(), self.request(message)));
                }
            }
        }
        let mut state = self.inner.state.write().await;
        let node = state
            .as_mut()
            .ok_or(ManagementChannelError::IdentityInvalid)?;
        if node.revoked {
            return Err(ManagementChannelError::Revoked);
        }
        if node.expires_at_ms <= now_ms() || !self.identity_valid() {
            self.inner.expires_at_ms.store(0, Ordering::Release);
            return Err(ManagementChannelError::Expired);
        }
        let roots = self.read_roots().await?;
        if node.ca_stamp.as_ref() != Some(&stamp) || node.channel.is_none() {
            node.channel = None;
            node.channel = Some(
                self.endpoint(&roots, Some(node))?
                    .connect()
                    .await
                    .map_err(|_| ManagementChannelError::Connect)?,
            );
            node.ca_stamp = Some(stamp);
        }
        if now_ms() >= node.renew_at_ms {
            let channel = node
                .channel
                .clone()
                .ok_or(ManagementChannelError::Connect)?;
            match NodeEnrollmentClient::new(channel)
                .max_decoding_message_size(64 * 1024)
                .renew(self.request(RenewNodeRequest {
                    csr_der: node.key.csr_der.clone(),
                }))
                .await
            {
                Ok(response) => {
                    let expected = node.workspace.as_ref().map(ToString::to_string);
                    accept_certificate(node, response.into_inner(), expected.as_deref())?;
                    self.accept_lifetime(node.expires_at_ms);
                    self.persist(node)?;
                    // Drop the old identity connection before installing the renewed leaf.
                    node.channel = None;
                    node.channel = Some(
                        self.endpoint(&roots, Some(node))?
                            .connect()
                            .await
                            .map_err(|_| ManagementChannelError::Connect)?,
                    );
                }
                Err(status)
                    if matches!(
                        status.code(),
                        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
                    ) =>
                {
                    node.revoked = true;
                    node.channel = None;
                    self.inner.expires_at_ms.store(0, Ordering::Release);
                    return Err(ManagementChannelError::Revoked);
                }
                Err(_) => {
                    node.renew_at_ms = now_ms().saturating_add(5_000).min(node.expires_at_ms);
                }
            }
        }
        Ok((
            node.channel
                .clone()
                .ok_or(ManagementChannelError::Connect)?,
            self.request(message),
        ))
    }

    fn accept_lifetime(&self, expires_at_ms: u64) {
        let elapsed = self
            .inner
            .started
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        self.inner.valid_until_elapsed_ms.store(
            elapsed.saturating_add(expires_at_ms.saturating_sub(now_ms())),
            Ordering::Release,
        );
        self.inner
            .expires_at_ms
            .store(expires_at_ms, Ordering::Release);
    }
    fn identity_valid(&self) -> bool {
        !self.inner.revoked.load(Ordering::Acquire)
            && self.inner.expires_at_ms.load(Ordering::Acquire) > now_ms()
            && self.inner.started.elapsed().as_millis()
                < self.inner.valid_until_elapsed_ms.load(Ordering::Acquire) as u128
    }

    pub(crate) fn observe_status(&self, status: &tonic::Status) {
        if status.code() == tonic::Code::Unauthenticated
            || (status.code() == tonic::Code::PermissionDenied
                && status
                    .metadata()
                    .get("hiroute-node-revoked")
                    .is_some_and(|value| value == "1"))
        {
            self.inner.revoked.store(true, Ordering::Release);
            self.inner.expires_at_ms.store(0, Ordering::Release);
        }
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.set_timeout(self.inner.timeout);
        request
    }
    async fn read_roots(&self) -> Result<Vec<u8>, ManagementChannelError> {
        let bytes = tokio::fs::read(&self.inner.ca_path)
            .await
            .map_err(|_| ManagementChannelError::TrustBundleRead)?;
        validate_ca_bundle(&bytes)?;
        Ok(bytes)
    }
    fn endpoint(
        &self,
        roots: &[u8],
        node: Option<&NodeConnection>,
    ) -> Result<Endpoint, ManagementChannelError> {
        validate_ca_bundle(roots)?;
        let mut tls = ClientTlsConfig::new()
            .domain_name(&self.inner.server_name)
            .ca_certificate(Certificate::from_pem(roots))
            .timeout(self.inner.timeout);
        if let Some(node) = node {
            tls = tls.identity(Identity::from_pem(
                node.certificate_pem
                    .as_ref()
                    .ok_or(ManagementChannelError::IdentityInvalid)?,
                Zeroizing::new(node.key.key.serialize_pem()).as_str(),
            ));
        }
        Endpoint::from(self.inner.origin.as_uri().clone())
            .connect_timeout(self.inner.timeout)
            .timeout(self.inner.timeout)
            .tls_config(tls)
            .map_err(|_| ManagementChannelError::TrustBundleInvalid)
    }
    fn load_identity(&self) -> Result<NodeConnection, ManagementChannelError> {
        let saved = self
            .inner
            .identity_directory
            .as_ref()
            .map(IdentityDirectory::load)
            .transpose()?
            .flatten();
        let mut node = NodeConnection {
            key: NodeKey::generate()?,
            workspace: None,
            certificate_pem: None,
            expires_at_ms: 0,
            renew_at_ms: 0,
            channel: None,
            ca_stamp: None,
            revoked: false,
        };
        if let Some(saved) = saved {
            if saved.version != 1 || saved.origin != self.inner.origin.as_uri().to_string() {
                return Err(ManagementChannelError::IdentityInvalid);
            }
            node.key = NodeKey::from_pem(&saved.private_key_pem)?;
            match (
                &saved.workspace_id,
                &saved.certificate_pem,
                saved.expires_at_ms,
            ) {
                (Some(workspace), Some(certificate), Some(expires_at_ms)) => {
                    let response = NodeCertificate {
                        node_id: node.key.node_id.clone(),
                        workspace_id: workspace.clone(),
                        certificate_pem: certificate.clone(),
                        expires_at_ms,
                    };
                    accept_certificate(&mut node, response, None)?;
                }
                (None, None, None) => (),
                _ => return Err(ManagementChannelError::IdentityInvalid),
            }
        }
        Ok(node)
    }
    fn persist(&self, node: &NodeConnection) -> Result<(), ManagementChannelError> {
        if let Some(directory) = &self.inner.identity_directory {
            directory.save(&SavedIdentity {
                version: 1,
                origin: self.inner.origin.as_uri().to_string(),
                private_key_pem: node.key.key.serialize_pem(),
                workspace_id: node.workspace.as_ref().map(ToString::to_string),
                certificate_pem: node.certificate_pem.clone(),
                expires_at_ms: node.workspace.as_ref().map(|_| node.expires_at_ms),
            })?;
        }
        Ok(())
    }
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| d.as_millis().try_into().ok())
        .unwrap_or(u64::MAX)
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
async fn read_join_token(
    path: &std::path::Path,
) -> Result<Zeroizing<String>, ManagementChannelError> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| ManagementChannelError::TokenRead)?;
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(4097)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ManagementChannelError::TokenRead)?;
    if bytes.len() > 4096 {
        return Err(ManagementChannelError::TokenInvalid);
    }
    let token = std::str::from_utf8(&bytes)
        .map_err(|_| ManagementChannelError::TokenInvalid)?
        .trim_end_matches(['\r', '\n']);
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ManagementChannelError::TokenInvalid);
    }
    Ok(Zeroizing::new(token.to_owned()))
}
fn accept_certificate(
    node: &mut NodeConnection,
    response: NodeCertificate,
    expected: Option<&str>,
) -> Result<(), ManagementChannelError> {
    use x509_parser::prelude::FromDer;
    let workspace =
        WorkspaceId::parse(response.workspace_id).map_err(|_| ManagementChannelError::Workspace)?;
    if expected.is_some_and(|value| value != workspace.as_str()) {
        return Err(ManagementChannelError::Workspace);
    }
    if response.node_id != node.key.node_id || response.certificate_pem.len() > 64 * 1024 {
        return Err(ManagementChannelError::IdentityInvalid);
    }
    let leaf = CertificateDer::pem_slice_iter(response.certificate_pem.as_bytes())
        .next()
        .ok_or(ManagementChannelError::IdentityInvalid)?
        .map_err(|_| ManagementChannelError::IdentityInvalid)?;
    let (_, certificate) = x509_parser::certificate::X509Certificate::from_der(leaf.as_ref())
        .map_err(|_| ManagementChannelError::IdentityInvalid)?;
    let expiry = u64::try_from(certificate.validity().not_after.timestamp())
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .ok_or(ManagementChannelError::IdentityInvalid)?;
    if certificate.public_key().raw != node.key.key.public_key_der()
        || response.expires_at_ms != expiry
        || !certificate.validity().is_valid()
    {
        return Err(ManagementChannelError::IdentityInvalid);
    }
    let remaining = expiry
        .checked_sub(now_ms())
        .filter(|&n| n > 5_000)
        .ok_or(ManagementChannelError::Expired)?;
    node.workspace = Some(workspace);
    node.certificate_pem = Some(response.certificate_pem);
    node.expires_at_ms = expiry;
    // Independently generated public keys spread renewal work across the middle
    // fifth of the lifetime without keeping another source of randomness.
    let renewal_percent =
        40 + u64::from(u8::from_str_radix(&node.key.node_id[..2], 16).unwrap_or(0) % 21);
    node.renew_at_ms = now_ms().saturating_add(remaining.saturating_mul(renewal_percent) / 100);
    Ok(())
}

#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "e2e-test-control"))]
mod tls_tests;
