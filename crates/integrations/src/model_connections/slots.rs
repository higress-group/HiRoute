use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, MutexGuard},
};

use hiroute_application::compute_management::TrustedComputeCandidateRegistry;
use hiroute_application_api::NativeNetworkCheckEvidenceV1;

use super::*;

pub const NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY: usize = 256;
// Protected-input hosts supply opaque references. Retain a bounded FIFO replay window.
const RETIRED_INPUT_CAPACITY: usize = 4096;

#[derive(Default)]
pub(super) struct CandidateSlots {
    entries: BTreeMap<String, CandidateSlot>,
    last_issued_revision: u64,
    retired_inputs: BTreeSet<CanonicalDigest>,
    retirement_order: VecDeque<CanonicalDigest>,
}

#[derive(Default)]
struct CandidateSlot {
    revision: u64,
    protected_input: bool,
    pin: Arc<()>,
    network: Option<(u64, NativeNetworkCheckEvidenceV1)>,
}

pub(super) struct IssuedCandidate {
    pub(super) reference: ComputeCandidateRefV2,
    pin: Arc<()>,
}

/// Keep the restored reference resident until dispatch has finished using it.
#[must_use]
pub struct NativeSavedCandidatePinV1 {
    _pin: Arc<()>,
}

impl<T: ModelDirectoryTransportV1>
    NativeModelConnectionServiceV1<TrustedComputeCandidateRegistry, T>
{
    /// Enable eviction for owners that release their protected input reservations.
    pub fn with_candidate_eviction(mut self) -> Self {
        self.remove_candidate = Some(TrustedComputeCandidateRegistry::remove_compute_candidate);
        self
    }

    /// Revoke the input's candidate and network evidence, including during an active check.
    pub fn release_protected_candidate_ref(
        &self,
        id: &str,
    ) -> Result<(), NativeModelConnectionErrorV1> {
        let mut slots = self.lock_slots()?;
        if slots
            .entries
            .get(id)
            .is_some_and(|slot| slot.protected_input)
        {
            self.candidates.remove_compute_candidate(id)?;
            slots.entries.remove(id);
            if slots.retirement_order.len() == RETIRED_INPUT_CAPACITY
                && let Some(oldest) = slots.retirement_order.pop_front()
            {
                slots.retired_inputs.remove(&oldest);
            }
            let digest = CanonicalDigest::of_bytes(id.as_bytes());
            slots.retired_inputs.insert(digest.clone());
            slots.retirement_order.push_back(digest);
        }
        Ok(())
    }
}

impl<P: ComputeCandidatePort, T: ModelDirectoryTransportV1> NativeModelConnectionServiceV1<P, T> {
    /// Reserve a reference supplied by the trusted protected-input channel.
    pub fn reserve_candidate_ref(
        &self,
        candidate: &ComputeCandidateRefV2,
    ) -> Result<(), NativeModelConnectionErrorV1> {
        if candidate.candidate_ref.trim().is_empty() || candidate.candidate_revision != 1 {
            return Err(NativeModelConnectionErrorV1::InvalidDraft);
        }
        let mut slots = self.lock_slots()?;
        let id = &candidate.candidate_ref;
        if let Some(slot) = slots.entries.get(id) {
            return if slot.protected_input && slot.revision == 0 {
                Ok(())
            } else {
                Err(NativeModelConnectionErrorV1::InvalidDraft)
            };
        }
        if slots
            .retired_inputs
            .contains(&CanonicalDigest::of_bytes(id.as_bytes()))
        {
            return Err(NativeModelConnectionErrorV1::InvalidDraft);
        }
        self.make_room(&mut slots)?;
        slots.entries.insert(
            id.clone(),
            CandidateSlot {
                protected_input: true,
                ..CandidateSlot::default()
            },
        );
        Ok(())
    }

    pub fn require_unused_candidate_ref(
        &self,
        candidate: &ComputeCandidateRefV2,
    ) -> Result<(), NativeModelConnectionErrorV1> {
        if candidate.candidate_revision == 1
            && self
                .lock_slots()?
                .entries
                .get(&candidate.candidate_ref)
                .is_some_and(|slot| slot.protected_input && slot.revision == 0)
        {
            Ok(())
        } else {
            Err(NativeModelConnectionErrorV1::InvalidDraft)
        }
    }

    /// Restore a revision floor from the exact persisted source, after the daemon verifies it.
    pub fn restore_saved_candidate_ref(
        &self,
        candidate: &ComputeCandidateRefV2,
    ) -> Result<NativeSavedCandidatePinV1, NativeModelConnectionErrorV1> {
        candidate
            .validate_shape()
            .map_err(|_| NativeModelConnectionErrorV1::InvalidDraft)?;
        let mut slots = self.lock_slots()?;
        if !slots.entries.contains_key(&candidate.candidate_ref) {
            self.make_room(&mut slots)?;
        }
        let slot = slots
            .entries
            .entry(candidate.candidate_ref.clone())
            .or_default();
        slot.revision = slot.revision.max(candidate.candidate_revision);
        Ok(NativeSavedCandidatePinV1 {
            _pin: Arc::clone(&slot.pin),
        })
    }

