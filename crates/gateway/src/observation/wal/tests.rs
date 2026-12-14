use super::super::producer::{ChannelProducer, ObservationProducerIdentity};
use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(1);
struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "hiroute-wal-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        Self(path)
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// New sender tests create exclusively owned roots, including on PID reuse.
pub(super) struct PrivateWalRoot(private_fs::OwnedDirectory);

impl PrivateWalRoot {
    pub(super) fn new() -> Self {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("hiroute-wal-report-{}", digest(&nonce)));
        Self(private_fs::OwnedDirectory::create(&root).unwrap())
    }

    pub(super) fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for PrivateWalRoot {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

fn bundle(revision: u64) -> Arc<WalBundleVersion> {
    Arc::new(WalBundleVersion {
        workspace_id: "workspace-1".into(),
        control_epoch: "control-1".into(),
        bundle_revision: revision,
        bundle_sha256: vec![revision as u8; 32],
    })
}

pub(super) fn producer(wal: Arc<Tier1Wal>, channel: &'static str) -> ChannelProducer {
    ChannelProducer::new(
        ObservationProducerIdentity {
            channel: channel.into(),
            component: "test".into(),
            revision: "1".into(),
            producer_id: format!("producer-{channel}").into(),
            producer_epoch: format!("epoch-{channel}").into(),
            stream_id: format!("stream-{channel}").into(),
        },
        512 * 1024,
        wal,
        Default::default(),
        hiroute_diagnostics::event::ObservationChannel::Facts,
    )
    .in_bundle(Some(bundle(1)))
}

fn native(producer: super::super::ProducerDescriptorV1, sequence: u64) -> serde_json::Value {
    json!({"schema_version":hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,"workspace_id":"workspace-1","request_id":"request-1","current_session_id":"session-1","ids":["session-1"],"complete":true,"proof_observation":null,"current_state":null,"invalid_edges":null,"ingress_at_ms":1000,"producer_id":producer.producer_id,"producer_epoch":producer.producer_epoch,"stream_id":producer.stream_id,"sequence":sequence,"event_id":format!("native-{sequence}")})
}

fn stop_observation(observation: GatewayObservation) {
    let completions = [
        &observation.channels.execution,
        &observation.channels.run_relation,
        &observation.channels.native_continuation,
    ]
    .map(|channel| channel.worker_completion().unwrap());
    drop(observation);
    let started = std::time::Instant::now();
    for completion in completions {
        completion
            .wait(Duration::from_secs(5).saturating_sub(started.elapsed()))
            .expect("observation worker must release its WAL before reopening");
    }
}

#[test]
fn registration_pointer_names_this_process_when_the_volume_has_history() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let original = wal.observation(512 * 1024).unwrap();
    let original_file = wal.observation_registration_filename(&original).unwrap();
    stop_observation(original);
    drop(wal);

    let wal = Tier1Wal::open(root.path()).unwrap();
    let current = wal.observation(512 * 1024).unwrap();
    let current_file = wal.observation_registration_filename(&current).unwrap();
    assert_ne!(current_file, original_file);
    assert_eq!(wal.producer_registrations().unwrap().len(), 2);
    assert_eq!(
        wal.read_producer_registration(&root.path().join(current_file))
            .unwrap()
            .0
            .identities,
        observation_identities(&current).unwrap()
    );
    stop_observation(current);
}

#[test]
fn repeated_observation_shutdown_releases_only_the_previous_wal_owner() {
    let root = PrivateWalRoot::new();
    for generation in 1..=8 {
        let wal = Tier1Wal::open(root.path()).unwrap();
        let observation = wal.observation(512 * 1024).unwrap();
        assert_eq!(wal.producer_registrations().unwrap().len(), generation);
        drop(wal);
        // Only the live worker sinks own this lock. A second writer must fail.
        assert!(Tier1Wal::open(root.path()).is_err());
        stop_observation(observation);
        // The next iteration opens directly, without polling or a fixed delay.
    }
    let wal = Tier1Wal::open(root.path()).unwrap();
    assert_eq!(wal.producer_registrations().unwrap().len(), 8);
}

