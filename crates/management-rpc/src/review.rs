//! Per-call Kubernetes authentication. The API server verifies the token's issuer,
//! signature, expiry, audience and object binding. Only its authenticated response
//! supplies workload authority; unverified JWT claims are never identity input.

use std::{collections::BTreeMap, io::Cursor, path::PathBuf, sync::Arc};

use hiroute_control_protocol::v1::InstanceIdentity;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tonic::Status;
use zeroize::Zeroizing;

pub const AUDIENCE: &str = "hiroute-control-v1";
const MAX_TOKEN_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const POD_NAME: &str = "authentication.kubernetes.io/pod-name";
const POD_UID: &str = "authentication.kubernetes.io/pod-uid";

/// The single Gateway service account this management listener admits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AllowedServiceAccount {
    pub namespace: String,
    pub service_account: String,
}

/// Identity established by TokenReview and bound to the request's declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkloadIdentity {
    pub namespace: String,
    pub service_account: String,
    pub pod_name: String,
    pub pod_uid: String,
}

pub struct KubeReviewConfig {
    /// HTTPS origin of kube-apiserver, for example https://kubernetes.default.svc.
    pub api_server: String,
    /// Cluster trust bundle. Public/system trust roots are excluded.
    pub ca_pem: Vec<u8>,
    /// Management SA's projected token, reopened for every TokenReview.
    pub bearer_token_file: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    #[error("invalid Kubernetes TokenReview configuration")]
    Configuration,
    #[error("invalid Kubernetes TokenReview trust bundle")]
    Trust,
    #[error("cannot construct Kubernetes TokenReview client")]
    Client,
}

/// Owns reusable HTTP transport, never a cached authentication decision.
pub struct KubeTokenReviewer {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    bearer_token_file: PathBuf,
}

impl KubeTokenReviewer {
    pub fn new(config: KubeReviewConfig) -> Result<Self, ReviewError> {
        let mut endpoint =
            reqwest::Url::parse(&config.api_server).map_err(|_| ReviewError::Configuration)?;
        if endpoint.scheme() != "https"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
            || config.bearer_token_file.as_os_str().is_empty()
        {
            return Err(ReviewError::Configuration);
        }
        endpoint.set_path("/apis/authentication.k8s.io/v1/tokenreviews");
        let certificates = rustls_pemfile::certs(&mut Cursor::new(config.ca_pem))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ReviewError::Trust)?;
        if certificates.is_empty() {
            return Err(ReviewError::Trust);
        }
        let mut roots = rustls::RootCertStore::empty();
        for certificate in certificates {
            roots.add(certificate).map_err(|_| ReviewError::Trust)?;
        }
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| ReviewError::Trust)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| ReviewError::Client)?;
        Ok(Self {
            client,
            endpoint,
            bearer_token_file: config.bearer_token_file,
        })
    }

    /// The caller bounds this entire future by the shorter review/RPC deadline.
    /// Dropping it cancels local HTTP/body waiting. It spawns no review task and
    /// never dispatches business work, including after an API response arrives.
    pub(crate) async fn authenticate(
        &self,
        token: &str,
        allowed: &AllowedServiceAccount,
        claimed: Option<&InstanceIdentity>,
    ) -> Result<WorkloadIdentity, Status> {
        if !valid_bearer(token) {
            return Err(Status::unauthenticated("invalid workload bearer token"));
        }
        let bearer = self.management_bearer().await?;
        let request = ReviewRequest {
            api_version: "authentication.k8s.io/v1",
            kind: "TokenReview",
            spec: ReviewSpec {
                token,
                audiences: [AUDIENCE],
            },
        };
        let request = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(bearer.as_str())
            .json(&request);
        drop(bearer);
        let mut response = request.send().await.map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(unavailable());
            }
            body.extend_from_slice(&chunk);
        }
        let response: ReviewResponse = serde_json::from_slice(&body).map_err(|_| unavailable())?;
        validate_review(response, allowed, claimed)
    }

    async fn management_bearer(&self) -> Result<Zeroizing<String>, Status> {
        let file = tokio::fs::File::open(&self.bearer_token_file)
            .await
            .map_err(|_| unavailable())?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_TOKEN_BYTES + 1));
        file.take((MAX_TOKEN_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| unavailable())?;
        if bytes.len() > MAX_TOKEN_BYTES {
            return Err(unavailable());
        }
        let bearer = std::str::from_utf8(&bytes).map_err(|_| unavailable())?;
        let bearer = bearer.trim();
        if !valid_bearer(bearer) {
            return Err(unavailable());
        }
        Ok(Zeroizing::new(bearer.to_owned()))
    }
}

