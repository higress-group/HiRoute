//! Immutable Tier 1 spool. Local fsync ACKs never authorize remote reclamation.
#[path = "wal/loss.rs"]
pub mod loss;
#[path = "wal/metrics.rs"]
mod metrics;
pub use metrics::WalMetrics;
#[path = "wal/model.rs"]
mod model;
pub use model::{ProducerRegistration, WalBundleVersion, WalRecord};
#[path = "wal/reporter.rs"]
pub mod reporter;
#[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
#[path = "wal/stall.rs"]
mod stall;
#[path = "wal/storage.rs"]
mod storage;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hiroute_diagnostics::files::{ExclusiveFileLock, PrivateDir, WRITER_LOCK_FILE};
use hiroute_platform::{durable, private_fs};
use model::{Segment, digest};
use thiserror::Error;

use super::{
    GatewayObservation, GatewayObservationSinks, ObservationAck, ObservationFeedbackIdentityV1,
    ObservationNack, ObservationRecord, ObservationRecordSink, accounted_acknowledgement,
};

const SCHEMA: &str = "hiroute.gateway.tier1-wal/v1";
const REGISTRATION_SCHEMA: &str = "hiroute.gateway.tier1-producers/v1";
const MAX_SEGMENT_BYTES: u64 = 96 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum WalError {
    #[error("enterprise WAL filesystem operation failed")]
    Io(#[from] io::Error),
    #[error("enterprise WAL identity, schema or integrity mismatch")]
    Invalid,
}

fn invalid() -> WalError {
    WalError::Invalid
}

pub struct Tier1Wal {
    metrics: Arc<WalMetrics>,
    root: PathBuf,
    root_identity: [u64; 2],
    _writer_lock: ExclusiveFileLock,
    directory: PrivateDir,
    next_segment: Mutex<u64>,
    reclamation: parking_lot::RwLock<()>,
    reporter_lock: Arc<tokio::sync::Mutex<()>>,
    loss_reporter_lock: Arc<tokio::sync::Mutex<()>>,
    failed_losses: Mutex<std::collections::BTreeMap<String, WalRecord>>,
    confirmed_losses: Mutex<std::collections::BTreeMap<String, WalRecord>>,
    reporter_wake: tokio::sync::Notify,
    loss_wake: tokio::sync::Notify,
    #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
    write_gate: Option<stall::Gate>,
}

impl Tier1Wal {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Reject shared or nested Replay backing before creating WAL files.
    pub fn open_isolated(root: &Path, replay_root: &Path) -> Result<Arc<Self>, WalError> {
        super::tier2::spill::check_wal_replay_roots(root, replay_root).map_err(|_| invalid())?;
        Self::open(root)
    }

    pub(crate) fn check_replay_root(&self, replay_root: &Path) -> Result<(), WalError> {
        self.check_root()?;
        super::tier2::spill::check_wal_replay_roots(&self.root, replay_root).map_err(|_| invalid())
    }

    pub fn open(root: &Path) -> Result<Arc<Self>, WalError> {
        if !root.is_absolute() {
            return Err(invalid());
        }
        private_fs::prepare_storage_directory(root).map_err(|_| invalid())?;
        if fs::canonicalize(root)? != root {
            return Err(invalid());
        }
        let root_identity = private_fs::directory_identity(root)?;
        let directory = PrivateDir::open_existing(root).map_err(|_| invalid())?;
        let file = directory
            .open_lock(WRITER_LOCK_FILE)
            .map_err(|_| invalid())?;
        let mut lock = ExclusiveFileLock::acquire(file)
            .map_err(|_| io::Error::other("enterprise WAL already owned"))?;
        lock.sync().map_err(|_| invalid())?;
        durable::directory_barrier(root)?;
        let mut next = 1;
        for path in entries(root)? {
            if let Some((ordinal, _)) =
                segment_name(&path).or_else(|| storage::ack_segment_name(&path))
            {
                next = next.max(ordinal.checked_add(1).ok_or_else(invalid)?);
            }
        }
        // Historical payload decoding belongs to the background reporter, not
        // model startup. Recovery readers validate every segment before use.
        Ok(Arc::new(Self {
            metrics: Arc::default(),
            root: root.into(),
            root_identity,
            _writer_lock: lock,
            directory,
            next_segment: Mutex::new(next),
            reclamation: Default::default(),
            reporter_lock: Arc::default(),
            loss_reporter_lock: Arc::default(),
            failed_losses: Mutex::default(),
            confirmed_losses: Mutex::default(),
            reporter_wake: tokio::sync::Notify::new(),
            loss_wake: tokio::sync::Notify::new(),
            #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
            write_gate: stall::Gate::from_environment(root)?,
        }))
    }

    fn check_root(&self) -> Result<(), WalError> {
        self.directory.recheck_identity().map_err(|_| invalid())?;
        if private_fs::directory_identity(&self.root)? != self.root_identity {
            return Err(invalid());
        }
        Ok(())
    }

    fn write_segment(&self, records: Vec<WalRecord>) -> Result<(), WalError> {
        self.write_segment_inner(records)
            .inspect_err(|_| self.metrics.invalidate())
    }

    fn write_segment_inner(&self, records: Vec<WalRecord>) -> Result<(), WalError> {
        if records.is_empty() {
            return Err(invalid());
        }
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(gate) = &self.write_gate {
            gate.wait()?;
        }
        // Gap heartbeats use a separate evidence RPC and are retained even after its ACK.
        let gaps = records.iter().filter(|record| record.gap).count();
        let pending = records.len() - gaps;
        let bytes = serde_json::to_vec(&Segment {
            schema_version: SCHEMA.into(),
            records,
        })
        .map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_SEGMENT_BYTES {
            return Err(invalid());
        }
        let mut next = self.next_segment.lock().map_err(|_| invalid())?;
        let metric_publication = if self.metrics.is_enabled() {
            // Recovery visitors may append while holding a recursive read lock.
            // Never wait for reclamation while owning the ordinal mutex.
            drop(next);
            let publication = self.reclamation.read_recursive();
            next = self.next_segment.lock().map_err(|_| invalid())?;
            Some(publication)
        } else {
            None
        };
        self.check_root()?;
        let ordinal = *next;
        *next = ordinal.checked_add(1).ok_or_else(invalid)?;
        // Reserve an ordinal even for an uncertain write; no later batch replaces it.
        let path = self
            .root
            .join(format!("segment-{ordinal:020}-{}.wal", digest(&bytes)));
        if path.exists() {
            return Err(invalid());
        }
        durable::write_private_atomic(&path, &bytes)?;
        self.check_root()?;
        if metric_publication.is_some() {
            self.metrics.update(
                &path,
                Some(metrics::SegmentMetrics::new(
                    pending,
                    bytes.len(),
                    std::time::SystemTime::now(),
                )),
            );
        }
        self.reporter_wake.notify_one();
        if gaps != 0 {
            self.loss_wake.notify_one();
        }
        Ok(())
    }

    pub fn register_producers(
        &self,
        identities: Vec<ObservationFeedbackIdentityV1>,
    ) -> Result<(), WalError> {
        let bytes = registration_bytes(identities)?;
        let path = self.root.join(registration_filename(&bytes));
        self.check_root()?;
        if path.exists() {
            return Err(invalid());
        }
        durable::write_private_atomic(&path, &bytes)?;
        durable::directory_barrier(&self.root)?;
        self.check_root()?;
        self.loss_wake.notify_one();
        Ok(())
    }

    /// Identify the original registration of this observation instance, regardless
    /// of how many earlier processes left registrations on the retained volume.
    pub(crate) fn observation_registration_filename(
        &self,
        observation: &GatewayObservation,
    ) -> Result<String, WalError> {
        let filename =
            registration_filename(&registration_bytes(observation_identities(observation)?)?);
        self.read_producer_registration(&self.root.join(&filename))?;
        Ok(filename)
    }

    pub fn producer_registrations(&self) -> Result<Vec<ProducerRegistration>, WalError> {
        self.check_root()?;
        entries(&self.root)?
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("producer-"))
            })
            .map(|path| {
                self.read_producer_registration(&path)
                    .map(|(value, _)| value)
            })
            .collect()
    }

    fn read_producer_registration(
        &self,
        path: &Path,
    ) -> Result<(ProducerRegistration, Vec<u8>), WalError> {
        self.check_root()?;
        if path.parent() != Some(self.root.as_path()) {
            return Err(invalid());
        }
        let bytes = read_private(path, 64 * 1024)?;
        if path.file_name().and_then(|name| name.to_str())
            != Some(registration_filename(&bytes).as_str())
        {
            return Err(invalid());
        }
        let value: ProducerRegistration = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if value.schema_version != REGISTRATION_SCHEMA
            || value.identities.len() != 3
            || !value.possible_tail_gap
        {
            return Err(invalid());
        }
        for identity in &value.identities {
            identity.validate().map_err(|_| invalid())?;
        }
        self.check_root()?;
        Ok((value, bytes))
    }

    /// Stream bounded segments while holding reclamation back for this visit.
    /// Producer appends use a separate lock and continue during recovery reads.
    pub fn visit_pending(
        &self,
        mut visit: impl FnMut(&[WalRecord]) -> Result<(), WalError>,
    ) -> Result<(), WalError> {
        let _snapshot = self.reclamation.read_recursive();
        for path in self.pending_segments()? {
            let segment = self.read_segment(&path)?;
            let records = segment
                .records
                .into_iter()
                .enumerate()
                .filter_map(|(index, record)| {
                    (!segment.acknowledged.contains(&index)).then_some(record)
                })
                .collect::<Vec<_>>();
            if !records.is_empty() {
                visit(&records)?;
            }
        }
        self.check_root()
    }

    pub fn observation(
        self: &Arc<Self>,
        queue_bytes: usize,
    ) -> Result<GatewayObservation, WalError> {
        let mut sinks = GatewayObservationSinks::discard();
        sinks.execution_fact = self.clone();
        sinks.run_relation = self.clone();
        sinks.native_continuation = self.clone();
        let mut observation = GatewayObservation::with_sinks(queue_bytes, sinks);
        observation.tier1_wal = true;
        self.register_observation(&observation)?;
        Ok(observation)
    }

    /// Compose the optional Tier 2 streams with the existing reliable facts.
    /// Content uses its own queue ceiling and independently owned temporary
    /// backing. The receiver's ACK never enters the WAL reclamation path.
    pub fn observation_with_tier2(
        self: &Arc<Self>,
        queue_bytes: usize,
        content_queue_bytes: usize,
        sink: Arc<dyn ObservationRecordSink>,
        spill: super::tier2::spill::Tier2ContentSpill,
    ) -> Result<GatewayObservation, WalError> {
        if queue_bytes == 0 || content_queue_bytes == 0 {
            return Err(invalid());
        }
        spill.check_tier1_root(&self.root).map_err(|_| invalid())?;
        let mut sinks = GatewayObservationSinks::discard();
        sinks.execution_fact = self.clone();
        sinks.run_relation = self.clone();
        sinks.native_continuation = self.clone();
        sinks.lifecycle = sink.clone();
        sinks.conversation_content = sink.clone();
        let mut observation = GatewayObservation::build_with_capacities(
            true,
            super::ObservationQueueCapacities {
                facts_and_projection: queue_bytes,
                content: content_queue_bytes,
                canonical_capture: 32 * 1024 * 1024,
            },
            sinks,
            super::OtelContentPolicy::Disabled,
            super::crypto::random_key(),
            Some(spill.factory()),
        );
        observation.tier1_wal = true;
        self.register_observation(&observation)?;
        observation.prepare_content_worker();
        Ok(observation.with_tier2_scopes(queue_bytes, content_queue_bytes, sink))
    }

    fn register_observation(&self, observation: &GatewayObservation) -> Result<(), WalError> {
        self.register_producers(observation_identities(observation)?)
    }
}

