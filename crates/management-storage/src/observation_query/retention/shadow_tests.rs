use super::*;
use crate::{PgPool, test_support::Fixture, tier1::BillingShadowDisposition};
use hiroute_control_protocol::billing::{
    AuthenticatedBillingEvent, BillingEvent, BillingKind, CallKind,
};

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn full_session_erase_scrubs_shadow_only_intent_without_query_projection() {
    let f = Fixture::load();
    let migrate = PgPool::open(f.config("migrate")).await.unwrap();
    migrate.bootstrap("hiroute_runtime").await.unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let pool = PgPool::open(f.config("runtime")).await.unwrap();
    let ws = "shadow/session-erasure";
    let mut db = pool.get().await.unwrap();
    db.batch_execute(
        "DELETE FROM billing_shadow_receipt WHERE workspace='shadow/session-erasure';
        DELETE FROM billing_shadow_attempt WHERE workspace='shadow/session-erasure';
        DELETE FROM observation_query_session_tombstone WHERE workspace='shadow/session-erasure';",
    )
    .await
    .unwrap();
    let source = AuthenticatedBillingEvent {
        version: 1,
        workspace_id: ws.into(),
        control_epoch: "epoch".into(),
        node_id: "a".repeat(64),
        process_epoch: "process".into(),
        node_generation: 1,
        bundle_revision: 1,
        event: BillingEvent {
            request_id: "unseen-request".into(),
            attempt_id: "unseen-attempt".into(),
            session_id: Some("erased-shadow-session".into()),
            occurred_at_ms: 100,
            model: "model".into(),
            provider_id: "provider".into(),
            provider_request_id: None,
            usage_complete: false,
            key_id: None,
            reservation_id: None,
            pricing: None,
            call: CallKind::Model,
            kind: BillingKind::Intent,
        },
    };
    let payload = source.encode().unwrap();
    assert_eq!(
        pool.commit_billing_shadow(ws, "1-0", &payload)
            .await
            .unwrap(),
        BillingShadowDisposition::Stored
    );
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM observation_query_request WHERE workspace=$1",
            &[&ws]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    let tx = db.transaction().await.unwrap();
    ingest::lock(&tx, ws, "epoch").await.unwrap();
    erase_session_in(
        &tx,
        &SessionDeletionSpecV1 {
            workspace_id: WorkspaceId::parse(ws).unwrap(),
            session_id: SessionId::parse("erased-shadow-session").unwrap(),
            data_class: DeletionDataClass::FactsAndContent,
            delete_rollups: true,
        },
        "epoch",
        500,
        500,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        pool.billing_shadow_attempts(ws, "epoch", "unseen-request")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.query_one(
            "SELECT octet_length(payload) FROM billing_shadow_receipt WHERE workspace=$1",
            &[&ws]
        )
        .await
        .unwrap()
        .get::<_, i32>(0),
        0
    );
    assert_eq!(
        pool.commit_billing_shadow(ws, "2-0", &payload)
            .await
            .unwrap(),
        BillingShadowDisposition::Erased
    );
}
