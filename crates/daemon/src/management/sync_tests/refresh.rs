use super::{
    Clock, GatewaySyncPolicy, ManagementSync, SnapshotProtectionKey, common, full, request,
};
use crate::control::runtime::enterprise_sync::RefreshCheckpoint::{
    self, BeforeReply, Capture, InputsRead, Publish, Readback, WriterPending,
};
use hiroute_control_protocol::{bundles::manifest_sha256, snapshots::PricingSnapshotV1, v1};
use hiroute_domain::*;
use hiroute_gateway::server::remote::bundle::{BundleError, BundleInstaller};
use hiroute_management_rpc::WorkloadIdentity;
use hiroute_management_storage::{PgPool, repository::PgControlRepository};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use tonic::{Code, Status};

const HMAC_TTL: u64 = 20_000;
const REFRESH_AHEAD: u64 = 100;
const WAIT: Duration = Duration::from_secs(30);

struct Replica {
    service: ManagementSync,
    clock: Arc<Clock>,
    request: v1::SyncConfigRequest,
    caller: WorkloadIdentity,
}

impl Replica {
    fn new(repository: PgControlRepository, key: SnapshotProtectionKey, pod: &str) -> Self {
        let clock = Arc::new(Clock::new(10_000));
        let mut request = request(repository.workspace(), "refresh-process");
        let instance = request.instance.as_mut().unwrap();
        instance.pod_name = pod.into();
        instance.pod_uid = format!("{pod}-uid");
        let caller = WorkloadIdentity {
            namespace: instance.namespace.clone(),
            service_account: instance.service_account.clone(),
            pod_name: instance.pod_name.clone(),
            pod_uid: instance.pod_uid.clone(),
            workspace_id: None,
            binding_generation: 0,
        };
        let service = ManagementSync::open_with_clock(
            repository,
            key,
            GatewaySyncPolicy {
                manifest_ttl_ms: 1_000,
                credential_ttl_ms: 10_000,
                hmac_ttl_ms: HMAC_TTL,
                refresh_ahead_ms: REFRESH_AHEAD,
                issuance_skew_ms: 1,
                deletion_page_size: 2,
            },
            clock.clone(),
        )
        .unwrap();
        Self {
            service,
            clock,
            request,
            caller,
        }
    }

    fn set_time(&self, now: u64) {
        self.clock.set_time(now);
    }

    fn sync(&self, pg: &common::Fixture) -> Result<v1::SyncConfigResponse, Status> {
        pg.runtime().block_on(
            self.service
                .sync_config(self.caller.clone(), self.request.clone()),
        )
    }

    fn paused(&self, checkpoints: &[RefreshCheckpoint]) -> Paused {
        let (reached, arrived) = mpsc::sync_channel(0);
        let (resume, released) = mpsc::sync_channel(0);
        let released = Mutex::new(released);
        let checkpoints = checkpoints.to_vec();
        let mut service = self.service.clone();
        service.refresh_checkpoint = Some(Arc::new(move |checkpoint| {
            if checkpoints.contains(&checkpoint) && reached.send(checkpoint).is_ok() {
                released.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
        }));
        let caller = self.caller.clone();
        let request = self.request.clone();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(service.sync_config(caller, request))
        });
        Paused {
            arrived,
            resume,
            worker,
        }
    }
}

struct Paused {
    arrived: mpsc::Receiver<RefreshCheckpoint>,
    resume: mpsc::SyncSender<()>,
    worker: thread::JoinHandle<Result<v1::SyncConfigResponse, Status>>,
}

impl Paused {
    fn wait_at(&self, checkpoint: RefreshCheckpoint) {
        assert_eq!(self.arrived.recv_timeout(WAIT).unwrap(), checkpoint);
    }

    fn resume(&self) {
        self.resume.send(()).unwrap();
    }

    fn finish(self) -> Result<v1::SyncConfigResponse, Status> {
        self.resume();
        self.worker.join().unwrap()
    }
}

