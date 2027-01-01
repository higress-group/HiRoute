use super::*;
use hiroute_control_protocol::billing::{
    AuthenticatedBillingEvent, BillingEvent, BillingKind, CallKind,
};
use hiroute_domain::ProtectedSecret;
use serde_json::Value;
use std::fs;

pub(in crate::management) fn deployment(
    workspace: &WorkspaceId,
) -> crate::management::BillingShadowDeployment {
    // The isolated daemon harness inherits this explicit fixture selector while
    // replacing HOME. No service discovery or host Redis defaults are consulted.
    let path = std::env::var_os("HIROUTE_BILLING_REPLICA_FIXTURE_MANIFEST")
        .expect("explicit owned Redis primary/replica fixture required");
    let manifest: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let user = &manifest["users"]["billing"];
    crate::management::BillingShadowDeployment {
        redis: crate::management::ManagementRedisDeployment {
            url: manifest["url"].as_str().unwrap().into(),
            username: user["username"].as_str().unwrap().into(),
            password_file: user["password_file"].as_str().unwrap().into(),
            ca_file: manifest["tls"]["ca_file"].as_str().unwrap().into(),
            prefix: manifest["prefix"].as_str().unwrap().into(),
            connection_timeout_ms: 2_000,
            operation_timeout_ms: 200,
            max_in_flight: 16,
        },
        workspaces: vec![workspace.to_string()],
    }
}

#[tokio::test]
#[ignore = "requires isolated PG and primary/replica Redis AOF fixtures"]
async fn billing_new_consumer_recovers_both_sides_of_commit_without_gateway() {
    let pg = hiroute_management_storage::test_support::Fixture::load_native();
    let migration = PgPool::open(pg.config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let pool = PgPool::open(pg.config("runtime")).await.unwrap();
    let workspace = WorkspaceId::parse("billing/recovery").unwrap();
    let ws = workspace.as_str();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![83; 32]).unwrap()).unwrap();
    let original = Billing::new(deployment(&workspace), key.clone()).unwrap();
    let request = original.consumer.clone();
    let mut envelope = AuthenticatedBillingEvent {
        version: 1,
        workspace_id: ws.into(),
        control_epoch: "epoch".into(),
        node_id: "b".repeat(64),
        process_epoch: "retired".into(),
        node_generation: 1,
        bundle_revision: 1,
        event: BillingEvent {
            request_id: request.clone(),
            attempt_id: request.clone(),
            session_id: None,
            occurred_at_ms: 1,
            model: "model".into(),
            provider_id: "supplier".into(),
            provider_request_id: None,
            usage_complete: false,
            key_id: None,
            reservation_id: None,
            pricing: None,
            call: CallKind::Model,
            kind: BillingKind::Intent,
        },
    };
    let intent = envelope.encode().unwrap();
    original.append(ws, &intent).await.unwrap();
    envelope.event.kind = BillingKind::Unknown;
    original
        .append(ws, &envelope.encode().unwrap())
        .await
        .unwrap();
    let old = original.streams.get(ws).unwrap();
    let pending = old.read(&original.consumer, 2).await.unwrap();
    assert_eq!(pending.len(), 2);
    assert_ne!(pending[0].payload, intent);
    assert!(
        key.open_billing_event("wrong-stream", &pending[0].payload)
            .is_err()
    );
    // The first transaction committed, but neither entry was acknowledged.
    pool.commit_billing_shadow(ws, &pending[0].id, &intent)
        .await
        .unwrap();
    drop(original);

    let stream = BillingStream::new(deployment(&workspace).redis.config("test").unwrap(), ws)
        .unwrap()
        .with_claim_idle(Duration::ZERO);
    let lane = Lane {
        workspace: ws.into(),
        stream: Arc::new(stream),
        key,
        consumer: "replacement".into(),
        pool: pool.clone(),
        stop: CancellationToken::new(),
    };
    lane.stream.ensure_group().await.unwrap();
    let recovered = lane
        .stream
        .claim(&lane.consumer, "0-0", PAGE)
        .await
        .unwrap();
    assert_eq!(recovered.messages, pending);
    lane.commit(recovered.messages).await.unwrap();
    let rows = pool
        .billing_shadow_attempts(ws, "epoch", &request)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "unknown");
    assert!(rows[0].valuation.is_none());
    assert!(
        lane.stream
            .claim("third", "0-0", PAGE)
            .await
            .unwrap()
            .messages
            .is_empty()
    );
}
