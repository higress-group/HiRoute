//! Owned scoped state, never configuration recovery or process-owned runtime resources.
use super::*;
use serde::{Deserialize, Serialize};

const SCHEMA: &str = "hiroute.gateway.agent-history-state/v1";
const MAX_VISIBLE_PART_BYTES: usize = 4096;
const MAX_VISIBLE_SCOPE_BYTES: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnedScopeSnapshot {
    schema_version: String,
    pub(super) scope: AgentTurnHistoryKey,
    pub(super) branches: Vec<OwnedBranch>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OwnedBranch {
    pub(super) key: AgentTurnHistoryKey,
    pub(super) idle_remaining_ms: u64,
    pub(super) unconfirmed_request: bool,
    pub(super) state: SessionEntry,
}

impl OwnedScopeSnapshot {
    pub(super) fn matches_epoch(&self, epoch: u64) -> bool {
        self.branches.iter().all(|branch| {
            branch
                .state
                .checkpoint
                .fingerprint_stamp
                .is_some_and(|stamp| stamp.key_epoch == epoch)
        })
    }
    pub(crate) fn encode(&self) -> Result<Vec<u8>, AgentTurnHistoryError> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|_| AgentTurnHistoryError::Integrity)
    }
    pub(crate) fn decode(
        bytes: &[u8],
        scope: &AgentTurnHistoryKey,
    ) -> Result<Self, AgentTurnHistoryError> {
        let snapshot: Self =
            serde_json::from_slice(bytes).map_err(|_| AgentTurnHistoryError::Integrity)?;
        if &snapshot.scope != scope {
            return Err(AgentTurnHistoryError::Integrity);
        }
        snapshot.validate()?;
        Ok(snapshot)
    }
    pub(super) fn validate(&self) -> Result<(), AgentTurnHistoryError> {
        if self.schema_version != SCHEMA
            || self.branches.is_empty()
            || self.branches.len() > branches::MAX_HEADS
        {
            return Err(AgentTurnHistoryError::Integrity);
        }
        let mut keys = BTreeSet::new();
        let mut visible_bytes = 0usize;
        for branch in &self.branches {
            let entry = &branch.state;
            let parts = entry
                .active
                .user
                .iter()
                .chain(entry.active.steps.iter().flatten())
                .chain(entry.closed.iter().flat_map(|turn| {
                    turn.wire
                        .user
                        .iter()
                        .chain(turn.wire.steps.iter().flatten())
                }));
            for part in parts {
                if let VisibleContentPart::Text { text }
                | VisibleContentPart::ToolActivity { tool: text, .. } = part
                {
                    visible_bytes = visible_bytes.saturating_add(text.len());
                    if text.len() > MAX_VISIBLE_PART_BYTES
                        || visible_bytes > MAX_VISIBLE_SCOPE_BYTES
                    {
                        return Err(AgentTurnHistoryError::Integrity);
                    }
                }
            }
            let stamp = entry
                .checkpoint
                .fingerprint_stamp
                .ok_or(AgentTurnHistoryError::Integrity)?;
            if !keys.insert(&branch.key)
                || entry.scope != self.scope
                || stamp.input_version != 1
                || stamp.key_epoch == 0
                || entry.revision == 0
                || entry.active.ordinal == 0
                || entry.next_turn_ordinal <= entry.active.ordinal
                || (!entry.delivery_confirmed
                    && (entry.response_boundary.is_some() || entry.tool_batch.is_some()))
            {
                return Err(AgentTurnHistoryError::Integrity);
            }
            if entry
                .response_boundary
                .as_ref()
                .is_some_and(|evidence| evidence.stamp != Some(stamp))
                || entry
                    .tool_batch
                    .as_ref()
                    .is_some_and(|batch| batch.fingerprint_stamp() != Some(stamp))
            {
                return Err(AgentTurnHistoryError::Integrity);
            }
        }
        Ok(())
    }
}

