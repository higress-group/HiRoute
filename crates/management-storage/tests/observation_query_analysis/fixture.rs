//! The oracle uses the original capture and independently computes its admitted
//! prefixes before asking PostgreSQL which records it acknowledged.
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::{PgConfig, PgPool, observation_query::PgObservationStore};
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[path = "../support/observation_content.rs"]
mod observation_content;

pub(super) const TEXT: &str = "T95 needle 甲İ乙 needle retained body";
const CAPTURE_SHA256: &str = "9eca1f4fc1ca0120d969d65d3e682e6aaf0c8b4f075d294598522bc6ac73ceb7";
const AUTHORITY_KEY: [u8; 32] = [95; 32];

#[derive(Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: Version,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(Deserialize)]
struct Version {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}

pub(super) enum Backend {
    Closed,
    Local(Box<LocalObservationStore>),
    Pg {
        pool: PgPool,
        store: PgObservationStore,
        epoch: String,
    },
}
pub(super) struct Fixture {
    pub now: i64,
    pub range: AnalysisTimeRangeV1,
    pub reader: ObservationReaderContext,
    /// The independently admitted 48 records. The original 63 are submitted to PG.
    pub records: Vec<UsageRecord>,
    pub requests: Vec<ObservedRequestSummary>,
    pub backend: Backend,
    pub authority: Arc<DigestAuthority>,
    directory: Option<tempfile::TempDir>,
    config: Option<PgConfig>,
}

fn original(epoch: &str) -> Vec<UsageRecord> {
    let path = std::env::var("HIROUTE_WAL_CAPTURE")
        .expect("HIROUTE_WAL_CAPTURE must name the retained T94/T95 captured.json");
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        CAPTURE_SHA256,
        "this oracle qualifies the retained 63-record capture"
    );
    let input: Vec<Captured> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(input.len(), 63);
    input
        .into_iter()
        .map(|r| {
            assert_eq!(Sha256::digest(&r.body).as_slice(), r.digest.as_slice());
            assert_eq!(r.version.workspace_id, WorkspaceId::DEFAULT);
            assert!(!r.version.control_epoch.is_empty());
            assert_eq!(r.version.bundle_sha256.len(), 32);
            let fact = project_execution_payload(&r.body).unwrap();
            assert_eq!(fact.sequence, r.sequence);
            assert_eq!(fact.event_id.as_str(), r.id);
            assert_eq!(fact.correlation.request_id.as_str(), r.request);
            assert_eq!(fact.producer.stream.producer_epoch.as_str(), r.epoch);
            UsageRecord {
                producer_epoch: r.epoch,
                sequence: r.sequence,
                event_id: r.id,
                request_id: r.request,
                stream: UsageStream::ExecutionFact as i32,
                bundle_version: Some(BundleVersion {
                    workspace_id: r.version.workspace_id,
                    control_epoch: epoch.into(),
                    bundle_revision: r.version.bundle_revision,
                    bundle_sha256: r.version.bundle_sha256,
                }),
                envelope_schema: r.schema,
                envelope_sha256: r.digest,
                envelope: r.body,
            }
        })
        .collect()
}