fn commit_empty_publication(repository: &PgControlRepository, revision: u64) {
    let workspace = repository.workspace();
    let publication = GatewayPublicationV1::new(
        workspace.clone(),
        GatewayPublicationRevision::new(revision).unwrap(),
        AliasRegistryV1::default(),
        vec![],
    )
    .unwrap();
    let record = PublicationRecordV1::from_publication(workspace.clone(), &publication).unwrap();
    let previous = GatewayPublicationRevision::new(revision - 1).ok();
    repository.prepare_publication(&record, previous).unwrap();
    repository
        .mark_publication_active(workspace, record.publication_revision, &record.digest)
        .unwrap();
}

fn assert_committed(replica: &Replica, version: &v1::BundleVersion) {
    let active = replica
        .service
        .snapshots()
        .active_bundle()
        .unwrap()
        .unwrap();
    assert!(active.manifest.version.as_ref() == Some(version));
}

fn refresh_due(reply: &v1::SyncConfigResponse) -> u64 {
    full(reply)
        .write_hmac_key
        .as_ref()
        .unwrap()
        .validity
        .as_ref()
        .unwrap()
        .expires_at_unix_ms
        - REFRESH_AHEAD
}

fn publish_other_payload(replica: &Replica, now: u64) -> v1::BundleVersion {
    let store = replica.service.snapshots();
    let active = store.active_bundle().unwrap().unwrap();
    let stamp = active.current_stamp;
    let mut manifest = active.manifest;
    let validity = |ttl| {
        Some(v1::Validity {
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + ttl,
        })
    };
    manifest.validity = validity(1_000);
    manifest.write_hmac_key.as_mut().unwrap().validity = validity(HMAC_TTL);
    let prices = hiroute_application::prices::PriceSnapshot::build(
        stamp.configuration.target + 1,
        vec![],
        vec![],
    )
    .unwrap();
    manifest.pricing = Some(
        PricingSnapshotV1::from_snapshot(store.workspace().clone(), &prices)
            .unwrap()
            .encode()
            .unwrap(),
    );
    manifest.version.as_mut().unwrap().bundle_revision += 1;
    manifest.version.as_mut().unwrap().bundle_sha256 = manifest_sha256(&manifest).to_vec();
    store.publish_bundle(&stamp, &manifest).unwrap()
}

