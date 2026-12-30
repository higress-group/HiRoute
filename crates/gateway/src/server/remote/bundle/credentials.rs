use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use hiroute_control_protocol::v1;
use hiroute_domain::ConnectorRuntimeKind;
use hiroute_gateway_core::runtime::attempt::RequestSendGuard;
use http::{HeaderMap, HeaderName, HeaderValue};

use super::clock::{BundleClock, ClockSample, ValidityWindow};
use super::context::CredentialDeadline;
use super::{BundleError, validation};
use crate::ports::{
    CredentialAuthorizationCapability, CredentialError, CredentialLeaseRequest,
    CredentialTransportOverride, ExecutionScope, HeaderSecretLeaseRequest,
};
use crate::server::composition::{CredentialResolver, PortError};
use crate::server::core_runtime::observation::ObservedCredentialResolver;
use crate::server::core_runtime::profiles::{AuthenticationSemantics, CandidateProtocolProfile};
use crate::server::publication::GatewayPublicationSnapshotV3;
use crate::server::request_plan::{ClassifierAuthenticationAuthorityV1, IngressProtocol};

struct StoredCredential {
    reference: Arc<str>,
    key_id: Arc<str>,
    generation: u64,
    header: HeaderName,
    capability: Arc<Authorization>,
    deadline: Arc<CredentialDeadline>,
    spending: Option<Arc<dyn crate::ports::AsyncKeySpendAuthority>>,
}

struct Authorization {
    header: HeaderName,
    value: HeaderValue,
}

impl CredentialAuthorizationCapability for Authorization {
    fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError> {
        headers.insert(self.header.clone(), self.value.clone());
        Ok(())
    }
}

impl StoredCredential {
    fn lease(
        &self,
        transport: Option<CredentialTransportOverride>,
    ) -> Result<crate::ports::CredentialLease, PortError> {
        self.lease_as(Arc::clone(&self.reference), transport)
    }

    fn lease_as(
        &self,
        reference: Arc<str>,
        transport: Option<CredentialTransportOverride>,
    ) -> Result<crate::ports::CredentialLease, PortError> {
        self.deadline.check().map_err(|_| PortError::Rejected)?;
        let capability: Arc<dyn CredentialAuthorizationCapability> = Arc::clone(&self.capability);
        let lease = match transport {
            Some(transport) => crate::ports::CredentialLease::from_capability_with_transport(
                Arc::clone(&reference),
                Arc::clone(&self.key_id),
                self.generation,
                capability,
                transport,
            ),
            None => crate::ports::CredentialLease::from_capability_with_authorization_header(
                Arc::clone(&reference),
                Arc::clone(&self.key_id),
                self.generation,
                capability,
                Some(self.header.clone()),
            ),
        }
        .map_err(|_| PortError::Rejected)?;
        Ok(lease
            .with_send_guard(self.deadline.clone())
            .with_async_spend_authority(self.spending.clone()))
    }
}

struct ExactTarget {
    binding: String,
    references: Vec<String>,
    destination: String,
    connector: String,
    model: String,
    native_model: String,
    runtime: ConnectorRuntimeKind,
    target: hiroute_domain::GatewayOperationalTargetV1,
    target_digest: hiroute_domain::CanonicalDigest,
    logical_endpoint: String,
    authentication: AuthenticationSemantics,
    path: String,
}

impl ExactTarget {
    fn matches(&self, request: &CredentialLeaseRequest<'_>) -> bool {
        self.binding == request.stable_binding_id
            && self
                .references
                .iter()
                .any(|reference| reference == request.credential_ref)
            && self.destination == request.credential_destination_ref
            && self.connector == request.connector_id
            && self.model == request.upstream_model_id
            && self.native_model == request.native_transport_model
            && self.runtime == request.connector_runtime
            && self.logical_endpoint == request.logical_endpoint
            && self.target.uri() == request.operational_target
            && self.target_digest.as_str() == request.operational_target_digest
            && self.target.runtime_epoch() == request.runtime_epoch
            && self.target.target_epoch() == request.target_epoch
            && self.authentication == *request.authentication
            && self.path == request.request_path
    }
}

