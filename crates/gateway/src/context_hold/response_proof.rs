//! A disconnected ordered route requires the immediate delivered response edge.
use super::*;
use crate::agent_turn_history::boundary::{BoundaryEvidence, incoming_evidence_with_mode};
use crate::context_hold::fingerprint::FingerprintBudget;
use crate::replay::ReplayStore;
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::model_ir::{MessageRole, ModelRequestIRV1};

impl ContextHoldStore {
    pub(crate) fn record_delivered_response(
        &self,
        ticket: &HoldTicket,
        evidence: BoundaryEvidence,
        now: Instant,
    ) -> bool {
        let Some(mut inner) = self.inner.try_lock() else {
            return false;
        };
        inner.remove_if_expired(&ticket.key, now, self.idle_ttl);
        let Some(entry) = inner.entries.get_mut(&ticket.key) else {
            return false;
        };
        if entry.entry_token != ticket.entry_token
            || entry.cycle != ticket.cycle
            || entry.checkpoint_revision != ticket.checkpoint_revision
            || !(entry.value_version == ticket.value_version
                || ticket.value_version.checked_add(1) == Some(entry.value_version))
        {
            return false;
        }
        let Some(revision) = entry.response_proof_revision.checked_add(1) else {
            return false;
        };
        entry.response_proof_revision = revision;
        entry.response_proof = Some(evidence);
        entry.shared_dirty = true;
        true
    }
}

impl PreparedHold<'_> {
    pub(crate) fn ordered_mirror_continuity_proven(
        &self,
        request: &ModelRequestIRV1,
        replay: &ReplayStore,
        mode: &FingerprintMode,
        now: Instant,
    ) -> bool {
        let Some(snapshot) = self.snapshot else {
            return false;
        };
        if !self.mirror_continuity_proven(Some(snapshot.message_count), now) {
            return false;
        }
        let Some(accepted) = snapshot.response_proof else {
            return false;
        };
        let Some(incoming) = incoming_evidence_with_mode(
            request,
            snapshot.message_count,
            replay,
            &mut FingerprintBudget::default(),
            mode,
        ) else {
            return false;
        };
        // An older answer can be a matching ancestor. The accepted edge must
        // end immediately before the sole new user/tool envelope.
        incoming.consumed_end.checked_add(1) == Some(request.messages.len())
            && request
                .messages
                .last()
                .is_some_and(|message| message.role == MessageRole::User)
            && accepted.matches(incoming) == Some(false)
    }
}
