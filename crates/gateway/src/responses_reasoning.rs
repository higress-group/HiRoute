//! Optional source evidence and stateless summary replay for native Responses.
//! These facts never authorize a request or a candidate.
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hiroute_gateway_core::runtime::body::{MemoryRole, Reservation, StreamBudget};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::content_ref::ContentValueExt;
use crate::context_hold::{ContextHoldKey, ContextHoldStore, ContextIdentityFacts};
use crate::replay::ReplayStore;
use crate::server::core_runtime::model_ir::{ContentPart, ModelRequestIRV1};
use crate::server::core_runtime::profiles::CandidateProtocolProfile;
use crate::server::publication::SealedCandidateExecutionV1;
use crate::server::request_plan::{AuthorizedRequestPlan, IngressProtocol};

const RETAINED_ITEMS: usize = 8192;
const MAX_PENDING_DELIVERIES: usize = 64;
const DELIVERY_WAIT: Duration = Duration::from_millis(250);
const REQUEST_ITEMS: usize = 512;
const RESPONSE_ITEMS: usize = 128;
const HASH_BYTES: usize = 4 * 1024 * 1024;

type Fingerprint = [u8; 32];
type ItemKey = (ContextHoldKey, Fingerprint);

mod local;
mod store;
use store::SharedReasoningScope;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReasoningSource {
    identity: Fingerprint,
    openai_responses: bool,
}

impl ReasoningSource {
    pub(crate) fn for_execution(execution: &SealedCandidateExecutionV1) -> Self {
        Self::for_profile(
            &execution.protocol_profile,
            execution.operational_target.uri(),
            &execution.credential_destination_ref,
        )
    }

    pub(crate) fn for_profile(
        profile: &CandidateProtocolProfile,
        endpoint: &str,
        destination: &str,
    ) -> Self {
        let (endpoint, destination) =
            profile
                .native_target
                .as_ref()
                .map_or((endpoint, destination), |target| {
                    (
                        target.operational_target.uri(),
                        target.credential_destination_ref.as_str(),
                    )
                });
        Self {
            identity: hash_identity(endpoint, destination.as_bytes())
                .finalize()
                .into(),
            openai_responses: endpoint.parse::<http::Uri>().is_ok_and(|uri| {
                uri.scheme_str() == Some("https")
                    && uri
                        .host()
                        .is_some_and(|host| host.eq_ignore_ascii_case("api.openai.com"))
                    && uri.port_u16().unwrap_or(443) == 443
                    && uri.path_and_query().map(http::uri::PathAndQuery::as_str)
                        == Some("/v1/responses")
            }),
        }
    }
}

#[derive(Default)]
pub(crate) struct ReasoningStore {
    items: Mutex<RetainedItems>,
    redis: Option<Arc<crate::shared_redis::SharedRedis>>,
    invalidation: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct RetainedItems {
    order: BTreeMap<u64, ItemKey>,
    sources: HashMap<ItemKey, CachedSource>,
    clock: u64,
    versions: HashMap<ContextHoldKey, (String, i64, Instant)>,
    scopes: HashMap<ContextHoldKey, usize>,
    pending: HashMap<ContextHoldKey, Vec<Arc<PendingReasoning>>>,
    pending_count: usize,
}

struct CachedSource {
    source: Option<ReasoningSource>,
    position: u64,
    expires: Option<Instant>,
    validity: Option<Arc<crate::server::remote::bundle::SharedStateIdentityKey>>,
    proof: Arc<std::sync::atomic::AtomicBool>,
    revoked: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone)]
pub(crate) struct ReasoningOrigin {
    store: Arc<ReasoningStore>,
    scope: ContextHoldKey,
    shared: Option<SharedReasoningScope>,
    source: ReasoningSource,
}

struct PendingReasoning {
    capture: ReasoningCapture,
    finished: CancellationToken,
}

/// Owns the fingerprints of a terminal response through its downstream write.
pub(crate) struct ReasoningDelivery {
    origin: ReasoningOrigin,
    pending: Arc<PendingReasoning>,
    registered: bool,
}

