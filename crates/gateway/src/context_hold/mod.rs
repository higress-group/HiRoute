pub(crate) mod fingerprint;
mod history;
mod identity;
mod previous;
mod replay_json;
mod routing;
mod shared;
pub(crate) mod shared_runtime;
mod store;

use std::time::Instant;

use http::HeaderMap;
use serde_json::Value;

use crate::replay::ReplayStore;
use crate::server::core_runtime::model_ir::ModelRequestIRV1;
use crate::server::request_plan::{AuthorizedRequestPlan, IngressProtocol};

pub(crate) use history::{
    HistoryEvidence, branch_anchors_with_mode, observed_history_with_replay,
    visible_history_with_mode,
};
#[cfg(test)]
pub(crate) use history::{branch_anchors, visible_history, visible_history_with_replay};
pub(crate) use replay_json::{
    CanonicalJsonReplayCursor, JsonFuel, JsonPumpStatus, write_canonical_json_with_replay,
};

#[derive(Clone, Debug)]
pub(crate) struct HistoryAnchors {
    pub(crate) complete: [u8; 32],
    pub(crate) prefixes: Vec<(usize, [u8; 32])>,
    /// Exact raw JSON bytes bound a prefix without canonical equivalence proof.
    pub(crate) contextual: bool,
}
pub(crate) use identity::{ContextIdentityFacts, identity_facts};
pub(crate) use routing::hermes_observed_input;
#[cfg(test)]
pub(crate) use routing::{NativeCheckpoint, NativeUserOrigin};
pub(crate) use routing::{
    NativeInput, NativeMessageWindow, NativeUserTurn, dsh_user_turns, native_input,
};
pub(crate) use store::{
    ContextHoldKey, ContextHoldStore, HistoryContinuity, HoldCompleteOutcome, HoldCompletion,
    HoldTicket, PreparedHold, ScopeKind,
};

#[derive(Clone, Copy)]
pub(crate) struct ContextRequest<'a, 'request> {
    pub(crate) ingress: IngressProtocol,
    pub(crate) headers: &'a HeaderMap,
    pub(crate) document: &'a Value,
    pub(crate) request: &'request ModelRequestIRV1,
    pub(crate) semantic_request: Option<&'request ModelRequestIRV1>,
    pub(crate) user_origin_unverified: bool,
    pub(crate) replay: &'request ReplayStore,
}

pub(crate) struct PreparedContext<'request> {
    pub(crate) identity: ContextIdentityFacts,
    pub(crate) hold: Option<PreparedHold<'request>>,
    pub(crate) native_user_unavailable: bool,
    pub(crate) retry_setup: Option<[u8; 32]>,
}

/// Native identity and routing enrichment read only these metadata roots. Keep
/// their pre-externalization values while moving the full document into the IR.
/// Prompt/history content still comes exclusively from the current request.
pub(crate) fn context_document(document: &Value) -> Value {
    Value::Object(
        ["metadata", "client_metadata"]
            .into_iter()
            .filter_map(|key| {
                document
                    .get(key)
                    .map(|value| (key.to_owned(), value.clone()))
            })
            .collect(),
    )
}

#[cfg(test)]
pub(crate) fn prepare_context<'request>(
    store: &ContextHoldStore,
    observation_key: &[u8; 32],
    authorized: &AuthorizedRequestPlan,
    input: ContextRequest<'_, 'request>,
    now: Instant,
) -> PreparedContext<'request> {
    prepare_context_inner(store, observation_key, authorized, input, now, false)
}

fn prepare_context_inner<'request>(
    store: &ContextHoldStore,
    observation_key: &[u8; 32],
    authorized: &AuthorizedRequestPlan,
    input: ContextRequest<'_, 'request>,
    now: Instant,
    shared_probe: bool,
) -> PreparedContext<'request> {
    let ContextRequest {
        ingress,
        headers,
        document,
        request,
        semantic_request,
        user_origin_unverified,
        replay,
    } = input;
    let mut identity = store.digest_key_for_request(authorized).map_or_else(
        ContextIdentityFacts::request_scoped,
        |hold_key| {
            identity_facts(
                authorized,
                ingress,
                headers,
                document,
                request,
                &hold_key,
                observation_key,
            )
        },
    );
    if let Some(snapshot) = authorized.request_snapshot() {
        identity.prepare_enterprise_observation(
            semantic_request.unwrap_or(request),
            headers,
            &snapshot.correlation_key(),
            replay,
        );
    }
    if user_origin_unverified {
        identity.mark_routing_origin_unverified();
    }
    let native = identity.native_checkpoint();
    // Known continuations/auxiliary calls must not reinterpret a synthetic User.
    // Unknown origin alone does not make a usable request unavailable.
    let mut native_user_unavailable = native.user_origin == routing::NativeUserOrigin::ExistingTurn;
    let mode = authorized.request_snapshot().map_or_else(
        crate::runtime_fingerprint::FingerprintMode::default,
        |snapshot| snapshot.fingerprint_mode(),
    );
    let history = store
        .digest_key_for_request(authorized)
        .and_then(|hold_key| {
            let history = if request.native_only {
                history::observed_history_with_mode(request, &hold_key, Some(replay), &mode)
            } else {
                visible_history_with_mode(request, &hold_key, Some(replay), &mode)
            }?;
            Some((history, hold_key))
        });
    // The retry fingerprint belongs to this immutable request. Keep it even
    // when the optional affinity checkpoint is busy or cannot be measured.
    let retry_setup = history
        .as_ref()
        .map(|(history, _)| history.instruction_digest);
    let ticket = history.and_then(|(history, hold_key)| {
        let history = history.with_semantic_request(semantic_request)?;
        let key = ContextHoldKey::from_request(authorized, ingress, &identity, &hold_key)?;
        let mut prepared = store.prepare_request(key, &history, request, now)?;
        prepared.set_native(native);
        native_user_unavailable = prepared.native_user_unavailable();
        if !shared_probe && !prepared.history_can_capture() {
            return None;
        }
        prepared.set_history_key(ContextHoldKey::routing_history(
            authorized, ingress, &identity, &hold_key,
        )?);
        Some(prepared)
    });
    PreparedContext {
        identity,
        hold: ticket,
        native_user_unavailable,
        retry_setup,
    }
}
