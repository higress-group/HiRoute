//! The oracle selects a fixed three-request scenario from direct receipt messages
//! and compares PostgreSQL with the independent Local semantic oracle.
use hiroute_control_protocol::v1::{ReportUsageBatchRequest, UsageRecord};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::{PgConfig, PgPool, observation_query::PgObservationStore};
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[path = "../support/observation_content.rs"]
mod observation_content;

pub(super) const TEXT: &str = "T95 needle 甲İ乙 needle retained body";
const AUTHORITY_KEY: [u8; 32] = [95; 32];

#[path = "../support/usage_records.rs"]
mod usage_records;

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
    /// The 48 direct records selected for the three-request oracle.
    pub records: Vec<UsageRecord>,
    pub requests: Vec<ObservedRequestSummary>,
    pub backend: Backend,
    pub authority: Arc<DigestAuthority>,
    directory: Option<tempfile::TempDir>,
    config: Option<PgConfig>,
}

fn original(epoch: &str) -> Vec<UsageRecord> {
    usage_records::captured()
        .into_iter()
        .map(|mut record| {
            assert_eq!(
                Sha256::digest(&record.envelope).as_slice(),
                record.envelope_sha256.as_slice()
            );
            let bundle = record.bundle_version.as_mut().unwrap();
            assert_eq!(bundle.workspace_id, WorkspaceId::DEFAULT);
            assert!(!bundle.control_epoch.is_empty());
            assert_eq!(bundle.bundle_sha256.len(), 32);
            bundle.control_epoch = epoch.into();
            let fact = project_execution_payload(&record.envelope).unwrap();
            assert_eq!(fact.sequence, record.sequence);
            assert_eq!(fact.event_id.as_str(), record.event_id);
            assert_eq!(fact.correlation.request_id.as_str(), record.request_id);
            assert_eq!(
                fact.producer.stream.producer_epoch.as_str(),
                record.producer_epoch
            );
            record
        })
        .collect()
}

fn selected_scenario(records: &[UsageRecord]) -> Vec<UsageRecord> {
    // Preserve the three-request oracle scenario. The direct receiver is given
    // only this selected input; it never quarantines a supplied record.
    let mut producers = BTreeMap::<&str, u64>::new();
    for record in records {
        producers
            .entry(&record.producer_epoch)
            .and_modify(|max| *max = (*max).max(record.sequence))
            .or_insert(record.sequence);
    }
    assert_eq!(producers.len(), 2);
    let short = producers.iter().min_by_key(|(_, last)| **last).unwrap().0;
    let admitted = records
        .iter()
        .filter(|record| {
            record.sequence
                <= if record.producer_epoch.as_str() == *short {
                    16
                } else {
                    32
                }
        })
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
        let records = selected_scenario(&original("local-oracle"));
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
        let records = selected_scenario(&all);
        let committed = pool
            .commit_direct_tier1_batch(
                WorkspaceId::DEFAULT,
                &epoch,
                &ReportUsageBatchRequest {
                    instance: None,
                    control_epoch: epoch.clone(),
                    batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
                        WorkspaceId::DEFAULT,
                        &epoch,
                        &records,
                    ),
                    records: records.clone(),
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
            "receipts must acknowledge every selected record"
        );
        let acknowledged = records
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
            "PG receipts must match the selected direct inputs"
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
