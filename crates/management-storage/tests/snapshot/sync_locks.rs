//! The complete SyncConfig transaction must share a configuration fence across
//! different nodes while preserving per-node replacement and writer exclusion.
use super::*;
use std::time::Duration;

async fn wait_for_lock_waiter(client: &tokio_postgres::Client, query: &str) -> bool {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = client
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                     WHERE application_name='hiroute-management' AND wait_event_type='Lock'
                       AND query LIKE $1)",
                    &[&query],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
fn real_pg_sync_pods_share_workspace_fence_and_keep_per_name_and_writer_exclusion() {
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
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    commit_initial_configuration(&repository, "sync-share-config", "sync-share-source");
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![91; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository, key).unwrap();
    store.initialize_workspace().unwrap();
    let publication = publication(&workspace, 1);
    let repository = store.control_repository();
    repository.prepare_publication(&publication, None).unwrap();
    repository
        .mark_publication_active(
            &workspace,
            publication.publication_revision,
            &publication.digest,
        )
        .unwrap();
    let version = publish(&store, 1000);
    let mut a = request(&workspace, "process-a");
    let mut b = request(&workspace, "process-b");
    b.instance.as_mut().unwrap().node_id = OTHER_NODE_ID.into();
    store.sync_reply(&a, NODE_ID, 1100, 500, 2).unwrap();
    store.sync_reply(&b, OTHER_NODE_ID, 1100, 500, 2).unwrap();
    a.confirmed_version = Some(version.clone());
    b.confirmed_version = Some(version);

    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let mut client = pool.get().await.unwrap();
        let observer = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        // This lock holder deliberately remains idle across bounded observation
        // windows. Scope its timeout to this test transaction, not the fixture.
        tx.batch_execute("SET LOCAL idle_in_transaction_session_timeout='10s'").await.unwrap();
        tx.query_one(
            "SELECT revision FROM hiroute.workspace_revision_heads WHERE workspace_id=$1 FOR SHARE",
            &[&workspace.as_str()],
        ).await.unwrap();
        let name = serde_json::to_string(&("hiroute", workspace.as_str(), "@hiroute-node", NODE_ID)).unwrap();
        tx.query_one("SELECT pg_advisory_xact_lock(hashtextextended($1,0))", &[&name]).await.unwrap();
        let owner = store.clone();
        let request_a = a.clone();
        let mut blocked = tokio::task::spawn_blocking(move || owner.sync_reply(&request_a, NODE_ID, 1200, 500, 2));
        let per_name_wait = wait_for_lock_waiter(&observer, "%pg_advisory_xact_lock(hashtextextended%") .await;
        let owner = store.clone();
        let request_b = b.clone();
        let mut parallel = tokio::task::spawn_blocking(move || owner.sync_reply(&request_b, OTHER_NODE_ID, 1200, 500, 2));
        let parallel_result = tokio::time::timeout(Duration::from_secs(2), &mut parallel).await;
        let same_node_still_waits = !blocked.is_finished();
        // Release before any assertion, including on the old exclusive-lock code.
        tx.rollback().await.unwrap();
        let a_reply = (&mut blocked).await.unwrap().unwrap();
        let b_reply = match parallel_result {
            Ok(result) => result.unwrap().unwrap(),
            Err(_) => {
                let _ = parallel.await;
                panic!("another node's SyncConfig waited for the shared workspace fence");
            }
        };
        assert!(per_name_wait && same_node_still_waits);
        assert!(matches!(a_reply.configuration, Some(Configuration::Unchanged(_))));
        assert!(matches!(b_reply.configuration, Some(Configuration::Unchanged(_))));

        // Configuration publication and epoch writers retain FOR UPDATE. Even
        // an Unchanged lease must wait for that transaction to finish.
        let tx = client.transaction().await.unwrap();
        // This lock holder deliberately remains idle across bounded observation
        // windows. Scope its timeout to this test transaction, not the fixture.
        tx.batch_execute("SET LOCAL idle_in_transaction_session_timeout='10s'").await.unwrap();
        tx.query_one(
            "SELECT revision FROM hiroute.workspace_revision_heads WHERE workspace_id=$1 FOR UPDATE",
            &[&workspace.as_str()],
        ).await.unwrap();
        let owner = store.clone();
        let mut blocked_writer = tokio::task::spawn_blocking(move || owner.sync_reply(&b, OTHER_NODE_ID, 1300, 500, 2));
        let writer_wait = wait_for_lock_waiter(&observer, "%workspace_revision_heads%FOR SHARE%").await;
        let writer_still_blocks = !blocked_writer.is_finished();
        tx.rollback().await.unwrap();
        let reply = (&mut blocked_writer).await.unwrap().unwrap();
        assert!(writer_wait && writer_still_blocks);
        assert!(matches!(reply.configuration, Some(Configuration::Unchanged(_))));
    });

    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        let mut client = pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        // This lock holder deliberately remains idle across bounded observation
        // windows. Scope its timeout to this test transaction, not the fixture.
        tx.batch_execute("SET LOCAL idle_in_transaction_session_timeout='10s'")
            .await
            .unwrap();
        tx.batch_execute("LOCK TABLE hiroute.gateway_bundle_materials IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        // A warm heartbeat should complete even when the full verification
        // query would block. Release the lock before joining a timed-out call.
        let mut heartbeat =
            tokio::task::spawn_blocking(move || store.sync_reply(&a, NODE_ID, 1400, 500, 2));
        let result = tokio::time::timeout(Duration::from_secs(2), &mut heartbeat).await;
        tx.rollback().await.unwrap();
        let reply = match result {
            Ok(reply) => reply.unwrap().unwrap(),
            Err(_) => {
                let _ = heartbeat.await;
                panic!("warm SyncConfig waited on the bundle material links");
            }
        };
        assert!(matches!(
            reply.configuration,
            Some(Configuration::Unchanged(_))
        ));
    });
}
