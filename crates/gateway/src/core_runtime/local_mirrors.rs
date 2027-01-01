//! SyncConfig fences optional session state while deletion pages are being cleared.

use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use hiroute_control_protocol::v1::DeletionBarrier;
use hiroute_gateway_core::transport::{
    GatewayRequestHead, GatewaySession, SessionReuse, TransportError,
};
use parking_lot::Mutex;

use super::ProductionGatewayRuntime;
use crate::agent_turn_history::AgentTurnHistoryStore;
use crate::context_hold::ContextHoldStore;
use crate::responses_reasoning::ReasoningStore;
use crate::server::remote::sync::{LocalMirrorInvalidator, MirrorClearError};

/// Borrow the production configuration while keeping fenced state request-local.
/// Early rejection and requests that skip a state family allocate no store for it.
pub(super) struct RequestRuntime<'a> {
    runtime: &'a ProductionGatewayRuntime,
    local: Option<RequestLocalMirrors>,
}

#[derive(Default)]
struct RequestLocalMirrors {
    holds: OnceLock<Arc<ContextHoldStore>>,
    reasoning: OnceLock<Arc<ReasoningStore>>,
    history: OnceLock<Arc<AgentTurnHistoryStore>>,
}

impl<'a> RequestRuntime<'a> {
    pub(super) fn new(runtime: &'a ProductionGatewayRuntime, shared: bool) -> Self {
        Self {
            runtime,
            local: (!shared).then(RequestLocalMirrors::default),
        }
    }

    pub(super) fn shared_mirrors_enabled(&self) -> bool {
        self.local.is_none()
    }

    pub(super) fn context_holds(&self) -> &Arc<ContextHoldStore> {
        self.local
            .as_ref()
            .map_or(&self.runtime.context_holds, |local| {
                local
                    .holds
                    .get_or_init(|| Arc::new(ContextHoldStore::default()))
            })
    }

    pub(super) fn responses_reasoning(&self) -> &Arc<ReasoningStore> {
        self.local
            .as_ref()
            .map_or(&self.runtime.responses_reasoning, |local| {
                local
                    .reasoning
                    .get_or_init(|| Arc::new(ReasoningStore::new(None)))
            })
    }

    pub(super) fn agent_turn_history(&self) -> &Arc<AgentTurnHistoryStore> {
        self.local
            .as_ref()
            .map_or(&self.runtime.agent_turn_history, |local| {
                local
                    .history
                    .get_or_init(|| Arc::new(AgentTurnHistoryStore::default()))
            })
    }
}

impl Deref for RequestRuntime<'_> {
    type Target = ProductionGatewayRuntime;

    fn deref(&self) -> &Self::Target {
        self.runtime
    }
}

pub(super) struct MirrorGate {
    state: Mutex<GateState>,
}

struct GateState {
    aligned: bool,
    active: usize,
}

impl Default for MirrorGate {
    fn default() -> Self {
        Self {
            state: Mutex::new(GateState {
                aligned: true,
                active: 0,
            }),
        }
    }
}

impl MirrorGate {
    pub(super) fn enter(self: &Arc<Self>) -> Option<MirrorAccess> {
        let mut state = self.state.lock();
        if !state.aligned {
            return None;
        }
        state.active += 1;
        Some(MirrorAccess(self.clone()))
    }
}

pub(super) struct MirrorAccess(Arc<MirrorGate>);

impl Drop for MirrorAccess {
    fn drop(&mut self) {
        self.0.state.lock().active -= 1;
    }
}

struct RuntimeMirrorInvalidator {
    gate: Arc<MirrorGate>,
    holds: Arc<ContextHoldStore>,
    reasoning: Arc<ReasoningStore>,
    history: Arc<AgentTurnHistoryStore>,
}

impl RuntimeMirrorInvalidator {
    fn clear(&self) -> Result<(), MirrorClearError> {
        let mut state = self.gate.state.lock();
        state.aligned = false;
        if state.active != 0 {
            return Err(MirrorClearError);
        }
        drop(state);
        // Request entry and drain use this same lock. Once these stores are erased,
        // an earlier Redis load or completion cannot repopulate them after the ACK.
        self.holds.clear_local_mirrors();
        self.reasoning.clear_local_mirrors();
        self.history.clear_local_mirrors();
        Ok(())
    }
}

#[async_trait]
impl LocalMirrorInvalidator for RuntimeMirrorInvalidator {
    fn set_aligned(&self, aligned: bool) {
        self.gate.state.lock().aligned = aligned;
    }

    async fn clear_all(&self, _: &str) -> Result<(), MirrorClearError> {
        self.clear()
    }

    async fn clear_sessions(&self, _: &[DeletionBarrier]) -> Result<(), MirrorClearError> {
        // Scope keys include keyed identity and protocol/branch fields. Clearing the
        // three bounded caches also covers linked HMAC generations for this barrier.
        self.clear()
    }
}