impl ReasoningDelivery {
    pub(crate) async fn register(mut self) -> Self {
        self.origin
            .store
            .prepare_delivery(
                &self.origin.scope,
                self.origin.shared.as_ref(),
                &self.pending.capture.items,
            )
            .await;
        let mut items = self.origin.store.items.lock();
        if items.pending_count < MAX_PENDING_DELIVERIES {
            items
                .pending
                .entry(self.origin.scope.clone())
                .or_default()
                .push(Arc::clone(&self.pending));
            items.pending_count += 1;
            self.registered = true;
        }
        drop(items);
        self
    }

    pub(crate) async fn confirm(self) {
        self.origin
            .store
            .record(
                &self.origin.scope,
                self.origin.shared.as_ref(),
                self.origin.source,
                &self.pending.capture.items,
            )
            .await;
    }
}

impl Drop for ReasoningDelivery {
    fn drop(&mut self) {
        if self.registered {
            let mut items = self.origin.store.items.lock();
            let pending = items
                .pending
                .get_mut(&self.origin.scope)
                .expect("registered delivery");
            pending.retain(|entry| !Arc::ptr_eq(entry, &self.pending));
            if pending.is_empty() {
                items.pending.remove(&self.origin.scope);
            }
            items.pending_count -= 1;
        }
        // A successful write recorded its source before this notification. A
        // cancelled or failed write removes the pending proof without a source.
        self.pending.finished.cancel();
    }
}

/// Request-owned candidate projection facts, separate from canonical history.
#[derive(Default)]
pub struct ResponsesReasoningReplay {
    scope: Option<(Arc<ReasoningStore>, ContextHoldKey)>,
    shared: Option<SharedReasoningScope>,
    source_validities: Vec<(usize, SourceValidity)>,
    sources: Vec<(usize, ReasoningSource)>,
    stateless_mixed_source: bool,
    _memory: Option<Reservation>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReasoningReplayProjection<'a> {
    sources: &'a [(usize, ReasoningSource)],
    target: Option<ReasoningSource>,
    validities: &'a [(usize, SourceValidity)],
    evidence_valid: bool,
    untracked_summary_ids: bool,
    denied: bool,
}

