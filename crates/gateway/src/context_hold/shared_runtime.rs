//! Request-owned Redis coordination. Every network operation uses owned snapshots.
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::ports::ExecutionScope;
use crate::server::core_runtime::profiles::HoldPreferenceV1;
use crate::server::remote::bundle::{SessionIdentity, SessionIdentityKeys};
use crate::server::request_plan::AuthorizedRequestPlan;

use super::shared::{
    SharedHoldAddress, SharedHoldError, SharedHoldStore, SharedHoldVersion, SharedHoldWrite,
    new_op_id,
};
use super::{ContextHoldKey, ContextHoldStore, ContextRequest, HoldTicket, PreparedContext};

#[derive(Clone)]
pub(crate) struct SharedHoldSession {
    backend: Arc<SharedHoldStore>,
    identity: SessionIdentity,
    address: SharedHoldAddress,
    version: Arc<Mutex<Option<SharedHoldVersion>>>,
    preferences: Arc<[HoldPreferenceV1]>,
    scope: ExecutionScope,
    pub(crate) degraded: bool,
    pub(crate) unusable: bool,
    conflict_rebuild: bool,
    current_missing: bool,
    previous_hint: Option<super::previous::PreviousHoldPreference>,
}

impl fmt::Debug for SharedHoldSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SharedHoldSession")
            .field("degraded", &self.degraded)
            .finish_non_exhaustive()
    }
}

pub(crate) async fn prepare_context<'request>(
    store: &ContextHoldStore,
    observation_key: &[u8; 32],
    authorized: &AuthorizedRequestPlan,
    input: ContextRequest<'_, 'request>,
    scope: ExecutionScope,
) -> PreparedContext<'request> {
    let shared_probe = store.shared.is_some() && authorized.request_snapshot().is_some();
    let mut prepared = super::prepare_context_inner(
        store,
        observation_key,
        authorized,
        input,
        Instant::now(),
        shared_probe,
    );
    let Some(backend) = store.shared.as_ref() else {
        return prepared;
    };
    let Some(snapshot) = authorized.request_snapshot() else {
        return prepared;
    };
    let Some(identities) =
        SessionIdentityKeys::capture(snapshot, authorized, input.ingress, &prepared.identity)
    else {
        prepared.hold = None;
        return prepared;
    };
    let Some(hold) = prepared.hold.take() else {
        return prepared;
    };
    if backend
        .governance()
        .link(&identities, &scope)
        .await
        .is_err()
    {
        return prepared;
    }
    let identity = identities.current().clone();
    let Some(identity_key) = identity.context_hold() else {
        return prepared;
    };
    let Some(address) = SharedHoldAddress::new(
        &identity,
        identity_key,
        &hold.key().scope_id(),
        snapshot.version.bundle_revision,
    ) else {
        return prepared;
    };
    let mut shared = SharedHoldSession {
        backend: Arc::clone(backend),
        identity,
        address,
        version: Arc::new(Mutex::new(None)),
        preferences: authorized_preferences(authorized, input.request).into(),
        scope,
        degraded: false,
        unusable: false,
        conflict_rebuild: false,
        current_missing: false,
        previous_hint: None,
    };
    let mut hold = if authorized.planner_policy().complexity_strategy.is_some() {
        Some(hold)
    } else {
        shared.load(store, hold.key()).await;
        if shared.current_missing {
            shared.previous_hint = super::previous::read_hint(
                &shared.backend,
                &identities,
                authorized,
                input,
                &shared.preferences,
                &shared.scope,
            )
            .await;
        }
        store.reprepare_shared(hold, Instant::now())
    };
    if let Some(hold) = hold.as_mut() {
        hold.shared = Some(shared);
        prepared.native_user_unavailable = hold.native_user_unavailable();
    }
    prepared.hold = hold;
    prepared
}