fn observation_identities(
    observation: &GatewayObservation,
) -> Result<Vec<ObservationFeedbackIdentityV1>, WalError> {
    [
        &observation.channels.execution,
        &observation.channels.run_relation,
        &observation.channels.native_continuation,
    ]
    .into_iter()
    .map(|channel| channel.identity().ok_or_else(invalid))
    .collect()
}

fn registration_bytes(identities: Vec<ObservationFeedbackIdentityV1>) -> Result<Vec<u8>, WalError> {
    if identities.len() != 3 {
        return Err(invalid());
    }
    let mut channels = std::collections::BTreeSet::new();
    for identity in &identities {
        identity.validate().map_err(|_| invalid())?;
        if !matches!(
            identity.channel.as_str(),
            "execution_fact" | "run_relation" | "native_continuation"
        ) || !channels.insert(&identity.channel)
        {
            return Err(invalid());
        }
    }
    let registration = ProducerRegistration {
        schema_version: REGISTRATION_SCHEMA.into(),
        identities,
        possible_tail_gap: true,
    };
    serde_json::to_vec(&registration).map_err(|_| invalid())
}

fn registration_filename(bytes: &[u8]) -> String {
    format!("producer-{}.json", digest(bytes))
}

impl ObservationRecordSink for Tier1Wal {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        self.deliver_batch(std::slice::from_ref(record)).remove(0)
    }

    fn deliver_batch(
        &self,
        records: &[ObservationRecord],
    ) -> Vec<Result<ObservationAck, ObservationNack>> {
        let Some(first) = records.first() else {
            return Vec::new();
        };
        let result = records
            .iter()
            .map(WalRecord::capture)
            .collect::<Result<Vec<_>, _>>()
            .and_then(|values| {
                let gaps = values
                    .iter()
                    .filter(|record| record.gap)
                    .cloned()
                    .collect::<Vec<_>>();
                let result = self.write_segment(values);
                if result.is_err() && !gaps.is_empty() {
                    self.remember_failed_losses(&gaps)?;
                }
                result
            });
        match result {
            Ok(()) => records
                .iter()
                .map(|record| Ok(accounted_acknowledgement(record)))
                .collect(),
            Err(_) => vec![Err(super::producer::receiver_unavailable_nack(first, true))],
        }
    }
}

