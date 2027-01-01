use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use http::{HeaderMap, HeaderName, HeaderValue, header};
use thiserror::Error;

use super::ExecutionScope;

// The lease API already exposes these types; consumers can implement guards
// without taking a second direct dependency on gateway-core.
pub use hiroute_gateway_core::runtime::attempt::{
    AttemptError as RequestSendError, RequestSendGuard,
};

pub struct CredentialLeaseRequest<'a> {
    /// Frozen routing identity for observations, independent of source membership.
    pub execution_binding_id: &'a str,
    /// Exact original source binding used by the credential authority.
    pub stable_binding_id: &'a str,
    pub credential_ref: &'a str,
    pub credential_destination_ref: &'a str,
    pub excluded_key_ids: &'a [Arc<str>],
    pub connector_runtime: hiroute_domain::ConnectorRuntimeKind,
    pub connector_id: &'a str,
    pub upstream_protocol: crate::server::request_plan::IngressProtocol,
    pub upstream_model_id: &'a str,
    pub native_transport_model: &'a str,
    pub logical_endpoint: &'a str,
    pub operational_target: &'a str,
    pub operational_target_digest: &'a str,
    pub runtime_epoch: Option<u64>,
    pub target_epoch: Option<u64>,
    pub protocol_profile_digest: &'a str,
    pub request_path: &'a str,
    pub authentication: &'a crate::server::core_runtime::profiles::AuthenticationSemantics,
}

pub struct HeaderSecretLeaseRequest<'a> {
    pub secret_ref: &'a str,
    pub header_name: &'a str,
}

/// Opaque authority that may apply credential material but cannot expose it.
pub trait CredentialAuthorizationCapability: Send + Sync {
    fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError>;
}

/// Exact credential lease. The authorization material intentionally has no
/// `Debug`, `Serialize`, or public field representation.
#[derive(Clone)]
pub struct CredentialLease {
    credential_ref: Arc<str>,
    key_id: Arc<str>,
    generation: u64,
    authorization: Arc<dyn CredentialAuthorizationCapability>,
    authorization_header: Option<HeaderName>,
    transport_override: Option<CredentialTransportOverride>,
    spend: Option<Arc<dyn super::AsyncKeySpendAuthority>>,
    send_guard: Option<Arc<dyn hiroute_gateway_core::runtime::attempt::RequestSendGuard>>,
}

/// Request-scoped target supplied by a trusted managed connector authority.
/// Native API credentials cannot use it to redirect a sealed HTTPS target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialTransportOverride {
    address: SocketAddr,
    request_path: Arc<str>,
}

impl CredentialTransportOverride {
    pub fn managed_loopback(
        address: SocketAddr,
        request_path: impl Into<Arc<str>>,
    ) -> Result<Self, CredentialError> {
        let request_path = request_path.into();
        if !address.ip().is_loopback()
            || address.port() == 0
            || !request_path.starts_with('/')
            || request_path.len() < 2
            || request_path.contains(['?', '#'])
        {
            return Err(CredentialError::InvalidLease);
        }
        Ok(Self {
            address,
            request_path,
        })
    }

    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn request_path(&self) -> &str {
        &self.request_path
    }
}

impl CredentialLease {
    pub fn new(
        credential_ref: impl Into<Arc<str>>,
        key_id: impl Into<Arc<str>>,
        generation: u64,
        authorization: impl Into<Arc<str>>,
    ) -> Result<Self, CredentialError> {
        let credential_ref = credential_ref.into();
        let key_id = key_id.into();
        let authorization = authorization.into();
        if credential_ref.trim().is_empty()
            || key_id.trim().is_empty()
            || generation == 0
            || authorization.is_empty()
        {
            return Err(CredentialError::InvalidLease);
        }
        Ok(Self {
            credential_ref,
            key_id,
            generation,
            authorization: Arc::new(BearerAuthorization(authorization)),
            authorization_header: Some(header::AUTHORIZATION),
            transport_override: None,
            spend: None,
            send_guard: None,
        })
    }