impl SharedHoldSession {
    async fn load(&mut self, store: &ContextHoldStore, key: &ContextHoldKey) {
        let state = store.shared_mirror_state(key, Instant::now());
        let token = state.as_ref().map(|(token, _, _)| *token);
        match self.backend.load(&self.address, &self.scope).await {
            Ok(Some(record)) => {
                let version = record.version.clone();
                if let Some((_, Some(base), true)) = state.as_ref() {
                    if base == &version {
                        *self.version.lock() = Some(version);
                        receipt("recovered", key, false, false);
                        return;
                    }
                    self.conflict_rebuild = true;
                }
                let imported_token = store.import_shared_record(
                    key.clone(),
                    token,
                    record,
                    &self.preferences,
                    Instant::now(),
                );
                if let Some(imported_token) = imported_token {
                    *self.version.lock() = Some(version);
                    if self.conflict_rebuild {
                        store.invalidate_shared(key, Some(imported_token));
                    }
                } else {
                    self.unusable = true;
                }
                receipt("redis", key, false, self.conflict_rebuild);
            }
            Ok(None) => {
                self.current_missing = true;
                store.invalidate_shared(key, token);
                *self.version.lock() = None;
                receipt("missing", key, false, false);
            }
            Err(error) if is_outage(error) => {
                *self.version.lock() = state.and_then(|(_, version, _)| version);
                self.degraded = true;
                receipt("local", key, false, false);
            }
            Err(_) => {
                store.invalidate_shared(key, token);
                self.unusable = true;
                receipt("invalid", key, false, false);
            }
        }
    }

    pub(crate) async fn on_branch(&self, store: &ContextHoldStore, key: &ContextHoldKey) -> Self {
        let mut scoped = self.clone();
        let address = self.identity.context_hold().and_then(|identity| {
            SharedHoldAddress::new(
                &self.identity,
                identity,
                &key.scope_id(),
                self.address.source_revision,
            )
        });
        let Some(address) = address else {
            scoped.unusable = true;
            return scoped;
        };
        scoped.address = address;
        scoped.version = Arc::new(Mutex::new(None));
        scoped.degraded = false;
        scoped.unusable = false;
        scoped.conflict_rebuild = false;
        scoped.current_missing = false;
        scoped.previous_hint = None;
        scoped.load(store, key).await;
        scoped
    }

    async fn publish(
        &self,
        store: &ContextHoldStore,
        ticket: &HoldTicket,
        completed: bool,
        scope: &ExecutionScope,
    ) -> bool {
        let Some((token, value, ttl)) =
            store.export_shared_for_ticket(ticket, completed, Instant::now())
        else {
            return false;
        };
        let expected = self.version.lock().clone();
        if self.degraded || self.unusable {
            return true;
        }
        let Some(op_id) = new_op_id() else {
            return false;
        };
        let started = Instant::now();
        let write = self
            .backend
            .compare_and_set(&self.address, expected.as_ref(), &value, ttl, &op_id, scope)
            .await;
        match write {
            Ok(SharedHoldWrite::Applied(version) | SharedHoldWrite::Duplicate(version)) => {
                let now = Instant::now();
                let synced = store.mark_shared_synced(
                    ticket.key(),
                    token,
                    version.clone(),
                    ttl.saturating_sub(now.saturating_duration_since(started)),
                    now,
                );
                *self.version.lock() = Some(version);
                if completed && synced {
                    receipt("delivered", ticket.key(), false, false);
                }
                synced
            }
            Ok(SharedHoldWrite::Conflict) => {
                store.invalidate_shared(ticket.key(), Some(token));
                receipt("conflict", ticket.key(), false, true);
                false
            }
            Err(_) => {
                receipt("write_failed", ticket.key(), false, false);
                false
            }
        }
    }
}

pub(crate) async fn publish_checkpoint(store: &ContextHoldStore, ticket: &mut HoldTicket) {
    let Some(shared) = ticket.shared.clone() else {
        return;
    };
    if shared.conflict_rebuild {
        ticket.hint = None;
        ticket.previous_success = None;
        ticket.cleaned_prefix_len = None;
    }
    let published = shared.publish(store, ticket, false, &shared.scope).await;
    if published && !shared.conflict_rebuild && ticket.hint.is_none() {
        ticket.hint = shared
            .previous_hint
            .as_ref()
            .and_then(super::previous::PreviousHoldPreference::preference_if_valid);
    }
    if !published {
        ticket.hint = None;
        ticket.previous_success = None;
        ticket.cleaned_prefix_len = None;
        ticket.shared = None;
    }
    receipt(
        if shared.degraded {
            "local_checked"
        } else {
            "redis_checked"
        },
        ticket.key(),
        ticket.hint.is_some(),
        shared.conflict_rebuild,
    );
}