#[test]
fn synced_batches_reopen_with_exact_envelopes_and_request_bundle() {
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let channel = producer(wal.clone(), "native_continuation");
    let old = channel.clone();
    old.publish(|p, s, _| native(p, s));
    channel
        .in_bundle(Some(bundle(2)))
        .publish(|p, s, _| native(p, s));
    // Old request can emit after V2; queue sidecar remains V1.
    old.publish(|p, s, _| native(p, s));
    channel.drain(Duration::from_secs(5)).unwrap();
    let mut records = Vec::new();
    wal.visit_pending(|batch| {
        records.extend_from_slice(batch);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        records
            .iter()
            .map(|r| r.bundle_version.as_ref().unwrap().bundle_revision)
            .collect::<Vec<_>>(),
        vec![1, 2, 1]
    );
    let expected = records.clone();
    let completion = channel.worker_completion().unwrap();
    drop(old);
    drop(channel);
    completion.wait(Duration::from_secs(5)).unwrap();
    drop(wal);
    let reopened = Tier1Wal::open(&root.0).unwrap();
    records.clear();
    reopened
        .visit_pending(|batch| {
            records.extend_from_slice(batch);
            Ok(())
        })
        .unwrap();
    assert_eq!(records, expected);
    for record in records {
        assert_eq!(record.event_id, format!("native-{}", record.sequence));
        assert!(!record.envelope().unwrap().is_empty());
    }
}

#[test]
fn only_one_writer_can_own_a_volume() {
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    assert!(Tier1Wal::open(&root.0).is_err());
    drop(wal);
    assert!(Tier1Wal::open(&root.0).is_ok());
}

pub(super) fn publish_tier1(channels: &[ChannelProducer; 3]) {
    let [execution, relation, continuation] = channels;
    execution.publish(|p,s,_| json!({
        "schema_version":super::super::EXECUTION_FACT_SCHEMA,
        "schema_digest":super::super::contracts::EXECUTION_FACT_PORT_DIGEST,
        "channel":"execution_fact","producer":p,"sequence":s,"event_id":format!("execution-{s}"),
        "correlation":{"workspace_id":"workspace-1","conversation_id":"session-1","session_scope":"conversation","correlation_provenance":"gateway_generated","turn_id":"turn-1","request_id":"request-1"},
        "attempt_id":null,"authority_id":"authority-1","authority_epoch":1,"served_model_id":"model-1","selector_source":"trusted_model_alias","agent_plan_id":null,
        "route":{"kind":"fixed","binding_digest":format!("sha256:{}","a".repeat(64))},
        "gateway_publication_revision":"1","gateway_publication_digest":format!("sha256:{}","b".repeat(64)),
        "grant_id":"grant-1","grant_generation":1,"ingress_protocol":"responses","occurred_at_unix_nanos":1000,
        "fact":{"kind":"request_finished","outcome":"success","attempts_started":0,"attempts_finished":0,"accepted_attempt_ordinal":null,"facts_completeness":"complete"},"loss_watermark":null,"completeness_delta":null
    }));
    relation.publish(|p,s,_| json!({
        "workspace_id":"workspace-1","request_id":"request-1","task_id":"task-1","run_id":"run-1",
        "producer_epoch":p.producer_epoch,"source_event_id":format!("relation-{s}"),"plan_id":"plan-1","plan_revision":"1",
        "publication_ref":"publication-1","harness_id":"test","protocol_kind":"responses",
        "native_session_id":null,"native_turn_id":null,"parent_context_ref":null,"continued_from_run_id":null
    }));
    continuation.publish(|p, s, _| native(p, s));
}

#[test]
fn all_tier1_streams_preserve_the_original_queue_identity_and_bytes() {
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let channels = ["execution_fact", "run_relation", "native_continuation"]
        .map(|channel| producer(wal.clone(), channel));
    publish_tier1(&channels);
    for channel in &channels {
        channel.drain(Duration::from_secs(5)).unwrap();
    }
    let mut records = Vec::new();
    wal.visit_pending(|batch| {
        records.extend_from_slice(batch);
        Ok(())
    })
    .unwrap();
    assert_eq!(records.len(), 3);
    for record in records {
        assert_eq!(record.sequence, 1);
        assert_eq!(
            record.identity.producer_epoch,
            format!("epoch-{}", record.identity.channel)
        );
        assert_eq!(
            record.identity.stream_id,
            format!("stream-{}", record.identity.channel)
        );
        assert_eq!(record.request_id.as_deref(), Some("request-1"));
        assert_eq!(record.bundle_version, Some((*bundle(1)).clone()));
    }
}

#[test]
fn cold_registration_names_all_three_fresh_producer_epochs() {
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let first = wal.observation(512 * 1024).unwrap();
    let before = wal.producer_registrations().unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].identities.len(), 3);
    assert!(before[0].possible_tail_gap);
    let second = wal.observation(512 * 1024).unwrap();
    let after = wal.producer_registrations().unwrap();
    assert_eq!(after.len(), 2);
    assert_ne!(
        after[0].identities[0].producer_epoch,
        after[1].identities[0].producer_epoch
    );
    first.drain_execution_facts(Duration::from_secs(1)).unwrap();
    second
        .drain_execution_facts(Duration::from_secs(1))
        .unwrap();
}

