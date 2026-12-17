//! Request-local association of a retained candidate with independently proven input.
//! This proof is deliberately skipped by the durable SessionEntry serializer.
use super::super::boundary::BoundaryEvidence;
use super::*;
use crate::agent_turn_history::projection::AnalyzedRequest;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RecoverySource {
    DeliveredHop,
    ClientVerifiedPrepared,
}

#[derive(Clone)]
pub(super) struct RecoveredPredecessor {
    pub(super) source: RecoverySource,
    pub(super) boundary: Option<BoundaryEvidence>,
    pub(super) tools: Option<Arc<DeliveredToolBatch>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MainRecoveryDecision {
    UseMain,
    RecoverOriginal,
    Reject,
}

impl SessionEntry {
    pub(super) fn association_boundary(&self) -> Option<BoundaryEvidence> {
        self.response_boundary
            .or_else(|| self.recovered_predecessor.as_ref()?.boundary)
    }
    pub(super) fn association_tools(&self) -> Option<&DeliveredToolBatch> {
        self.tool_batch
            .as_deref()
            .or_else(|| self.recovered_predecessor.as_ref()?.tools.as_deref())
    }
    pub(super) fn confirmed_hop(&self) -> bool {
        self.delivery_confirmed
            || self
                .recovered_predecessor
                .as_ref()
                .is_some_and(|proof| proof.source == RecoverySource::DeliveredHop)
    }
}

fn proves_latest(
    entry: &SessionEntry,
    proof: &RecoveredPredecessor,
    analyzed: &AnalyzedRequest,
    inputs: &TurnDecisionInputs,
    respect_hints: bool,
) -> bool {
    if entry.checkpoint.fingerprint_stamp != analyzed.fingerprint_mode.stamp()
        || opening::request_prefix(&entry.checkpoint, analyzed) != opening::RequestPrefix::Match
        || (respect_hints
            && analyzed.branch_cursor != (None, None)
            && entry.branch_cursor != (None, None)
            && analyzed.branch_cursor != entry.branch_cursor)
    {
        return false;
    }
    let Some(edge) = matching_edge(entry, proof, analyzed) else {
        return false;
    };
    // A complete original response immediately before a new input identifies
    // the predecessor independently; the new activation may have its own turn ID.
    // Tool-only same-stage association retains the existing native-turn constraint.
    !respect_hints
        || (edge == RecoveryEdge::FullResponse
            && opening::has_appended_input(&entry.checkpoint, analyzed))
        || inputs
            .native_turn
            .zip(entry.active.native_turn)
            .is_none_or(|(a, b)| a == b)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RecoveryEdge {
    FullResponse,
    StrictTools,
}

fn matching_edge(
    entry: &SessionEntry,
    proof: &RecoveredPredecessor,
    analyzed: &AnalyzedRequest,
) -> Option<RecoveryEdge> {
    let position = entry.checkpoint.message_count;
    let strict_tools = || {
        !opening::has_appended_input(&entry.checkpoint, analyzed)
            && proof.tools.as_ref().is_some_and(|batch| {
                analyzed
                    .tool_suffixes
                    .iter()
                    .any(|(start, suffix)| *start == position && batch.matches(suffix))
            })
    };
    if let Some(saved) = proof.boundary
        && let Some((_, incoming)) = analyzed
            .boundaries
            .iter()
            .find(|(start, _)| *start == position)
    {
        match saved.matches(*incoming) {
            // A comparable conflict is stronger than any tool-only association.
            None => return None,
            // A completed main write may also be identified by the two
            // complete Chat fields. Branch selection still marks that match
            // contextual. A prepared response or omitted reasoning cannot qualify.
            Some(projected)
                if Some(incoming.consumed_end) == analyzed.current_input_start
                    && incoming.consumed_end.checked_add(1) == Some(analyzed.message_count)
                    && (!projected
                        || (entry.delivery_confirmed
                            && entry.active.finalized
                            && entry.response_boundary.is_some()
                            && proof.source == RecoverySource::DeliveredHop
                            && saved.modeled_chat_replay(*incoming))) =>
            {
                return Some(RecoveryEdge::FullResponse);
            }
            // Chat results continue the open turn, so they cannot satisfy the
            // new-user edge above. Require a completed main write, never just
            // a prepared candidate or a projected/omitted response.
            Some(false)
                if proof.source == RecoverySource::DeliveredHop
                    && entry.delivery_confirmed
                    && entry.response_boundary.is_some()
                    && !entry.active.finalized
                    && entry.active.decision.is_some()
                    && analyzed.chat_tool_response == Some(position)
                    && !opening::has_appended_input(&entry.checkpoint, analyzed) =>
            {
                return Some(RecoveryEdge::FullResponse);
            }
            Some(_) => {}
        }
    }
    strict_tools().then_some(RecoveryEdge::StrictTools)
}

impl OwnedScopeSnapshot {
    pub(super) fn recovery_heads(
        &self,
        branch: &str,
        turn: &str,
        tools: bool,
    ) -> Option<Vec<(usize, bool)>> {
        let target = self
            .branches
            .iter()
            .find(|b| b.state.branch_id == branch && b.state.active.agent_turn_id == turn)?;
        Some(vec![(target.state.checkpoint.message_count, tools)])
    }
    pub(super) fn normalize_recovery_proof(
        &self,
        branch: &str,
        turn: &str,
        mut proof: RecoveredPredecessor,
        analyzed: &AnalyzedRequest,
    ) -> Option<RecoveredPredecessor> {
        let target = self
            .branches
            .iter()
            .find(|b| b.state.branch_id == branch && b.state.active.agent_turn_id == turn)?;
        if matching_edge(&target.state, &proof, analyzed)? == RecoveryEdge::StrictTools {
            // Only the independently verified batch is eligible. A contextual
            // full boundary never becomes exact or authorizes provider affinity.
            proof.boundary = None;
        }
        Some(proof)
    }

    pub(super) fn contains_request(
        &self,
        branch: &str,
        turn: &str,
        request: &str,
        complete: bool,
    ) -> bool {
        self.branches.iter().any(|b| {
            b.state.branch_id == branch
                && b.state.active.agent_turn_id == turn
                && b.state.active.last_request_id.as_deref() == Some(request)
                && (!complete
                    || (!b.unconfirmed_request
                        && b.state.delivery_confirmed
                        && (b.state.response_boundary.is_some() || b.state.tool_batch.is_some())))
        })
    }
    pub(super) fn completed_main_actor(&self, branch: &str) -> bool {
        let mut entries = self
            .branches
            .iter()
            .filter(|owned| owned.state.branch_id == branch);
        let Some(owned) = entries.next() else {
            return false;
        };
        entries.next().is_none()
            && !owned.unconfirmed_request
            && owned.state.delivery_confirmed
            && owned
                .state
                .active
                .last_request_id
                .as_ref()
                .is_some_and(|id| !id.is_empty())
            && (owned.state.response_boundary.is_some() || owned.state.tool_batch.is_some())
    }

    pub(super) fn verify_recovery(
        &self,
        branch: &str,
        turn: &str,
        proof: &RecoveredPredecessor,
        analyzed: &AnalyzedRequest,
        inputs: &TurnDecisionInputs,
    ) -> bool {
        let Some(target) = self
            .branches
            .iter()
            .find(|b| b.state.branch_id == branch && b.state.active.agent_turn_id == turn)
        else {
            return false;
        };
        if !proves_latest(&target.state, proof, analyzed, inputs, true) {
            return false;
        }
        // Neither a public ancestor nor a sibling with the same response establishes uniqueness.
        !self
            .branches
            .iter()
            .filter(|b| b.key != target.key)
            .any(|b| {
                let saved = RecoveredPredecessor {
                    source: RecoverySource::DeliveredHop,
                    boundary: b.state.association_boundary(),
                    tools: b.state.tool_batch.clone(),
                };
                proves_latest(&b.state, &saved, analyzed, inputs, false)
            })
    }
}

impl AgentTurnHistoryStore {
    pub(super) fn has_completed_recovery_request(
        &self,
        scope: &AgentTurnHistoryKey,
        branch: &str,
        turn: &str,
        request: &str,
    ) -> bool {
        self.inner.lock().scope_entries(scope).any(|(_, entry)| {
            entry.branch_id == branch
                && entry.active.agent_turn_id == turn
                && entry.active.last_request_id.as_deref() == Some(request)
                && entry.pending_request.is_none()
                && entry.delivery_confirmed
                && (entry.response_boundary.is_some() || entry.tool_batch.is_some())
        })
    }

    pub(super) fn main_actor_completed(&self, scope: &AgentTurnHistoryKey, actor: &str) -> bool {
        let inner = self.inner.lock();
        let mut entries = inner
            .scope_entries(scope)
            .filter(|(_, entry)| entry.branch_id == actor);
        let Some((_, entry)) = entries.next() else {
            return false;
        };
        entries.next().is_none()
            && entry.pending_request.is_none()
            && entry.delivery_confirmed
            && entry
                .active
                .last_request_id
                .as_ref()
                .is_some_and(|id| !id.is_empty())
            && (entry.response_boundary.is_some() || entry.tool_batch.is_some())
    }

    pub(super) fn main_contains_recovery_request(
        &self,
        scope: &AgentTurnHistoryKey,
        branch: &str,
        turn: &str,
        request: &str,
    ) -> bool {
        self.inner.lock().scope_entries(scope).any(|(_, entry)| {
            entry.branch_id == branch
                && entry.active.agent_turn_id == turn
                && entry.active.last_request_id.as_deref() == Some(request)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn candidate_main_source(
        &self,
        scope: &AgentTurnHistoryKey,
        actor: &str,
        branch: &str,
        turn: &str,
        request: &str,
        base: u64,
        current: u64,
        original_gap_consumed: bool,
        analyzed: &AnalyzedRequest,
        inputs: &TurnDecisionInputs,
    ) -> MainRecoveryDecision {
        // Equal-base main is the predecessor, not evidence that the latest
        // candidate has completed. It must never hide that candidate's proof gate.
        if current == base {
            return MainRecoveryDecision::RecoverOriginal;
        }
        if current < base {
            return MainRecoveryDecision::Reject;
        }
        let complete = self.main_actor_completed(scope, actor);
        if complete && self.completed_main_continuity(scope, actor, analyzed, inputs) {
            return MainRecoveryDecision::UseMain;
        }
        if !complete
            && original_gap_consumed
            && base.checked_add(1) == Some(current)
            && actor == branch
            && self.main_contains_recovery_request(scope, branch, turn, request)
        {
            MainRecoveryDecision::RecoverOriginal
        } else {
            MainRecoveryDecision::Reject
        }
    }

    /// An advanced main CAS is only a candidate source. Current client input
    /// must independently and uniquely identify its actual completed actor.
    pub(super) fn completed_main_continuity(
        &self,
        scope: &AgentTurnHistoryKey,
        actor: &str,
        analyzed: &AnalyzedRequest,
        inputs: &TurnDecisionInputs,
    ) -> bool {
        let inner = self.inner.lock();
        let mut completed = inner.scope_entries(scope).filter(|(_, entry)| {
            entry.branch_id == actor
                && entry.pending_request.is_none()
                && entry.delivery_confirmed
                && entry
                    .active
                    .last_request_id
                    .as_ref()
                    .is_some_and(|id| !id.is_empty())
                && (entry.response_boundary.is_some() || entry.tool_batch.is_some())
        });
        let Some((key, target)) = completed.next() else {
            return false;
        };
        if completed.next().is_some() {
            return false;
        }
        let proof = RecoveredPredecessor {
            source: RecoverySource::DeliveredHop,
            boundary: target.response_boundary,
            tools: target.tool_batch.clone(),
        };
        proves_latest(target, &proof, analyzed, inputs, true)
            && !inner
                .scope_entries(scope)
                .filter(|(other, _)| *other != key)
                .any(|(_, other)| {
                    let alternative = RecoveredPredecessor {
                        source: RecoverySource::DeliveredHop,
                        boundary: other.association_boundary(),
                        tools: other.tool_batch.clone(),
                    };
                    proves_latest(other, &alternative, analyzed, inputs, false)
                })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn recovery_ambiguous(
        &self,
        scope: &AgentTurnHistoryKey,
        branch: &str,
        turn: &str,
        request: &str,
        analyzed: &AnalyzedRequest,
        inputs: &TurnDecisionInputs,
    ) -> bool {
        self.inner.lock().scope_entries(scope).any(|(_, entry)| {
            if entry.branch_id == branch
                && entry.active.agent_turn_id == turn
                && entry.active.last_request_id.as_deref() == Some(request)
            {
                return false;
            }
            let saved = RecoveredPredecessor {
                source: RecoverySource::DeliveredHop,
                boundary: entry.association_boundary(),
                tools: entry.tool_batch.clone(),
            };
            proves_latest(entry, &saved, analyzed, inputs, false)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn install_recovered_scope(
        &self,
        mut snapshot: OwnedScopeSnapshot,
        branch: &str,
        turn: &str,
        proof: RecoveredPredecessor,
        elapsed: Duration,
        maximum_remaining: Duration,
        now: Instant,
    ) -> Result<(), AgentTurnHistoryError> {
        snapshot.validate()?;
        let mut target = None;
        for (index, owned) in snapshot.branches.iter_mut().enumerate() {
            // The immutable snapshot's age and remote candidate TTL both constrain import.
            owned.idle_remaining_ms = owned.idle_remaining_ms.min(
                maximum_remaining
                    .saturating_add(elapsed)
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );
            if owned.state.branch_id == branch && owned.state.active.agent_turn_id == turn {
                target = Some(index);
            }
        }
        let owned = snapshot
            .branches
            .get_mut(target.ok_or(AgentTurnHistoryError::Integrity)?)
            .ok_or(AgentTurnHistoryError::Integrity)?;
        let state = &mut owned.state;
        let stamp = state.checkpoint.fingerprint_stamp;
        if (proof.boundary.is_none() && proof.tools.is_none())
            || proof
                .boundary
                .is_some_and(|boundary| boundary.stamp != stamp)
            || proof
                .tools
                .as_ref()
                .is_some_and(|tools| tools.fingerprint_stamp() != stamp)
        {
            return Err(AgentTurnHistoryError::Integrity);
        }
        state.recovered_predecessor = Some(Box::new(proof));
        // The pre-terminal snapshot cannot supply missing scoring output or final attempts.
        state.history_partial = true;
        state.active.capture_partial = true;
        state.active.scope_partial = true;
        state.active.association_unverified = true;
        state.active.provider_outcomes_known = false;
        state.response_boundary = None;
        state.tool_batch = None;
        state.delivery_confirmed = false;
        owned.unconfirmed_request = true;
        self.install_shared_scope(snapshot, elapsed, now)
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