    pub fn new_header(
        credential_ref: impl Into<Arc<str>>,
        key_id: impl Into<Arc<str>>,
        generation: u64,
        header_name: HeaderName,
        value: impl Into<Arc<str>>,
    ) -> Result<Self, CredentialError> {
        let credential_ref = credential_ref.into();
        let key_id = key_id.into();
        let value = value.into();
        if credential_ref.trim().is_empty()
            || key_id.trim().is_empty()
            || generation == 0
            || value.is_empty()
        {
            return Err(CredentialError::InvalidLease);
        }
        Ok(Self {
            credential_ref,
            key_id,
            generation,
            authorization: Arc::new(HeaderAuthorization {
                name: header_name.clone(),
                value,
            }),
            authorization_header: Some(header_name),
            transport_override: None,
            spend: None,
            send_guard: None,
        })
    }

    pub fn from_capability(
        credential_ref: impl Into<Arc<str>>,
        key_id: impl Into<Arc<str>>,
        generation: u64,
        authorization: Arc<dyn CredentialAuthorizationCapability>,
    ) -> Result<Self, CredentialError> {
        let credential_ref = credential_ref.into();
        let key_id = key_id.into();
        if credential_ref.trim().is_empty() || key_id.trim().is_empty() || generation == 0 {
            return Err(CredentialError::InvalidLease);
        }
        Ok(Self {
            credential_ref,
            key_id,
            generation,
            authorization,
            authorization_header: Some(header::AUTHORIZATION),
            transport_override: None,
            spend: None,
            send_guard: None,
        })
    }

    pub fn from_capability_with_authorization_header(
        credential_ref: impl Into<Arc<str>>,
        key_id: impl Into<Arc<str>>,
        generation: u64,
        authorization: Arc<dyn CredentialAuthorizationCapability>,
        authorization_header: Option<HeaderName>,
    ) -> Result<Self, CredentialError> {
        let mut lease = Self::from_capability(credential_ref, key_id, generation, authorization)?;
        lease.authorization_header = authorization_header;
        Ok(lease)
    }

    pub fn from_capability_with_transport(
        credential_ref: impl Into<Arc<str>>,
        key_id: impl Into<Arc<str>>,
        generation: u64,
        authorization: Arc<dyn CredentialAuthorizationCapability>,
        transport_override: CredentialTransportOverride,
    ) -> Result<Self, CredentialError> {
        let mut lease = Self::from_capability(credential_ref, key_id, generation, authorization)?;
        lease.transport_override = Some(transport_override);
        Ok(lease)
    }

    pub fn with_send_guard(
        mut self,
        guard: Arc<dyn hiroute_gateway_core::runtime::attempt::RequestSendGuard>,
    ) -> Self {
        self.send_guard = Some(guard);
        self
    }

    pub fn send_guard(
        &self,
    ) -> Option<Arc<dyn hiroute_gateway_core::runtime::attempt::RequestSendGuard>> {
        self.send_guard.as_ref().map(Arc::clone)
    }