#[test]
fn tier2_composition_keeps_facts_in_wal_and_content_on_its_own_queue() {
    #[derive(Default)]
    struct Tier2Sink(Mutex<Vec<String>>);
    impl ObservationRecordSink for Tier2Sink {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            self.0
                .lock()
                .unwrap()
                .push(record.feedback_identity().channel);
            Ok(accounted_acknowledgement(record))
        }
    }
    let root = Root::new();
    let content_root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let spill =
        super::super::tier2::spill::Tier2ContentSpill::open(&content_root.0, &root.0).unwrap();
    let sink = Arc::new(Tier2Sink::default());
    let factory = spill.factory();
    let observation = wal
        .observation_with_tier2(512 * 1024, 64 * 1024, sink.clone(), spill)
        .unwrap();
    assert!(observation.tier2_producer_identities().is_empty());
    let source = hiroute_control_protocol::v1::BundleVersion {
        workspace_id: "workspace-1".into(),
        control_epoch: "control-1".into(),
        bundle_revision: 1,
        bundle_sha256: vec![1; 32],
    };
    observation.install_tier2_scope(&source);
    let (lifecycle, content) = observation
        .tier2_scopes
        .as_ref()
        .unwrap()
        .channels_for(&source)
        .unwrap();
    assert_eq!(
        observation.channels.execution.content_capacity(),
        Some(512 * 1024)
    );
    assert_eq!(content.content_capacity(), Some(64 * 1024));
    assert_eq!(
        observation
            .tier2_producer_identities()
            .iter()
            .map(|identity| identity.channel.as_str())
            .collect::<Vec<_>>(),
        vec!["lifecycle", "conversation_content"]
    );
    let channels = [
        &observation.channels.execution,
        &observation.channels.run_relation,
        &observation.channels.native_continuation,
    ]
    .map(|channel| channel.in_bundle(Some(bundle(1))));
    publish_tier1(&channels);
    lifecycle.publish(|_, _, _| json!({"phase":"accepted"}));
    let spool = Arc::new(super::super::producer::ContentSpool::default());
    spool.bind(factory);
    super::super::content_work::inline(content.publish_content(
        None,
        1024,
        false,
        false,
        &spool,
        |_, _, _| json!({"phase":"content"}),
    ))
    .unwrap();
    observation
        .drain_execution_facts(Duration::from_secs(2))
        .unwrap();
    lifecycle.flush(Duration::from_secs(2));
    content.flush(Duration::from_secs(2));
    let mut tier2_channels = sink.0.lock().unwrap().clone();
    tier2_channels.sort();
    assert_eq!(tier2_channels, vec!["conversation_content", "lifecycle"]);
    let mut retained = Vec::new();
    wal.visit_pending(|records| {
        retained.extend_from_slice(records);
        Ok(())
    })
    .unwrap();
    assert_eq!(retained.len(), 3);
    assert!(retained.iter().all(|record| matches!(
        record.identity.channel.as_str(),
        "execution_fact" | "run_relation" | "native_continuation"
    )));
}