fn unavailable() -> Status {
    Status::unavailable("Kubernetes TokenReview unavailable")
}

fn valid_bearer(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewRequest<'a> {
    api_version: &'static str,
    kind: &'static str,
    spec: ReviewSpec<'a>,
}

#[derive(Serialize)]
struct ReviewSpec<'a> {
    token: &'a str,
    audiences: [&'static str; 1],
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewResponse {
    api_version: String,
    kind: String,
    status: ReviewStatus,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReviewStatus {
    authenticated: bool,
    audiences: Vec<String>,
    user: ReviewUser,
    error: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReviewUser {
    username: String,
    extra: BTreeMap<String, Vec<String>>,
}

fn validate_review(
    response: ReviewResponse,
    allowed: &AllowedServiceAccount,
    claimed: Option<&InstanceIdentity>,
) -> Result<WorkloadIdentity, Status> {
    if response.api_version != "authentication.k8s.io/v1" || response.kind != "TokenReview" {
        return Err(unavailable());
    }
    let status = response.status;
    if !status.authenticated
        || !status.error.is_empty()
        || !status.audiences.iter().any(|audience| audience == AUDIENCE)
    {
        return Err(Status::unauthenticated("workload token rejected"));
    }
    let expected = format!(
        "system:serviceaccount:{}:{}",
        allowed.namespace, allowed.service_account
    );
    if allowed.namespace.is_empty()
        || allowed.service_account.is_empty()
        || status.user.username != expected
    {
        return Err(Status::permission_denied(
            "Gateway service account rejected",
        ));
    }
    let pod_name = pod_extra(&status.user.extra, POD_NAME)?;
    let pod_uid = pod_extra(&status.user.extra, POD_UID)?;
    let claimed = claimed.ok_or_else(|| Status::unauthenticated("workload identity required"))?;
    if claimed.namespace != allowed.namespace
        || claimed.service_account != allowed.service_account
        || claimed.pod_name != pod_name
        || claimed.pod_uid != pod_uid
    {
        return Err(Status::permission_denied("workload identity mismatch"));
    }
    Ok(WorkloadIdentity {
        namespace: allowed.namespace.clone(),
        service_account: allowed.service_account.clone(),
        pod_name: pod_name.to_owned(),
        pod_uid: pod_uid.to_owned(),
    })
}

fn pod_extra<'a>(extras: &'a BTreeMap<String, Vec<String>>, key: &str) -> Result<&'a str, Status> {
    match extras.get(key).map(Vec::as_slice) {
        Some([value]) if !value.is_empty() => Ok(value),
        _ => Err(Status::unauthenticated(
            "TokenReview requires singleton bound Pod name and UID extras",
        )),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mounted_token_tests {
    use super::*;

    fn reviewer(path: PathBuf) -> KubeTokenReviewer {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        KubeTokenReviewer::new(KubeReviewConfig {
            api_server: "https://kubernetes.default.svc".to_owned(),
            ca_pem: certified.cert.pem().into_bytes(),
            bearer_token_file: path,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn management_bearer_is_zeroizing_trimmed_and_reopened() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token");
        let reviewer = reviewer(path.clone());
        std::fs::write(&path, b" test-token\r\n").unwrap();
        let bearer: Zeroizing<String> = reviewer.management_bearer().await.unwrap();
        assert_eq!(bearer.as_str(), "test-token");
        std::fs::write(&path, b"rotated-token").unwrap();
        assert_eq!(
            reviewer.management_bearer().await.unwrap().as_str(),
            "rotated-token"
        );
    }

    #[tokio::test]
    async fn management_bearer_rejects_invalid_oversized_and_missing_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token");
        let reviewer = reviewer(path.clone());
        for invalid in [b"".as_slice(), b"\xff", b"a\0b", b"a\nb", b"a b"] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(
                reviewer.management_bearer().await.unwrap_err().code(),
                tonic::Code::Unavailable
            );
        }
        std::fs::write(&path, vec![b'a'; MAX_TOKEN_BYTES]).unwrap();
        assert_eq!(
            reviewer.management_bearer().await.unwrap().len(),
            MAX_TOKEN_BYTES
        );
        std::fs::write(&path, vec![b'a'; MAX_TOKEN_BYTES + 1]).unwrap();
        assert_eq!(
            reviewer.management_bearer().await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            reviewer.management_bearer().await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
    }
}