struct DecisionPool {
    binding: hiroute_domain::DecisionCredentialBindingV1,
    keys: Vec<hiroute_domain::DecisionCredentialKeyV1>,
    references: BTreeMap<String, String>,
    state: hiroute_domain::CanonicalDigest,
}

pub(super) struct SnapshotCredentials {
    values: BTreeMap<String, Vec<StoredCredential>>,
    targets: BTreeMap<IngressProtocol, BTreeMap<String, Vec<ExactTarget>>>,
    headers: BTreeSet<(String, String)>,
    decisions: BTreeMap<String, DecisionPool>,
    prices: Arc<hiroute_domain::PriceSnapshot>,
    workspace: hiroute_domain::WorkspaceId,
    clock: Arc<dyn BundleClock>,
}

impl SnapshotCredentials {
    pub(super) fn build(
        publication: &GatewayPublicationSnapshotV3,
        values: &[v1::CredentialLease],
        decision_sources: &[v1::DecisionSourceCredentials],
        spending: Option<Arc<dyn crate::ports::AsyncKeySpendAuthority>>,
        prices: Arc<hiroute_domain::PriceSnapshot>,
        clock: Arc<dyn BundleClock>,
        now: ClockSample,
    ) -> Result<Arc<dyn CredentialResolver>, BundleError> {
        let mut decoded: BTreeMap<String, Vec<StoredCredential>> = BTreeMap::new();
        let mut previous = None;
        for value in values {
            let identity = (
                value.credential_ref.as_str(),
                value.key_id.as_str(),
                value.generation,
            );
            if value.credential_ref.trim().is_empty()
                || value.key_id.trim().is_empty()
                || value.generation == 0
                || previous.is_some_and(|previous| previous >= identity)
            {
                return Err(BundleError::Incomplete);
            }
            previous = Some(identity);
            let header = HeaderName::from_bytes(value.authorization_header.as_bytes())
                .map_err(|_| BundleError::Incomplete)?;
            let mut authorization = HeaderValue::from_bytes(&value.authorization_value)
                .map_err(|_| BundleError::Incomplete)?;
            if authorization.is_empty() {
                return Err(BundleError::Incomplete);
            }
            authorization.set_sensitive(true);
            let capability = Arc::new(Authorization {
                header: header.clone(),
                value: authorization,
            });
            decoded
                .entry(value.credential_ref.clone())
                .or_default()
                .push(StoredCredential {
                    reference: value.credential_ref.clone().into(),
                    key_id: value.key_id.clone().into(),
                    generation: value.generation,
                    header,
                    capability,
                    spending: spending.clone(),
                    deadline: Arc::new(CredentialDeadline {
                        clock: Arc::clone(&clock),
                        validity: ValidityWindow::at(value.validity.as_ref(), now)?,
                    }),
                });
        }
        let mut targets: BTreeMap<IngressProtocol, BTreeMap<String, Vec<ExactTarget>>> =
            BTreeMap::new();
        for candidate in validation::candidates(publication) {
            for profile in &candidate.protocol_profiles {
                let profile: CandidateProtocolProfile = serde_json::from_value(
                    serde_json::to_value(profile).map_err(|_| BundleError::Publication)?,
                )
                .map_err(|_| BundleError::Publication)?;
                let authentication = profile
                    .connector
                    .authentication
                    .exact()
                    .ok_or(BundleError::Dependencies)?
                    .clone();
                if matches!(authentication, AuthenticationSemantics::None) {
                    continue;
                }
                let expected_header = match &authentication {
                    AuthenticationSemantics::Bearer => http::header::AUTHORIZATION,
                    AuthenticationSemantics::ApiKeyHeader { header } => {
                        HeaderName::from_bytes(header.as_bytes())
                            .map_err(|_| BundleError::Dependencies)?
                    }
                    AuthenticationSemantics::None => unreachable!(),
                };
                for reference in &candidate.credential_refs {
                    let credentials = decoded.get(reference).ok_or(BundleError::Dependencies)?;
                    if credentials
                        .iter()
                        .any(|credential| credential.header != expected_header)
                    {
                        return Err(BundleError::Dependencies);
                    }
                }
                let target = match &profile.native_target {
                    Some(native) => native.operational_target.clone(),
                    None if candidate.connector_runtime == ConnectorRuntimeKind::BuiltinNative => {
                        candidate
                            .operational_target
                            .for_protocol_path(&profile.connector.request_path)
                            .ok_or(BundleError::Dependencies)?
                    }
                    None => candidate.operational_target.clone(),
                };
                targets
                    .entry(profile.capability.upstream_protocol)
                    .or_default()
                    .entry(candidate.stable_target_key.clone())
                    .or_default()
                    .push(ExactTarget {
                        binding: candidate
                            .source_binding_id
                            .as_deref()
                            .unwrap_or(&candidate.stable_target_key)
                            .into(),
                        references: candidate.credential_refs.clone(),
                        destination: profile
                            .native_target
                            .as_ref()
                            .map_or(candidate.credential_destination_ref.as_str(), |target| {
                                target.credential_destination_ref.as_str()
                            })
                            .into(),
                        connector: profile.connector.connector_id.clone(),
                        model: candidate.upstream_model_id.clone(),
                        native_model: candidate.native_transport_model.clone(),
                        runtime: candidate.connector_runtime,
                        target_digest: hiroute_domain::CanonicalDigest::of(&target)
                            .map_err(|_| BundleError::Dependencies)?,
                        logical_endpoint: if candidate.connector_runtime
                            == ConnectorRuntimeKind::BuiltinNative
                        {
                            target.uri().to_owned()
                        } else {
                            candidate.endpoint.clone()
                        },
                        target,
                        authentication,
                        path: profile.connector.request_path.clone(),
                    });
            }
        }
        let mut headers = BTreeSet::new();
        let mut decisions = BTreeMap::new();
        for classifier in validation::classifiers(publication)? {
            match &classifier.authentication {
                ClassifierAuthenticationAuthorityV1::Header {
                    name,
                    value_secret_ref,
                } => {
                    let header = HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| BundleError::Dependencies)?;
                    if decoded
                        .get(value_secret_ref.as_ref())
                        .is_none_or(|values| values.iter().any(|value| value.header != header))
                    {
                        return Err(BundleError::Dependencies);
                    }
                    headers.insert((value_secret_ref.to_string(), header.as_str().to_owned()));
                }
                ClassifierAuthenticationAuthorityV1::SharedDecision { binding } => {
                    let material =
                        hiroute_control_protocol::snapshots::decision_source_credentials(
                            binding,
                            decision_sources,
                            values,
                        )
                        .map_err(|_| BundleError::Dependencies)?;
                    let keys = material
                        .iter()
                        .map(|value| hiroute_domain::DecisionCredentialKeyV1 {
                            key_id: value.key_id.clone(),
                            generation: value.generation,
                        })
                        .collect::<Vec<_>>();
                    let references = material
                        .iter()
                        .map(|value| (value.key_id.clone(), value.credential_ref.clone()))
                        .collect();
                    let state = hiroute_domain::CanonicalDigest::of(&(binding, &keys))
                        .map_err(|_| BundleError::Dependencies)?;
                    decisions.insert(
                        binding.consumer_binding_id.clone(),
                        DecisionPool {
                            binding: binding.clone(),
                            keys,
                            references,
                            state,
                        },
                    );
                }
                ClassifierAuthenticationAuthorityV1::None => {}
            }
        }
        Ok(Arc::new(ObservedCredentialResolver::new(Arc::new(Self {
            values: decoded,
            targets,
            headers,
            decisions,
            prices,
            workspace: hiroute_domain::WorkspaceId::parse(&publication.workspace_id)
                .map_err(|_| BundleError::Workspace)?,
            clock,
        }))))
    }

    fn target(&self, request: &CredentialLeaseRequest<'_>) -> Result<&ExactTarget, PortError> {
        self.targets
            .get(&request.upstream_protocol)
            .and_then(|by_binding| by_binding.get(request.execution_binding_id))
            .and_then(|targets| targets.iter().find(|target| target.matches(request)))
            .ok_or(PortError::Rejected)
    }
}

