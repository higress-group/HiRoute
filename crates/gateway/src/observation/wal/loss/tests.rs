use super::*;

impl Tier1Wal {
    fn loss_requests(
        &self,
        instance: &InstanceIdentity,
        scope: &ReportGeneration,
    ) -> Result<Vec<ReportLossEvidenceRequest>, WalError> {
        let mut records = self.pending_loss_declarations()?;
        self.visit_pending(|rows| {
            records.extend(rows.iter().filter(|row| row.gap).cloned());
            Ok(())
        })?;
        let mut requests = Vec::new();
        let (registrations, _) = self.discover_losses(&BTreeSet::new(), None)?;
        for (_, registration, original) in registrations {
            requests.push(loss_request(instance, scope, &original, Vec::new())?);
            let mut declarations = records
                .iter()
                .filter(|record| registration.identities.contains(&record.identity))
                .map(|record| serde_json::to_vec(record).map_err(|_| invalid()))
                .collect::<Result<Vec<_>, _>>()?;
            declarations.sort();
            declarations.dedup();
            for rows in declarations.chunks(DECLARATIONS_PER_BATCH) {
                requests.push(loss_request(instance, scope, &original, rows.to_vec())?);
            }
        }
        Ok(requests)
    }
}
use base64::Engine;
use serde_json::json;

use super::super::tests::PrivateWalRoot;
use crate::server::core_runtime::observation::ObservationFeedbackIdentityV1;

fn instance() -> InstanceIdentity {
    InstanceIdentity {
        namespace: "test".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "pod-1".into(),
        process_epoch: "current-process".into(),
    }
}

fn scope(epoch: &str) -> ReportGeneration {
    ReportGeneration {
        workspace_id: "workspace-1".into(),
        control_epoch: epoch.into(),
    }
}

fn registration(epoch: &str) -> ProducerRegistration {
    ProducerRegistration {
        schema_version: "hiroute.gateway.tier1-producers/v1".into(),
        possible_tail_gap: true,
        identities: ["execution_fact", "run_relation", "native_continuation"]
            .into_iter()
            .map(|channel| ObservationFeedbackIdentityV1 {
                channel: channel.into(),
                producer_id: format!("producer-{channel}"),
                producer_epoch: format!("{epoch}-{channel}"),
                stream_id: format!("stream-{channel}"),
            })
            .collect(),
    }
}

fn gap(registration: &ProducerRegistration, first: u64, last: u64) -> WalRecord {
    let identity = registration.identities[0].clone();
    let event_id = format!("gap:{}:{first}:{last}:sink_failed", identity.stream_id);
    let envelope = serde_json::to_vec(&json!({
        "schema_version":"hiroute.observation.gap-heartbeat/v1",
        "channel":identity.channel,
        "producer":{
            "component":"gateway", "revision":"1",
            "producer_id":identity.producer_id,
            "producer_epoch":identity.producer_epoch,
            "stream_id":identity.stream_id,
        },
        "sequence":last, "event_id":event_id,
        "loss_watermark":{"first_sequence":first,"last_sequence":last,"reason":"sink_failed"},
        "completeness_delta":"partial",
    }))
    .unwrap();
    WalRecord {
        identity,
        sequence: last,
        event_id,
        request_id: None,
        bundle_version: None,
        envelope_schema: "hiroute.observation.gap-heartbeat/v1".into(),
        envelope_sha256: super::super::model::digest(&envelope),
        envelope_base64: base64::engine::general_purpose::STANDARD.encode(envelope),
        gap: true,
    }
}

#[test]
fn registration_only_retains_original_epoch_under_a_new_destination_guard() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("original-boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    let old = wal
        .loss_requests(&instance(), &scope("old-control"))
        .unwrap();
    let current = wal
        .loss_requests(&instance(), &scope("new-control"))
        .unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(current.len(), 1);
    assert_ne!(old[0].batch_id, current[0].batch_id);
    assert_eq!(old[0].registration, current[0].registration);
    assert_eq!(
        serde_json::from_slice::<ProducerRegistration>(&current[0].registration).unwrap(),
        registration,
    );
    assert!(current[0].declarations.is_empty());
    assert_eq!(current[0].control_epoch, "new-control");
}