#[test]
fn tier2_streams_rotate_with_accounting_scope_and_keep_the_registration_anchor() {
    #[derive(Default)]
    struct SequenceSink(Mutex<Vec<(String, u64)>>);
    impl ObservationRecordSink for SequenceSink {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            self.0.lock().unwrap().push((
                record.feedback_identity().producer_epoch,
                record.stamp().sequence,
            ));
            Ok(accounted_acknowledgement(record))
        }
    }
    let root = Root::new();
    let content_root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let spill =
        super::super::tier2::spill::Tier2ContentSpill::open(&content_root.0, &root.0).unwrap();
    let sink = Arc::new(SequenceSink::default());
    let observation = wal
        .observation_with_tier2(64 * 1024, 64 * 1024, sink.clone(), spill)
        .unwrap();
    let mut source = hiroute_control_protocol::v1::BundleVersion {
        workspace_id: "workspace-1".into(),
        control_epoch: "control-1".into(),
        bundle_revision: 1,
        bundle_sha256: vec![1; 32],
    };
    let initial = source.clone();
    assert!(observation.tier2_producer_identities().is_empty());
    observation.install_tier2_scope(&source);
    let first_ids = observation.tier2_producer_identities();
    let scopes = observation.tier2_scopes.as_ref().unwrap();
    let old = scopes.channels_for(&source).unwrap();
    old.0.publish(|_, _, _| json!({"event":"before"}));
    old.0.flush(Duration::from_secs(2));
    source.bundle_revision = 2;
    source.bundle_sha256 = vec![2; 32];
    observation.install_tier2_scope(&source);
    assert_eq!(observation.tier2_producer_identities(), first_ids);
    let generation = reporter::ReportGeneration {
        workspace_id: source.workspace_id.clone(),
        control_epoch: source.control_epoch.clone(),
    };
    assert!(
        observation.tier2_registration(&generation).unwrap().0 == initial,
        "registration must retain its initial bundle anchor"
    );
    source.control_epoch = "control-2".into();
    observation.install_tier2_scope(&source);
    let next_ids = observation.tier2_producer_identities();
    assert_ne!(next_ids, first_ids);
    assert!(scopes.channels_for(&initial).is_none());
    assert!(observation.tier2_registration(&generation).is_none());
    let current = scopes.channels_for(&source).unwrap();
    current.0.publish(|_, _, _| json!({"event":"current"}));
    current.0.flush(Duration::from_secs(2));
    old.0.publish(|_, _, _| json!({"event":"old-in-flight"}));
    old.0.flush(Duration::from_secs(2));
    assert_eq!(
        *sink.0.lock().unwrap(),
        vec![
            (first_ids[0].producer_epoch.clone(), 1),
            (next_ids[0].producer_epoch.clone(), 1),
            (first_ids[0].producer_epoch.clone(), 2),
        ]
    );
}

