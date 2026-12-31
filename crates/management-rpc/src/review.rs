//! Kubernetes authentication with explicitly bounded positive-decision caching. The API server verifies the token's issuer,
//! signature, expiry, audience and object binding. Only its authenticated response
//! supplies workload authority; unverified JWT claims are never identity input.

mod cache;
pub(crate) use cache::CacheKey;
pub use cache::KubeReviewCacheConfig;
use cache::{CachedBearer, Lookup, PositiveCache, cache_key};

use std::{
    collections::BTreeMap,
    io::Cursor,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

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
/// When authenticated through a dynamic multi-workspace `AuthBoundary`,
/// `workspace_id` and `binding_generation` carry the server-resolved active binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkloadIdentity {
    pub namespace: String,
    pub service_account: String,
    pub pod_name: String,
    pub pod_uid: String,
    pub workspace_id: Option<String>,
    pub binding_generation: u64,
}

pub(crate) enum ProcessEpochValidation {
    Unchecked,
    Bounded,
    Portable,
}

impl WorkloadIdentity {
    pub(crate) fn matches_instance(
        &self,
        instance: &InstanceIdentity,
        epoch: ProcessEpochValidation,
    ) -> bool {
        self.namespace == instance.namespace
            && self.service_account == instance.service_account
            && self.pod_name == instance.pod_name
            && self.pod_uid == instance.pod_uid
            && match epoch {
                ProcessEpochValidation::Unchecked => true,
                ProcessEpochValidation::Bounded | ProcessEpochValidation::Portable => {
                    !instance.process_epoch.is_empty()
                        && instance.process_epoch.len() <= 256
                        && (matches!(epoch, ProcessEpochValidation::Bounded)
                            || !instance.process_epoch.chars().any(|character| {
                                character.is_control() || character.is_whitespace()
                            }))
                }
            }
    }
}

pub struct KubeReviewConfig {
    /// HTTPS origin of kube-apiserver, for example https://kubernetes.default.svc.
    pub api_server: String,
    /// Cluster trust bundle. Public/system trust roots are excluded.
    pub ca_pem: Vec<u8>,
    /// Management SA's projected token; refresh policy is local to the reviewer.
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

/// Owns reusable HTTPS transport and a bounded cache of API-verified Pod identities.
pub struct KubeTokenReviewer {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    bearer_token_file: PathBuf,
    cache_config: KubeReviewCacheConfig,
    positive: RwLock<PositiveCache>,
    management_token: tokio::sync::Mutex<Option<CachedBearer>>,
}

impl KubeTokenReviewer {
    /// Preserve the original per-call admission contract for library embeddings.
    pub fn new(config: KubeReviewConfig) -> Result<Self, ReviewError> {
        Self::new_with_cache(config, KubeReviewCacheConfig::disabled())
    }