#[async_trait]
impl CredentialResolver for SnapshotCredentials {
    fn acquire(&self, _: &str) -> Result<crate::server::composition::CredentialLease, PortError> {
        Err(PortError::Unavailable(
            "exact snapshot credential request required",
        ))
    }

    fn decision_spend_estimates(
        &self,
        binding: &hiroute_domain::DecisionCredentialBindingV1,
        input_bound: u64,
    ) -> BTreeMap<String, hiroute_domain::KeySpendEstimateV1> {
        use hiroute_domain::*;
        let Some(pool) = self
            .decisions
            .get(&binding.consumer_binding_id)
            .filter(|pool| pool.binding == *binding)
        else {
            return BTreeMap::new();
        };
        if binding.wire_protocol != DecisionWireProtocolV2::OpenaiDecisions {
            return BTreeMap::new();
        }
        let currencies = pool
            .references
            .values()
            .filter_map(|reference| self.values.get(reference))
            .flatten()
            .filter_map(|credential| {
                credential
                    .spending
                    .as_ref()?
                    .currency(&credential.key_id)
                    .ok()
                    .flatten()
            })
            .collect::<BTreeSet<_>>();
        let Ok(model) =
            CanonicalDigest::of(&(&binding.endpoint, binding.wire_protocol, &binding.model))
        else {
            return BTreeMap::new();
        };
        let at_ms = self.clock.sample().unix_ms.min(i64::MAX as u64) as i64;
        let handle = hiroute_domain::PriceSnapshotHandle::Available(self.prices.clone());
        currencies
            .into_iter()
            .filter_map(|currency| {
                let target = PriceTargetV1 {
                    workspace_id: self.workspace.clone(),
                    source_id: binding.source_id.clone(),
                    source_identity_digest: binding.source_lineage_digest.clone(),
                    model_identity: PriceModelIdentityV1::LocalModel(format!(
                        "decision/{}",
                        &model.as_str()[7..]
                    )),
                    currency: currency.clone(),
                    valuation_kind: PriceValuationKindV1::UsageEstimate,
                };
                let quote = handle
                    .freeze_price(&target, at_ms / 1000, PriceBillingContextV1::StandardTokens)
                    .ok()?;
                let estimate = KeySpendEstimateV1 {
                    input_bound,
                    output_bound: 0,
                    input_price_tiers: vec![],
                    pricing: ExecutionPricingEvidenceV1 {
                        schema_version: EXECUTION_PRICING_SCHEMA_V1.into(),
                        request_generation: Some(self.prices.generation_ref().clone()),
                        captured_at_ms: at_ms,
                        attempt_execution_at_ms: at_ms,
                        unknown_reason: quote.unknown_reasons.first().copied(),
                        quote: Some(quote),
                        reference_quote: None,
                        usage_semantics: UsageSemanticsV1 {
                            frame_kind: UsageFrameKindV1::Cumulative,
                            input: InputUsageMeaningV1::IncludesExclusiveCache,
                            output: OutputUsageMeaningV1::IncludesReasoning,
                            cache_buckets_exclusive: true,
                        },
                    },
                };
                estimate.upper_bound_micros()?;
                Some((currency, estimate))
            })
            .collect()
    }

