use super::*;
use hiroute_management_storage::workspace_directory::{NodeAccess, PgWorkspaceDirectory};
use sha2::{Digest, Sha256};

fn directory_fixture() -> Fixture {
    let fixture = Fixture::load();
    fixture.control("start");
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    fixture
}

fn key(value: &str) -> (String, Vec<u8>) {
    let bytes = Sha256::digest(value.as_bytes()).to_vec();
    let id = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    (id, bytes)
}
fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_workspace_node_join_reuse_revoke_and_archive() {
    let fixture = directory_fixture();
    let ws = common::workspace();
    let other = common::workspace();
    let directory = PgWorkspaceDirectory::new(fixture.repository(ws.clone()));
    let created = directory
        .ensure_default_workspace(&ws, "Primary", 1)
        .unwrap();
    assert_eq!(
        directory
            .ensure_default_workspace(&ws, "Ignored", 2)
            .unwrap(),
        created
    );
    directory.create_workspace(&other, "Other", 3).unwrap();
    let (grant, secret) = directory.create_join_token(&ws).unwrap();
    assert_eq!(
        serde_json::to_value(&grant).unwrap(),
        json!({"grantId": grant.grant_id, "createdAtMs": grant.created_at_ms, "revoked": false})
    );
    let digest = hash(&secret);
    assert!(digest != secret.as_bytes());
    let (id, bytes) = key(ws.as_str());
    let runtime = fixture.runtime();
    let pool = runtime
        .block_on(PgPool::open(fixture.config("runtime")))
        .unwrap();
    let access = NodeAccess {
        workspace_id: ws.to_string(),
        generation: 1,
    };
    runtime.block_on(async {
        assert!(
            pool.enroll_node(&digest, &bytes, &id, Some(other.as_str()))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            pool.enroll_node(&[0; 32], &bytes, &id, None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            pool.enroll_node(&digest, &bytes, &id, Some(ws.as_str()))
                .await
                .unwrap(),
            Some(access.clone())
        );
        assert_eq!(
            pool.enroll_node(&digest, &bytes, &id, None).await.unwrap(),
            Some(access.clone())
        );
        assert_eq!(
            pool.authorize_node(&id, &bytes).await.unwrap(),
            Some(access.clone())
        );
        assert!(pool.authorize_node(&id, &[0; 32]).await.unwrap().is_none());
        let (second_id, second_key) = key(other.as_str());
        assert!(
            pool.enroll_node(&digest, &second_key, &second_id, None)
                .await
                .unwrap()
                .is_some()
        );
    });
    let overview = directory.list_cluster_overview().unwrap();
    let entry = overview
        .iter()
        .find(|entry| entry.workspace_id == ws.as_str())
        .unwrap();
    assert_eq!(entry.nodes.len(), 2);
    assert!(entry.nodes.iter().any(|node| node.node_id == id));
    assert!(
        entry
            .nodes
            .iter()
            .all(|node| node.grant_id == grant.grant_id)
    );
    assert!(!serde_json::to_string(entry).unwrap().contains(&secret));
    assert_eq!(
        directory.revoke_node(&other, &id).unwrap_err().code,
        PortErrorCode::NotFound
    );
    assert_eq!(
        directory
            .revoke_join_token(&other, &grant.grant_id)
            .unwrap_err()
            .code,
        PortErrorCode::NotFound
    );
    directory.revoke_join_token(&ws, &grant.grant_id).unwrap();
    directory.revoke_join_token(&ws, &grant.grant_id).unwrap();
    runtime.block_on(async {
        assert_eq!(
            pool.authorize_node(&id, &bytes).await.unwrap(),
            Some(access.clone())
        );
        assert!(
            pool.enroll_node(&digest, &bytes, &id, None)
                .await
                .unwrap()
                .is_none()
        );
    });
    directory.revoke_node(&ws, &id).unwrap();
    directory.revoke_node(&ws, &id).unwrap();
    let (_, retry) = directory.create_join_token(&ws).unwrap();
    runtime.block_on(async {
        assert!(pool.authorize_node(&id, &bytes).await.unwrap().is_none());
        assert!(
            pool.enroll_node(&hash(&retry), &bytes, &id, None)
                .await
                .unwrap()
                .is_none()
        );
    });
    let (permanent, reusable) = directory.create_join_token(&other).unwrap();
    // Age the grant beyond any former TTL without changing the host clock.
    fixture.operator_sql(&format!(
        "UPDATE hiroute.enterprise_node_join_grants SET created_at_ms=1 WHERE grant_id='{}';",
        permanent.grant_id
    ));
    let (other_id, other_key) = key(&format!("{other}-own-node"));
    runtime.block_on(async {
        // Reusing a grant cannot move another gateway's registered key.
        let (previous_id, previous_key) = key(other.as_str());
        assert!(
            pool.enroll_node(&hash(&reusable), &previous_key, &previous_id, None)
                .await
                .unwrap()
                .is_none()
        );

        assert!(
            pool.enroll_node(&hash(&reusable), &other_key, &other_id, None)
                .await
                .unwrap()
                .is_some()
        );
    });
    fixture.control("restart");
    let pool = runtime
        .block_on(PgPool::open(fixture.config("runtime")))
        .unwrap();
    runtime.block_on(async {
        assert!(
            pool.authorize_node(&other_id, &other_key)
                .await
                .unwrap()
                .is_some()
        );
    });
    runtime.block_on(async {
        let token_hash = hash(&reusable);
        // The previous maximum was 1,000 registrations per grant.
        for n in 0..1_001 {
            let (node_id, public_key) = key(&format!("{other}-{n}"));
            assert!(
                pool.enroll_node(&token_hash, &public_key, &node_id, None)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
    });
    let directory = PgWorkspaceDirectory::new(fixture.repository(other.clone()));
    let scope = directory
        .list_cluster_overview()
        .unwrap()
        .into_iter()
        .find(|entry| entry.workspace_id == other.as_str())
        .unwrap();
    assert_eq!(scope.nodes.len(), 1_002);
    assert_eq!(scope.grants.len(), 1);
    directory.archive_workspace(&other, 4).unwrap();
    assert_eq!(
        directory.create_join_token(&other).unwrap_err().code,
        PortErrorCode::Conflict
    );
    assert_eq!(
        directory
            .ensure_default_workspace(&other, "Do not revive", 5)
            .unwrap()
            .status
            .as_str(),
        "archived"
    );
    runtime.block_on(async {
        assert!(
            pool.authorize_node(&other_id, &other_key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            pool.enroll_node(&hash(&reusable), &other_key, &other_id, None)
                .await
                .unwrap()
                .is_none()
        );
    });
    let archived = directory
        .list_cluster_overview()
        .unwrap()
        .into_iter()
        .find(|entry| entry.workspace_id == other.as_str())
        .unwrap();
    assert!(archived.nodes.iter().all(|node| node.revoked));
    assert!(archived.grants.iter().all(|grant| grant.revoked));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_workspace_node_join_concurrency_allows_distinct_keys_and_replay() {
    let fixture = directory_fixture();
    let ws = common::workspace();
    let directory = PgWorkspaceDirectory::new(fixture.repository(ws.clone()));
    directory.create_workspace(&ws, "Concurrent", 1).unwrap();
    let (_, secret) = directory.create_join_token(&ws).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let handles = ["left", "right"].map(|name| {
        let config = fixture.config("runtime");
        let barrier = Arc::clone(&barrier);
        let secret = secret.clone();
        let seed = format!("{}-{name}", ws.as_str());
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let pool = runtime.block_on(PgPool::open(config)).unwrap();
            let (id, key) = key(&seed);
            barrier.wait();
            runtime
                .block_on(pool.enroll_node(&hash(&secret), &key, &id, None))
                .unwrap()
        })
    });
    let outcomes = handles.map(|handle| handle.join().unwrap());
    assert!(outcomes.iter().all(Option::is_some));
    let barrier = Arc::new(Barrier::new(2));
    let handles = [0, 1].map(|_| {
        let config = fixture.config("runtime");
        let barrier = Arc::clone(&barrier);
        let secret = secret.clone();
        let ws = ws.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let pool = runtime.block_on(PgPool::open(config)).unwrap();
            let (id, key) = key(ws.as_str());
            barrier.wait();
            runtime
                .block_on(pool.enroll_node(&hash(&secret), &key, &id, None))
                .unwrap()
        })
    });
    assert!(
        handles
            .map(|handle| handle.join().unwrap())
            .iter()
            .all(|result| result.is_some())
    );
    let entry = directory
        .list_cluster_overview()
        .unwrap()
        .into_iter()
        .find(|entry| entry.workspace_id == ws.as_str())
        .unwrap();
    assert_eq!(entry.nodes.len(), 3);
    assert_eq!(entry.grants.len(), 1);
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_workspace_node_join_archive_serializes_with_enrollment() {
    let fixture = directory_fixture();
    let ws = common::workspace();
    let directory = PgWorkspaceDirectory::new(fixture.repository(ws.clone()));
    directory.create_workspace(&ws, "Archive race", 1).unwrap();
    let (_, secret) = directory.create_join_token(&ws).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let archive_barrier = Arc::clone(&barrier);
    let archive_directory = directory.clone();
    let archive_ws = ws.clone();
    let archive = std::thread::spawn(move || {
        archive_barrier.wait();
        archive_directory.archive_workspace(&archive_ws, 2).unwrap()
    });
    let runtime = fixture.runtime();
    let pool = runtime
        .block_on(PgPool::open(fixture.config("runtime")))
        .unwrap();
    let (id, key) = key(ws.as_str());
    barrier.wait();
    runtime
        .block_on(pool.enroll_node(&hash(&secret), &key, &id, None))
        .unwrap();
    archive.join().unwrap();
    runtime.block_on(async {
        assert!(pool.authorize_node(&id, &key).await.unwrap().is_none());
        assert!(
            pool.enroll_node(&hash(&secret), &key, &id, None)
                .await
                .unwrap()
                .is_none()
        );
    });
    let entry = directory
        .list_cluster_overview()
        .unwrap()
        .into_iter()
        .find(|entry| entry.workspace_id == ws.as_str())
        .unwrap();
    assert!(entry.nodes.iter().all(|node| node.revoked));
    assert!(entry.grants.iter().all(|grant| grant.revoked));
}