    pub fn new_with_cache(
        config: KubeReviewConfig,
        cache_config: KubeReviewCacheConfig,
    ) -> Result<Self, ReviewError> {
        cache_config.validate()?;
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
            cache_config,
            positive: RwLock::default(),
            management_token: tokio::sync::Mutex::new(None),
        })
    }

    pub(crate) fn decision_key(
        &self,
        token: &str,
        allowed: &AllowedServiceAccount,
        binding_generation: u64,
        claimed: Option<&InstanceIdentity>,
    ) -> Result<Option<CacheKey>, Status> {
        if !valid_bearer(token) {
            return Err(Status::unauthenticated("invalid workload bearer token"));
        }
        Ok((self.cache_config.positive_ttl_ms > 0)
            .then(|| cache_key(token, allowed, binding_generation, claimed))
            .flatten())
    }

    /// The caller bounds this entire future by the shorter review/RPC deadline.
    /// Dropping it cancels local HTTP/body waiting. It spawns no review task and
    /// never dispatches business work, including after an API response arrives.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn authenticate(
        &self,
        token: &str,
        allowed: &AllowedServiceAccount,
        bound_workspace: Option<&str>,
        binding_generation: u64,
        claimed: Option<&InstanceIdentity>,
        key: Option<CacheKey>,
        deadline: tokio::time::Instant,
    ) -> Result<Arc<WorkloadIdentity>, Status> {
        // A review may have completed while we waited for a permit.
        if let Some(identity) = key.and_then(|key| self.cached_identity(&key)) {
            return Ok(identity);
        }
        let started = Instant::now();
        let result = self
            .review_token(token, allowed, claimed)
            .await
            .map(|mut identity| {
                identity.workspace_id = bound_workspace.map(str::to_owned);
                identity.binding_generation = binding_generation;
                Arc::new(identity)
            });
        if let Some(key) = key {
            let mut cache = self
                .positive
                .write()
                .unwrap_or_else(|error| error.into_inner());
            match &result {
                Ok(identity)
                    if self.cache_config.positive_ttl_ms > 0
                        && tokio::time::Instant::now() < deadline =>
                {
                    cache.insert(
                        key,
                        Arc::clone(identity),
                        started + Duration::from_millis(self.cache_config.positive_ttl_ms),
                        Instant::now(),
                        self.cache_config.capacity,
                    );
                }
                _ => cache.remove(&key),
            }
        }
        result
    }

    pub(crate) fn cached_identity(&self, key: &CacheKey) -> Option<Arc<WorkloadIdentity>> {
        let now = Instant::now();
        let lookup = self
            .positive
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .peek(key, now);
        match lookup {
            Lookup::Hit(identity) => Some(identity),
            Lookup::Miss => None,
            Lookup::Expired => {
                self.positive
                    .write()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove_if_expired(key, now);
                None
            }
        }
    }

    async fn review_token(
        &self,
        token: &str,
        allowed: &AllowedServiceAccount,
        claimed: Option<&InstanceIdentity>,
    ) -> Result<WorkloadIdentity, Status> {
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
            if matches!(response.status().as_u16(), 401 | 403) {
                *self.management_token.lock().await = None;
            }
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

    async fn management_bearer(&self) -> Result<Arc<Zeroizing<String>>, Status> {
        if self.cache_config.bearer_refresh_ms == 0 {
            return self.read_management_bearer().await.map(Arc::new);
        }
        let mut cached = self.management_token.lock().await;
        let now = Instant::now();
        if let Some(token) = cached.as_ref().filter(|token| now < token.expires) {
            return Ok(token.value.clone());
        }
        // Failed refreshes cannot fall back to a retained credential or get cached.
        *cached = None;
        let bearer = Arc::new(self.read_management_bearer().await?);
        if self.cache_config.bearer_refresh_ms > 0 {
            *cached = Some(CachedBearer {
                value: bearer.clone(),
                expires: now + Duration::from_millis(self.cache_config.bearer_refresh_ms),
            });
        }
        Ok(bearer)
    }

    async fn read_management_bearer(&self) -> Result<Zeroizing<String>, Status> {
        let file = tokio::fs::File::open(&self.bearer_token_file)
            .await
            .map_err(|_| unavailable())?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(4096));
        file.take((MAX_TOKEN_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| unavailable())?;
        if bytes.len() > MAX_TOKEN_BYTES {
            return Err(unavailable());
        }
        let bearer = std::str::from_utf8(&bytes)
            .map_err(|_| unavailable())?
            .trim();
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
    let identity = WorkloadIdentity {
        namespace: allowed.namespace.clone(),
        service_account: allowed.service_account.clone(),
        pod_name: pod_name.to_owned(),
        pod_uid: pod_uid.to_owned(),
        workspace_id: None,
        binding_generation: 0,
    };
    if !identity.matches_instance(claimed, ProcessEpochValidation::Unchecked) {
        return Err(Status::permission_denied("workload identity mismatch"));
    }
    Ok(identity)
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
        reviewer_with_cache(path, KubeReviewCacheConfig::disabled())
    }

    fn reviewer_with_cache(path: PathBuf, cache: KubeReviewCacheConfig) -> KubeTokenReviewer {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        KubeTokenReviewer::new_with_cache(
            KubeReviewConfig {
                api_server: "https://kubernetes.default.svc".to_owned(),
                ca_pem: certified.cert.pem().into_bytes(),
                bearer_token_file: path,
            },
            cache,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn bearer_cache_reuses_only_within_its_refresh_window_and_never_keeps_a_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token");
        let reviewer = reviewer_with_cache(path.clone(), KubeReviewCacheConfig::default());
        std::fs::write(&path, "original-token").unwrap();
        let first = reviewer.management_bearer().await.unwrap();
        std::fs::write(&path, "rotated-token").unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &reviewer.management_bearer().await.unwrap()
        ));
        reviewer
            .management_token
            .lock()
            .await
            .as_mut()
            .unwrap()
            .expires = Instant::now();
        assert_eq!(
            reviewer.management_bearer().await.unwrap().as_str(),
            "rotated-token"
        );
        reviewer
            .management_token
            .lock()
            .await
            .as_mut()
            .unwrap()
            .expires = Instant::now();
        std::fs::remove_file(&path).unwrap();
        assert!(reviewer.management_bearer().await.is_err());
        assert!(reviewer.management_token.lock().await.is_none());
        std::fs::write(&path, "restored-token").unwrap();
        assert_eq!(
            reviewer.management_bearer().await.unwrap().as_str(),
            "restored-token"
        );
    }

    #[tokio::test]
    async fn management_bearer_is_zeroizing_trimmed_and_reopened() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token");
        let reviewer = reviewer(path.clone());
        std::fs::write(&path, b" test-token\r\n").unwrap();
        let bearer: Arc<Zeroizing<String>> = reviewer.management_bearer().await.unwrap();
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