    fn admit_decision_credentials(
        &self,
        binding: &hiroute_domain::DecisionCredentialBindingV1,
    ) -> Result<hiroute_domain::DecisionCredentialAdmissionV1, PortError> {
        let pool = self
            .decisions
            .get(&binding.consumer_binding_id)
            .filter(|pool| pool.binding == *binding)
            .ok_or(PortError::Rejected)?;
        Ok(hiroute_domain::DecisionCredentialAdmissionV1 {
            state: hiroute_domain::MaterializationState::Ready,
            keys: pool.keys.clone(),
            credential_state_revision: pool.state.clone(),
        })
    }

    async fn lease_decision_credential(
        &self,
        request: &hiroute_domain::DecisionCredentialLeaseRequestV1,
        scope: &ExecutionScope,
    ) -> Result<Option<crate::ports::CredentialLease>, PortError> {
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        request.validate().map_err(|_| PortError::Rejected)?;
        let pool = self
            .decisions
            .get(&request.binding.consumer_binding_id)
            .filter(|pool| pool.binding == request.binding && pool.keys == request.admitted_keys)
            .ok_or(PortError::Rejected)?;
        let reference = pool
            .references
            .get(&request.key_id)
            .ok_or(PortError::Rejected)?;
        let value = self
            .values
            .get(reference)
            .and_then(|values| {
                values
                    .iter()
                    .find(|value| value.key_id.as_ref() == request.key_id)
            })
            .ok_or(PortError::Rejected)?;
        if value.deadline.check().is_err() {
            return Ok(None);
        }
        value
            .lease_as(request.key_id.as_str().into(), None)
            .map(Some)
    }