    pub(super) fn issue_candidate(
        &self,
        requested: Option<&str>,
        protected: bool,
    ) -> Result<IssuedCandidate, NativeModelConnectionErrorV1> {
        let mut slots = self.lock_slots()?;
        let id = if let Some(id) = requested {
            let slot = slots
                .entries
                .get(id)
                .ok_or(NativeModelConnectionErrorV1::InvalidDraft)?;
            if protected && self.remove_candidate.is_some() && !slot.protected_input {
                return Err(NativeModelConnectionErrorV1::InvalidDraft);
            }
            id.to_owned()
        } else {
            loop {
                let id = random_candidate_ref()?;
                if !slots.entries.contains_key(&id)
                    && !slots
                        .retired_inputs
                        .contains(&CanonicalDigest::of_bytes(id.as_bytes()))
                {
                    self.make_room(&mut slots)?;
                    break id;
                }
            }
        };
        let floor = if self.remove_candidate.is_some() {
            slots.last_issued_revision
        } else {
            0
        };
        let slot = slots.entries.entry(id.clone()).or_default();
        let revision = slot
            .revision
            .max(floor)
            .checked_add(1)
            .ok_or(NativeModelConnectionErrorV1::InvalidDraft)?;
        slot.revision = revision;
        let pin = Arc::clone(&slot.pin);
        // An evicted reference can be restored from a persisted source. Do not reissue
        // revisions from earlier checks of that reference within this process.
        slots.last_issued_revision = revision;
        Ok(IssuedCandidate {
            reference: ComputeCandidateRefV2 {
                candidate_ref: id,
                candidate_revision: revision,
            },
            pin,
        })
    }

    pub(super) fn publish_candidate(
        &self,
        issued: &IssuedCandidate,
        facts: ComputeCandidateFactsV2,
    ) -> Result<ComputeCandidateViewV2, NativeModelConnectionErrorV1> {
        let mut slots = self.lock_slots()?;
        slots.current_slot(issued)?;
        Ok(self.candidates.register_compute_candidate(facts)?)
    }

    pub(super) fn publish_network_evidence(
        &self,
        issued: &IssuedCandidate,
        evidence: NativeNetworkCheckEvidenceV1,
    ) -> Result<(), NativeModelConnectionErrorV1> {
        let mut slots = self.lock_slots()?;
        let slot = slots.current_slot(issued)?;
        let revision = issued.reference.candidate_revision;
        if slot
            .network
            .as_ref()
            .is_none_or(|(current, _)| *current <= revision)
        {
            slot.network = Some((revision, evidence));
        }
        Ok(())
    }

    /// Save authority uses the exact checked backend revision.
    pub fn network_check_evidence(
        &self,
        candidate: &ComputeCandidateRefV2,
    ) -> Result<NativeNetworkCheckEvidenceV1, NativeModelConnectionErrorV1> {
        self.lock_slots()?
            .entries
            .get(&candidate.candidate_ref)
            .and_then(|slot| slot.network.as_ref())
            .filter(|(revision, _)| *revision == candidate.candidate_revision)
            .map(|(_, network)| network.clone())
            .ok_or(NativeModelConnectionErrorV1::InvalidDraft)
    }

    fn lock_slots(&self) -> Result<MutexGuard<'_, CandidateSlots>, NativeModelConnectionErrorV1> {
        self.slots
            .lock()
            .map_err(|_| NativeModelConnectionErrorV1::InvalidDraft)
    }

    fn make_room(&self, slots: &mut CandidateSlots) -> Result<(), NativeModelConnectionErrorV1> {
        if slots.entries.len() < NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY {
            return Ok(());
        }
        let remove = self
            .remove_candidate
            .ok_or(NativeModelConnectionErrorV1::InvalidDraft)?;
        let id = slots
            .entries
            .iter()
            .filter(|(_, slot)| !slot.protected_input && Arc::strong_count(&slot.pin) == 1)
            .min_by_key(|(_, slot)| slot.revision)
            .map(|(id, _)| id.clone())
            .ok_or(NativeModelConnectionErrorV1::InvalidDraft)?;
        remove(&self.candidates, &id)?;
        slots.entries.remove(&id);
        Ok(())
    }
}

impl CandidateSlots {
    fn current_slot(
        &mut self,
        issued: &IssuedCandidate,
    ) -> Result<&mut CandidateSlot, NativeModelConnectionErrorV1> {
        self.entries
            .get_mut(&issued.reference.candidate_ref)
            .filter(|slot| Arc::ptr_eq(&slot.pin, &issued.pin))
            .ok_or(NativeModelConnectionErrorV1::InvalidDraft)
    }
}
