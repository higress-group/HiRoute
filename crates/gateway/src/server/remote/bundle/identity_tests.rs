use super::*;
use crate::server::composition::RuntimePublicationFeed;
use crate::server::core_runtime::observation::{
    GatewayObservation, GatewayObservationSinks, RequestObservation,
};
use crate::server::dispatch::GatewayRequestAuthority;
use crate::server::request_plan::IngressProtocol;
use hiroute_control_protocol::v1::{self, sync_config_response};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct Clock {
    base: Instant,
    elapsed: AtomicU64,
}
impl Clock {
    fn advance(&self, ms: u64) {
        self.elapsed.fetch_add(ms, Ordering::SeqCst);
    }
}
impl BundleClock for Clock {
    fn sample(&self) -> ClockSample {
        let elapsed = self.elapsed.load(Ordering::SeqCst);
        ClockSample {
            unix_ms: 1_000_000 + elapsed,
            monotonic: self.base + Duration::from_millis(elapsed),
        }
    }
}
fn installer() -> (Arc<Clock>, Arc<BundleInstaller>) {
    installer_at_revision(1)
}

fn installer_at_revision(revision: u64) -> (Arc<Clock>, Arc<BundleInstaller>) {
    let clock = Arc::new(Clock {
        base: Instant::now(),
        elapsed: AtomicU64::new(0),
    });
    let installer = Arc::new(
        BundleInstaller::new(
            WorkspaceId::default(),
            clock.clone(),
            NativeProxyEnvironmentV1::from_variables("identity-test".into(), []),
        )
        .unwrap(),
    );
    installer
        .apply_verified_response(&fixture::full_response(revision, 1_000_000, 120_000, None))
        .unwrap();
    (clock, installer)
}
fn rotated(secret: u8) -> v1::SyncConfigResponse {
    let mut response = fixture::full_response(1, 1_000_000, 120_000, None);
    let Some(sync_config_response::Configuration::FullBundle(bundle)) =
        response.configuration.as_mut()
    else {
        unreachable!()
    };
    bundle.version.as_mut().unwrap().bundle_revision = 2;
    bundle.write_hmac_key.as_mut().unwrap().key_epoch = 2;
    bundle.write_hmac_key.as_mut().unwrap().key = vec![secret; 32];
    bundle.previous_read_hmac_key = Some(v1::HmacKey {
        key_epoch: 1,
        key: vec![17; 32],
        validity: Some(fixture::validity(1_000_000, 20_000)),
    });
    fixture::seal(bundle);
    response.target_version = bundle.version.clone();
    response
}
fn observation(installer: &Arc<BundleInstaller>, body: bool, reliable: bool) -> RequestObservation {
    let mut headers = http::HeaderMap::new();
    let mut document =
        json!({"model":"enterprise-smoke","input":[{"role":"user","content":"same actual input"}]});
    if reliable {
        if body {
            document["client_metadata"] = json!({"thread_id":"thread-1","session_id":"session-1"});
        } else {
            headers.insert("thread-id", "thread-1".parse().unwrap());
            headers.insert("session-id", "session-1".parse().unwrap());
        }
    }
    observe_document(installer, "enterprise-client-v1", &document, &headers)
}

