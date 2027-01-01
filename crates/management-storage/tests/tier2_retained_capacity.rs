//! Real PostgreSQL checks for the shared staging/wire accounting trigger.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use hiroute_management_storage::PgPool;
use tokio_postgres::{Client, error::SqlState};

const LIMIT: i64 = 512 * 1024 * 1024;
const CHUNK: &str = "INSERT INTO observation_tier2_chunk(workspace,control_epoch,request_id,content_id,ordinal,body,sha256) VALUES($1,$2,'capacity-request','capacity-content',0,$3,'fixture-sha')";
const WIRE: &str = "INSERT INTO observation_upstream_wire(workspace,control_epoch,request_id,attempt_ordinal,capture_id,digest,source_bundle,body,expires_at_ms) VALUES($1,$2,'capacity-request',1,'capacity-capture','fixture-digest',''::bytea,$3,999999)";

async fn usage(db: &Client, workspace: &str, epoch: &str) -> i64 {
    db.query_one(
        "SELECT retained_bytes FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace, &epoch],
    )
    .await
    .unwrap()
    .get(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn shared_tier2_capacity_serializes_wire_and_chunks_and_releases_deleted_bytes() {
    let fixture = common::Fixture::load_native();
    fixture.control("start");
    let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
    migrate
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let first = pool.get().await.unwrap();
    let second = pool.get().await.unwrap();
    let workspace = common::workspace().to_string();
    let epoch = "capacity-epoch";
    first.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) VALUES($1,$2,'capacity-request','capacity-session','capacity-turn','complete',1000,1000,'{}')", &[&workspace,&epoch]).await.unwrap();
    first.execute("INSERT INTO observation_tier2_part(workspace,control_epoch,request_id,content_id,metadata,expires_at_ms) VALUES($1,$2,'capacity-request','capacity-content','{}',999999)", &[&workspace,&epoch]).await.unwrap();
    // Represent an already-retained population at the capacity boundary without
    // allocating 512 MiB. Both contested inserts and all accounting use real PG.
    let baseline = LIMIT - 12;
    first.execute("INSERT INTO observation_tier2_usage(workspace,control_epoch,retained_bytes) VALUES($1,$2,$3)", &[&workspace,&epoch,&baseline]).await.unwrap();
    let bytes = vec![17u8; 8];
    let parameters: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&workspace, &epoch, &bytes];
    let (chunk, wire) = tokio::join!(
        first.execute(CHUNK, parameters),
        second.execute(WIRE, parameters),
    );
    assert_ne!(chunk.is_ok(), wire.is_ok(), "only one upload fits");
    let failure = if let Err(error) = &chunk {
        error
    } else {
        wire.as_ref().unwrap_err()
    };
    let database = failure.as_db_error().unwrap();
    assert_eq!(database.code(), &SqlState::CHECK_VIOLATION);
    assert_eq!(
        database.constraint(),
        Some("observation_tier2_retained_capacity")
    );
    assert_eq!(usage(&first, &workspace, epoch).await, baseline + 8);
    let counts = first.query_one("SELECT (SELECT count(*) FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2)", &[&workspace,&epoch]).await.unwrap();
    assert_eq!(counts.get::<_, i64>(0) + counts.get::<_, i64>(1), 1);

    let (delete, retry) = if chunk.is_ok() {
        (
            "DELETE FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2",
            WIRE,
        )
    } else {
        (
            "DELETE FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2",
            CHUNK,
        )
    };
    first.execute(delete, &[&workspace, &epoch]).await.unwrap();
    assert_eq!(usage(&first, &workspace, epoch).await, baseline);
    first
        .execute(retry, &[&workspace, &epoch, &bytes])
        .await
        .unwrap();
    assert_eq!(usage(&first, &workspace, epoch).await, baseline + 8);

    // A pre-existing over-limit counter remains recoverable. A new insert is
    // rejected atomically, and cascading erasure can still release its bytes.
    fixture.operator_sql(&format!("UPDATE hiroute.observation_tier2_usage SET retained_bytes={} WHERE workspace='{workspace}' AND control_epoch='{epoch}'", LIMIT + 8));
    let other = if retry == WIRE { CHUNK } else { WIRE };
    assert!(
        first
            .execute(other, &[&workspace, &epoch, &bytes])
            .await
            .is_err()
    );
    assert_eq!(usage(&first, &workspace, epoch).await, LIMIT + 8);
    first.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id='capacity-request'", &[&workspace,&epoch]).await.unwrap();
    assert_eq!(usage(&first, &workspace, epoch).await, LIMIT);
}