#[test]
fn failed_gap_retries_preserve_disjoint_ranges_and_receipts_release_only_their_originals() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    let first = gap(&registration, 2, 4);
    let second = gap(&registration, 9, 9);
    wal.remember_failed_losses(&[first.clone(), second.clone()])
        .unwrap();
    wal.remember_failed_losses(std::slice::from_ref(&first))
        .unwrap();
    assert_eq!(wal.pending_loss_declarations().unwrap().len(), 2);
    let requests = wal.loss_requests(&instance(), &scope("control")).unwrap();
    assert_eq!(requests.len(), 2);
    let transmitted = requests[1]
        .declarations
        .iter()
        .map(|bytes| serde_json::from_slice::<WalRecord>(bytes).unwrap())
        .collect::<Vec<_>>();
    assert!(transmitted.contains(&first));
    assert!(transmitted.contains(&second));
    let first_bytes = serde_json::to_vec(&first).unwrap();
    wal.confirm_buffered_losses(&[first_bytes]).unwrap();
    assert_eq!(wal.pending_loss_declarations().unwrap(), vec![second]);
}

#[test]
fn loss_receipt_never_reclaims_persisted_gap_or_changes_usage_prefix() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    let declaration = gap(&registration, 2, 4);
    wal.write_segment(vec![declaration.clone()]).unwrap();
    wal.remember_failed_losses(std::slice::from_ref(&declaration))
        .unwrap();
    let request = wal
        .loss_requests(&instance(), &scope("control"))
        .unwrap()
        .remove(1);
    wal.confirm_buffered_losses(&request.declarations).unwrap();
    assert!(wal.pending_loss_declarations().unwrap().is_empty());
    let mut retained = Vec::new();
    wal.visit_pending(|rows| {
        retained.extend_from_slice(rows);
        Ok(())
    })
    .unwrap();
    assert_eq!(retained, vec![declaration]);
    assert_eq!(
        wal.confirmed_prefix("workspace-1", "control", "boot-execution_fact", 1)
            .unwrap(),
        0
    );
}

#[test]
fn retained_loss_evidence_is_not_a_usage_backlog() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.write_segment(vec![gap(&registration, 1, 3)]).unwrap();
    let metrics = wal.metrics().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !metrics
        .render_prometheus()
        .contains("hiroute_wal_metrics_ready 1")
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    wal.write_segment(vec![gap(&registration, 4, 7)]).unwrap();
    let snapshot = metrics.render_prometheus();
    for name in ["records", "segments", "bytes"] {
        assert!(
            snapshot.contains(&format!("hiroute_wal_pending_{name} 0\n")),
            "{snapshot}"
        );
    }
    assert_eq!(wal.pending_segments().unwrap().len(), 2);
}

#[test]
fn wrong_batch_and_epoch_receipts_preserve_live_declarations() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    let declaration = gap(&registration, 2, 2);
    wal.remember_failed_losses(std::slice::from_ref(&declaration))
        .unwrap();
    let request = wal
        .loss_requests(&instance(), &scope("control"))
        .unwrap()
        .remove(1);
    for (batch_id, control_epoch) in [
        ("unrelated", "control"),
        (request.batch_id.as_str(), "old-control"),
    ] {
        let response = ReportLossEvidenceResponse {
            batch_id: batch_id.into(),
            control_epoch: control_epoch.into(),
        };
        assert!(
            !wal.confirm_loss_receipt(
                &request.batch_id,
                &request.control_epoch,
                &request.declarations,
                &response,
            )
            .unwrap()
        );
        assert_eq!(
            wal.pending_loss_declarations().unwrap(),
            vec![declaration.clone()]
        );
    }
    assert!(
        wal.confirm_loss_receipt(
            &request.batch_id,
            &request.control_epoch,
            &request.declarations,
            &ReportLossEvidenceResponse {
                batch_id: request.batch_id.clone(),
                control_epoch: request.control_epoch.clone(),
            },
        )
        .unwrap()
    );
    assert!(wal.pending_loss_declarations().unwrap().is_empty());
}

