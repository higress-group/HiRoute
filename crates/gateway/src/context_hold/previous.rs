//! A previous HMAC generation may supply a verified routing preference only.
use std::time::Instant;

use crate::ports::ExecutionScope;
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::model_ir::ModelRequestIRV1;
use crate::server::core_runtime::profiles::HoldPreferenceV1;
use crate::server::remote::bundle::{SessionIdentityKeys, SharedStateIdentityKey};
use crate::server::request_plan::AuthorizedRequestPlan;

use super::ContextRequest;
use super::history::{observed_history_with_mode, visible_history_with_mode};
use super::shared::{SharedHoldAddress, SharedHoldStore};
use super::store::SharedHoldValue;

#[derive(Clone)]
pub(crate) struct PreviousHoldPreference {
    preference: HoldPreferenceV1,
    identity: SharedStateIdentityKey,
    expires_at: Instant,
}

impl PreviousHoldPreference {
    pub(crate) fn preference_if_valid(&self) -> Option<HoldPreferenceV1> {
        (self.identity.readable() && Instant::now() < self.expires_at)
            .then(|| self.preference.clone())
    }
}

/// The caller has observed a genuine current-generation root-address miss.
/// Branch addresses require an independently proven previous-generation mapping.
pub(crate) async fn read_hint(
    backend: &SharedHoldStore,
    identities: &SessionIdentityKeys,
    authorized: &AuthorizedRequestPlan,
    input: ContextRequest<'_, '_>,
    preferences: &[HoldPreferenceV1],
    scope: &ExecutionScope,
) -> Option<PreviousHoldPreference> {
    if authorized.planner_policy().complexity_strategy.is_some() {
        return None;
    }
    let snapshot = authorized.request_snapshot()?;
    for previous in identities
        .read_candidates()
        .into_iter()
        .filter(|candidate| candidate.version() != identities.current().version())
    {
        scope.ensure_active().ok()?;
        let identity = previous.context_hold()?;
        let mode = snapshot.read_fingerprint_mode(previous.version())?;
        let address = SharedHoldAddress::new(
            previous,
            identity,
            identity.digest(),
            snapshot.version.bundle_revision,
        )?;
        if address.writable() {
            return None;
        }
        let record = backend.load(&address, scope).await.ok()??;
        let expires_at = Instant::now().checked_add(record.remaining_ttl)?;
        let preference = verify_original(
            &record.value,
            input.request,
            Some(input.replay),
            &snapshot.correlation_key(),
            &mode,
            preferences,
        )?;
        scope.ensure_active().ok()?;
        if snapshot.is_valid()
            && identity.readable()
            && snapshot.read_fingerprint_mode(previous.version()).is_some()
            && Instant::now() < expires_at
        {
            return Some(PreviousHoldPreference {
                preference,
                identity: identity.clone(),
                expires_at,
            });
        }
    }
    None
}

