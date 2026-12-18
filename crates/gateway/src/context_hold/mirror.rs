//! Owned digest snapshots cross the network without carrying a cache lock.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::*;
use crate::context_hold::routing::{NativeCheckpoint, NativeUserOrigin};

/// A local compare-and-swap token. Loads cannot replace a checkpoint advanced
/// while Redis was being read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MirrorToken {
    entry_token: u64,
    cycle: u64,
    checkpoint_revision: u64,
    value_version: u64,
    response_proof_revision: u64,
}

/// The shared cache contains opaque fingerprints and numeric checkpoint facts.
/// Candidate identities are recovered from the current authorized candidate set.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedHoldValue {
    schema: u8,
    #[serde(default)]
    fingerprint_stamp: Option<FingerprintStamp>,
    cycle: u64,
    checkpoint_revision: u64,
    value_version: u64,
    instruction_digest: [u8; 32],
    message_count: usize,
    history_digest: [u8; 32],
    semantic_history_digest: [u8; 32],
    native: SharedNativeCheckpoint,
    preference_digest: Option<[u8; 32]>,
    hint_valid: bool,
    cleaned_prefix_len: Option<usize>,
    #[serde(default)]
    response_proof: Option<crate::agent_turn_history::boundary::BoundaryEvidence>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SharedNativeCheckpoint {
    turn: Option<[u8; 32]>,
    checkpoint: Option<[u8; 32]>,
    generation: Option<u64>,
    compacted: bool,
    requires_checkpoint: bool,
    user_origin: u8,
    branch_leaf: Option<[u8; 32]>,
    branch_path: Option<[u8; 32]>,
}