fn observe_document(
    installer: &Arc<BundleInstaller>,
    token: &str,
    document: &serde_json::Value,
    headers: &http::HeaderMap,
) -> RequestObservation {
    use crate::context_hold::{ContextHoldKey, ContextHoldStore, ContextRequest};
    use crate::replay::{ReplayConfig, ReplayManager};
    use hiroute_gateway_core::runtime::body::BudgetTree;

    let protocol = IngressProtocol::Responses;
    let authority = GatewayRequestAuthority::new(installer.clone());
    let authorized = authority
        .authorize_bytes(
            protocol,
            Some(&format!("Bearer {token}")),
            &serde_json::to_vec(document).unwrap(),
            Instant::now(),
        )
        .unwrap();
    let mut request =
        crate::server::core_runtime::adapters::decode_ingress_request(protocol, document).unwrap();
    static NEXT_REPLAY_ROOT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "hiroute-observation-identity-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT_REPLAY_ROOT.fetch_add(1, Ordering::Relaxed),
    ));
    let manager = ReplayManager::open(ReplayConfig {
        root: root.clone(),
        ..ReplayConfig::production_default()
    })
    .unwrap();
    let replay = manager
        .begin_request(
            BudgetTree::new(1024 * 1024, 1024 * 1024)
                .unwrap()
                .stream(1024 * 1024)
                .unwrap(),
        )
        .unwrap();
    crate::content_ref::externalize_model_request(&mut request, &replay, 8 * 1024).unwrap();
    let local = ContextHoldStore::default();
    let observer = GatewayObservation::with_sinks(512 * 1024, GatewayObservationSinks::discard());
    let prepared = crate::context_hold::prepare_context(
        &local,
        &observer.correlation_key(),
        &authorized,
        ContextRequest {
            ingress: protocol,
            headers,
            document: &crate::context_hold::context_document(document),
            request: &request,
            semantic_request: Some(&request),
            user_origin_unverified: request.native_only,
            replay: &replay,
        },
        Instant::now(),
    );
    if prepared.identity.reliable_observation_identity().is_none() {
        assert!(prepared.hold.is_none());
        assert!(prepared.identity.observation_identity().is_none());
        let key = authorized.request_snapshot().unwrap().correlation_key();
        assert!(
            ContextHoldKey::from_request(&authorized, protocol, &prepared.identity, &key).is_none()
        );
        assert!(
            ContextHoldKey::routing_history(&authorized, protocol, &prepared.identity, &key)
                .is_none()
        );
        assert!(
            ContextHoldKey::responses_reasoning(&authorized, protocol, &prepared.identity, &key)
                .is_none()
        );
    }
    let observation = observer.begin_request_with_content(
        &authorized,
        protocol,
        &prepared.identity,
        false,
        Some((
            headers,
            hiroute_diagnostics::event::NativeInputProjection::Wire,
        )),
    );
    drop(prepared);
    drop((replay, manager));
    std::fs::remove_dir_all(root).unwrap();
    observation
}

#[test]
fn independent_replicas_and_header_body_paths_share_the_same_scopes() {
    let (_, a) = installer();
    let (_, b) = installer();
    let head = observation(&a, false, true);
    let body = observation(&b, true, true);
    assert_eq!(
        head.metadata().conversation_id,
        body.metadata().conversation_id
    );
    let head = head.shared_identity().unwrap();
    let body = body.shared_identity().unwrap();
    assert_eq!(
        serde_json::to_value(head).unwrap(),
        serde_json::to_value(body).unwrap()
    );
    for identity in [head, body] {
        let current = identity.current();
        assert!(
            current
                .context_hold()
                .unwrap()
                .writable_for(current.version())
        );
        assert!(current.routing_history().is_some());
        assert!(current.reasoning().is_some());
        assert!(current.agent_history().is_some());
    }
}

#[test]
fn absent_native_identity_groups_only_observation_across_replicas() {
    let (_, a) = installer();
    let (_, b) = installer();
    let first = observation(&a, false, false);
    let headers = http::HeaderMap::new();
    let continued = observe_document(
        &b,
        "enterprise-client-v1",
        &json!({
            "model":"enterprise-smoke",
            "provider_extension":true,
            "input":[
                {"role":"user","content":"same actual input"},
                {"role":"assistant","content":"reply"},
                {"role":"user","content":"another turn"}
            ]
        }),
        &headers,
    );
    assert_eq!(
        first.metadata().conversation_id,
        continued.metadata().conversation_id
    );
    assert_ne!(first.metadata().request_id, continued.metadata().request_id);
    assert_ne!(first.metadata().turn_id, continued.metadata().turn_id);
    for request in [first, continued] {
        assert!(request.shared_identity().is_none());
        assert_eq!(request.metadata().session_scope, "conversation");
        assert_eq!(
            request.metadata().correlation_provenance,
            "gateway_generated"
        );
    }
}