struct Call {
    request: ReportLossEvidenceRequest,
    reply: tokio::sync::oneshot::Sender<Result<ReportLossEvidenceResponse, ReportUnavailable>>,
}

struct ControlledPort(tokio::sync::mpsc::UnboundedSender<Call>);

#[async_trait]
impl LossReportPort for ControlledPort {
    async fn report_loss_evidence(
        &self,
        request: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, ReportUnavailable> {
        let (reply, receive) = tokio::sync::oneshot::channel();
        self.0
            .send(Call { request, reply })
            .map_err(|_| ReportUnavailable)?;
        receive.await.map_err(|_| ReportUnavailable)?
    }
}

#[tokio::test]
async fn refused_original_registration_does_not_starve_other_live_evidence() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let old = registration("old-boot");
    let current = registration("current-boot");
    wal.register_producers(old.identities.clone()).unwrap();
    wal.register_producers(current.identities.clone()).unwrap();
    let declaration = gap(&current, 2, 2);
    wal.remember_failed_losses(std::slice::from_ref(&declaration))
        .unwrap();
    let (sender, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let (generations, receiver) = watch::channel(Some(scope("control")));
    let delivery = tokio::spawn(run_loss_reporter(
        wal.clone(),
        instance(),
        receiver,
        Arc::new(ControlledPort(sender)),
    ));
    let mut refused = false;
    let mut confirmed = false;
    for _ in 0..3 {
        let call = tokio::time::timeout(Duration::from_secs(2), calls.recv())
            .await
            .unwrap()
            .unwrap();
        let submitted: ProducerRegistration =
            serde_json::from_slice(&call.request.registration).unwrap();
        if submitted == old {
            refused = true;
            assert!(call.reply.send(Err(ReportUnavailable)).is_ok());
        } else {
            assert_eq!(submitted, current);
            confirmed |= !call.request.declarations.is_empty();
            assert!(
                call.reply
                    .send(Ok(ReportLossEvidenceResponse {
                        control_epoch: call.request.control_epoch,
                        batch_id: call.request.batch_id,
                    }))
                    .is_ok()
            );
        }
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while !wal.pending_loss_declarations().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(refused && confirmed);
    assert_eq!(wal.producer_registrations().unwrap().len(), 2);
    drop(generations);
    delivery.await.unwrap().unwrap();
}

#[test]
fn discovery_skips_previously_inspected_immutable_segments() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    wal.write_segment(vec![gap(&registration, 2, 2)]).unwrap();
    let (registrations, paths) = wal.discover_losses(&BTreeSet::new(), None).unwrap();
    assert_eq!(registrations.len(), 1);
    assert_eq!(paths.len(), 1);
    let known = registrations
        .iter()
        .map(|(name, _, _)| name.clone())
        .collect();
    let ordinal = super::super::segment_name(&paths[0]).unwrap().0;
    let (registrations, paths) = wal.discover_losses(&known, Some(ordinal)).unwrap();
    assert!(registrations.is_empty());
    assert!(paths.is_empty());
}

#[tokio::test]
async fn idle_loss_reporter_wakes_for_new_failed_gap_without_ordinary_appends() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    let (sender, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let (generations, receiver) = watch::channel(Some(scope("control")));
    let delivery = tokio::spawn(run_loss_reporter(
        wal.clone(),
        instance(),
        receiver,
        Arc::new(ControlledPort(sender)),
    ));
    let registration_call = tokio::time::timeout(Duration::from_secs(2), calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(registration_call.request.declarations.is_empty());
    assert!(
        registration_call
            .reply
            .send(Ok(ReportLossEvidenceResponse {
                control_epoch: registration_call.request.control_epoch,
                batch_id: registration_call.request.batch_id,
            }))
            .is_ok()
    );
    let declaration = gap(&registration, 2, 2);
    wal.remember_failed_losses(std::slice::from_ref(&declaration))
        .unwrap();
    let gap_call = tokio::time::timeout(Duration::from_secs(2), calls.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gap_call.request.declarations.len(), 1);
    assert_eq!(
        serde_json::from_slice::<WalRecord>(&gap_call.request.declarations[0]).unwrap(),
        declaration,
    );
    // Closing the generation while the RPC is pending keeps volatile evidence.
    drop(generations);
    delivery.await.unwrap().unwrap();
    assert_eq!(wal.pending_loss_declarations().unwrap(), vec![declaration]);
}

#[test]
fn confirmed_failed_heartbeat_is_memoized_until_the_destination_scope_changes() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    let declaration = gap(&registration, 2, 2);
    let bytes = serde_json::to_vec(&declaration).unwrap();
    wal.remember_failed_losses(std::slice::from_ref(&declaration))
        .unwrap();
    wal.confirm_buffered_losses(&[bytes]).unwrap();
    for _ in 0..3 {
        wal.remember_failed_losses(std::slice::from_ref(&declaration))
            .unwrap();
    }
    assert!(wal.pending_loss_declarations().unwrap().is_empty());
    wal.requeue_confirmed_losses().unwrap();
    assert_eq!(wal.pending_loss_declarations().unwrap(), vec![declaration]);
}

#[test]
fn every_confirmed_volatile_loss_requeues_after_the_destination_scope_changes() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    // The two declarations ending at sequence 4 are distinct evidence too.
    let mut declarations = vec![
        gap(&registration, 2, 2),
        gap(&registration, 3, 4),
        gap(&registration, 4, 4),
    ];
    wal.remember_failed_losses(&declarations).unwrap();
    let bytes = declarations
        .iter()
        .map(|declaration| serde_json::to_vec(declaration).unwrap())
        .collect::<Vec<_>>();
    wal.confirm_buffered_losses(&bytes).unwrap();
    // Replays and out-of-order receipts cannot replace older declarations.
    wal.remember_failed_losses(&declarations).unwrap();
    wal.confirm_buffered_losses(&bytes[..1]).unwrap();
    assert!(wal.pending_loss_declarations().unwrap().is_empty());
    wal.requeue_confirmed_losses().unwrap();
    let mut pending = wal.pending_loss_declarations().unwrap();
    declarations.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    pending.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(pending, declarations);
    wal.confirm_buffered_losses(&bytes).unwrap();
    wal.requeue_confirmed_losses().unwrap();
    let mut replay = wal.pending_loss_declarations().unwrap();
    replay.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(replay, declarations);
}