impl ContextHoldStore {
    /// Refresh an owned request snapshot after asynchronous shared storage I/O.
    /// The evidence retains its request-pinned fingerprint key and mode.
    pub(crate) fn reprepare_shared<'request>(
        &self,
        prepared: PreparedHold<'request>,
        now: Instant,
    ) -> Option<PreparedHold<'request>> {
        let source = prepared.measured_source.as_ref()?;
        let mut refreshed =
            self.prepare_with_measure(prepared.key, source, now, |prefix| source.measure(prefix))?;
        refreshed.measured_source = prepared.measured_source;
        refreshed.native = prepared.native;
        refreshed.history_key = prepared.history_key;
        refreshed.shared = prepared.shared;
        Some(refreshed)
    }

    #[cfg(test)]
    pub(crate) fn mirror_token(&self, key: &ContextHoldKey, now: Instant) -> Option<MirrorToken> {
        let mut inner = self.inner.try_lock()?;
        inner.remove_if_expired(key, now, self.idle_ttl);
        inner.entries.get(key).map(MirrorToken::from)
    }

    #[cfg(test)]
    pub(crate) fn export_shared(
        &self,
        key: &ContextHoldKey,
        now: Instant,
    ) -> Option<(MirrorToken, SharedHoldValue, Duration)> {
        let mut inner = self.inner.try_lock()?;
        inner.remove_if_expired(key, now, self.idle_ttl);
        let entry = inner.entries.get(key)?;
        let elapsed = now
            .checked_duration_since(entry.last_access)
            .unwrap_or_default();
        let remaining = self.idle_ttl.checked_sub(elapsed)?;
        Some((
            MirrorToken::from(entry),
            SharedHoldValue::from(entry),
            remaining,
        ))
    }

    pub(crate) fn shared_mirror_state(
        &self,
        key: &ContextHoldKey,
        now: Instant,
    ) -> Option<(
        MirrorToken,
        Option<super::super::shared::SharedHoldVersion>,
        bool,
    )> {
        let mut inner = self.inner.try_lock()?;
        inner.remove_if_expired(key, now, self.idle_ttl);
        let entry = inner.entries.get(key)?;
        Some((
            MirrorToken::from(entry),
            entry.shared_version.clone(),
            entry.shared_dirty,
        ))
    }

    pub(crate) fn export_shared_for_ticket(
        &self,
        ticket: &HoldTicket,
        completed: bool,
        now: Instant,
    ) -> Option<(MirrorToken, SharedHoldValue, Duration)> {
        let mut inner = self.inner.try_lock()?;
        inner.remove_if_expired(&ticket.key, now, self.idle_ttl);
        let entry = inner.entries.get(&ticket.key)?;
        if entry.entry_token != ticket.entry_token
            || entry.cycle != ticket.cycle
            || entry.checkpoint_revision != ticket.checkpoint_revision
            || entry.value_version != ticket.value_version.checked_add(u64::from(completed))?
        {
            return None;
        }
        let elapsed = now
            .checked_duration_since(entry.last_access)
            .unwrap_or_default();
        let remaining = self.idle_ttl.checked_sub(elapsed)?;
        Some((
            MirrorToken::from(entry),
            SharedHoldValue::from(entry),
            remaining,
        ))
    }

    /// A successful shared write refreshes trust only for the exact local value
    /// sent to Redis. A late acknowledgment cannot bless newer local state.
    pub(crate) fn mark_shared_synced(
        &self,
        key: &ContextHoldKey,
        token: MirrorToken,
        version: super::super::shared::SharedHoldVersion,
        ttl: Duration,
        now: Instant,
    ) -> bool {
        if ttl.is_zero() {
            return false;
        }
        let Some(until) = now.checked_add(ttl.min(self.idle_ttl)) else {
            return false;
        };
        let Some(mut inner) = self.inner.try_lock() else {
            return false;
        };
        inner.remove_if_expired(key, now, self.idle_ttl);
        let Some(entry) = inner.entries.get(key) else {
            return false;
        };
        if MirrorToken::from(entry) != token {
            return false;
        }
        let previous_bytes = entry
            .shared_version
            .as_ref()
            .map_or(0, shared_version_bytes);
        let next_bytes = shared_version_bytes(&version);
        for _ in 0..=EVICTION_BATCH {
            let projected = inner
                .accounted_bytes()
                .saturating_sub(previous_bytes)
                .saturating_add(next_bytes);
            if projected <= self.max_memory_bytes {
                let entry = inner
                    .entries
                    .get_mut(key)
                    .expect("protected shared checkpoint exists");
                entry.shared_version = Some(version);
                entry.shared_trust_until = Some(until);
                entry.shared_dirty = false;
                inner.dynamic_bytes = inner
                    .dynamic_bytes
                    .saturating_sub(previous_bytes)
                    .saturating_add(next_bytes);
                inner.peak_accounted_bytes =
                    inner.peak_accounted_bytes.max(inner.accounted_bytes());
                return true;
            }
            if !inner.evict_lru(Some(key)) {
                return false;
            }
        }
        false
    }

    /// Import only if the local checkpoint is still the one observed before I/O.
    /// Redis TTL is a remaining duration, so it maps onto the same monotonic idle
    /// clock as local entries and never transfers an Instant between processes.
    #[cfg(test)]
    pub(crate) fn import_shared(
        &self,
        key: ContextHoldKey,
        expected: Option<MirrorToken>,
        value: SharedHoldValue,
        remaining_ttl: Duration,
        preferences: &[HoldPreferenceV1],
        now: Instant,
    ) -> bool {
        self.import_shared_inner(
            key,
            expected,
            value,
            (remaining_ttl, None),
            preferences,
            now,
        )
        .is_some()
    }

    pub(crate) fn import_shared_record(
        &self,
        key: ContextHoldKey,
        expected: Option<MirrorToken>,
        record: super::super::shared::SharedHoldRecord,
        preferences: &[HoldPreferenceV1],
        now: Instant,
    ) -> Option<MirrorToken> {
        self.import_shared_inner(
            key,
            expected,
            record.value,
            (record.remaining_ttl, Some(record.version)),
            preferences,
            now,
        )
    }

    fn import_shared_inner(
        &self,
        key: ContextHoldKey,
        expected: Option<MirrorToken>,
        value: SharedHoldValue,
        lifetime: (Duration, Option<super::super::shared::SharedHoldVersion>),
        preferences: &[HoldPreferenceV1],
        now: Instant,
    ) -> Option<MirrorToken> {
        let (remaining_ttl, shared_version) = lifetime;
        if value.schema != 1
            || value.cycle == 0
            || value.checkpoint_revision == 0
            || remaining_ttl.is_zero()
            || value
                .cleaned_prefix_len
                .is_some_and(|end| end == 0 || end > value.message_count)
        {
            return None;
        }
        let native = value.native.restore()?;
        let mut inner = self.inner.try_lock()?;
        inner.remove_if_expired(&key, now, self.idle_ttl);
        if inner.entries.get(&key).map(MirrorToken::from) != expected {
            return None;
        }
        let entry_token = inner.allocate_entry_token()?;
        let access_order = inner.allocate_access_order()?;
        let preference = value.preference_digest.and_then(|digest| {
            preferences
                .iter()
                .find(|preference| preference_digest(preference) == digest)
                .cloned()
        });
        let age = self
            .idle_ttl
            .saturating_sub(remaining_ttl.min(self.idle_ttl));
        let last_access = now.checked_sub(age)?;
        let entry = HoldEntry {
            entry_token,
            cycle: value.cycle,
            checkpoint_revision: value.checkpoint_revision,
            value_version: value.value_version,
            instruction_digest: value.instruction_digest,
            fingerprint_stamp: value.fingerprint_stamp,
            message_count: value.message_count,
            history_digest: value.history_digest,
            semantic_history_digest: value.semantic_history_digest,
            native,
            hint_valid: value.hint_valid && preference.is_some(),
            preference,
            cleaned_prefix_len: value.cleaned_prefix_len,
            last_access,
            access_order,
            shared_trust_until: shared_version
                .as_ref()
                .and_then(|_| now.checked_add(remaining_ttl.min(self.idle_ttl))),
            shared_dirty: shared_version.is_none(),
            shared_version,
            response_proof: value.response_proof,
            response_proof_revision: 0,
        };
        // The imported mirror shares the local cache's existing memory budget.
        // Reserve while the previous entry is still present, then replace it.
        let previous_dynamic = inner.entries.get(&key).map_or(0, HoldEntry::dynamic_bytes);
        let extra_entries = usize::from(!inner.entries.contains_key(&key));
        for _ in 0..=EVICTION_BATCH {
            let projected = retained_bytes(
                inner.entries.len().saturating_add(extra_entries),
                inner
                    .dynamic_bytes
                    .saturating_sub(previous_dynamic)
                    .saturating_add(entry.dynamic_bytes()),
            );
            if projected <= self.max_memory_bytes {
                inner.remove_entry(&key);
                inner.dynamic_bytes = inner.dynamic_bytes.saturating_add(entry.dynamic_bytes());
                inner.lru.insert(LruRecord {
                    last_access,
                    access_order,
                    key: key.clone(),
                });
                let token = MirrorToken::from(&entry);
                inner.entries.insert(key, entry);
                inner.peak_accounted_bytes =
                    inner.peak_accounted_bytes.max(inner.accounted_bytes());
                return Some(token);
            }
            if !inner.evict_lru(Some(&key)) {
                return None;
            }
        }
        None
    }

    pub(crate) fn invalidate_shared(
        &self,
        key: &ContextHoldKey,
        expected: Option<MirrorToken>,
    ) -> bool {
        let Some(mut inner) = self.inner.try_lock() else {
            return false;
        };
        if inner.entries.get(key).map(MirrorToken::from) != expected {
            return false;
        }
        inner.remove_entry(key)
    }
}

