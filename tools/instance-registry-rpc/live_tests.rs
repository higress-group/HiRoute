//! Authenticated T09/T19 + actual PG component boundary. Session writes are
//! explicit committed T07 inputs, not a replacement snapshot/ACK state machine.
#[path = "adapter.rs"]
mod adapter;
#[path = "live_support.rs"]
mod live;
#[allow(dead_code)]
#[path = "../../crates/management-storage/tests/instance_registry/support.rs"]
mod pg;
use hiroute_control_protocol::v1::{self, SyncConfigRequest, SyncConfigResponse};
use hiroute_management_rpc::{ManagementHandlers, WorkloadIdentity};
use hiroute_management_storage::{PgPool, repository::PgControlRepository};
use serde_json::{Value, json};
use std::time::Duration;
use tonic::{Code, Request, Status};
#[derive(Clone)]
struct CommittedT07Inputs {
    pool: PgPool,
    repo: PgControlRepository,
}
#[tonic::async_trait]
impl ManagementHandlers for CommittedT07Inputs {
    async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|_| Status::unavailable("PG acquire"))?;
        let tx = client
            .transaction()
            .await
            .map_err(|_| Status::unavailable("PG transaction"))?;
        let contact = adapter::fence_authenticated_sync(&self.repo, &tx, &caller, &request).await?;
        let identity = request.instance.as_ref().unwrap();
        pg::write_session(
            &tx,
            pg::WORKSPACE,
            identity,
            request
                .confirmed_version
                .as_ref()
                .map(|v| v.bundle_revision),
            request.deletion_cursor.as_ref().map_or(0, |v| v.sequence),
            request.cleared_through.as_ref().map_or(0, |v| v.sequence),
            contact,
        )
        .await;
        tx.commit()
            .await
            .map_err(|_| Status::unavailable("PG commit"))?;
        Ok(SyncConfigResponse {
            target_version: request.confirmed_version,
            ..Default::default()
        })
    }
    async fn report_usage_batch(
        &self,
        _: WorkloadIdentity,
        _: v1::ReportUsageBatchRequest,
    ) -> Result<v1::ReportUsageBatchResponse, Status> {
        Err(Status::unimplemented("component does not mint usage ACKs"))
    }
}
fn request(
    identity: v1::InstanceIdentity,
    revision: Option<u64>,
    delivered: u64,
    cleared: u64,
) -> SyncConfigRequest {
    SyncConfigRequest {
        instance: Some(identity),
        workspace_id: pg::WORKSPACE.into(),
        confirmed_version: revision.map(pg::version),
        deletion_cursor: Some(v1::DeletionCursor {
            control_epoch: pg::EPOCH.into(),
            sequence: delivered,
        }),
        cleared_through: Some(v1::DeletionCursor {
            control_epoch: pg::EPOCH.into(),
            sequence: cleared,
        }),
        ..Default::default()
    }
}
async fn call(rpc: &mut live::Rpc, token: &str, body: SyncConfigRequest) -> Result<(), Status> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    rpc.client.sync_config(request).await.map(|_| ())
}
fn rows(repo: &PgControlRepository) -> Value {
    serde_json::to_value(repo.list_sync_instances(1000).unwrap()).unwrap()
}
fn record(trace: &mut Vec<Value>, name: &str, repo: &PgControlRepository) -> Value {
    let rows = rows(repo);
    trace.push(json!({"stage":name,"instances":rows}));
    rows
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive real PostgreSQL and pinned T09 HTTPS TokenReview source"]
async fn authenticated_uid_replacement_late_ack_and_deletion_progress_are_isolated() {
    let fixture = pg::Fixture::load();
    fixture.bootstrap().await;
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let repo = fixture.repository(pg::WORKSPACE);
    let api = live::Api::start().await;
    let handlers = CommittedT07Inputs {
        pool: pool.clone(),
        repo: repo.clone(),
    };
    let mut rpc = live::Rpc::start(&api, handlers.clone()).await;
    let mut trace = Vec::new();
    assert_eq!(record(&mut trace, "no_contacts", &repo), json!([]));
    let a = pg::identity("a", "uid-a", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let old = pg::identity("b", "uid-b-old", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let new = pg::identity("b", "uid-b-new", "cccccccccccccccccccccccccccccccc");
    call(&mut rpc, "pod-a", request(a.clone(), None, 0, 0))
        .await
        .unwrap();
    call(&mut rpc, "pod-b-old", request(old.clone(), None, 0, 0))
        .await
        .unwrap();
    call(&mut rpc, "pod-a", request(a.clone(), Some(1), 3, 2))
        .await
        .unwrap();
    call(&mut rpc, "pod-b-old", request(old.clone(), Some(1), 4, 1))
        .await
        .unwrap();
    let initial = record(&mut trace, "authenticated_v1_committed_inputs", &repo);
    assert_eq!(initial.as_array().unwrap().len(), 2);
    assert_eq!(pg::pod(&initial, "a")["cleared_through"], 2);
    assert_eq!(pg::pod(&initial, "b")["cleared_through"], 1);
    pool.get().await.unwrap().execute("UPDATE hiroute.gateway_sync_workspaces SET active_bundle_revision=2 WHERE workspace_id=$1",&[&pg::WORKSPACE]).await.unwrap();
    call(&mut rpc, "pod-a", request(a.clone(), Some(2), 5, 3))
        .await
        .unwrap();
    let staggered = record(&mut trace, "target_v2_a_v2_b_v1", &repo);
    assert_eq!(pg::pod(&staggered, "a")["confirmed_revision"], 2);
    assert_eq!(pg::pod(&staggered, "b")["confirmed_revision"], 1);
    assert_eq!(pg::pod(&staggered, "b")["delivered_through"], 4);
    assert_eq!(pg::pod(&staggered, "b")["cleared_through"], 1);
    assert_eq!(
        call(&mut rpc, "pod-a", request(a.clone(), Some(1), 99, 99))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert_eq!(
        record(&mut trace, "authenticated_late_a_ack_rejected", &repo),
        staggered
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    call(&mut rpc, "pod-a", request(a.clone(), Some(2), 5, 3))
        .await
        .unwrap();
    let expired = record(&mut trace, "fresh_a_stale_b", &repo);
    assert_eq!(pg::pod(&expired, "a")["status"], "contacted");
    assert_eq!(pg::pod(&expired, "b")["status"], "unknown");
    for field in [
        "last_contact_at_ms",
        "confirmed_revision",
        "delivered_through",
        "cleared_through",
    ] {
        assert_eq!(
            pg::pod(&expired, "b")[field],
            pg::pod(&staggered, "b")[field]
        );
    }
    call(&mut rpc, "pod-b-new", request(new.clone(), None, 0, 0))
        .await
        .unwrap();
    let replaced = record(&mut trace, "authenticated_same_name_new_uid", &repo);
    assert_eq!(pg::pod(&replaced, "b")["pod_uid"], "uid-b-new");
    assert_eq!(pg::pod(&replaced, "b")["status"], "unconfirmed");
    assert_eq!(pg::pod(&replaced, "b")["confirmed_revision"], Value::Null);
    assert_eq!(pg::pod(&replaced, "b")["delivered_through"], 0);
    assert_eq!(pg::pod(&replaced, "b")["cleared_through"], 0);
    for process in [
        old.process_epoch.clone(),
        "dddddddddddddddddddddddddddddddd".into(),
    ] {
        let mut late = old.clone();
        late.process_epoch = process;
        assert_eq!(
            call(&mut rpc, "pod-b-old", request(late, Some(2), 99, 99))
                .await
                .unwrap_err()
                .code(),
            Code::FailedPrecondition
        );
        assert_eq!(
            record(&mut trace, "authenticated_old_uid_ack_rejected", &repo),
            replaced
        );
    }
    assert_eq!(
        call(&mut rpc, "invalid", request(new.clone(), None, 0, 0))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    assert_eq!(
        call(&mut rpc, "pod-b-old", request(new.clone(), None, 0, 0))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let mut foreign = request(a, Some(2), 5, 3);
    foreign.workspace_id = "t19/foreign".into();
    assert_eq!(
        call(&mut rpc, "pod-a", foreign).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    assert_eq!(
        record(
            &mut trace,
            "invalid_auth_identity_and_workspace_rejected",
            &repo
        ),
        replaced
    );
    assert_eq!(
        api.reviewed
            .lock()
            .unwrap()
            .iter()
            .filter(|(pod, uid)| pod == "b" && uid == "uid-b-old")
            .count(),
        5,
        "old UID still authenticates and reaches the durable fence"
    );
    rpc.finish().await;
    let restarted = live::Rpc::start(&api, handlers).await;
    assert_eq!(
        record(&mut trace, "management_rpc_restart_preserves_pg", &repo),
        replaced
    );
    restarted.finish().await;
    fixture.save("authenticated-state-trace.json",&json!({"scope":"production T09 HTTPS authentication and T19 adapter/PG; explicit committed T07 session inputs","uncontacted_c_absent":true,"no_kubernetes_pod_list":true,"states":trace,"pending":"full T07 snapshot offer/installation/ACK business composition"}));
}