#[test]
fn inferred_observation_is_scoped_to_full_input_grant_and_correlation_key() {
    let (_, a) = installer();
    let (_, other_grant) = installer_at_revision(2);
    let headers = http::HeaderMap::new();
    let prefix = "same ".repeat(500);
    let first = json!({"model":"enterprise-smoke","input":format!("{prefix}a")});
    let different = json!({"model":"enterprise-smoke","input":format!("{prefix}b")});
    let original = observe_document(&a, "enterprise-client-v1", &first, &headers);
    let different = observe_document(&a, "enterprise-client-v1", &different, &headers);
    let other_grant = observe_document(&other_grant, "enterprise-client-v2", &first, &headers);
    a.apply_verified_response(&rotated(34)).unwrap();
    let rotated = observe_document(&a, "enterprise-client-v1", &first, &headers);
    for request in [different, other_grant, rotated] {
        assert!(request.shared_identity().is_none());
        assert_eq!(request.metadata().session_scope, "conversation");
        assert_ne!(
            original.metadata().conversation_id,
            request.metadata().conversation_id
        );
    }
}

#[test]
fn externalized_first_user_keeps_observation_identity_across_tool_continuations() {
    let (_, first_replica) = installer();
    let (_, second_replica) = installer();
    let headers = http::HeaderMap::new();
    // Production externalizes this text before identity preparation. Its entire
    // value, including the tail, must remain the observation anchor.
    let prompt = format!(
        "<system-reminder data-role=\"user-context\">{}\n</system-reminder>\ntask A",
        "上下文 ".repeat(2000)
    );
    let first = observe_document(
        &first_replica,
        "enterprise-client-v1",
        &json!({"model":"enterprise-smoke","input":[
            {"role":"user","content":prompt},
            {"type":"function_call","call_id":"tool-1","name":"lookup","arguments":"{}"}
        ]}),
        &headers,
    );
    let continued = observe_document(
        &second_replica,
        "enterprise-client-v1",
        &json!({"model":"enterprise-smoke","input":[
            {"role":"user","content":prompt},
            {"type":"function_call","call_id":"tool-1","name":"lookup","arguments":"{}"},
            {"type":"function_call_output","call_id":"tool-1","output":"actual result"}
        ]}),
        &headers,
    );
    let different = observe_document(
        &second_replica,
        "enterprise-client-v1",
        &json!({"model":"enterprise-smoke","input":prompt.replace("task A", "task B")}),
        &headers,
    );
    assert_eq!(
        first.metadata().conversation_id,
        continued.metadata().conversation_id
    );
    assert_ne!(
        first.metadata().conversation_id,
        different.metadata().conversation_id
    );
    for request in [first, continued, different] {
        assert_eq!(request.metadata().session_scope, "conversation");
        assert_eq!(
            request.metadata().correlation_provenance,
            "gateway_generated"
        );
        assert!(request.shared_identity().is_none());
    }
}

#[test]
fn unsafe_or_missing_first_user_stays_request_scoped() {
    let (_, a) = installer();
    let mut conflict = http::HeaderMap::new();
    conflict.insert("session-id", "header-session".parse().unwrap());
    let mut invalid = http::HeaderMap::new();
    invalid.append("session-id", "one".parse().unwrap());
    invalid.append("session-id", "two".parse().unwrap());
    let mut auxiliary = http::HeaderMap::new();
    auxiliary.insert("x-hiroute-agent", "hermes".parse().unwrap());
    auxiliary.insert("x-hiroute-request-purpose", "summary".parse().unwrap());
    let input = json!({"model":"enterprise-smoke","input":"actual input"});
    for (headers, document) in [
        (
            conflict,
            json!({"model":"enterprise-smoke","input":"actual input","client_metadata":{"session_id":"body-session"}}),
        ),
        (invalid, input.clone()),
        (auxiliary, input),
        (
            http::HeaderMap::new(),
            json!({"model":"enterprise-smoke","input":[]}),
        ),
        (
            http::HeaderMap::new(),
            json!({"model":"enterprise-smoke","input":[
                {"role":"user","content":[{"type":"input_image","image_url":"https://example.invalid/image.png"}]},
                {"role":"user","content":"later text"}
            ]}),
        ),
        (
            http::HeaderMap::new(),
            json!({"model":"enterprise-smoke","input":[
                {"role":"user","content":"actual input","unknown_message_extension":true}
            ]}),
        ),
        (
            http::HeaderMap::new(),
            json!({"model":"enterprise-smoke","input":[
                {"role":"user","content":"ancestor input"},
                {"type":"agent_message","author":"peer","recipient":"agent",
                 "content":[{"type":"input_text","text":"peer input"}]},
                {"type":"function_call_output","call_id":"tool","output":"result"}
            ]}),
        ),
    ] {
        let one = observe_document(&a, "enterprise-client-v1", &document, &headers);
        let two = observe_document(&a, "enterprise-client-v1", &document, &headers);
        assert!(one.shared_identity().is_none());
        assert_eq!(one.metadata().session_scope, "request_scoped");
        assert_eq!(one.metadata().correlation_provenance, "unproven");
        assert_ne!(
            one.metadata().conversation_id,
            two.metadata().conversation_id
        );
    }
}