#[test]
fn terminal_capture_policy_is_pinned_to_the_admitted_request() {
    use crate::server::composition::RuntimePublicationFeed;
    use crate::server::remote::bundle::{BundleInstaller, SystemBundleClock, fixture};
    use crate::server::request_plan::{AuthorizedRequestPlan, IngressProtocol};

    #[derive(Default)]
    struct TerminalSink(Mutex<Vec<serde_json::Value>>);
    impl ObservationRecordSink for TerminalSink {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::from_slice(record.payload()).unwrap());
            Ok(accounted_acknowledgement(record))
        }
    }
    let unscoped_sink = Arc::new(TerminalSink::default());
    let mut sinks = super::super::GatewayObservationSinks::discard();
    sinks.execution_fact = unscoped_sink.clone();
    let mut unscoped = GatewayObservation::with_sinks(512 * 1024, sinks);

    let root = Root::new();
    let spill_root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let tier1_only = wal.observation(512 * 1024).unwrap();
    let spill =
        super::super::tier2::spill::Tier2ContentSpill::open(&spill_root.0, &root.0).unwrap();
    let mut tier2 = wal
        .observation_with_tier2(
            512 * 1024,
            64 * 1024,
            super::super::GatewayObservationSinks::discard().conversation_content,
            spill,
        )
        .unwrap();
    let installer = BundleInstaller::new(
        hiroute_domain::WorkspaceId::default(),
        Arc::new(SystemBundleClock),
        hiroute_domain::NativeProxyEnvironmentV1::from_variables("wal-test".into(), []),
    )
    .unwrap();
    let now = super::super::unix_nanos() / 1_000_000;
    installer
        .apply_verified_response(&fixture::full_response(1, now, 120_000, None))
        .unwrap();
    let snapshot = installer.pin().unwrap().request_snapshot.clone().unwrap();
    let scope = snapshot.version.clone();
    let install_policy = |revision, policy| {
        use hiroute_control_protocol::v1::sync_config_response::Configuration;
        let mut response = fixture::full_response(revision, now, 120_000, None);
        let Some(Configuration::FullBundle(manifest)) = response.configuration.as_mut() else {
            panic!("expected full bundle");
        };
        manifest.managed_content_capture_enabled = Some(policy);
        fixture::seal(manifest);
        response.target_version = manifest.version.clone();
        installer.apply_verified_response(&response).unwrap();
        crate::server::publication::authorized_native_consumer_fixture(None)
            .with_request_snapshot(installer.pin().unwrap().request_snapshot.clone())
    };
    let legacy = crate::server::publication::authorized_native_consumer_fixture(None);
    let remote = crate::server::publication::authorized_native_consumer_fixture(None)
        .with_request_snapshot(Some(snapshot));
    let admit = |observation: &GatewayObservation, request: &AuthorizedRequestPlan, capture| {
        observation.begin_request_with_content(
            request,
            IngressProtocol::Responses,
            &crate::context_hold::ContextIdentityFacts::request_scoped(),
            capture,
            None,
        )
    };

    // Ordinary WAL records require a source bundle. Check unscoped legacy
    // and cold-start terminal policies on a recording sink instead of feeding
    // invalid records into the same batch as the scoped WAL assertions.
    let legacy_request = admit(&unscoped, &legacy, true);
    let without_tier2 = admit(&tier1_only, &remote, true);
    let unavailable = admit(&tier2, &remote, true);
    tier2.install_tier2_scope(&scope);
    let disabled = admit(&tier2, &remote, false);
    let enabled = admit(&tier2, &remote, true);
    tier2.require_managed_content_policy();
    unscoped.tier1_wal = true;
    unscoped.require_managed_content_policy();
    let cold = admit(&unscoped, &legacy, false);
    let on = install_policy(2, true);
    let missing = admit(&tier2, &remote, false);
    let managed_on = admit(&tier2, &on, false);
    let off = install_policy(3, false);
    let managed_off = admit(&tier2, &off, false);
    let on_again = install_policy(4, true);
    let pinned_off = admit(&tier2, &off, false);
    let managed_on_again = admit(&tier2, &on_again, false);
    let mut next_scope = scope;
    next_scope.control_epoch.push_str("-next");
    tier2.install_tier2_scope(&next_scope);
    let stale = admit(&tier2, &on_again, false);

    let cases = [
        (legacy_request, None),
        (cold, Some(false)),
        (missing, Some(false)),
        (managed_on, Some(true)),
        (managed_off, Some(false)),
        (pinned_off, Some(false)),
        (managed_on_again, Some(true)),
        (without_tier2, Some(false)),
        (unavailable, Some(false)),
        (disabled, Some(false)),
        (enabled, Some(true)),
        (stale, Some(false)),
    ];
    let mut pending = std::collections::BTreeMap::new();
    for (request, policy) in cases {
        assert_eq!(request.captures_content(), policy.unwrap_or(true));
        pending.insert(request.metadata().request_id.clone(), policy);
        request.finish("accepted");
    }
    for observation in [&tier1_only, &tier2, &unscoped] {
        observation
            .drain_execution_facts(Duration::from_secs(5))
            .unwrap();
    }
    let mut terminals = unscoped_sink.0.lock().unwrap().clone();
    wal.visit_pending(|records| {
        for record in records
            .iter()
            .filter(|record| record.identity.channel == "execution_fact" && !record.gap)
        {
            terminals.push(serde_json::from_slice(&record.envelope()?).unwrap());
        }
        Ok(())
    })
    .unwrap();
    for json in terminals {
        assert_eq!(json["fact"]["kind"], "request_finished");
        let id = json["correlation"]["request_id"].as_str().unwrap();
        let expected = pending.remove(id).unwrap();
        match expected {
            Some(value) => {
                assert_eq!(json["fact"]["content_capture_enabled"], value);
                assert_eq!(
                    json["schema_digest"],
                    super::super::PRE_FAILURE_REASON_EXECUTION_FACT_PORT_DIGEST
                );
            }
            None => {
                assert!(json["fact"].get("content_capture_enabled").is_none());
                assert_eq!(
                    json["schema_digest"],
                    super::super::PRE_CONTENT_CAPTURE_EXECUTION_FACT_PORT_DIGEST
                );
            }
        }
    }
    assert!(
        pending.is_empty(),
        "missing terminal capture policies: {pending:?}"
    );
}