    pub fn with_spend_authority(
        mut self,
        authority: Option<Arc<dyn hiroute_domain::KeySpendAuthorityV1>>,
    ) -> Self {
        self.spend = authority.map(super::spending::local_authority);
        self
    }
    pub(crate) fn with_async_spend_authority(
        mut self,
        authority: Option<Arc<dyn super::AsyncKeySpendAuthority>>,
    ) -> Self {
        self.spend = authority;
        self
    }
    pub fn spending_currency(&self) -> hiroute_domain::PortResult<Option<String>> {
        self.spend
            .as_ref()
            .map(|port| port.currency(self.key_id()))
            .transpose()
            .map(Option::flatten)
    }
    pub async fn reserve_spending(
        &self,
        estimate: Option<&hiroute_domain::KeySpendEstimateV1>,
        scope: &ExecutionScope,
    ) -> Result<Option<KeySpendGuard>, hiroute_domain::KeyBudgetGateErrorV1> {
        let Some(authority) = &self.spend else {
            return Ok(None);
        };
        if authority.currency(self.key_id())?.is_none() {
            return Ok(None);
        }
        authority.start_cleanup();
        let mut guard = KeySpendGuard::new(
            Arc::clone(authority),
            scope.clone(),
            authority.reservation_id(self.key_id())?,
            estimate.cloned(),
        )?;
        let reservation = match authority
            .reserve(&guard.id, self.key_id(), self.generation(), estimate, scope)
            .await
        {
            Ok(Some(reservation)) => reservation,
            Ok(None) => {
                guard.close();
                return Ok(None);
            }
            Err(error) => {
                if !authority.client_locator_is_durable()
                    || !matches!(error, hiroute_domain::KeyBudgetGateErrorV1::Authority(_))
                {
                    guard.close()
                }
                return Err(error);
            }
        };
        guard.id = reservation.reservation_id;
        Ok(Some(guard))
    }
    pub fn credential_ref(&self) -> &str {
        &self.credential_ref
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn transport_override(&self) -> Option<&CredentialTransportOverride> {
        self.transport_override.as_ref()
    }

    pub fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError> {
        let before = headers.clone();
        if self
            .authorization_header
            .as_ref()
            .is_some_and(|name| before.contains_key(name))
            || self.authorization.apply_authorization(headers).is_err()
        {
            *headers = before;
            return Err(CredentialError::InvalidLease);
        }
        let Some(name) = self.authorization_header.as_ref() else {
            if headers != &before {
                *headers = before;
                return Err(CredentialError::InvalidLease);
            }
            return Ok(());
        };
        let mut values = headers.get_all(name).iter();
        let authorization = values.next().filter(|value| value.is_sensitive()).cloned();
        let duplicate = values.next().is_some();
        headers.remove(name);
        let other_headers_changed = headers != &before;
        let Some(authorization) = authorization else {
            *headers = before;
            return Err(CredentialError::InvalidLease);
        };
        if duplicate || other_headers_changed {
            *headers = before;
            return Err(CredentialError::InvalidLease);
        }
        headers.insert(name.clone(), authorization);
        Ok(())
    }
}

struct BearerAuthorization(Arc<str>);

impl CredentialAuthorizationCapability for BearerAuthorization {
    fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError> {
        let mut value =
            HeaderValue::from_str(&self.0).map_err(|_| CredentialError::InvalidLease)?;
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
        Ok(())
    }
}

struct HeaderAuthorization {
    name: HeaderName,
    value: Arc<str>,
}

impl CredentialAuthorizationCapability for HeaderAuthorization {
    fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError> {
        let mut value =
            HeaderValue::from_str(&self.value).map_err(|_| CredentialError::InvalidLease)?;
        value.set_sensitive(true);
        headers.insert(self.name.clone(), value);
        Ok(())
    }
}

#[async_trait]
pub trait CredentialResolver: Send + Sync {
    /// Returns one exact lease that is not in `excluded_key_ids`. Returning
    /// `None` means this credential reference is exhausted; it never exposes
    /// the complete Secret pool to the runtime.
    async fn lease_exact(
        &self,
        request: CredentialLeaseRequest<'_>,
        scope: &ExecutionScope,
    ) -> Result<Option<CredentialLease>, CredentialError>;

    async fn lease_header_secret(
        &self,
        request: HeaderSecretLeaseRequest<'_>,
        scope: &ExecutionScope,
    ) -> Result<Option<CredentialLease>, CredentialError>;
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum CredentialError {
    #[error("credential authority is unavailable")]
    Unavailable,
    #[error("credential authority rejected the exact lease request")]
    Rejected,
    #[error("credential authority returned an invalid lease")]
    InvalidLease,
}

pub use super::spending::KeySpendGuard;

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_domain::{KeySpendAuthorityV1, KeySpendReservationV1, KeySpendSettlementV1};
    use hiroute_gateway_core::runtime::attempt::RequestSendCommit;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Spending {
        marked: AtomicUsize,
        fail_settlement_once: AtomicBool,
        settlements: Mutex<Vec<KeySpendSettlementV1>>,
    }

