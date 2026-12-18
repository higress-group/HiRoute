//! Persist and project loss evidence for a verified original producer/PVC assignment.
mod read;
mod receive;
mod storage;
mod wal;
use hiroute_control_protocol::v1::UsageStream;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
pub use storage::{EvidenceScope, LossSnapshot, StorageLossError, StreamSnapshot};

pub use hiroute_domain::{Tier1LossAlertV1 as Alert, Tier1StreamIdentityV1 as Identity};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Declaration {
    pub event_id: String,
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub reason: String,
    pub envelope_sha256: String,
    /// Original checksum-verified heartbeat bytes, retained for audit.
    #[serde(skip)]
    pub envelope: Vec<u8>,
}

/// Snapshot for one registered stream. Its declarations survive recovery of the ordinary data.
#[derive(Debug, Serialize)]
pub struct Projection<'a> {
    pub identity: &'a Identity,
    pub declarations: Vec<&'a Declaration>,
    pub alerts: Vec<Alert>,
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum LossError {
    #[error("invalid T13 producer registration")]
    Registration,
    #[error("stream lacks a matching durable registration")]
    Unregistered,
    #[error("invalid T13 loss declaration")]
    Declaration,
    #[error("loss envelope SHA-256 mismatch")]
    Digest,
    #[error("invalid durable record coordinate or digest")]
    Coordinate,
    #[error("durable evidence conflicts with previous input")]
    Conflict,
}

#[derive(Default)]
struct Stream {
    cohort: usize,
    // Multiple declarations may end at the same sequence, including a recovered event.
    declarations: BTreeMap<String, Declaration>,
    ordinary_events: BTreeMap<String, (u64, String)>,
    ordinary_sequences: BTreeSet<u64>,
}

#[derive(Default)]
pub struct LossReceiver {
    streams: BTreeMap<Identity, Stream>,
}

impl LossReceiver {
    /// Accept a whole durable T13 registration. Reordering a replay is harmless.
    pub fn register(&mut self, registration: &[u8]) -> Result<(), LossError> {
        let identities = wal::registration(registration)?;
        let mut previous = identities.iter().filter_map(|id| self.streams.get(id));
        if let Some(first) = previous.next() {
            return if previous.filter(|s| s.cohort == first.cohort).count() == 2 {
                Ok(())
            } else {
                Err(LossError::Conflict)
            };
        }
        let cohort = self.streams.len();
        for id in identities {
            self.streams.insert(
                id,
                Stream {
                    cohort,
                    ..Stream::default()
                },
            );
        }
        Ok(())
    }

    /// Accept a gap WalRecord. Returns false for an identical replay.
    pub fn declare(&mut self, wal_json: &[u8]) -> Result<bool, LossError> {
        let (id, declaration) = wal::declaration(wal_json)?;
        let stream = self.streams.get_mut(&id).ok_or(LossError::Unregistered)?;
        if let Some(existing) = stream.declarations.get(&declaration.event_id) {
            return if existing == &declaration {
                Ok(false)
            } else {
                Err(LossError::Conflict)
            };
        }
        if stream.ordinary_events.contains_key(&declaration.event_id) {
            return Err(LossError::Conflict);
        }
        stream
            .declarations
            .insert(declaration.event_id.clone(), declaration);
        Ok(true)
    }

    /// Observe an already verified ordinary record from durable WAL or T94 storage.
    /// A T94 adapter must independently resolve its full producer identity before calling.
    /// This method only consumes coordinates; the ordinary admission path owns full record equality.
    pub fn observe_durable(
        &mut self,
        identity: &Identity,
        sequence: u64,
        event_id: &str,
        record_sha256: &str,
    ) -> Result<bool, LossError> {
        let stream = self
            .streams
            .get_mut(identity)
            .ok_or(LossError::Unregistered)?;
        if sequence == 0
            || event_id.trim().is_empty()
            || record_sha256.len() != 64
            || !record_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(LossError::Coordinate);
        }
        if let Some((previous, hash)) = stream.ordinary_events.get(event_id) {
            return if *previous == sequence && hash == record_sha256 {
                Ok(false)
            } else {
                Err(LossError::Conflict)
            };
        }
        if stream.declarations.contains_key(event_id) || !stream.ordinary_sequences.insert(sequence)
        {
            return Err(LossError::Conflict);
        }
        stream
            .ordinary_events
            .insert(event_id.to_owned(), (sequence, record_sha256.to_owned()));
        Ok(true)
    }

    /// Current alert state. Consumers replace the snapshot for this ownership domain
    /// and identity, so repeated queries and replays cannot increment alert counters.
    pub fn projection(&self, id: &Identity) -> Result<Projection<'_>, LossError> {
        let (identity, stream) = self
            .streams
            .get_key_value(id)
            .ok_or(LossError::Unregistered)?;
        let mut alerts = vec![Alert::PossibleTail];
        let ranges = stream.unrecovered_ranges();
        if !ranges.is_empty() {
            // Disjoint in [1, u64::MAX], so the count is representable.
            let count = ranges.iter().map(|(first, last)| last - first + 1).sum();
            alerts.push(Alert::Exact { ranges, count });
        }
        Ok(Projection {
            identity,
            declarations: stream.declarations.values().collect(),
            alerts,
        })
    }
}

impl Stream {
    fn unrecovered_ranges(&self) -> Vec<(u64, u64)> {
        let mut intervals: Vec<_> = self
            .declarations
            .values()
            .map(|d| (d.first_sequence, d.last_sequence))
            .collect();
        intervals.sort_unstable();
        let mut union: Vec<(u64, u64)> = Vec::new();
        for (first, last) in intervals {
            if let Some(prev) = union
                .last_mut()
                .filter(|prev| first <= prev.1.saturating_add(1))
            {
                prev.1 = prev.1.max(last);
            } else {
                union.push((first, last));
            }
        }

        let mut gaps = Vec::new();
        for (first, last) in union {
            let mut cursor = Some(first);
            for &recovered in self.ordinary_sequences.range(first..=last) {
                if let Some(start) = cursor.filter(|&start| start < recovered) {
                    gaps.push((start, recovered - 1));
                }
                cursor = recovered.checked_add(1);
            }
            if let Some(start) = cursor.filter(|&start| start <= last) {
                gaps.push((start, last));
            }
        }
        gaps
    }
}

/// Decode a complete registration before resolving its management-owned PVC assignment.
pub fn registration_identities(bytes: &[u8]) -> Result<[Identity; 3], LossError> {
    wal::registration(bytes)
}

fn stream_number(channel: &str) -> Result<i32, StorageLossError> {
    match channel {
        "execution_fact" => Ok(UsageStream::ExecutionFact as i32),
        "run_relation" => Ok(UsageStream::RunRelation as i32),
        "native_continuation" => Ok(UsageStream::NativeContinuation as i32),
        _ => Err(StorageLossError::WrongScope),
    }
}

#[cfg(test)]
mod tests;