#[test]
fn native_lineage_uses_the_request_snapshot_hmac_before_wal_enqueue() {
    use crate::server::composition::RuntimePublicationFeed;
    use crate::server::remote::bundle::{BundleInstaller, SystemBundleClock, fixture};
    use crate::server::request_plan::IngressProtocol;
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let observation = wal.observation(512 * 1024).unwrap();
    let now = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()) as u64;
    let installer = BundleInstaller::new(
        hiroute_domain::WorkspaceId::default(),
        Arc::new(SystemBundleClock),
        hiroute_domain::NativeProxyEnvironmentV1::from_variables("wal-test".into(), []),
    )
    .unwrap();
    installer
        .apply_verified_response(&fixture::full_response(1, now, 120_000, None))
        .unwrap();
    let snapshot = installer.pin().unwrap().request_snapshot.clone().unwrap();
    let authorized = crate::server::publication::authorized_native_consumer_fixture(Some(
        hiroute_domain::AgentModelConsumerV1::Hermes,
    ))
    .with_request_snapshot(Some(snapshot));
    let mut headers = http::HeaderMap::new();
    headers.insert("x-hermes-session-id", "child".parse().unwrap());
    headers.insert("x-hermes-compression-lineage", json!({"version":1,"ids":["parent","child"],"complete":true,"proof_observation":{"observer_id":"observer-1","sequence":1,"observed_at_ms":1000,"age_ms":0}}).to_string().parse().unwrap());
    let body = json!({"model":"route","input":[{"role":"user","content":"actual input"}]});
    let ir = crate::server::core_runtime::adapters::decode_ingress_request(
        IngressProtocol::Responses,
        &body,
    )
    .unwrap();
    let identity = crate::context_hold::identity_facts(
        &authorized,
        IngressProtocol::Responses,
        &headers,
        &body,
        &ir,
        &[1; 32],
        &[2; 32],
    );
    let request = observation.begin_request_with_content(
        &authorized,
        IngressProtocol::Responses,
        &identity,
        false,
        Some((
            &headers,
            hiroute_diagnostics::event::NativeInputProjection::Wire,
        )),
    );
    observation
        .drain_execution_facts(Duration::from_secs(5))
        .unwrap();
    let mut native = Vec::new();
    wal.visit_pending(|records| {
        native.extend(
            records
                .iter()
                .filter(|r| r.identity.channel == "native_continuation")
                .cloned(),
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        native.len(),
        1,
        "valid pinned-key lineage was rejected or dropped"
    );
    let envelope: hiroute_domain::NativeContinuationEvidenceV1 =
        serde_json::from_slice(&native[0].envelope().unwrap()).unwrap();
    assert_eq!(
        envelope.ids.last(),
        Some(&request.metadata().conversation_id)
    );
    assert_eq!(
        native[0].bundle_version.as_ref().unwrap().bundle_revision,
        1
    );
}

#[test]
fn damaged_committed_segment_is_preserved_and_refuses_recovery() {
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let channel = producer(wal.clone(), "native_continuation");
    channel.publish(|p, s, _| native(p, s));
    channel.drain(Duration::from_secs(5)).unwrap();
    let path = entries(&root.0)
        .unwrap()
        .into_iter()
        .find(|p| segment_name(p).is_some())
        .unwrap();
    fs::write(&path, b"damaged").unwrap();
    assert!(wal.visit_pending(|_| Ok(())).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"damaged");
    drop(channel);
    drop(wal);
    let reopened = (0..100)
        .find_map(|_| {
            let result = Tier1Wal::open(&root.0).ok();
            if result.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
            result
        })
        .expect("historical payloads must not gate cold configuration assembly");
    assert!(reopened.visit_pending(|_| Ok(())).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"damaged");
}

#[test]
fn incomplete_unpublished_stage_never_becomes_a_recovered_record() {
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    fs::write(root.0.join(".hiroute-write-001122.tmp"), b"partial").unwrap();
    let mut count = 0;
    wal.visit_pending(|records| {
        count += records.len();
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 0);
    assert!(root.0.join(".hiroute-write-001122.tmp").exists());
}

#[cfg(unix)]
#[test]
fn substituted_root_and_links_are_rejected_without_touching_foreign_data() {
    use std::os::unix::fs::symlink;
    let root = Root::new();
    let wal = Tier1Wal::open(&root.0).unwrap();
    let old = Root::new();
    fs::rename(&root.0, &old.0).unwrap();
    fs::create_dir(&root.0).unwrap();
    fs::write(root.0.join("foreign"), b"retain").unwrap();
    assert!(wal.visit_pending(|_| Ok(())).is_err());
    assert_eq!(fs::read(root.0.join("foreign")).unwrap(), b"retain");
    let link = Root::new();
    symlink(&old.0, &link.0).unwrap();
    assert!(Tier1Wal::open(&link.0).is_err());
    fs::remove_file(&link.0).unwrap();
}

#[path = "tests/t37.rs"]
mod t37;