#[test]
fn rotation_reads_the_previous_address_but_only_the_new_address_is_writable() {
    let (_, installer) = installer();
    let old = observation(&installer, false, true);
    installer.apply_verified_response(&rotated(34)).unwrap();
    let new = observation(&installer, true, true);
    let old = old.shared_identity().unwrap().current();
    let keys = new.shared_identity().unwrap();
    let candidates = keys.read_candidates();
    assert_eq!(candidates.len(), 2);
    assert_ne!(
        candidates[0].observation_session_id(),
        old.observation_session_id()
    );
    assert_eq!(
        candidates[1].observation_session_id(),
        old.observation_session_id()
    );
    assert_eq!(
        candidates[1].context_hold().unwrap().digest(),
        old.context_hold().unwrap().digest()
    );
    assert!(
        !old.context_hold()
            .unwrap()
            .writable_for(candidates[0].version())
    );
    assert!(
        !candidates[1]
            .context_hold()
            .unwrap()
            .writable_for(candidates[0].version())
    );
    let mut values = std::collections::BTreeMap::new();
    values.insert(
        old.context_hold().unwrap().digest().to_string(),
        "old-value",
    );
    let read = |values: &std::collections::BTreeMap<String, &'static str>| {
        candidates
            .iter()
            .find_map(|candidate| values.get(candidate.context_hold()?.digest()).copied())
    };
    assert_eq!(read(&values), Some("old-value"));
    let current = candidates[0].context_hold().unwrap();
    assert!(current.writable_for(candidates[0].version()));
    values.insert(current.digest().into(), "new-value");
    assert_eq!(read(&values), Some("new-value"));
}

#[test]
fn captured_previous_read_addresses_expire_without_renewal() {
    let (clock, installer) = installer();
    installer.apply_verified_response(&rotated(34)).unwrap();
    let observation = observation(&installer, false, true);
    let keys = observation.shared_identity().unwrap();
    let previous = keys.read_candidates()[1].context_hold().unwrap().clone();
    assert!(previous.readable());
    clock.advance(21_000);
    assert!(!previous.readable());
    assert_eq!(keys.read_candidates().len(), 1);
    assert_eq!(
        serde_json::to_value(keys).unwrap()["read_candidates"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(installer.pin().is_some());
}

#[test]
fn unchanged_secret_material_still_uses_distinct_key_epoch_addresses() {
    let (_, installer) = installer();
    let old = observation(&installer, false, true);
    let old_inferred = observation(&installer, false, false);
    installer.apply_verified_response(&rotated(17)).unwrap();
    let new = observation(&installer, false, true);
    let new_inferred = observation(&installer, false, false);
    assert_eq!(
        old_inferred.metadata().conversation_id,
        new_inferred.metadata().conversation_id
    );
    assert!(old_inferred.shared_identity().is_none());
    assert!(new_inferred.shared_identity().is_none());
    assert_eq!(
        old.metadata().conversation_id,
        new.metadata().conversation_id
    );
    let old = old
        .shared_identity()
        .unwrap()
        .current()
        .context_hold()
        .unwrap();
    let current = new.shared_identity().unwrap().current();
    assert_ne!(old.digest(), current.context_hold().unwrap().digest());
    assert!(!old.writable_for(current.version()));
}

#[test]
fn known_previous_epoch_cannot_be_rebound_to_different_secret_material() {
    let (_, installer) = installer();
    let mut response = rotated(34);
    let Some(sync_config_response::Configuration::FullBundle(bundle)) =
        response.configuration.as_mut()
    else {
        unreachable!()
    };
    bundle.previous_read_hmac_key.as_mut().unwrap().key = vec![99; 32];
    fixture::seal(bundle);
    response.target_version = bundle.version.clone();
    assert!(matches!(
        installer.apply_verified_response(&response),
        Err(BundleError::Rollback)
    ));
    assert_eq!(installer.confirmed_version().unwrap().bundle_revision, 1);
}