impl HoldTicket {
    pub(crate) fn key(&self) -> &ContextHoldKey {
        &self.key
    }
}

impl PreparedHold<'_> {
    /// A cached ancestor prefix alone cannot establish that a mirror is current.
    /// The execution-history owner additionally proves the immediately preceding
    /// accepted response at this exact input boundary on the admitted branch.
    pub(crate) fn mirror_continuity_proven(
        &self,
        predecessor_input_count: Option<usize>,
        now: Instant,
    ) -> bool {
        self.snapshot.is_some_and(|snapshot| {
            snapshot.shared_trust_until.is_some_and(|until| now < until)
                && predecessor_input_count == Some(snapshot.message_count)
                && self.instruction_digest == snapshot.instruction_digest
                && self.fingerprint_stamp == snapshot.fingerprint_stamp
                && self.measured.message_count > snapshot.message_count
                && self.measured.prefix_digest == Some(snapshot.history_digest)
        })
    }

    pub(crate) fn key(&self) -> &ContextHoldKey {
        &self.key
    }
}

impl ContextHoldKey {
    pub(crate) fn branch_key(&self, branch: &[u8; 32]) -> Option<Self> {
        self.on_branch(branch)
    }
}

impl From<&HoldEntry> for MirrorToken {
    fn from(entry: &HoldEntry) -> Self {
        Self {
            entry_token: entry.entry_token,
            cycle: entry.cycle,
            checkpoint_revision: entry.checkpoint_revision,
            value_version: entry.value_version,
            response_proof_revision: entry.response_proof_revision,
        }
    }
}