impl AgentTurnHistoryStore {
    /// Clone only this namespace's bounded heads. JSON encoding occurs after unlocking.
    pub(crate) fn capture_shared_scope(
        &self,
        scope: &AgentTurnHistoryKey,
        now: Instant,
    ) -> Result<OwnedScopeSnapshot, AgentTurnHistoryError> {
        let inner = self.inner.lock();
        let snapshot = freeze_scope(&inner, scope, self.idle_ttl, now);
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Freeze pending response evidence separately; it is never accepted-output state.
    pub(super) fn capture_prepared_scope(
        &self,
        scope: &AgentTurnHistoryKey,
        ticket: &AgentTurnTicket,
        now: Instant,
    ) -> Result<PreparedScopeSource, AgentTurnHistoryError> {
        let inner = self.inner.lock();
        let entry = inner
            .entries
            .get(&ticket.key)
            .ok_or(AgentTurnHistoryError::TurnContextUnavailable)?;
        if &entry.scope != scope
            || entry.entry_token != ticket.entry_token
            || entry.revision != ticket.revision
            || entry.active.agent_turn_id != ticket.agent_turn_id
            || entry.pending_request.map(|pending| pending.token) != Some(ticket.request_token)
        {
            return Err(AgentTurnHistoryError::TurnContextUnavailable);
        }
        let snapshot = freeze_scope(&inner, scope, self.idle_ttl, now);
        snapshot.validate()?;
        Ok(PreparedScopeSource {
            snapshot,
            // Scoring gaps do not erase this request's independently captured
            // boundary. Its own unavailable state rejects a current capture gap.
            boundary: Some(entry.active.boundary.clone()),
            handoff: entry.pending_tool_handoff.clone(),
            branch_id: entry.branch_id.clone(),
        })
    }

    /// The coordinator supplies trusted elapsed server time; never deserialize Instant.
    pub(crate) fn install_shared_scope(
        &self,
        snapshot: OwnedScopeSnapshot,
        elapsed: Duration,
        now: Instant,
    ) -> Result<(), AgentTurnHistoryError> {
        snapshot.validate()?;
        let mut inner = self.inner.lock();
        if inner
            .scope_entries(&snapshot.scope)
            .any(|(_, entry)| entry.pending_request.is_some() || entry.snapshot_pins > 0)
        {
            return Err(AgentTurnHistoryError::TurnContextUnavailable);
        }
        let old = inner
            .scope_entries(&snapshot.scope)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        let mut incoming = Vec::new();
        let mut branches = snapshot.branches;
        branches.sort_by_key(|branch| branch.state.admission_sequence);
        for branch in branches {
            let remaining = Duration::from_millis(branch.idle_remaining_ms)
                .min(self.idle_ttl)
                .saturating_sub(elapsed);
            if remaining.is_zero() {
                continue;
            }
            let mut state = branch.state;
            state.last_access = now;
            state.imported_idle_age = self.idle_ttl.saturating_sub(remaining);
            state.entry_token = inner.allocate_token()?;
            state.admission_sequence = inner.allocate_request_token()?;
            state.pending_request = None;
            state.pending_tool_handoff = None;
            state.snapshot_pins = 0;
            state.capture_gap_epoch = self
                .capture_gap_epoch(&snapshot.scope)
                .load(Ordering::Acquire);
            for closed in &mut state.closed {
                closed.bytes = closed.wire.retained_bytes()
                    + completed_bytes(&closed.completed)
                    + decision_bytes(&closed.decision);
            }
            state.closed_bytes = state.closed.iter().map(|closed| closed.bytes).sum();
            if branch.unconfirmed_request {
                state.history_partial = true;
                state.active.capture_partial = true;
                state.active.scope_partial = true;
                state.active.provider_outcomes_known = false;
                state.response_boundary = None;
                state.tool_batch = None;
                state.delivery_confirmed = false;
            }
            state.accounted_bytes = entry_bytes(&branch.key, &state);
            incoming.push((branch.key, state));
        }
        let needed = incoming
            .iter()
            .map(|(_, entry)| entry.accounted_bytes)
            .sum::<usize>();
        let old_bytes = old
            .iter()
            .filter_map(|key| inner.entries.get(key))
            .map(|entry| entry.accounted_bytes)
            .sum::<usize>();
        let other_budget = self
            .max_memory_bytes
            .saturating_sub(needed)
            .saturating_add(old_bytes);
        inner.evict_to_budget_with_scope(other_budget, None, Some(&snapshot.scope));
        let projected = inner
            .accounted_bytes
            .saturating_sub(old_bytes)
            .saturating_add(needed);
        if projected > self.max_memory_bytes {
            return Err(AgentTurnHistoryError::Resource);
        }
        for key in old {
            inner.remove(&key);
        }
        for (key, state) in incoming {
            inner
                .scopes
                .entry(snapshot.scope.clone())
                .or_default()
                .insert(key.clone());
            inner.accounted_bytes = inner.accounted_bytes.saturating_add(state.accounted_bytes);
            inner.entries.insert(key, state);
        }
        inner.note_peak();
        Ok(())
    }
}

pub(super) struct PreparedScopeSource {
    pub(super) snapshot: OwnedScopeSnapshot,
    pub(super) boundary: Option<crate::agent_turn_history::boundary::BoundaryCapture>,
    pub(super) handoff: Option<Arc<ToolDeliveryHandoff>>,
    pub(super) branch_id: String,
}

fn freeze_scope(
    inner: &StoreInner,
    scope: &AgentTurnHistoryKey,
    idle_ttl: Duration,
    now: Instant,
) -> OwnedScopeSnapshot {
    let mut remaining = MAX_VISIBLE_SCOPE_BYTES;
    let branches = inner
        .scope_entries(scope)
        .map(|(key, entry)| {
            let mut state = entry.clone();
            // Shared history carries bounded visible context. Exact continuity
            // digests are preserved independently from this optional projection.
            let mut clipped = clip_parts(&mut state.active.user, &mut remaining);
            for step in state.active.steps.iter_mut().rev() {
                clipped |= clip_parts(step, &mut remaining);
            }
            for closed in state.closed.iter_mut().rev() {
                let wire = Arc::make_mut(&mut closed.wire);
                let mut turn_clipped = clip_parts(&mut wire.user, &mut remaining);
                for step in wire.steps.iter_mut().rev() {
                    turn_clipped |= clip_parts(step, &mut remaining);
                }
                if turn_clipped {
                    closed.completed.history_partial = true;
                    if let Some(membership) = &mut closed.completed.history_membership {
                        membership.capture_partial = true;
                    }
                }
                clipped |= turn_clipped;
            }
            if clipped {
                state.mark_scope_partial();
                if let Some(segment) = &mut state.current_segment {
                    segment.partial = true;
                }
                if let Some(segment) = &mut state.referenced_segment {
                    segment.partial = true;
                }
            }
            state.active.user_bytes =
                content_bytes(&state.active.user, state.active.user.capacity());
            state.active.steps_bytes = steps_bytes(&state.active.steps);
            let unconfirmed_request = state.pending_request.is_some();
            // A strong digest alone never upgrades an unfinished hop into delivered.
            if unconfirmed_request || !state.delivery_confirmed {
                state.response_boundary = None;
                state.tool_batch = None;
                state.delivery_confirmed = false;
            }
            OwnedBranch {
                key: key.clone(),
                idle_remaining_ms: millis(idle_ttl.saturating_sub(entry.idle_age(now))),
                unconfirmed_request,
                state,
            }
        })
        .collect();
    OwnedScopeSnapshot {
        schema_version: SCHEMA.into(),
        scope: scope.clone(),
        branches,
    }
}

fn clip_parts(parts: &mut Vec<VisibleContentPart>, remaining: &mut usize) -> bool {
    let mut clipped = false;
    for part in parts.iter_mut() {
        let (VisibleContentPart::Text { text }
        | VisibleContentPart::ToolActivity { tool: text, .. }) = part
        else {
            continue;
        };
        let mut end = text.len().min(MAX_VISIBLE_PART_BYTES).min(*remaining);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end < text.len() {
            text.truncate(end);
            clipped = true;
        }
        *remaining -= end;
    }
    if clipped {
        parts.push(VisibleContentPart::Unavailable {
            source_kind: "shared_context_truncated".into(),
        });
    }
    clipped
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

pub(super) mod optional_arc {
    use super::*;
    pub fn serialize<S: serde::Serializer, T: Serialize>(
        value: &Option<Arc<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_deref().serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<Arc<T>>, D::Error> {
        Option::<T>::deserialize(deserializer).map(|value| value.map(Arc::new))
    }
}

pub(super) mod visible_turn {
    use super::*;
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        branch_id: Option<String>,
        executed_branch_id: Option<String>,
        user: Vec<VisibleContentPart>,
        status: AgentTurnStatus,
        steps: Vec<Vec<VisibleContentPart>>,
    }
    pub fn serialize<S: serde::Serializer>(
        value: &Arc<VisibleAgentTurn>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Ref<'a> {
            branch_id: Option<&'a str>,
            executed_branch_id: Option<&'a str>,
            user: &'a [VisibleContentPart],
            status: AgentTurnStatus,
            steps: &'a [Vec<VisibleContentPart>],
        }
        Ref {
            branch_id: value.branch_id.as_deref(),
            executed_branch_id: value.executed_branch_id.as_deref(),
            user: &value.user,
            status: value.status,
            steps: &value.steps,
        }
        .serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<VisibleAgentTurn>, D::Error> {
        let value = Wire::deserialize(deserializer)?;
        Ok(Arc::new(VisibleAgentTurn {
            branch_id: value.branch_id,
            executed_branch_id: value.executed_branch_id,
            user: value.user,
            status: value.status,
            steps: value.steps,
        }))
    }
}

#[cfg(test)]
#[path = "shared_codec_tests.rs"]
mod tests;