fn read_private(path: &Path, limit: u64) -> Result<Vec<u8>, WalError> {
    let file = private_fs::open_private_file(path)?;
    private_fs::verify_single_link(&file)?;
    if file.metadata()?.len() > limit {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid());
    }
    Ok(bytes)
}

fn segment_name(path: &Path) -> Option<(u64, String)> {
    let name = path.file_name()?.to_str()?;
    let middle = name.strip_prefix("segment-")?.strip_suffix(".wal")?;
    let (ordinal, digest) = middle.split_once('-')?;
    if ordinal.len() != 20
        || !ordinal.bytes().all(|b| b.is_ascii_digit())
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some((ordinal.parse().ok()?, digest.into()))
}

fn entries(root: &Path) -> Result<Vec<PathBuf>, WalError> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(invalid)?;
        let stage = name.starts_with(".hiroute-write-") && name.ends_with(".tmp");
        let removable = segment_name(&path).is_some() || storage::ack_segment_name(&path).is_some();
        if name != "writer.lock"
            && !removable
            && !storage::prefix_name(&path)
            && !(name.starts_with("producer-") && name.ends_with(".json"))
            && !stage
        {
            return Err(invalid());
        }
        match entry.file_type() {
            Ok(kind) if kind.is_file() => {}
            Ok(_) => return Err(invalid()),
            // Some filesystems stat by name here. Atomic publication or a
            // concurrent reclaim can legitimately remove a listed directory entry.
            Err(e) if e.kind() == io::ErrorKind::NotFound && (stage || removable) => continue,
            Err(e) => return Err(e.into()),
        }
        paths.push(path);
    }
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
#[path = "wal/path_tests.rs"]
mod path_tests;
#[cfg(test)]
#[path = "wal/tests.rs"]
mod tests;
