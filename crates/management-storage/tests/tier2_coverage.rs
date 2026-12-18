//! Owned PG query vectors. Metadata below is explicitly fixture data; actual
//! management report acceptance uses the separately retained Gateway traffic.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use std::{collections::BTreeSet, sync::Arc};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn tier2_report_preserves_unknowns_and_requires_current_workspace_authority() {
    let fixture = common::Fixture::load_native();
    fixture.control("start");
    let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
    migrate
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let workspace = common::workspace();
    let snapshots = PgGatewaySnapshots::open(
        fixture.repository(workspace.clone()),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![41; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let epoch = snapshots.initialize_workspace().unwrap();
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_tier2_stream \
         (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,received,contiguous,accounted) VALUES \
         ('{workspace}','{epoch}','conversation_content','content','epoch-content','stream-content',10,12,12), \
         ('{workspace}','{epoch}','conversation_content','many-gaps','epoch-many','stream-many',1,1,403), \
         ('{workspace}','{epoch}','conversation_content','unknown','epoch-unknown','stream-unknown',1,1,3), \
         ('{workspace}','{epoch}','lifecycle','complete','epoch-complete','stream-complete',2,2,2), \
         ('{workspace}','{epoch}','lifecycle','tail','epoch-tail','stream-tail',2,2,2); \
         INSERT INTO hiroute.observation_tier2_gap VALUES \
         ('{workspace}','{epoch}','conversation_content','content','epoch-content','stream-content',11,12,true,NULL,'queue_capacity'), \
         ('{workspace}','{epoch}','conversation_content','unknown','epoch-unknown','stream-unknown',2,3,false,NULL,'missing'); \
         INSERT INTO hiroute.observation_tier2_gap \
         SELECT '{workspace}','{epoch}','conversation_content','many-gaps','epoch-many','stream-many',n,n,false,NULL,'missing' \
         FROM generate_series(2,402,2) n; \
         INSERT INTO hiroute.observation_tier2_tail VALUES \
         ('{workspace}','{epoch}','lifecycle','tail','epoch-tail','stream-tail','\"producer_replaced\"'); \
         ALTER ROLE hiroute_runtime SET default_transaction_read_only=on;"
    ));
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let authority = Arc::new(hiroute_observation::DigestAuthority::new([43; 32]));
    let mut store =
        PgObservationStore::from_pool(pool.clone(), epoch.clone(), authority.clone()).unwrap();
    // This binding is SELECT-only. Report reads must not call bind_authority,
    // whose INSERT would fail under this genuinely read-only runtime role.
    store.bind_recovery_reads(&workspace).unwrap();
    let now = 1000;
    let reader = ObservationReaderContext::local_user(
        workspace.clone(),
        "workspace-reader".into(),
        1,
        2000,
        false,
        false,
    )
    .unwrap();
    let query = Tier2CoverageQueryV1::default();
    let before = snapshot(&pool, &workspace, &epoch).await;
    let report = ObservationQueryPort::tier2_coverage(&store, &reader, &query, now).unwrap();
    assert_eq!(report.schema, "hiroute.observation.tier2-coverage/v1");
    assert_eq!(report.coverage_scope, "accounted_prefix");
    assert_eq!(report.workspace_id, workspace);
    assert_eq!(report.control_epoch, epoch);
    assert_eq!(report.streams.len(), 5);
    assert!(!report.truncated);
    let stream = |id: &str| report.streams.iter().find(|s| s.producer_id == id).unwrap();
    let content = stream("content");
    assert_eq!(content.received_records, 10);
    assert_eq!(content.declared_lost_records, 2);
    assert_eq!(content.state, "partial");
    assert!((content.coverage_ratio.unwrap() - 10.0 / 12.0).abs() < f64::EPSILON);
    assert_eq!(content.gaps[0].first_sequence, 11);
    let unknown = stream("unknown");
    assert_eq!(unknown.declared_lost_records, 0);
    assert_eq!(unknown.state, "unknown");
    assert!(unknown.coverage_ratio.is_none());
    assert!(!unknown.gaps[0].known_loss);
    let tail = stream("tail");
    assert!(tail.uncertain_tail);
    assert!(matches!(
        tail.uncertain_tail_cause,
        Some(Tier2TailCause::ProducerReplaced)
    ));
    assert!(tail.coverage_ratio.is_none());
    assert_eq!(tail.state, "unknown");
    assert_eq!(stream("complete").coverage_ratio, Some(1.0));
    assert_eq!(stream("complete").state, "complete");
    assert_eq!(stream("many-gaps").gaps.len(), 200);
    assert!(stream("many-gaps").gaps_truncated);
    let limited = ObservationQueryPort::tier2_coverage(
        &store,
        &reader,
        &Tier2CoverageQueryV1 {
            limit: 1,
            ..query.clone()
        },
        now,
    )
    .unwrap();
    assert_eq!(limited.streams.len(), 1);
    assert!(limited.truncated);
    for limit in [0, 201] {
        assert!(matches!(
            ObservationQueryPort::tier2_coverage(
                &store,
                &reader,
                &Tier2CoverageQueryV1 {
                    limit,
                    ..query.clone()
                },
                now,
            ),
            Err(ObservationQueryError::InvalidQuery)
        ));
    }
    let run_reader = ObservationReaderContext::run_scoped(
        workspace.clone(),
        "run-reader".into(),
        1,
        2000,
        BTreeSet::from(["one-run".into()]),
        false,
        false,
    )
    .unwrap();
    assert!(matches!(
        ObservationQueryPort::tier2_coverage(&store, &run_reader, &query, now),
        Err(ObservationQueryError::Unauthorized)
    ));
    let foreign = ObservationReaderContext::local_user(
        WorkspaceId::parse("foreign-workspace").unwrap(),
        "other-reader".into(),
        1,
        2000,
        false,
        false,
    )
    .unwrap();
    assert!(matches!(
        ObservationQueryPort::tier2_coverage(&store, &foreign, &query, now),
        Err(ObservationQueryError::Unauthorized)
    ));
    assert!(matches!(
        ObservationQueryPort::tier2_coverage(&store, &reader, &query, 2000),
        Err(ObservationQueryError::Unauthorized)
    ));
    let stale =
        PgObservationStore::from_pool(pool.clone(), "stale-epoch".into(), authority).unwrap();
    assert!(matches!(
        ObservationQueryPort::tier2_coverage(&stale, &reader, &query, now),
        Err(ObservationQueryError::Unauthorized)
    ));
    fixture.operator_sql(&format!("UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id='{workspace}' AND control_epoch='{epoch}'"));
    assert!(matches!(
        ObservationQueryPort::tier2_coverage(&store, &reader, &query, now),
        Err(ObservationQueryError::Unauthorized)
    ));
    fixture.operator_sql(&format!("UPDATE hiroute.gateway_control_epochs SET recovery_ready=true WHERE workspace_id='{workspace}' AND control_epoch='{epoch}'; ALTER ROLE hiroute_runtime RESET default_transaction_read_only;"));
    assert_eq!(snapshot(&pool, &workspace, &epoch).await, before);
    fixture.evidence("tier2-coverage-port.json", &serde_json::json!({
        "scope":"owned fixture metadata/query boundary, not actual Gateway traffic",
        "runtime_default_transaction_read_only":true,"report":report,"limited":limited,
        "before_after_equal":true,"rejections":["run_limited","foreign_workspace","expired_reader","stale_epoch","recovery_not_ready","limit0","limit201"]
    }));
}

async fn snapshot(pool: &PgPool, workspace: &WorkspaceId, epoch: &str) -> serde_json::Value {
    let db = pool.get().await.unwrap();
    let row = db.query_one(
        "SELECT jsonb_build_object( \
         'streams',(SELECT jsonb_agg(to_jsonb(s) ORDER BY channel,producer_id) FROM observation_tier2_stream s WHERE workspace=$1 AND control_epoch=$2), \
         'gaps',(SELECT jsonb_agg(to_jsonb(g) ORDER BY channel,producer_id,first_sequence) FROM observation_tier2_gap g WHERE workspace=$1 AND control_epoch=$2), \
         'tails',(SELECT jsonb_agg(to_jsonb(t) ORDER BY channel,producer_id) FROM observation_tier2_tail t WHERE workspace=$1 AND control_epoch=$2), \
         'authorities',(SELECT count(*) FROM observation_query_authority WHERE workspace=$1 AND control_epoch=$2), \
         'tier1',(SELECT count(*) FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2))::text",
        &[&workspace.as_str(), &epoch],
    ).await.unwrap();
    serde_json::from_str(&row.get::<_, String>(0)).unwrap()
}