impl SharedHoldValue {
    /// Shared storage admits only source-measured HMAC-SHA256 evidence pinned
    /// to the identity generation used for this Redis address.
    pub(crate) fn valid_for_epoch(&self, key_epoch: u64) -> bool {
        self.schema == 1
            && self
                .fingerprint_stamp
                .is_some_and(|stamp| stamp.input_version == 1 && stamp.key_epoch == key_epoch)
    }

    /// An authorized previous identity generation can contribute only a current
    /// candidate preference. Old keyed hashes remain in their original scope.
    pub(crate) fn previous_preference(
        &self,
        evidence: &HistoryEvidence<'_>,
        preferences: &[HoldPreferenceV1],
    ) -> Option<HoldPreferenceV1> {
        if self.schema != 1
            || !self.hint_valid
            || self.cycle == 0
            || self.checkpoint_revision == 0
            || evidence.instruction_digest != self.instruction_digest
            || evidence.fingerprint_stamp() != self.fingerprint_stamp
        {
            return None;
        }
        let measured = evidence.measure(Some(self.message_count))?;
        if measured.message_count < self.message_count
            || measured.prefix_digest != Some(self.history_digest)
        {
            return None;
        }
        let digest = self.preference_digest?;
        preferences
            .iter()
            .find(|preference| preference_digest(preference) == digest)
            .cloned()
    }
}

impl From<&HoldEntry> for SharedHoldValue {
    fn from(entry: &HoldEntry) -> Self {
        Self {
            schema: 1,
            fingerprint_stamp: entry.fingerprint_stamp,
            cycle: entry.cycle,
            checkpoint_revision: entry.checkpoint_revision,
            value_version: entry.value_version,
            instruction_digest: entry.instruction_digest,
            message_count: entry.message_count,
            history_digest: entry.history_digest,
            semantic_history_digest: entry.semantic_history_digest,
            native: SharedNativeCheckpoint::from(entry.native),
            preference_digest: entry.preference.as_ref().map(preference_digest),
            hint_valid: entry.hint_valid,
            cleaned_prefix_len: entry.cleaned_prefix_len,
            response_proof: entry.response_proof,
        }
    }
}

fn preference_digest(preference: &HoldPreferenceV1) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"context-hold-preference/v1");
    for field in [
        &preference.stable_binding_id,
        &preference.candidate_id,
        &preference.profile_digest,
        &preference.reasoning_profile_id,
        &preference.origin_group_id,
    ] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    hash.finalize().into()
}

impl From<NativeCheckpoint> for SharedNativeCheckpoint {
    fn from(native: NativeCheckpoint) -> Self {
        Self {
            turn: native.turn,
            checkpoint: native.checkpoint,
            generation: native.generation,
            compacted: native.compacted,
            requires_checkpoint: native.requires_checkpoint,
            user_origin: match native.user_origin {
                NativeUserOrigin::Wire => 0,
                NativeUserOrigin::NativeTurn => 1,
                NativeUserOrigin::CurrentUser => 2,
                NativeUserOrigin::ExistingTurn => 3,
                NativeUserOrigin::Observed => 4,
            },
            branch_leaf: native.branch_leaf,
            branch_path: native.branch_path,
        }
    }
}

impl SharedNativeCheckpoint {
    fn restore(&self) -> Option<NativeCheckpoint> {
        Some(NativeCheckpoint {
            turn: self.turn,
            checkpoint: self.checkpoint,
            generation: self.generation,
            compacted: self.compacted,
            requires_checkpoint: self.requires_checkpoint,
            user_origin: match self.user_origin {
                0 => NativeUserOrigin::Wire,
                1 => NativeUserOrigin::NativeTurn,
                2 => NativeUserOrigin::CurrentUser,
                3 => NativeUserOrigin::ExistingTurn,
                4 => NativeUserOrigin::Observed,
                _ => return None,
            },
            branch_leaf: self.branch_leaf,
            branch_path: self.branch_path,
        })
    }
}