    fn current_credential_refs(
        &self,
        request: CredentialLeaseRequest<'_>,
    ) -> Result<Option<Vec<String>>, PortError> {
        Ok(Some(self.target(&request)?.references.clone()))
    }

    async fn lease_exact(
        &self,
        request: CredentialLeaseRequest<'_>,
        scope: &ExecutionScope,
    ) -> Result<Option<crate::ports::CredentialLease>, PortError> {
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        let target = self.target(&request)?;
        let values = self
            .values
            .get(request.credential_ref)
            .ok_or(PortError::Rejected)?;
        let value = values.iter().find(|value| {
            !request
                .excluded_key_ids
                .iter()
                .any(|key| key.as_ref() == value.key_id.as_ref())
                && value.deadline.check().is_ok()
        });
        let Some(value) = value else {
            return Ok(None);
        };
        let transport = match &target.target {
            hiroute_domain::GatewayOperationalTargetV1::ManagedCpaLoopback { uri, .. } => {
                let uri: http::Uri = uri.parse().map_err(|_| PortError::Rejected)?;
                let address = uri
                    .authority()
                    .ok_or(PortError::Rejected)?
                    .as_str()
                    .parse()
                    .map_err(|_| PortError::Rejected)?;
                Some(
                    CredentialTransportOverride::managed_loopback(address, target.path.as_str())
                        .map_err(|_| PortError::Rejected)?,
                )
            }
            _ => None,
        };
        value.lease(transport).map(Some)
    }

    async fn lease_header_secret(
        &self,
        request: HeaderSecretLeaseRequest<'_>,
        scope: &ExecutionScope,
    ) -> Result<Option<crate::ports::CredentialLease>, PortError> {
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        let header = HeaderName::from_bytes(request.header_name.as_bytes())
            .map_err(|_| PortError::Rejected)?;
        if !self
            .headers
            .contains(&(request.secret_ref.to_owned(), header.as_str().to_owned()))
        {
            return Err(PortError::Rejected);
        }
        self.values
            .get(request.secret_ref)
            .and_then(|values| values.iter().find(|value| value.deadline.check().is_ok()))
            .map(|value| value.lease(None))
            .transpose()
    }
}
