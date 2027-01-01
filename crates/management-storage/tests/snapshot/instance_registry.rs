//! Exercise instance fencing through the real T07 transaction.
use super::*;

fn visible(fixture: &Fixture, workspace: &WorkspaceId) -> serde_json::Value {
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let rows = pool
            .get()
            .await
            .unwrap()
            .query(
                "SELECT row_to_json(s)::text FROM hiroute.gateway_sync_sessions s
                 WHERE workspace_id=$1 AND NOT superseded ORDER BY namespace,pod_name",
                &[&workspace.as_str()],
            )
            .await
            .unwrap();
        let sessions: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| serde_json::from_str(&row.get::<_, String>(0)).unwrap())
            .collect();
        json!(sessions)
    })
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
fn real_pg_sync_reply_commits_instance_fence_confirmation_and_server_contact_together() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    fixture.runtime().block_on(async {
        PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .install_tier1_schema()
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    commit_initial_configuration(
        &repository,
        "instance-registry-configuration",
        "instance-registry-source",
    );
    let protection =
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![71; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), protection.clone()).unwrap();
    let epoch = store.initialize_workspace().unwrap();
    let first = publication(&workspace, 1);
    repository.prepare_publication(&first, None).unwrap();
    repository
        .mark_publication_active(&workspace, first.publication_revision, &first.digest)
        .unwrap();
    let first_version = publish(&store, 1000);
    assert_eq!(visible(&fixture, &workspace), json!([]));
    let instances = || serde_json::to_value(repository.gateway_instances().unwrap()).unwrap();
    assert_eq!(instances(), json!({"instances": [], "truncated": false}));

    // A failed checkout must carry a safe cause, without installing a session.
    let pool = repository.usage_pool().unwrap();
    // Keep newly opened connection drivers running during synchronous sync calls.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let held = runtime.block_on(async {
        let mut held = Vec::new();
        for _ in 0..pool.status().max_size {
            held.push(pool.get().await.unwrap());
        }
        held
    });
    let mut original = request(&workspace, "original-process");
    let Err(error) = store.sync_reply(&original, NODE_ID, 1500, 500, 2) else {
        panic!("a saturated pool must reject the sync");
    };
    assert_eq!(error.code, PortErrorCode::Unavailable);
    assert_eq!(error.context, "snapshot.pg.acquire.timeout");
    assert_eq!(repository.pool_metrics().timeouts, 1);
    drop(held);
    assert_eq!(visible(&fixture, &workspace), json!([]));

    let reply = store.sync_reply(&original, NODE_ID, 1500, 500, 2).unwrap();
    let Some(Configuration::FullBundle(bundle)) = reply.configuration else {
        panic!("the first process must receive a full bundle");
    };
    // PG contact time must not replace the separate manifest/material clock.
    assert_eq!(bundle.validity.unwrap().issued_at_unix_ms, 1500);
    let rows = visible(&fixture, &workspace);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["confirmed_revision"], serde_json::Value::Null);
    assert_eq!(rows[0]["namespace"], "@hiroute-node");
    assert_eq!(rows[0]["service_account"], "mtls");
    assert_eq!(rows[0]["pod_name"], rows[0]["pod_uid"]);
    assert!(
        store
            .sync_reply(&original, OTHER_NODE_ID, 1500, 500, 2)
            .is_err()
    );
    assert!(rows[0]["last_contact_at_ms"].as_u64().unwrap() > 1500);

    let envelope = serde_json::to_vec(&json!({
        "workspace_id":workspace, "request_id":"request-node-fence", "task_id":"task", "run_id":"run",
        "producer_epoch":"producer-node-fence", "source_event_id":"event-node-fence",
        "plan_id":"plan", "plan_revision":"1", "publication_ref":"publication",
        "harness_id":"harness", "protocol_kind":"responses"
    })).unwrap();
    let record = v1::UsageRecord {
        producer_epoch: "producer-node-fence".into(),
        stream: v1::UsageStream::RunRelation as i32,
        sequence: 1,
        event_id: "event-node-fence".into(),
        request_id: "request-node-fence".into(),
        bundle_version: Some(first_version.clone()),
        envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
        envelope_sha256: Sha256::digest(&envelope).to_vec(),
        envelope,
    };
    let usage = v1::ReportUsageBatchRequest {
        instance: original.instance.clone(),
        control_epoch: epoch.clone(),
        batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
            workspace.as_str(),
            &epoch,
            std::slice::from_ref(&record),
        ),
        records: vec![record],
    };
    fixture
        .runtime()
        .block_on(pool.commit_direct_tier1_batch(workspace.as_str(), &epoch, &usage))
        .unwrap();
    original.confirmed_version = Some(first_version.clone());
    let reply = store.sync_reply(&original, NODE_ID, 1550, 500, 2).unwrap();
    assert!(matches!(
        reply.configuration,
        Some(Configuration::Unchanged(_))
    ));
    let confirmed = visible(&fixture, &workspace);
    assert_eq!(confirmed[0]["confirmed_revision"], 1);
    let mut delayed = original.clone();
    delayed.confirmed_version = None;
    assert_eq!(
        store
            .sync_reply(&delayed, NODE_ID, 1600, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&fixture, &workspace), confirmed);

    let mut replacement = request(&workspace, "replacement-process");
    replacement.instance.as_mut().unwrap().node_id = NODE_ID.into();
    // The fence retires the old row before T07 rejects the unproven recovery.
    // Both effects must roll back, including any candidate contact timestamp.
    replacement.confirmed_version = Some(v1::BundleVersion {
        control_epoch: "unproven-control-epoch".into(),
        ..first_version.clone()
    });
    assert_eq!(
        store
            .sync_reply(&replacement, NODE_ID, 1650, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&fixture, &workspace), confirmed);

    replacement.confirmed_version = None;
    let reply = store
        .sync_reply(&replacement, NODE_ID, 1700, 500, 2)
        .unwrap();
    assert!(matches!(
        reply.configuration,
        Some(Configuration::FullBundle(_))
    ));
    let replaced = visible(&fixture, &workspace);
    assert_eq!(replaced.as_array().unwrap().len(), 1);
    assert_eq!(replaced[0]["pod_uid"], NODE_ID);
    let mut retired_uid = original.clone();
    assert_eq!(
        store
            .sync_reply(&retired_uid, NODE_ID, 1750, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&fixture, &workspace), replaced);

    assert!(matches!(
        fixture.runtime().block_on(pool.commit_direct_tier1_batch(
            workspace.as_str(),
            &epoch,
            &usage
        )),
        Err(hiroute_management_storage::tier1::ReportError::Storage(
            hiroute_management_storage::PgError::Permission
        ))
    ));
    let mut restarted = replacement.clone();
    restarted.instance.as_mut().unwrap().process_epoch = "restarted-process".into();
    let reply = store.sync_reply(&restarted, NODE_ID, 1800, 500, 2).unwrap();
    assert!(matches!(
        reply.configuration,
        Some(Configuration::FullBundle(_))
    ));
    restarted.confirmed_version = Some(first_version.clone());
    store.sync_reply(&restarted, NODE_ID, 1850, 500, 2).unwrap();

    let second = publication(&workspace, 2);
    repository
        .prepare_publication(&second, Some(first.publication_revision))
        .unwrap();
    repository
        .mark_publication_active(&workspace, second.publication_revision, &second.digest)
        .unwrap();
    let second_version = publish(&store, 1900);
    store.sync_reply(&restarted, NODE_ID, 1950, 500, 2).unwrap();
    assert_eq!(visible(&fixture, &workspace)[0]["confirmed_revision"], 1);
    let lagging = instances();
    assert_eq!(lagging["instances"].as_array().unwrap().len(), 1);
    let row = &lagging["instances"][0];
    assert_eq!(row["target"]["revision"], "2");
    assert_eq!(row["confirmed"]["revision"], "1");
    assert_eq!(row["target"]["controlEpoch"], epoch);
    assert_eq!(row["contact"], "recent");
    assert!(row.get("pod_uid").is_none());
    restarted.confirmed_version = Some(second_version.clone());
    store.sync_reply(&restarted, NODE_ID, 2000, 500, 2).unwrap();
    let current = visible(&fixture, &workspace);
    assert_eq!(current[0]["confirmed_revision"], 2);
    delayed = restarted.clone();
    delayed.confirmed_version = Some(first_version);
    assert_eq!(
        store
            .sync_reply(&delayed, NODE_ID, 2050, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&fixture, &workspace), current);

    fixture.control("restart");
    let reopened =
        PgGatewaySnapshots::open(fixture.repository(workspace.clone()), protection).unwrap();
    retired_uid.confirmed_version = original.confirmed_version;
    assert!(
        reopened
            .sync_reply(&retired_uid, NODE_ID, 2100, 500, 2)
            .is_err()
    );
    assert!(
        reopened
            .sync_reply(&restarted, NODE_ID, 2150, 500, 2)
            .is_ok()
    );
    assert_eq!(reopened.initialize_workspace().unwrap(), epoch);
    let mut peer = request(&workspace, "peer-process");
    let identity = peer.instance.as_mut().unwrap();
    identity.node_id = PEER_NODE_ID.into();
    store.sync_reply(&peer, PEER_NODE_ID, 2200, 500, 2).unwrap();
    peer.rejected_version = Some(second_version);
    peer.rejection_reason = v1::RejectionReason::UnsupportedSchema as i32;
    store.sync_reply(&peer, PEER_NODE_ID, 2250, 500, 2).unwrap();
    let observed = instances();
    let rows = observed["instances"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["target"], rows[0]["confirmed"]);
    assert_eq!(rows[1]["instance"], PEER_NODE_ID);
    assert_eq!(rows[1]["rejected"], rows[1]["target"]);
    assert_eq!(rows[1]["rejectionReason"], "UNSUPPORTED_SCHEMA");
    assert!(rows[1]["confirmed"].is_null());
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.gateway_sync_sessions(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch,control_epoch,last_contact_at_ms) \
         VALUES('{}','old-system','old-gateway','old-pod','old-uid','old-process','{}',0)",
        workspace, epoch
    ));
    let historical = instances();
    let retained = historical["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["instance"] == "old-system/old-pod")
        .unwrap();
    assert!(retained["nodeId"].is_null());
    assert_eq!(retained["contact"], "stale");
    let other = repository.for_workspace(common::workspace());
    assert_eq!(
        serde_json::to_value(other.gateway_instances().unwrap()).unwrap()["instances"],
        json!([])
    );
    fixture.evidence("snapshot-instance-registry.json", &json!({
        "status":"passed", "scope":"actual T07 sync_reply transaction; authenticated native product qualification remains separate",
        "server_contact":true, "lease_clock_preserved":true, "late_confirmation_rejected":true,
        "failed_replacement_rolled_back":true, "same_node_restart_is_full":true,
        "retired_process_stays_fenced_after_pg_restart":true
    }));
}