fn replicas() -> (common::Fixture, PgControlRepository, Replica, Replica) {
    let pg = common::Fixture::load_native();
    pg.bootstrap();
    pg.runtime().block_on(async {
        PgPool::open(pg.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = pg.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![29; 32]).unwrap()).unwrap();
    let left = Replica::new(repository.clone(), key.clone(), "gateway-0");
    let right = Replica::new(pg.repository(workspace.clone()), key, "gateway-1");
    let mut configuration = common::operation(
        &workspace,
        "refresh-config",
        0,
        None,
        common::source("refresh-source"),
    );
    let authorization = common::authorize(&repository, &configuration, "refresh-config");
    assert!(matches!(
        repository
            .begin_operation(&configuration, &authorization)
            .unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(
            &configuration.operation_id,
            &workspace,
            0,
            configuration.plan.control(),
        )
        .unwrap();
    repository.activate_control(&effect).unwrap();
    common::terminal(&repository, &mut configuration, OperationState::Succeeded);
    commit_empty_publication(&repository, 1);

    (pg, repository, left, right)
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture"]
fn real_pg_sync_waits_for_writer_and_finalization() {
    let (pg, repository, mut left, right) = replicas();
    let initial = left.sync(&pg).unwrap();
    left.request.confirmed_version = initial.target_version.clone();
    let pending = left.paused(&[BeforeReply, WriterPending]);
    pending.wait_at(BeforeReply);

    // A control operation starts after publication but before the reply transaction.
    let source = common::source("refresh-source");
    let mut desired = source.clone();
    desired.revision = 2;
    desired.display_name = "Updated source".into();
    let mut op = common::operation(
        repository.workspace(),
        "pending-writer",
        1,
        Some(&source),
        desired,
    );
    let auth = common::authorize(&repository, &op, "pending-writer");
    repository.begin_operation(&op, &auth).unwrap();
    pending.resume();
    pending.wait_at(WriterPending);

    op.state = OperationState::RolledBack;
    repository.finish_operation(&mut op).unwrap();
    assert!(repository.operation_finalization_pending(&op).unwrap());
    pending.resume();
    pending.wait_at(WriterPending);
    repository.complete_operation_finalization(&op).unwrap();
    pending.resume();
    pending.wait_at(BeforeReply);
    let reply = pending.finish().unwrap();
    assert!(reply.target_version == initial.target_version);
    assert!(matches!(
        reply.configuration,
        Some(v1::sync_config_response::Configuration::Unchanged(_))
    ));

    // A writer that stays active must never obtain a stale reply or renewal.
    let mut stuck = common::operation(repository.workspace(), "stuck-writer", 1, Some(&source), {
        let mut another = source.clone();
        another.revision = 2;
        another.display_name = "Another update".into();
        another
    });
    let auth = common::authorize(&repository, &stuck, "stuck-writer");
    repository.begin_operation(&stuck, &auth).unwrap();
    let error = right.sync(&pg).err().expect("writer should fence sync");
    assert_eq!(error.code(), Code::Unavailable);
    common::terminal(&repository, &mut stuck, OperationState::RolledBack);
    assert_committed(&right, initial.target_version.as_ref().unwrap());
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture"]
fn real_pg_overlapping_gateway_refreshes() {
    let (pg, repository, mut left, mut right) = replicas();
    let workspace = repository.workspace().clone();
    // Neither request has a previous lease. Both target the first bundle.
    let pending = left.paused(&[Publish]);
    pending.wait_at(Publish);
    let initial = right.sync(&pg).unwrap();
    let first = pending.finish().unwrap();
    assert!(first.target_version == initial.target_version);
    assert_eq!(initial.target_version.as_ref().unwrap().bundle_revision, 1);
    let installer = BundleInstaller::new(
        workspace,
        left.clock.clone(),
        Err(NativeNetworkErrorV1::InvalidEnvironment),
    )
    .unwrap();
    installer.apply_verified_response(&initial).unwrap();
    let mut winner = initial.clone();
    // A new publication also requires assembly even with live leases.
    for (revision, checkpoint) in [(2, Publish), (3, InputsRead)] {
        let before = winner.target_version.clone().unwrap();
        left.request.confirmed_version = Some(before.clone());
        right.request.confirmed_version = Some(before.clone());
        commit_empty_publication(&repository, revision);
        let pending = left.paused(&[checkpoint]);
        pending.wait_at(checkpoint);
        right.set_time(10_000 + revision);
        winner = right.sync(&pg).unwrap();
        left.set_time(10_000 + revision);
        let also = pending.finish().unwrap();
        let version = winner.target_version.as_ref().unwrap();
        assert_eq!(version.bundle_revision, before.bundle_revision + 1);
        assert!(also.target_version.as_ref() == Some(version));
        installer.apply_verified_response(&also).unwrap();
        assert_committed(&left, version);
    }

    for checkpoint in [Publish, Capture] {
        let before = winner.target_version.clone().unwrap();
        let now = refresh_due(&winner);
        left.request.confirmed_version = Some(before.clone());
        right.request.confirmed_version = Some(before.clone());
        // Issue the winner slightly later than the losing worker. Their lease
        // times, and therefore the original candidate digests, differ.
        left.set_time(now);
        right.set_time(now + 1);
        let pending = left.paused(&[checkpoint]);
        pending.wait_at(checkpoint);
        winner = right.sync(&pg).unwrap();
        left.set_time(now + 1);
        let also = pending.finish().unwrap();
        let version = winner.target_version.as_ref().unwrap();
        assert_eq!(version.bundle_revision, before.bundle_revision + 1);
        assert!(also.target_version.as_ref() == Some(version));
        assert!(full(&also).write_hmac_key == full(&winner).write_hmac_key);
        installer.apply_verified_response(&also).unwrap();
        assert_committed(&left, version);
    }
    assert!(matches!(
        installer.apply_verified_response(&initial),
        Err(BundleError::Rollback)
    ));

    left.request.confirmed_version = winner.target_version.clone();
    assert!(matches!(
        left.sync(&pg).unwrap().configuration,
        Some(v1::sync_config_response::Configuration::Unchanged(_))
    ));

    // A real publication change between capture and CAS remains a conflict.
    let now = refresh_due(&winner);
    left.set_time(now);
    right.set_time(now);
    let pending = left.paused(&[Publish]);
    pending.wait_at(Publish);
    commit_empty_publication(&repository, 4);
    winner = right.sync(&pg).unwrap();
    assert_eq!(
        pending.finish().err().expect("refresh must fail").code(),
        Code::FailedPrecondition
    );
    assert_committed(&left, winner.target_version.as_ref().unwrap());

    // The next revision under the same stamp can still carry a distinct payload.
    let now = refresh_due(&winner);
    left.set_time(now);
    let pending = left.paused(&[Publish]);
    pending.wait_at(Publish);
    let alternate = publish_other_payload(&left, now);
    assert_eq!(
        pending.finish().err().expect("refresh must fail").code(),
        Code::FailedPrecondition
    );
    assert_committed(&left, &alternate);

    let lock_runtime = pg.runtime();
    let pool = lock_runtime
        .block_on(PgPool::open(pg.config("migrate")))
        .unwrap();
    let mut lock_client = lock_runtime.block_on(pool.get()).unwrap();
    let mut now = now + HMAC_TTL - REFRESH_AHEAD;
    for fault in ["expiry", "timeout", "outage"] {
        left.set_time(now);
        right.set_time(now);
        let pending = left.paused(&[Publish, Readback]);
        pending.wait_at(Publish);
        winner = right.sync(&pg).unwrap();
        pending.resume();
        pending.wait_at(Readback);
        match fault {
            "expiry" => left.set_time(now + HMAC_TTL),
            "outage" => pg.control("stop"),
            _ => {}
        }
        let locked = if fault == "timeout" {
            let transaction = lock_runtime.block_on(lock_client.transaction()).unwrap();
            lock_runtime
                .block_on(transaction.batch_execute(
                    "SET LOCAL idle_in_transaction_session_timeout = 0; \
                 LOCK TABLE hiroute.gateway_bundle_versions IN ACCESS EXCLUSIVE MODE",
                ))
                .unwrap();
            Some(transaction)
        } else {
            None
        };
        let result = pending.finish();
        if let Some(locked) = locked {
            lock_runtime.block_on(locked.rollback()).unwrap();
        }
        if fault == "outage" {
            pg.control("start");
        }
        assert_eq!(
            result.err().expect("refresh must fail").code(),
            Code::Unavailable,
            "fault: {fault}"
        );
        assert_committed(&left, winner.target_version.as_ref().unwrap());
        now = refresh_due(&winner);
    }

    // Dependency changes after the CAS failure still fence the readback.
    left.set_time(now);
    right.set_time(now);
    let pending = left.paused(&[Publish, Readback]);
    pending.wait_at(Publish);
    winner = right.sync(&pg).unwrap();
    pending.resume();
    pending.wait_at(Readback);
    repository.set_content_capture_policy(0, true).unwrap();
    assert_eq!(
        pending.finish().err().expect("refresh must fail").code(),
        Code::FailedPrecondition
    );
    assert_committed(&left, winner.target_version.as_ref().unwrap());

    // A second advance before readback must not be adopted, even when the
    // losing request and first winner assembled the same new publication.
    commit_empty_publication(&repository, 5);
    let pending = left.paused(&[Publish, Readback]);
    pending.wait_at(Publish);
    let first = right.sync(&pg).unwrap();
    pending.resume();
    pending.wait_at(Readback);
    let later = publish_other_payload(&right, now);
    assert_eq!(
        later.bundle_revision,
        first.target_version.unwrap().bundle_revision + 1
    );
    assert_eq!(
        pending
            .finish()
            .err()
            .expect("must reject later head")
            .code(),
        Code::FailedPrecondition
    );
    assert_committed(&right, &later);
}