#[derive(Clone)]
struct SourceValidity {
    expires: Option<Instant>,
    identity: Option<Arc<crate::server::remote::bundle::SharedStateIdentityKey>>,
    proof: Option<Arc<std::sync::atomic::AtomicBool>>,
    revoked: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl SourceValidity {
    fn revoked(&self) -> bool {
        self.revoked
            .as_ref()
            .is_some_and(|proof| proof.load(std::sync::atomic::Ordering::Acquire))
    }
    fn valid(&self) -> bool {
        !self.revoked()
            && self
                .proof
                .as_ref()
                .is_none_or(|proof| proof.load(std::sync::atomic::Ordering::Acquire))
            && self.expires.is_none_or(|expiry| Instant::now() < expiry)
            && self
                .identity
                .as_ref()
                .is_none_or(|identity| identity.readable())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ReasoningReplayAction {
    Preserve,
    Foreign,
    PortableSummary,
}

impl ReasoningReplayProjection<'_> {
    pub(crate) fn is_empty(self) -> bool {
        self.sources.is_empty() && !self.untracked_summary_ids && !self.denied
    }

    pub(crate) fn untracked_summary_ids(self) -> bool {
        self.untracked_summary_ids
    }

    pub(crate) fn action(self, index: usize) -> ReasoningReplayAction {
        let validity = self
            .validities
            .binary_search_by_key(&index, |(index, _)| *index)
            .ok()
            .map(|position| &self.validities[position].1);
        if self.denied || validity.is_some_and(SourceValidity::revoked) {
            return ReasoningReplayAction::Foreign;
        }
        let valid = self.evidence_valid && validity.is_none_or(SourceValidity::valid);
        if !valid {
            return if self.untracked_summary_ids {
                ReasoningReplayAction::PortableSummary
            } else {
                ReasoningReplayAction::Preserve
            };
        }
        match self
            .sources
            .binary_search_by_key(&index, |(index, _)| *index)
        {
            Ok(position) if Some(self.sources[position].1) != self.target => {
                ReasoningReplayAction::Foreign
            }
            Err(_) if self.untracked_summary_ids => ReasoningReplayAction::PortableSummary,
            _ => ReasoningReplayAction::Preserve,
        }
    }
}

impl ResponsesReasoningReplay {
    pub(crate) async fn prepare(
        store: &Arc<ReasoningStore>,
        holds: &ContextHoldStore,
        authorized: &AuthorizedRequestPlan,
        identity: &ContextIdentityFacts,
        request: &ModelRequestIRV1,
        replay: &ReplayStore,
        deadline: Instant,
    ) -> Self {
        if request.ingress_protocol != IngressProtocol::Responses
            || authorized.candidates().len() < 2
        {
            return Self::default();
        }
        let Some(scope) = holds.digest_key_for_request(authorized).and_then(|key| {
            ContextHoldKey::responses_reasoning(
                authorized,
                request.ingress_protocol,
                identity,
                &key,
            )
        }) else {
            return Self::default();
        };
        let capacity = request.responses_reasoning_history.len().min(REQUEST_ITEMS);
        let mut result = Self {
            scope: Some((Arc::clone(store), scope.clone())),
            shared: SharedReasoningScope::capture(authorized, identity),
            stateless_mixed_source: capacity != 0
                && request
                    .responses_options
                    .as_ref()
                    .is_some_and(|options| options.store == Some(false))
                && matches!(
                    authorized.planner_policy().identity,
                    crate::server::core_runtime::profiles::PlannerRouteIdentityV2::Plan { .. }
                )
                && authorized
                    .candidates()
                    .windows(2)
                    .any(|pair| pair[0].endpoint != pair[1].endpoint),
            ..Self::default()
        };
        if capacity == 0 {
            store
                .lookup(&scope, result.shared.as_ref(), &[], deadline)
                .await;
            return result;
        }
        let Some(layout) = request.native_history_layout() else {
            return result;
        };
        let bytes_per_item = size_of::<(usize, Fingerprint)>()
            + size_of::<(usize, ReasoningSource)>()
            + size_of::<(usize, SourceValidity)>();
        let Ok(memory) = replay
            .budget()
            .reserve(MemoryRole::ModelIrBacking, capacity * bytes_per_item)
        else {
            return result;
        };
        let mut remaining = HASH_BYTES;
        let mut fingerprints = Vec::with_capacity(capacity);
        fingerprints.extend(
            request
                .responses_reasoning_history
                .keys()
                .rev()
                .take(capacity)
                .filter_map(|&index| {
                    if !layout[index].modeled {
                        return None;
                    }
                    let id = request.responses_item_ids.get(&index)?;
                    let encrypted = match request.messages[index].content.as_slice() {
                        [] => None,
                        [ContentPart::ProviderState { state }]
                            if state.kind == "encrypted_content" =>
                        {
                            Some(state.value.as_str()?)
                        }
                        _ => return None,
                    };
                    fingerprint(id, encrypted, Some(replay), &mut remaining)
                        .map(|digest| (index, digest))
                }),
        );
        let mut pending = store
            .items
            .lock()
            .pending
            .get(&scope)
            .cloned()
            .unwrap_or_default();
        pending.retain(|delivery| {
            fingerprints
                .iter()
                .any(|(_, digest)| delivery.capture.items.binary_search(digest).is_ok())
        });
        if !pending.is_empty() {
            // A client can read EOS before the writer has returned locally.
            // Wait only for in-flight writes with an exact replay fingerprint.
            #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
            if let Some(path) =
                crate::server::test_control::observation_marker("reasoning-delivery.waiting")
            {
                let _ = std::fs::write(path, b"");
            }
            let deadline = deadline.min(Instant::now() + DELIVERY_WAIT);
            let _ = tokio::time::timeout_at(deadline.into(), async {
                for delivery in &pending {
                    delivery.finished.cancelled().await;
                }
            })
            .await;
            pending.retain(|delivery| !delivery.finished.is_cancelled());
        }
        let known = store
            .lookup(
                &scope,
                result.shared.as_ref(),
                &fingerprints
                    .iter()
                    .map(|(_, digest)| *digest)
                    .collect::<Vec<_>>(),
                deadline,
            )
            .await;
        result.source_validities = store.projection_validities(&scope, &fingerprints, &known);
        result.sources.reserve_exact(fingerprints.len());
        result
            .sources
            .extend(fingerprints.into_iter().zip(known).rev().filter_map(
                |((index, digest), source)| {
                    if pending
                        .iter()
                        .any(|delivery| delivery.capture.items.binary_search(&digest).is_ok())
                    {
                        return None;
                    }
                    source.map(|source| (index, source))
                },
            ));
        if result.sources.is_empty() {
            result.sources = Vec::new();
        } else {
            result._memory = Some(memory);
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn expired_for_test() -> Self {
        Self {
            sources: vec![(
                0,
                ReasoningSource {
                    identity: [1; 32],
                    openai_responses: false,
                },
            )],
            source_validities: vec![(
                0,
                SourceValidity {
                    expires: Some(Instant::now()),
                    identity: None,
                    proof: None,
                    revoked: None,
                },
            )],
            stateless_mixed_source: true,
            ..Self::default()
        }
    }

    pub(crate) fn projection_valid(&self) -> bool {
        self.source_validities
            .iter()
            .all(|(_, validity)| validity.valid())
            && self.shared.as_ref().is_none_or(|scope| !scope.is_revoked())
    }

    pub(crate) fn can_project(&self) -> bool {
        !self.sources.is_empty()
            || self.stateless_mixed_source
            || self
                .shared
                .as_ref()
                .is_some_and(SharedReasoningScope::is_revoked)
    }

    pub(crate) fn project(
        &self,
        target: impl FnOnce() -> ReasoningSource,
    ) -> ReasoningReplayProjection<'_> {
        if !self.can_project() {
            return ReasoningReplayProjection::default();
        }
        let target = target();
        ReasoningReplayProjection {
            sources: &self.sources,
            target: Some(target),
            validities: &self.source_validities,
            // Each captured source owns its live, scope-specific proof. A
            // different session's cache invalidation cannot demote this fact.
            evidence_valid: true,
            untracked_summary_ids: self.stateless_mixed_source && target.openai_responses,
            denied: self
                .shared
                .as_ref()
                .is_some_and(SharedReasoningScope::is_revoked),
        }
    }

    pub(crate) fn origin(
        &self,
        source: impl FnOnce() -> ReasoningSource,
    ) -> Option<ReasoningOrigin> {
        let (store, scope) = self.scope.as_ref()?;
        Some(ReasoningOrigin {
            store: Arc::clone(store),
            scope: scope.clone(),
            shared: self.shared.clone(),
            source: source(),
        })
    }
}

/// Capture only bounded fingerprints from the actual native response. A
/// completed, delivered snapshot is required before publishing any evidence.
pub(crate) struct ReasoningCapture {
    items: Vec<Fingerprint>,
    remaining: usize,
    completed: bool,
    _memory: Reservation,
}

impl ReasoningCapture {
    pub(crate) fn new(budget: &StreamBudget) -> Option<Self> {
        let memory = budget
            .reserve(
                MemoryRole::SemanticState,
                RESPONSE_ITEMS * size_of::<Fingerprint>(),
            )
            .ok()?;
        Some(Self {
            items: Vec::with_capacity(RESPONSE_ITEMS),
            remaining: HASH_BYTES,
            completed: false,
            _memory: memory,
        })
    }

    pub(crate) fn observe_item(&mut self, item: &Map<String, Value>) {
        if self.items.len() == RESPONSE_ITEMS
            || item.get("type").and_then(Value::as_str) != Some("reasoning")
        {
            return;
        }
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        let encrypted = match item.get("encrypted_content") {
            None | Some(Value::Null) => None,
            Some(Value::String(ciphertext)) => Some(ciphertext.as_str()),
            _ => return,
        };
        if let Some(digest) = fingerprint(id, encrypted, None, &mut self.remaining)
            && !self.items.contains(&digest)
        {
            self.items.push(digest);
        }
    }

    pub(crate) fn observe_completed(&mut self, response: &Map<String, Value>) {
        if response.get("status").and_then(Value::as_str) != Some("completed") {
            return;
        }
        if let Some(output) = response.get("output").and_then(Value::as_array) {
            for item in output.iter().filter_map(Value::as_object) {
                self.observe_item(item);
            }
        }
        self.completed = true;
    }

    pub(crate) fn into_delivery(mut self, origin: ReasoningOrigin) -> Option<ReasoningDelivery> {
        if !self.completed || self.items.is_empty() {
            return None;
        }
        self.items.sort_unstable();
        Some(ReasoningDelivery {
            origin,
            pending: Arc::new(PendingReasoning {
                capture: self,
                finished: CancellationToken::new(),
            }),
            registered: false,
        })
    }
}

fn hash_identity(id: &str, suffix: &[u8]) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update((id.len() as u64).to_be_bytes());
    hash.update(id.as_bytes());
    hash.update(suffix);
    hash
}

fn fingerprint(
    id: &str,
    encrypted: Option<&str>,
    replay: Option<&ReplayStore>,
    remaining: &mut usize,
) -> Option<Fingerprint> {
    if id.is_empty() || id.len() > 256 || (replay.is_some() && id.content_ref().is_some()) {
        return None;
    }
    let mut hash = hash_identity(id, &[]);
    let text = encrypted.unwrap_or_default();
    if let Some(reference) = replay.and_then(|_| text.content_ref()) {
        *remaining = remaining.checked_sub(usize::try_from(reference.byte_len()).ok()?)?;
        let mut reader = replay?.reader(&reference).ok()?;
        let mut chunk = [0; 8192];
        loop {
            let count = reader.read(&mut chunk).ok()?;
            if count == 0 {
                break;
            }
            hash.update(&chunk[..count]);
        }
        reader.verify_terminal().ok()?;
    } else {
        *remaining = remaining.checked_sub(text.len())?;
        hash.update(text.as_bytes());
    }
    Some(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::core_runtime::adapters::{
        decode_ingress_request, project_candidate_request_template_with_history,
    };
    use crate::server::core_runtime::profiles::{
        Fidelity, NativeProviderStateEmission, fixed_reasoning,
    };
    use serde_json::json;

    #[test]
    fn synchronization_clears_reasoning_and_revokes_captured_proofs() {
        let store = ReasoningStore::default();
        let scope = ContextHoldKey::for_runtime_test(249);
        let fingerprint = [9; 32];
        let source = ReasoningSource {
            identity: [7; 32],
            openai_responses: false,
        };
        store
            .items
            .lock()
            .record(&scope, &[fingerprint], Some(source), None, None);
        let (proof, revoked) = {
            let items = store.items.lock();
            let entry = items.sources.get(&(scope.clone(), fingerprint)).unwrap();
            (entry.proof.clone(), entry.revoked.clone())
        };
        store.clear_local_mirrors();
        assert!(store.items.lock().sources.is_empty());
        assert!(!proof.load(std::sync::atomic::Ordering::Acquire));
        assert!(revoked.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn another_session_revocation_preserves_a_captured_foreign_source_projection() {
        let store = Arc::new(ReasoningStore::default());
        let a = ContextHoldKey::for_runtime_test(246);
        let b = ContextHoldKey::for_runtime_test(247);
        let source = ReasoningSource {
            identity: [7; 32],
            openai_responses: false,
        };
        let target = ReasoningSource {
            identity: [8; 32],
            openai_responses: false,
        };
        let fingerprint = [9; 32];
        store
            .items
            .lock()
            .record(&b, &[fingerprint], Some(source), None, None);
        let validities = store.projection_validities(&b, &[(0, fingerprint)], &[Some(source)]);
        let replay = ResponsesReasoningReplay {
            scope: Some((store.clone(), b)),
            sources: vec![(0, source)],
            source_validities: validities,
            ..Default::default()
        };
        assert!(matches!(
            replay.project(|| target).action(0),
            ReasoningReplayAction::Foreign
        ));
        // Match the Store's confirmed-revocation path without requiring Redis.
        store
            .invalidation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        store.items.lock().revoke_scope(&a);
        assert!(replay.projection_valid());
        assert!(
            matches!(
                replay.project(|| target).action(0),
                ReasoningReplayAction::Foreign
            ),
            "an unrelated session cannot downgrade a valid foreign-source proof to unknown/preserve"
        );
    }

    #[test]
    fn explicit_scope_denial_cleans_provider_state_but_ordinary_unknown_stays_native() {
        let body = json!({"model":"route","input":[
            {"role":"user","content":"before"},
            {"type":"reasoning","id":"rs_deleted","encrypted_content":"deleted-cipher","summary":[]},
            {"type":"reasoning","id":"rs_portable","summary":[{"type":"summary_text","text":"portable context"}]},
            {"role":"user","content":"after"}
        ]});
        let request = decode_ingress_request(IngressProtocol::Responses, &body).unwrap();
        let mut profile = CandidateProtocolProfile::exact_portable_path(
            IngressProtocol::Responses,
            IngressProtocol::Responses,
            "fixture",
            fixed_reasoning("fixture"),
        );
        profile.capability.native_provider_state = NativeProviderStateEmission::Native;
        profile.capability.request.provider_state = Fidelity::Exact;
        profile.capability.response.provider_state = Fidelity::Exact;
        let target = ReasoningSource::for_profile(
            &profile,
            "https://native.invalid/v1/responses",
            "credential",
        );
        let shared = SharedReasoningScope::for_test("deleted-scope");
        let replay = ResponsesReasoningReplay {
            shared: Some(shared.clone()),
            ..Default::default()
        };
        let native = project_candidate_request_template_with_history(
            &request,
            &profile,
            None,
            replay.project(|| target),
            None,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&native.bytes).unwrap()["input"],
            body["input"]
        );
        shared.deny();
        assert!(
            !replay.can_project(),
            "expired or conflicting evidence alone retains ordinary unknown-source semantics"
        );
        shared.revoke();
        assert!(replay.can_project());
        let cleaned = project_candidate_request_template_with_history(
            &request,
            &profile,
            None,
            replay.project(|| target),
            None,
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&cleaned.bytes).unwrap();
        let text = value.to_string();
        assert!(
            !text.contains("deleted-cipher")
                && !text.contains("rs_deleted")
                && !text.contains("rs_portable")
        );
        assert!(text.contains("portable context"));
        assert_eq!(value["input"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn revoked_scope_proof_cleans_an_existing_projection_without_revoking_another_scope() {
        let store = ReasoningStore::default();
        let a = ContextHoldKey::for_runtime_test(241);
        let b = ContextHoldKey::for_runtime_test(242);
        let source = ReasoningSource {
            identity: [7; 32],
            openai_responses: false,
        };
        let fingerprint = [9; 32];
        {
            let mut items = store.items.lock();
            items.record(&a, &[fingerprint], Some(source), None, None);
            items.record(&b, &[fingerprint], Some(source), None, None);
        }
        let known = [(0, fingerprint)];
        let a_valid = store.projection_validities(&a, &known, &[Some(source)]);
        let b_valid = store.projection_validities(&b, &known, &[Some(source)]);
        let sources = [(0, source)];
        store.items.lock().revoke_scope(&a);
        let revoked = ReasoningReplayProjection {
            sources: &sources,
            target: Some(source),
            validities: &a_valid,
            evidence_valid: true,
            ..Default::default()
        };
        let unrelated = ReasoningReplayProjection {
            validities: &b_valid,
            ..revoked
        };
        assert!(matches!(revoked.action(0), ReasoningReplayAction::Foreign));
        assert!(matches!(
            unrelated.action(0),
            ReasoningReplayAction::Preserve
        ));
        store.items.lock().clear_scope(&b);
        assert!(
            matches!(unrelated.action(0), ReasoningReplayAction::Preserve),
            "ordinary unknown-source fallback retains its released meaning"
        );
    }

    #[test]
    fn expired_proof_keeps_stateless_summary_handling_and_current_source_proof() {
        let current = ReasoningSource {
            identity: [2; 32],
            openai_responses: true,
        };
        let replay = ResponsesReasoningReplay {
            sources: vec![
                (
                    0,
                    ReasoningSource {
                        identity: [1; 32],
                        openai_responses: false,
                    },
                ),
                (1, current),
            ],
            source_validities: vec![(
                0,
                SourceValidity {
                    expires: Some(Instant::now()),
                    identity: None,
                    proof: None,
                    revoked: None,
                },
            )],
            stateless_mixed_source: true,
            ..Default::default()
        };
        assert!(!replay.projection_valid());
        let projection = replay.project(|| current);
        assert!(matches!(
            projection.action(0),
            ReasoningReplayAction::PortableSummary
        ));
        assert!(matches!(
            projection.action(1),
            ReasoningReplayAction::Preserve
        ));
        let expired = ResponsesReasoningReplay::expired_for_test();
        assert!(!expired.projection_valid());
        assert!(matches!(
            expired.project(|| current).action(0),
            ReasoningReplayAction::PortableSummary
        ));
    }

    #[test]
    fn stateless_openai_replay_keeps_old_summaries_without_resolving_old_ids() {
        let body = json!({
            "model": "route", "store": false, "stream": true,
            "input": [
                {"role":"user","content":"Earlier task"},
                {"type":"reasoning","id":"rs_old_absent","summary":[
                    {"type":"summary_text","text":"An earlier portable summary"}]},
                {"type":"reasoning","id":"rs_old_null","encrypted_content":null,"summary":[
                    {"type":"summary_text","text":"Another earlier summary"}]},
                {"type":"reasoning","id":"rs_same_source","summary":[
                    {"type":"summary_text","text":"Same-source history"}]},
                {"type":"reasoning","id":"rs_unknown_ciphertext","summary":[],"encrypted_content":"opaque"},
                {"type":"reasoning","id":"rs_reference_only","summary":[]},
                {"type":"reasoning","id":"rs_native_extension","summary":[
                    {"type":"summary_text","text":"Unknown history"}],"provider_extension":true},
                {"type":"reasoning","id":"rs_incomplete","status":"incomplete","summary":[
                    {"type":"summary_text","text":"Incomplete history"}]},
                {"type":"function_call","id":"fc_original","call_id":"call_a","name":"lookup","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_a","output":"result"},
                {"role":"user","content":"Current task"}
            ]
        });
        let request = decode_ingress_request(IngressProtocol::Responses, &body).unwrap();
        let original = request.clone();
        let mut profile = CandidateProtocolProfile::exact_portable_path(
            IngressProtocol::Responses,
            IngressProtocol::Responses,
            "fixture",
            fixed_reasoning("fixture"),
        );
        profile.capability.native_provider_state = NativeProviderStateEmission::Native;
        profile.capability.request.provider_state = Fidelity::Exact;
        profile.capability.response.provider_state = Fidelity::Exact;
        let openai = "https://api.openai.com/v1/responses";
        let openai_source = ReasoningSource::for_profile(&profile, openai, "openai-key");

        for (endpoint, mixed_sources, expected_removed) in [
            (openai, true, 2),
            (openai, false, 0),
            ("http://127.0.0.1:28001/v1/responses", true, 0),
            ("https://api.openai.com.example/v1/responses", true, 0),
        ] {
            // An upgraded process has no delivery evidence for the older IDs.
            let replay = ResponsesReasoningReplay {
                sources: if endpoint == openai {
                    vec![(3, openai_source)]
                } else {
                    Vec::new()
                },
                stateless_mixed_source: mixed_sources,
                ..Default::default()
            };
            let reasoning =
                replay.project(|| ReasoningSource::for_profile(&profile, endpoint, "openai-key"));
            let template = project_candidate_request_template_with_history(
                &request, &profile, None, reasoning, None,
            )
            .unwrap();
            let rendered: Value = serde_json::from_slice(&template.bytes).unwrap();
            let mut expected = body["input"].clone();
            if expected_removed != 0 {
                for index in [1, 2] {
                    expected[index].as_object_mut().unwrap().remove("id");
                }
            }
            assert_eq!(rendered["input"], expected, "{endpoint}");
            assert_eq!(template.reasoning_history_removed, expected_removed);
            assert_eq!(request, original);
        }
    }
}

#[cfg(test)]
mod native_tests;