pub(crate) fn publish_completion(store: &Arc<ContextHoldStore>, ticket: &HoldTicket) {
    if ticket.response_proof_pending {
        return;
    }
    let Some(shared) = ticket.shared.clone() else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    static COMPLETION_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
    let Ok(permit) = COMPLETION_SLOTS.try_acquire() else {
        return;
    };
    let store = Arc::clone(store);
    let ticket = ticket.clone();
    runtime.spawn(async move {
        let _permit = permit;
        let scope = ExecutionScope::new(
            Instant::now() + Duration::from_millis(500),
            tokio_util::sync::CancellationToken::new(),
        );
        shared.publish(&store, &ticket, true, &scope).await;
    });
}

fn is_outage(error: SharedHoldError) -> bool {
    matches!(error, SharedHoldError::Redis(error) if matches!(error.code,
        crate::shared_redis::RedisErrorCode::Unavailable
        | crate::shared_redis::RedisErrorCode::Timeout
        | crate::shared_redis::RedisErrorCode::Busy))
}

fn authorized_preferences(
    authorized: &AuthorizedRequestPlan,
    request: &crate::server::core_runtime::model_ir::ModelRequestIRV1,
) -> Vec<HoldPreferenceV1> {
    let Ok(bindings) = authorized.core_binding().candidate_bindings() else {
        return Vec::new();
    };
    let mut preferences = Vec::new();
    for binding in bindings {
        let Ok(attempt) = authorized.core_binding().resolve_attempt(*binding) else {
            continue;
        };
        let Ok(configs) = attempt.acquire_attempt_configs() else {
            continue;
        };
        let [config_id] = attempt.plan().config_cell_ids.as_ref() else {
            continue;
        };
        let Some(config) = configs.value(*config_id) else {
            continue;
        };
        let Some(compiled) = authorized.candidate_config(binding.local_id(), config) else {
            continue;
        };
        let Some(published) = compiled.profiles.get(&request.ingress_protocol) else {
            continue;
        };
        let Ok(profile) = published.protocol_profile.for_request_reasoning(request) else {
            continue;
        };
        let mut facts = published.clone();
        facts.protocol_profile = profile;
        let Ok(profile_digest) = facts.recompute_profile_digest() else {
            continue;
        };
        let Ok(reasoning) = facts.protocol_profile.selected_reasoning() else {
            continue;
        };
        for group in &authorized.planner_policy().groups {
            if group.candidate_ids.contains(&facts.candidate_id) {
                preferences.push(HoldPreferenceV1 {
                    stable_binding_id: facts.stable_binding_id.clone(),
                    candidate_id: facts.candidate_id.clone(),
                    profile_digest: profile_digest.clone(),
                    reasoning_profile_id: reasoning.profile_id.clone(),
                    origin_group_id: group.group_id.clone(),
                });
            }
        }
    }
    preferences
}

pub(crate) fn record_ordered_continuity(key: &ContextHoldKey, proven: bool) {
    receipt("local_checked", key, proven, false);
}

fn receipt(source: &str, key: &ContextHoldKey, fingerprint_checked: bool, conflict: bool) {
    #[cfg(feature = "e2e-test-control")]
    if std::env::var("HIROUTE_E2E_ENTERPRISE_IDENTITY_RECEIPTS").as_deref() == Ok("1") {
        eprintln!(
            "context hold {}",
            serde_json::json!({"source":source,"key":key.scope_id(),"fingerprint_checked":fingerprint_checked,"conflict":conflict})
        );
    }
    let _ = (source, key, fingerprint_checked, conflict);
}
