//! Real PG component acceptance. T07 commits are supplied as dependency inputs.
#[path = "instance_registry/support.rs"]
mod support;

use hiroute_domain::PortErrorCode;
use hiroute_management_storage::PgPool;
use serde_json::json;
use support::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive PostgreSQL 16.16 TLS fixture and exact T07 schema"]
async fn real_pg_instance_registry_projection_uid_fence_and_restart() {
    let fixture = Fixture::load();
    fixture.bootstrap().await;
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let repo = fixture.repository(WORKSPACE);
    let mut history = Vec::new();
    assert_eq!(
        trace(&mut history, "no_successful_contacts", &repo),
        json!([])
    );
    let a = identity("a", "uid-a", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let b = identity("b", "uid-b-old", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let first_a = commit_session(&pool, &repo, &a, None, 0, 0).await.unwrap();
    let rows = trace(&mut history, "a_first_contact", &repo);
    assert_eq!(pod(&rows, "a")["status"], "unconfirmed");
    assert_eq!(pod(&rows, "a")["confirmed_revision"], json!(null));
    assert_eq!(pod(&rows, "a")["last_contact_at_ms"], first_a);

    commit_session(&pool, &repo, &a, Some(1), 3, 2)
        .await
        .unwrap();
    commit_session(&pool, &repo, &b, None, 0, 0).await.unwrap();
    assert_eq!(
        pod(&trace(&mut history, "b_first_contact", &repo), "b")["status"],
        "unconfirmed"
    );
    let b_contact = commit_session(&pool, &repo, &b, Some(1), 4, 3)
        .await
        .unwrap();
    pool.get().await.unwrap().execute(
        "UPDATE hiroute.gateway_sync_workspaces SET active_bundle_revision=2 WHERE workspace_id=$1",
        &[&WORKSPACE],
    ).await.unwrap();
    commit_session(&pool, &repo, &a, Some(2), 5, 5)
        .await
        .unwrap();
    let rows = trace(&mut history, "v2_a_confirmed_b_v1", &repo);
    assert_eq!(rows.as_array().unwrap().len(), 2);
    for name in ["a", "b"] {
        assert_eq!(pod(&rows, name)["target_revision"], 2);
        assert_eq!(pod(&rows, name)["status"], "contacted");
    }
    assert_eq!(pod(&rows, "a")["confirmed_revision"], 2);
    assert_eq!(pod(&rows, "b")["confirmed_revision"], 1);
    assert_eq!(pod(&rows, "b")["last_contact_at_ms"], b_contact);
    assert_eq!(pod(&rows, "b")["delivered_through"], 4);
    assert_eq!(pod(&rows, "b")["cleared_through"], 3);
    for late_confirmation in [Some(1), None] {
        assert_eq!(
            commit_session(&pool, &repo, &a, late_confirmation, 1, 0)
                .await
                .unwrap_err()
                .code,
            PortErrorCode::Conflict
        );
    }
    assert_eq!(
        trace(
            &mut history,
            "a_delayed_v1_and_cold_request_rejected",
            &repo
        ),
        rows
    );

    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE hiroute.gateway_sync_sessions SET last_contact_at_ms=last_contact_at_ms-120000
         WHERE workspace_id=$1 AND pod_name='b'",
            &[&WORKSPACE],
        )
        .await
        .unwrap();
    let rows = trace(&mut history, "b_outside_contact_window", &repo);
    assert_eq!(pod(&rows, "b")["status"], "unknown");
    assert_eq!(pod(&rows, "b")["confirmed_revision"], 1);
    assert_eq!(pod(&rows, "b")["last_contact_at_ms"], b_contact - 120_000);

    let new_b = identity("b", "uid-b-new", "cccccccccccccccccccccccccccccccc");
    // A later failure in T07 rolls back the UID transition with its session write.
    let mut client = pool.get().await.unwrap();
    let tx = client.transaction().await.unwrap();
    repo.fence_sync_instance(&tx, &new_b, None).await.unwrap();
    tx.rollback().await.unwrap();
    drop(client);
    let rows = trace(&mut history, "replacement_transaction_rolled_back", &repo);
    assert_eq!(pod(&rows, "b")["pod_uid"], "uid-b-old");

    let mut first = pool.get().await.unwrap();
    let transition = first.transaction().await.unwrap();
    let new_contact = repo
        .fence_sync_instance(&transition, &new_b, None)
        .await
        .unwrap();
    write_session(&transition, WORKSPACE, &new_b, None, 0, 0, new_contact).await;
    let late_repo = repo.clone();
    let late_pool = pool.clone();
    let late_b = b.clone();
    let (entered, entering) = tokio::sync::oneshot::channel();
    let late = tokio::spawn(async move {
        let mut client = late_pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        entered.send(()).unwrap();
        late_repo
            .fence_sync_instance(&tx, &late_b, Some(&version(1)))
            .await
            .unwrap_err()
            .code
    });
    entering.await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        !late.is_finished(),
        "overlapping fence must wait for the current workspace transaction"
    );
    transition.commit().await.unwrap();
    assert_eq!(late.await.unwrap(), PortErrorCode::Conflict);
    drop(first);
    let replacement = trace(&mut history, "b_same_name_new_uid", &repo);
    assert_eq!(replacement.as_array().unwrap().len(), 2);
    assert_eq!(pod(&replacement, "b")["pod_uid"], "uid-b-new");
    assert_eq!(pod(&replacement, "b")["confirmed_revision"], json!(null));
    assert_eq!(pod(&replacement, "b")["status"], "unconfirmed");
    assert_eq!(pod(&replacement, "b")["last_contact_at_ms"], new_contact);
    assert_eq!(pod(&replacement, "b")["delivered_through"], 0);
    assert_eq!(pod(&replacement, "b")["cleared_through"], 0);
    for old in [
        b.clone(),
        identity("b", "uid-b-old", "dddddddddddddddddddddddddddddddd"),
    ] {
        assert_eq!(
            commit_session(&pool, &repo, &old, Some(2), 9, 9)
                .await
                .unwrap_err()
                .code,
            PortErrorCode::Conflict
        );
    }
    assert_eq!(
        trace(
            &mut history,
            "old_uid_delayed_and_unseen_process_rejected",
            &repo
        ),
        replacement
    );

    let restarted_a = identity("a", "uid-a", "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    commit_session(&pool, &repo, &restarted_a, None, 0, 0)
        .await
        .unwrap();
    let restarted = trace(&mut history, "same_pod_process_restart", &repo);
    assert_eq!(pod(&restarted, "a")["confirmed_revision"], json!(null));
    assert_eq!(pod(&restarted, "a")["cleared_through"], 0);
    assert_eq!(
        commit_session(&pool, &repo, &a, Some(2), 9, 9)
            .await
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    let foreign = fixture.repository("t19/other-workspace");
    assert!(foreign.list_sync_instances(WINDOW_MS).unwrap().is_empty());
    pool.get().await.unwrap().batch_execute(&format!(
        "INSERT INTO hiroute.workspace_revision_heads(workspace_id) VALUES('t19/other-workspace');
         INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready)
         VALUES('t19/other-workspace','{EPOCH}',true);
         INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id,active_bundle_revision)
         VALUES('t19/other-workspace','{EPOCH}','test-component-key',7);"
    )).await.unwrap();
    commit_session(&pool, &foreign, &restarted_a, None, 0, 0)
        .await
        .unwrap();
    let foreign_rows = snapshot(&foreign);
    assert_eq!(foreign_rows.as_array().unwrap().len(), 1);
    assert_eq!(pod(&foreign_rows, "a")["target_revision"], 7);
    assert_eq!(snapshot(&repo), restarted);
    assert!(repo.list_sync_instances(0).is_err());

    // The recovery owner's committed epoch/session transition is another
    // dependency input. A delayed pre-recovery confirmation cannot reopen it.
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready)
         VALUES('{WORKSPACE}','t19-recovered',true);
         UPDATE hiroute.gateway_sync_workspaces SET control_epoch='t19-recovered'
         WHERE workspace_id='{WORKSPACE}';
         UPDATE hiroute.gateway_sync_sessions SET control_epoch='t19-recovered',confirmed_revision=1
         WHERE workspace_id='{WORKSPACE}' AND pod_name='a' AND NOT superseded;"
        ))
        .await
        .unwrap();
    let recovered = trace(&mut history, "committed_recovery_session", &repo);
    let mut client = pool.get().await.unwrap();
    let tx = client.transaction().await.unwrap();
    assert_eq!(
        repo.fence_sync_instance(&tx, &restarted_a, Some(&version(2)))
            .await
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    tx.rollback().await.unwrap();
    drop(client);
    assert_eq!(
        trace(&mut history, "old_epoch_confirmation_rejected", &repo),
        recovered
    );

    let runtime = pool.get().await.unwrap();
    let privileges = runtime
        .query_one(
            "SELECT has_table_privilege(current_user,'hiroute.gateway_sync_sessions','SELECT'),
         has_schema_privilege(current_user,'hiroute','CREATE'),
         has_table_privilege(current_user,'hiroute.gateway_sync_sessions','UPDATE')",
            &[],
        )
        .await
        .unwrap();
    fixture.save("permissions.json", &json!({
        "database_role":"hiroute_runtime", "session_select":privileges.get::<_,bool>(0),
        "schema_create":privileges.get::<_,bool>(1), "session_update":privileges.get::<_,bool>(2),
        "kubernetes_requirement":"create tokenreviews.authentication.k8s.io (T09)",
        "kubernetes_pod_list_required":false
    }));
    assert!(privileges.get::<_, bool>(0));
    assert!(!privileges.get::<_, bool>(1));
    drop(runtime);
    drop(repo);
    pool.close();
    fixture.restart();
    let reopened = fixture.repository(WORKSPACE);
    assert_eq!(
        trace(&mut history, "database_and_management_reopen", &reopened),
        recovered
    );
    fixture.save(
        "state-trace.json",
        &json!({
            "scope":"PG component with explicit committed T07 session inputs",
            "contact_window_ms":WINDOW_MS, "states":history,
            "pending":"real T07/T09 management SyncConfig composition and cluster TokenReview"
        }),
    );
}