impl ProductionGatewayRuntime {
    /// Bind synchronization to the actual stores used by this production runtime.
    /// A busy request withholds the deletion ACK until its load/write leases drain.
    pub fn local_mirror_invalidator(&mut self) -> Arc<dyn LocalMirrorInvalidator> {
        let gate = self
            .mirror_gate
            .get_or_insert_with(|| Arc::new(MirrorGate::default()));
        Arc::new(RuntimeMirrorInvalidator {
            gate: gate.clone(),
            holds: self.context_holds.clone(),
            reasoning: self.responses_reasoning.clone(),
            history: self.agent_turn_history.clone(),
        })
    }

    pub(super) async fn process_with_mirrors(
        &self,
        session: &mut dyn GatewaySession,
        request: GatewayRequestHead,
    ) -> Result<SessionReuse, TransportError> {
        let Some(gate) = &self.mirror_gate else {
            return self.process_request(session, request).await;
        };
        match gate.enter() {
            Some(_access) => self.process_request(session, request).await,
            None => {
                self.process_request_with_mirrors(session, request, false)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalidator() -> RuntimeMirrorInvalidator {
        RuntimeMirrorInvalidator {
            gate: Arc::new(MirrorGate::default()),
            holds: Arc::new(ContextHoldStore::default()),
            reasoning: Arc::new(ReasoningStore::default()),
            history: Arc::new(AgentTurnHistoryStore::default()),
        }
    }

    fn runtime() -> ProductionGatewayRuntime {
        let publications = Arc::new(
            crate::server::publication::GatewayPublicationInstaller::open_for_product_authority(
                "unused-local-mirrors.json",
            )
            .unwrap(),
        );
        ProductionGatewayRuntime::compose_control_plane(
            crate::server::composition::ProductionPorts::fail_closed(publications),
        )
    }

    #[test]
    fn fenced_requests_initialize_only_used_stores_and_keep_them_isolated() {
        let runtime = runtime();
        let first = RequestRuntime::new(&runtime, false);
        let local = first.local.as_ref().unwrap();
        assert!(!first.shared_mirrors_enabled());
        assert!(local.holds.get().is_none());
        assert!(local.reasoning.get().is_none());
        assert!(local.history.get().is_none());

        let holds = first.context_holds();
        assert!(Arc::ptr_eq(holds, first.context_holds()));
        assert!(!Arc::ptr_eq(holds, &runtime.context_holds));
        assert!(local.reasoning.get().is_none());
        assert!(local.history.get().is_none());

        let second = RequestRuntime::new(&runtime, false);
        assert!(!Arc::ptr_eq(holds, second.context_holds()));
        assert!(!Arc::ptr_eq(
            first.responses_reasoning(),
            second.responses_reasoning()
        ));
        assert!(!Arc::ptr_eq(
            first.agent_turn_history(),
            second.agent_turn_history()
        ));
    }

    #[test]
    fn aligned_requests_borrow_the_production_stores() {
        let runtime = runtime();
        let request = RequestRuntime::new(&runtime, true);
        assert!(request.shared_mirrors_enabled());
        assert!(request.local.is_none());
        assert!(Arc::ptr_eq(request.context_holds(), &runtime.context_holds));
        assert!(Arc::ptr_eq(
            request.responses_reasoning(),
            &runtime.responses_reasoning
        ));
        assert!(Arc::ptr_eq(
            request.agent_turn_history(),
            &runtime.agent_turn_history
        ));
    }

    #[tokio::test]
    async fn deletion_ack_waits_for_inflight_access_and_fences_new_access() {
        let invalidator = invalidator();
        let active = invalidator.gate.enter().unwrap();
        invalidator.set_aligned(false);
        assert!(invalidator.gate.enter().is_none());
        assert!(invalidator.clear_all("workspace").await.is_err());
        drop(active);
        invalidator.clear_all("workspace").await.unwrap();
        assert!(invalidator.gate.enter().is_none());
        invalidator.set_aligned(true);
        assert!(invalidator.gate.enter().is_some());
    }

    #[tokio::test]
    async fn paginated_barriers_stay_fenced_until_explicit_alignment() {
        let invalidator = invalidator();
        invalidator.set_aligned(false);
        let barrier = DeletionBarrier {
            sequence: 1,
            workspace_id: "workspace".into(),
            session_id: "session".into(),
            session_generation: 1,
            operation_id: "operation".into(),
        };
        invalidator
            .clear_sessions(std::slice::from_ref(&barrier))
            .await
            .unwrap();
        invalidator
            .clear_sessions(std::slice::from_ref(&barrier))
            .await
            .unwrap();
        assert!(invalidator.gate.enter().is_none());
        invalidator.set_aligned(true);
        assert!(invalidator.gate.enter().is_some());
    }
}