fn verify_original(
    value: &SharedHoldValue,
    request: &ModelRequestIRV1,
    replay: Option<&crate::replay::ReplayStore>,
    nonce: &[u8; 32],
    mode: &FingerprintMode,
    preferences: &[HoldPreferenceV1],
) -> Option<HoldPreferenceV1> {
    if !matches!(mode, FingerprintMode::Shared(_)) {
        return None;
    }
    // Shared history encoding reads original canonical bytes with this pinned
    // generation. The legacy nonce argument is ignored in Shared mode.
    let evidence = if request.native_only {
        observed_history_with_mode(request, nonce, replay, mode)
    } else {
        visible_history_with_mode(request, nonce, replay, mode)
    }?;
    value.previous_preference(&evidence, preferences)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_hold::{ContextHoldKey, ContextHoldStore};
    use crate::server::core_runtime::adapters::decode_ingress_request;
    use crate::server::request_plan::IngressProtocol;
    use serde_json::json;
    use std::time::Instant;

    fn request(instruction: &str, first: &str, continued: bool) -> ModelRequestIRV1 {
        let mut input = vec![json!({"role":"user","content":first})];
        if continued {
            input.push(json!({"role":"assistant","content":"accepted answer"}));
            input.push(json!({"role":"user","content":"next actual turn"}));
        }
        decode_ingress_request(
            IngressProtocol::Responses,
            &json!({"model":"test","instructions":instruction,"input":input}),
        )
        .unwrap()
    }

    fn preference() -> HoldPreferenceV1 {
        HoldPreferenceV1 {
            stable_binding_id: "current-binding".into(),
            candidate_id: "current-candidate".into(),
            profile_digest: "sha256:current-profile".into(),
            reasoning_profile_id: "current-reasoning".into(),
            origin_group_id: "current-group".into(),
        }
    }

    fn previous_value(mode: &FingerprintMode) -> SharedHoldValue {
        let source = ContextHoldStore::default();
        let request = request("fixed setup", "actual first turn", false);
        let evidence = visible_history_with_mode(&request, &[1; 32], None, mode).unwrap();
        let now = Instant::now();
        let key = ContextHoldKey::for_runtime_test(71);
        let ticket = source.begin(key.clone(), &evidence, now).unwrap();
        source.complete(&ticket, preference(), now);
        source.export_shared(&key, now).unwrap().1
    }

    #[test]
    fn previous_generation_recomputes_original_bytes_and_only_returns_current_preference() {
        let previous = FingerprintMode::shared(1, [17; 32]);
        let current = FingerprintMode::shared(2, [34; 32]);
        let value = previous_value(&previous);
        let continued = request("fixed setup", "actual first turn", true);
        let candidates = [preference()];
        assert_eq!(
            verify_original(&value, &continued, None, &[99; 32], &previous, &candidates),
            Some(preference())
        );
        assert!(
            verify_original(&value, &continued, None, &[1; 32], &current, &candidates).is_none()
        );
        assert!(
            verify_original(
                &value,
                &continued,
                None,
                &[1; 32],
                &FingerprintMode::Local,
                &candidates
            )
            .is_none()
        );
        assert!(verify_original(&value, &continued, None, &[1; 32], &previous, &[]).is_none());
        let mut obsolete = preference();
        obsolete.profile_digest = "sha256:obsolete-profile".into();
        assert!(
            verify_original(&value, &continued, None, &[1; 32], &previous, &[obsolete]).is_none()
        );
    }

    #[test]
    fn previous_generation_rejects_rewritten_setup_or_prefix_and_missing_originals() {
        let previous = FingerprintMode::shared(1, [17; 32]);
        let value = previous_value(&previous);
        let candidates = [preference()];
        for changed in [
            request("changed setup", "actual first turn", true),
            request("fixed setup", "rewritten first turn", true),
        ] {
            assert!(
                verify_original(&value, &changed, None, &[1; 32], &previous, &candidates).is_none()
            );
        }
        let (root, manager, replay) = crate::runtime_fingerprint::strong_tests::replay();
        let mut continued = request("fixed setup", "actual first turn", true);
        crate::content_ref::externalize_model_request(&mut continued, &replay, 0).unwrap();
        assert!(
            verify_original(
                &value,
                &continued,
                Some(&replay),
                &[1; 32],
                &previous,
                &candidates
            )
            .is_some()
        );
        assert!(
            verify_original(&value, &continued, None, &[1; 32], &previous, &candidates).is_none()
        );
        drop(continued);
        drop(replay);
        drop(manager);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cached_previous_preference_expires_before_later_consumption() {
        use crate::server::dispatch::GatewayRequestAuthority;
        use crate::server::remote::bundle::{BundleClock, BundleInstaller, ClockSample, fixture};
        use hiroute_control_protocol::v1::{HmacKey, sync_config_response};
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };
        use std::time::Duration;

        struct Clock {
            base: Instant,
            elapsed: AtomicU64,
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
        let clock = Arc::new(Clock {
            base: Instant::now(),
            elapsed: AtomicU64::new(0),
        });
        let installer = Arc::new(
            BundleInstaller::new(
                hiroute_domain::WorkspaceId::default(),
                clock.clone(),
                hiroute_domain::NativeProxyEnvironmentV1::from_variables(
                    "previous-test".into(),
                    [],
                ),
            )
            .unwrap(),
        );
        let mut response = fixture::full_response(1, 1_000_000, 120_000, None);
        let Some(sync_config_response::Configuration::FullBundle(bundle)) =
            response.configuration.as_mut()
        else {
            unreachable!()
        };
        bundle.write_hmac_key.as_mut().unwrap().key_epoch = 2;
        bundle.write_hmac_key.as_mut().unwrap().key = vec![34; 32];
        bundle.previous_read_hmac_key = Some(HmacKey {
            key_epoch: 1,
            key: vec![17; 32],
            validity: Some(fixture::validity(1_000_000, 20_000)),
        });
        fixture::seal(bundle);
        response.target_version = bundle.version.clone();
        installer.apply_verified_response(&response).unwrap();
        let authorized = GatewayRequestAuthority::new(installer)
            .authorize_bytes(
                IngressProtocol::Responses,
                Some("Bearer enterprise-client-v1"),
                br#"{"model":"enterprise-smoke"}"#,
                Instant::now(),
            )
            .unwrap();
        let snapshot = authorized.request_snapshot().unwrap();
        let request = request("fixed setup", "actual first turn", true);
        let mut headers = http::HeaderMap::new();
        headers.insert("thread-id", "thread-1".parse().unwrap());
        headers.insert("session-id", "session-1".parse().unwrap());
        let identity = crate::context_hold::identity_facts(
            &authorized,
            IngressProtocol::Responses,
            &headers,
            &json!({}),
            &request,
            &snapshot.correlation_key(),
            &snapshot.correlation_key(),
        );
        let identities = SessionIdentityKeys::capture(
            snapshot,
            &authorized,
            IngressProtocol::Responses,
            &identity,
        )
        .unwrap();
        let candidate = PreviousHoldPreference {
            preference: preference(),
            identity: identities.read_candidates()[1]
                .context_hold()
                .unwrap()
                .clone(),
            expires_at: Instant::now() + Duration::from_secs(60),
        };
        assert_eq!(candidate.preference_if_valid(), Some(preference()));
        let mut expired_value = candidate.clone();
        expired_value.expires_at = Instant::now();
        assert!(expired_value.preference_if_valid().is_none());
        clock.elapsed.store(21_000, Ordering::SeqCst);
        assert!(snapshot.is_valid());
        assert!(candidate.preference_if_valid().is_none());
    }
}