    impl KeySpendAuthorityV1 for Spending {
        fn currency(&self, _: &str) -> hiroute_domain::PortResult<Option<String>> {
            Ok(Some("USD".into()))
        }
        fn reserve(
            &self,
            _: &str,
            _: u64,
            _: Option<&hiroute_domain::KeySpendEstimateV1>,
        ) -> Result<Option<KeySpendReservationV1>, hiroute_domain::KeyBudgetGateErrorV1> {
            Ok(Some(KeySpendReservationV1 {
                reservation_id: "reservation/test".into(),
                budget_id: "budget/test".into(),
                amount_micros: 10,
                budget_epoch: 1,
            }))
        }
        fn mark_sent(&self, _: &str) -> hiroute_domain::PortResult<()> {
            self.marked.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn settle(&self, _: &str, value: &KeySpendSettlementV1) -> hiroute_domain::PortResult<()> {
            self.settlements.lock().unwrap().push(value.clone());
            if self.fail_settlement_once.swap(false, Ordering::SeqCst) {
                return Err(hiroute_domain::PortError::new(
                    hiroute_domain::PortErrorCode::Unavailable,
                    "test.settlement",
                ));
            }
            Ok(())
        }
    }

    async fn reserved(spending: Arc<Spending>) -> KeySpendGuard {
        CredentialLease::new("credential", "key", 1, "Bearer synthetic")
            .unwrap()
            .with_spend_authority(Some(spending))
            .reserve_spending(
                None,
                &ExecutionScope::new(
                    std::time::Instant::now() + std::time::Duration::from_secs(5),
                    tokio_util::sync::CancellationToken::new(),
                ),
            )
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn connection_wait_keeps_budget_unsent_until_the_explicit_send_commit() {
        let spending = Arc::new(Spending::default());
        let reservation = reserved(spending.clone()).await;
        assert_eq!(spending.marked.load(Ordering::SeqCst), 0);
        drop(reservation);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            *spending.settlements.lock().unwrap(),
            [KeySpendSettlementV1::Unsent]
        );
        assert_eq!(spending.marked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_post_commit_guard_denial_stays_proven_unsent_across_a_settlement_retry() {
        let spending = Arc::new(Spending::default());
        let reservation = reserved(spending.clone()).await;
        reservation.prepare().await.unwrap();
        assert_eq!(spending.marked.load(Ordering::SeqCst), 1);
        spending.fail_settlement_once.store(true, Ordering::SeqCst);
        reservation.cancel_unsent();
        drop(reservation);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let settlements = spending.settlements.lock().unwrap();
        assert!(settlements.len() >= 2);
        assert!(
            settlements
                .iter()
                .all(|value| matches!(value, KeySpendSettlementV1::Unsent))
        );
    }

    #[tokio::test]
    async fn an_interrupted_committed_send_keeps_the_existing_unknown_reservation() {
        let spending = Arc::new(Spending::default());
        let reservation = reserved(spending.clone()).await;
        reservation.prepare().await.unwrap();
        drop(reservation);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            *spending.settlements.lock().unwrap(),
            [KeySpendSettlementV1::Unknown]
        );
    }

    struct MutatingCapability;

    impl CredentialAuthorizationCapability for MutatingCapability {
        fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError> {
            let mut authorization = HeaderValue::from_static("Bearer private");
            authorization.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, authorization);
            headers.insert("x-unsealed-capability", HeaderValue::from_static("mutated"));
            Ok(())
        }
    }

    #[test]
    fn opaque_capability_can_only_install_one_sensitive_authorization_value() {
        let lease =
            CredentialLease::from_capability("credential", "key", 1, Arc::new(MutatingCapability))
                .unwrap();
        let mut headers =
            HeaderMap::from_iter([(header::HOST, HeaderValue::from_static("provider.invalid"))]);
        let before = headers.clone();
        assert_eq!(
            lease.apply_authorization(&mut headers),
            Err(CredentialError::InvalidLease)
        );
        assert_eq!(headers, before);

        let valid = CredentialLease::new("credential", "key", 1, "Bearer private").unwrap();
        valid.apply_authorization(&mut headers).unwrap();
        assert!(headers[header::AUTHORIZATION].is_sensitive());
        headers.remove(header::AUTHORIZATION);
        assert_eq!(headers, before);
    }
}