#[test]
fn initial_discovery_includes_legacy_segment_ordinal_zero() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("boot");
    wal.register_producers(registration.identities.clone())
        .unwrap();
    wal.write_segment(vec![gap(&registration, 2, 2)]).unwrap();
    let (_, paths) = wal.discover_losses(&BTreeSet::new(), None).unwrap();
    let (_, digest) = super::super::segment_name(&paths[0]).unwrap();
    let zero = paths[0].with_file_name(format!("segment-{:020}-{digest}.wal", 0));
    std::fs::rename(&paths[0], &zero).unwrap();
    let (_, paths) = wal.discover_losses(&BTreeSet::new(), None).unwrap();
    assert_eq!(paths, vec![zero]);
}

#[test]
fn historical_registration_whitespace_is_preserved_in_the_wire_evidence() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let registration = registration("historical-boot");
    let original = serde_json::to_vec_pretty(&registration).unwrap();
    assert_ne!(original, serde_json::to_vec(&registration).unwrap());
    let path = root.path().join(format!(
        "producer-{}.json",
        super::super::model::digest(&original),
    ));
    super::super::durable::write_private_atomic(&path, &original).unwrap();
    assert_eq!(wal.producer_registrations().unwrap(), vec![registration]);
    let requests = wal.loss_requests(&instance(), &scope("control")).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].registration, original);
}
