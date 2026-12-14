//! Run only in the final actual-main native PG qualification lane.
use super::*;
use crate::test_common as common;
use crate::{
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_domain::{ProtectedSecret, WorkspaceId};

#[test]
#[ignore = "requires owned native PG fixture; implementation worktrees do not execute tests"]
fn managed_text_pg_reopen_retry_delete_and_scope_fences() {
    let fixture = common::Fixture::load_native();
    let mut config = fixture.config("migrate");
    config.schema = format!(
        "t96_text_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        config.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config.clone()).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    drop(runtime);
    let workspace = WorkspaceId::parse("t96-managed").unwrap();
    let mut serving = config.clone();
    serving.username = "hiroute_runtime".into();
    serving.password_file = fixture.config("runtime").password_file;
    let repository = PgControlRepository::open(serving, workspace.clone()).unwrap();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap();
    let epoch = PgGatewaySnapshots::open(repository.clone(), key)
        .unwrap()
        .initialize_workspace()
        .unwrap();
    let open = || {
        PgObservationStore::from_pool(
            repository.usage_pool().unwrap(),
            epoch.clone(),
            std::sync::Arc::new(hiroute_observation::DigestAuthority::new([7; 32])),
        )
        .unwrap()
    };
    let source = tempfile::tempdir().unwrap();
    let local = hiroute_observation::LocalObservationStore::open(
        source.path().join("observation"),
        hiroute_observation::DigestAuthority::new([7; 32]),
    )
    .unwrap();
    let pg = open();
    let scope = ManagedTextScope {
        workspace_id: workspace,
        task_id: "task".into(),
        run_id: "run".into(),
    };
    let input = ManagedTextInput {
        scope: scope.clone(),
        purpose: ManagedTextPurpose::Result,
        source_event_id: "event".into(),
        source_revision: 1,
        original_created_at_ms: 100,
        import_origin: None,
    };
    let left = local.managed_text_put(&input, 100).unwrap();
    let right = pg.managed_text_put(&input, 100).unwrap();
    assert_eq!(left, right);
    for (index, bytes) in [b"first ".as_slice(), "正文".as_bytes()]
        .into_iter()
        .enumerate()
    {
        local
            .managed_text_append(&scope, &left, index as u64, bytes, 100)
            .unwrap();
        pg.managed_text_append(&scope, &right, index as u64, bytes, 100)
            .unwrap();
        pg.managed_text_append(&scope, &right, index as u64, bytes, 100)
            .unwrap();
    }
    assert_eq!(
        pg.managed_text_append(&scope, &right, 1, b"changed", 100),
        Err(ManagedTextError::Conflict)
    );
    let left = local.managed_text_finish(&scope, &left, 2, 100).unwrap();
    let right = pg.managed_text_finish(&scope, &right, 2, 100).unwrap();
    assert_eq!(left, right);
    drop(pg);
    let pg = open();
    let page = pg.managed_text_read(&scope, &right, 0, 1, 100).unwrap();
    assert_eq!(
        page,
        local.managed_text_read(&scope, &left, 0, 1, 100).unwrap()
    );
    assert_eq!(page.next_chunk, Some(1));
    let wrong = ManagedTextScope {
        run_id: "other".into(),
        ..scope.clone()
    };
    assert_eq!(
        pg.managed_text_read(&wrong, &right, 0, 1, 100),
        Err(ManagedTextError::ScopeMismatch)
    );
    let mut pending_input = input.clone();
    pending_input.source_event_id = "pending-source".into();
    let pending_ref = pg.managed_text_put(&pending_input, 100).unwrap();
    pg.managed_text_append(&scope, &pending_ref, 0, b"published prefix", 100)
        .unwrap();
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool=PgPool::open(config.clone()).await.unwrap();let db=pool.get().await.unwrap();
        db.execute(&format!("INSERT INTO \"{}\".observation_managed_text_pending_chunk(workspace,control_epoch,ref_id,ordinal,digest,expected_size,provisional_body) VALUES($1,$2,$3,1,$4,16,NULL)",config.schema),&[&scope.workspace_id.as_str(),&epoch,&pending_ref.opaque_id,&digest(b"original payload")]).await.unwrap();
    });
    drop(runtime);
    assert_eq!(
        pg.managed_text_read(&scope, &pending_ref, 0, 16, 100)
            .unwrap()
            .bytes,
        b"published prefix"
    );
    assert_eq!(
        pg.managed_text_finish(&scope, &pending_ref, 1, 100),
        Err(ManagedTextError::Conflict)
    );
    assert!(
        !pg.managed_text_recover_pending_chunk(&scope, &pending_ref, 1, 100)
            .unwrap()
    );
    let runtime = fixture.runtime();
    runtime.block_on(async{
        let pool=PgPool::open(config.clone()).await.unwrap();let db=pool.get().await.unwrap();
        db.execute(&format!("UPDATE \"{}\".observation_managed_text_pending_chunk SET provisional_body=$4 WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3",config.schema),&[&scope.workspace_id.as_str(),&epoch,&pending_ref.opaque_id,&&b"original"[..]]).await.unwrap();
    });
    drop(runtime);
    assert!(
        !pg.managed_text_recover_pending_chunk(&scope, &pending_ref, 1, 100)
            .unwrap()
    );
    assert_eq!(
        pg.managed_text_append(&scope, &pending_ref, 1, b"different bytes!", 100),
        Err(ManagedTextError::Conflict)
    );
    pg.managed_text_append(&scope, &pending_ref, 1, b"original payload", 100)
        .unwrap();
    pg.managed_text_append(&scope, &pending_ref, 1, b"original payload", 100)
        .unwrap();
    assert!(
        pg.managed_text_recover_pending_chunk(&scope, &pending_ref, 1, 100)
            .unwrap()
    );
    let completed = pg
        .managed_text_finish(&scope, &pending_ref, 2, 100)
        .unwrap();
    assert_eq!(
        completed.original_retention_deadline_ms,
        pending_ref.original_retention_deadline_ms
    );
    assert_eq!(
        pg.managed_text_read(&scope, &completed, 0, 16, 100)
            .unwrap()
            .bytes,
        b"published prefixoriginal payload"
    );

    let mut full_input = input.clone();
    full_input.source_event_id = "durable-uncommitted-source".into();
    let full = pg.managed_text_put(&full_input, 100).unwrap();
    let runtime = fixture.runtime();
    runtime.block_on(async{
        let pool=PgPool::open(config.clone()).await.unwrap();let db=pool.get().await.unwrap();
        db.execute(&format!("INSERT INTO \"{}\".observation_managed_text_pending_chunk(workspace,control_epoch,ref_id,ordinal,digest,expected_size,provisional_body) VALUES($1,$2,$3,0,$4,16,$5)",config.schema),&[&scope.workspace_id.as_str(),&epoch,&full.opaque_id,&digest(b"original payload"),&&b"original payload"[..]]).await.unwrap();
    });
    drop(runtime);
    assert_eq!(
        pg.managed_text_read(&scope, &full, 0, 16, 100)
            .unwrap()
            .bytes,
        b""
    );
    assert_eq!(pg.managed_text_recover_pending_chunks(100, 10).unwrap(), 1);
    assert_eq!(pg.managed_text_recover_pending_chunks(100, 10).unwrap(), 0);
    assert!(
        pg.managed_text_recover_pending_chunk(&scope, &full, 0, 100)
            .unwrap()
    );
    assert!(
        pg.managed_text_recover_pending_chunk(&scope, &full, 0, 100)
            .unwrap()
    );
    let finished = pg.managed_text_finish(&scope, &full, 1, 100).unwrap();
    assert_eq!(
        pg.managed_text_read(&scope, &finished, 0, 16, 100)
            .unwrap()
            .bytes,
        b"original payload"
    );
    assert_eq!(
        finished.original_retention_deadline_ms,
        full.original_retention_deadline_ms
    );

    let preview = pg.managed_text_delete_preview(&scope, 100, 100).unwrap();
    let deleted = pg.managed_text_delete_apply(&preview).unwrap();
    assert_eq!(deleted, pg.managed_text_delete_apply(&preview).unwrap());
    assert_eq!(
        pg.managed_text_read(&scope, &right, 0, 1, 100),
        Err(ManagedTextError::Unavailable)
    );
    let jobs = pg
        .managed_text_pending_native_cleanup_page(None, 10)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    pg.managed_text_native_gc_ack_exact(&jobs[0]).unwrap();
    pg.managed_text_native_gc_ack_exact(&jobs[0]).unwrap();
    assert!(
        pg.managed_text_pending_native_cleanup_page(None, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        pg.managed_text_resolve(&scope, &right, 100 + RETENTION_MS)
            .unwrap()
            .state,
        ManagedTextState::Expired
    );
}