fn prefixes(records: &[UsageRecord]) -> Vec<UsageRecord> {
    let mut sequences = BTreeMap::<&str, BTreeSet<u64>>::new();
    for record in records {
        assert!(
            sequences
                .entry(&record.producer_epoch)
                .or_default()
                .insert(record.sequence),
            "capture repeats a stream sequence"
        );
    }
    let through = sequences
        .iter()
        .map(|(epoch, seen)| {
            let mut n = 0;
            while seen.contains(&(n + 1)) {
                n += 1;
            }
            (*epoch, n)
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        through.values().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([16, 32])
    );
    assert_eq!(through.len(), 2);
    let admitted = records
        .iter()
        .filter(|r| r.sequence <= through[r.producer_epoch.as_str()])
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(admitted.len(), 48);
    assert_eq!(
        admitted
            .iter()
            .map(|r| &r.request_id)
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    let sessions = admitted
        .iter()
        .map(|r| {
            project_execution_payload(&r.envelope)
                .unwrap()
                .correlation
                .conversation_id
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(sessions.len(), 3);
    admitted
}

fn drain_local(store: &LocalObservationStore, now: i64) {
    for _ in 0..16 {
        if store.settle_pending_valuations(200).unwrap() == 0 {
            for _ in 0..16 {
                if store.reconcile_analysis_batch(now).unwrap() == 0 {
                    return;
                }
            }
            panic!("Local analysis reconciliation did not drain within 16 batches");
        }
    }
    panic!("Local valuation settlement did not drain within 16 batches");
}

fn request_query(now: i64) -> ObservationRequestQuery {
    ObservationRequestQuery {
        from_ms: 0,
        to_ms: now + 1,
        session_id: None,
        request_id: None,
        limit: 200,
        cursor: None,
        agent_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    }
}

impl Fixture {
    fn assemble(
        backend: Backend,
        records: Vec<UsageRecord>,
        directory: Option<tempfile::TempDir>,
        config: Option<PgConfig>,
    ) -> Self {
        let times = records
            .iter()
            .map(|r| {
                project_execution_payload(&r.envelope)
                    .unwrap()
                    .occurred_at_ms()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let first = *times.iter().min().unwrap();
        let now = times.into_iter().max().unwrap() + 1;
        let reader = ObservationReaderContext::local_user(
            WorkspaceId::default(),
            "t95-six-view-reader".into(),
            1,
            now + 40 * 86_400_000,
            true,
            true,
        )
        .unwrap();
        let mut f = Self {
            now,
            range: AnalysisTimeRangeV1 {
                requested_from_ms: first,
                requested_to_ms: now,
                effective_from_ms: first,
                effective_to_ms: now,
                from_utc_offset_seconds: 0,
                to_utc_offset_seconds: 0,
                clipped_for_retention: false,
            },
            reader,
            records,
            requests: Vec::new(),
            backend,
            authority: Arc::new(DigestAuthority::new(AUTHORITY_KEY)),
            directory,
            config,
        };
        f.requests = f
            .port()
            .list_observed_requests(&f.reader, &request_query(now), now)
            .unwrap()
            .requests;
        assert_eq!(f.requests.len(), 3);
        let mut starts = BTreeMap::<String, i64>::new();
        for record in &f.records {
            let at = project_execution_payload(&record.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap();
            starts
                .entry(record.request_id.clone())
                .and_modify(|first| *first = (*first).min(at))
                .or_insert(at);
        }
        let mut expected = starts.into_iter().collect::<Vec<_>>();
        expected.sort_by(|(left_id, left_at), (right_id, right_at)| {
            right_at.cmp(left_at).then_with(|| left_id.cmp(right_id))
        });
        assert_eq!(
            f.requests
                .iter()
                .map(|r| (r.request_id.clone(), r.started_at_ms))
                .collect::<Vec<_>>(),
            expected,
            "public request membership, start times and order must match the admitted capture"
        );
        f
    }

    pub fn local() -> Self {
        let records = prefixes(&original("local-oracle"));
        let directory = tempfile::tempdir().unwrap();
        let store =
            LocalObservationStore::open(directory.path(), DigestAuthority::new(AUTHORITY_KEY))
                .unwrap();
        for record in &records {
            let fact = project_execution_payload(&record.envelope).unwrap();
            assert!(
                matches!(
                    store.ingest_fact(&fact, &[]).unwrap(),
                    IngestOutcome::Ack(_)
                ),
                "Local rejected retained record {}",
                record.event_id
            );
        }
        let f = Self::assemble(
            Backend::Local(Box::new(store)),
            records,
            Some(directory),
            None,
        );
        if let Backend::Local(store) = &f.backend {
            f.put_text_local(store, &f.requests[0].request_id);
            drain_local(store, f.now);
        }
        f
    }

    pub async fn pg() -> Self {
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(
                std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").expect("isolated PG fixture manifest"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            std::path::Path::new(manifest["root"].as_str().unwrap())
                .join(".hiroute-management-pg-fixture")
                .is_file(),
            "PG fixture ownership marker missing"
        );
        let config = |role: &str| {
            serde_json::from_slice::<PgConfig>(
                &std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap(),
            )
            .unwrap()
        };
        let migrate = PgPool::open(config("migrate")).await.unwrap();
        migrate.bootstrap("hiroute_runtime").await.unwrap();
        migrate.install_tier1_schema().await.unwrap();
        migrate.install_observation_query_schema().await.unwrap();
        let config = config("runtime");
        let pool = PgPool::open(config.clone()).await.unwrap();
        let epoch = format!(
            "t95-six-views-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let all = original(&epoch);
        let records = prefixes(&all);
        let committed = pool
            .commit_tier1_batch(
                WorkspaceId::DEFAULT,
                &epoch,
                &ReportUsageBatchRequest {
                    instance: None,
                    control_epoch: epoch.clone(),
                    batch_id: "six-views-original-capture".into(),
                    records: all.clone(),
                },
            )
            .await
            .unwrap();
        let mut expected_watermarks = BTreeMap::<(String, i32), u64>::new();
        for record in &records {
            expected_watermarks
                .entry((record.producer_epoch.clone(), record.stream))
                .and_modify(|through| *through = (*through).max(record.sequence))
                .or_insert(record.sequence);
        }
        let actual_watermarks = committed
            .committed
            .iter()
            .map(|w| ((w.producer_epoch.clone(), w.stream), w.through_sequence))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            actual_watermarks.len(),
            committed.committed.len(),
            "duplicate acknowledgement stream"
        );
        assert_eq!(
            actual_watermarks, expected_watermarks,
            "acknowledged watermarks must stop at 32 and 16, including the missing-sequence boundary"
        );
        let acknowledged = all
            .iter()
            .filter(|r| {
                committed.committed.iter().any(|w| {
                    w.producer_epoch == r.producer_epoch
                        && w.stream == r.stream
                        && r.sequence <= w.through_sequence
                })
            })
            .map(|r| &r.event_id)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            acknowledged,
            records.iter().map(|r| &r.event_id).collect::<BTreeSet<_>>(),
            "PG acknowledgement must match the independent 32+16 prefix"
        );
        let store = PgObservationStore::open(
            config.clone(),
            epoch.clone(),
            Arc::new(DigestAuthority::new(AUTHORITY_KEY)),
        )
        .unwrap();
        let f = Self::assemble(
            Backend::Pg { pool, store, epoch },
            records,
            None,
            Some(config),
        );
        f.put_text(&f.requests[0].request_id).await;
        f.reconcile().await;
        f
    }

    pub fn port(&self) -> &dyn ObservationQueryPort {
        match &self.backend {
            Backend::Local(store) => store.as_ref(),
            Backend::Pg { store, .. } => store,
            Backend::Closed => unreachable!("fixture is reopening"),
        }
    }

    pub fn reopen(&mut self) {
        let previous = std::mem::replace(&mut self.backend, Backend::Closed);
        self.backend = match previous {
            Backend::Local(store) => {
                drop(store);
                Backend::Local(Box::new(
                    LocalObservationStore::open(
                        self.directory.as_ref().unwrap().path(),
                        DigestAuthority::new(AUTHORITY_KEY),
                    )
                    .unwrap(),
                ))
            }
            Backend::Pg { pool, store, epoch } => {
                drop(store);
                let store = PgObservationStore::open(
                    self.config.as_ref().unwrap().clone(),
                    epoch.clone(),
                    self.authority.clone(),
                )
                .unwrap();
                Backend::Pg { pool, store, epoch }
            }
            Backend::Closed => unreachable!("fixture is already reopening"),
        };
    }

    pub async fn reconcile(&self) {
        match &self.backend {
            Backend::Local(store) => {
                drain_local(store, self.now);
            }
            Backend::Closed => unreachable!("fixture is reopening"),
            Backend::Pg { store, .. } => {
                assert_eq!(
                    store
                        .run_retention(
                            &ObservationPrincipalV1::local_user(WorkspaceId::default()),
                            self.now
                        )
                        .unwrap(),
                    0
                );
            }
        }
    }

    fn put_text_local(&self, store: &LocalObservationStore, request: &str) {
        let record = self
            .records
            .iter()
            .find(|r| r.request_id == request)
            .unwrap();
        let fact = project_execution_payload(&record.envelope).unwrap();
        observation_content::ingest_local(store, &self.authority, &fact, TEXT, self.now);
    }

    /// Called once per fixture on requests[0], matching the existing content helper.
    pub async fn put_text(&self, request: &str) {
        match &self.backend {
            Backend::Closed => unreachable!("fixture is reopening"),
            Backend::Local(store) => self.put_text_local(store, request),
            Backend::Pg { pool, epoch, .. } => {
                let request = LogicalRequestId::parse(request).unwrap();
                pool.put_observation_text(
                    &WorkspaceId::default(),
                    epoch,
                    &request,
                    "content-example",
                    "message-example",
                    ConversationContentDirectionV2::RequestInput,
                    TEXT,
                    self.now + hiroute_observation::managed_text::RETENTION_MS,
                    &self.authority,
                )
                .await
                .unwrap();
                pool.put_observation_catalog_entry(
                    &WorkspaceId::default(),
                    epoch,
                    &ObservationCatalogEntryV2 {
                        request_id: request.clone(),
                        content_id: "content-example".into(),
                        message_occurrence_id: "message-example".into(),
                        message_ordinal: 0,
                        part_ordinal: 0,
                        role: "user".into(),
                        kind: "text".into(),
                        direction: "request_input".into(),
                        fork_id: "fork-request".into(),
                        media_type: "text/plain".into(),
                        byte_count: TEXT.len() as u64,
                        state: "complete".into(),
                        downstream_delivery: None,
                        attempt_id: None,
                        capture: None,
                    },
                )
                .await
                .unwrap();
                pool.put_observation_transcript_root(
                    &WorkspaceId::default(),
                    epoch,
                    &ObservationTranscriptRootV2 {
                        transcript_root: format!("transcript-{}", "17".repeat(32)),
                        request_id: request,
                        fork_id: "fork-request".into(),
                        direction: "request_input".into(),
                        state: "finish".into(),
                    },
                    None,
                    self.now,
                )
                .await
                .unwrap();
            }
        }
    }
}
