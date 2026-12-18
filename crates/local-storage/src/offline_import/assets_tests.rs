use super::super::verification::ObservationVerifier;
use super::*;
use hiroute_observation::{DigestAuthority, LocalObservationStore};
use rusqlite::params;

fn fixture() -> (crate::TestTempDir, Connection, DigestAuthority) {
    let directory = crate::test_tempdir().unwrap();
    let authority = DigestAuthority::new([7; 32]);
    let observation = directory.path().join("observation");
    drop(LocalObservationStore::open(&observation, authority.clone()).unwrap());
    let connection = Connection::open(observation.join("activity.db")).unwrap();
    (directory, connection, authority)
}

fn managed_ref(connection: &Connection, ready: bool, state: &str, deadline: i64) -> String {
    connection
        .execute("INSERT INTO managed_text_scopes(scope) VALUES('scope')", [])
        .unwrap();
    connection
        .execute(
            "INSERT INTO managed_text_refs(id,scope,input_digest,created_ms,deadline_ms,state,chunk_count)
             VALUES('ref','scope','input',1,?1,?2,?3)",
            params![deadline, state, i64::from(ready)],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO managed_text_chunks(ref_id,ordinal,digest,size,ready)
             VALUES('ref',0,?1,4,?2)",
            params![format!("{:x}", Sha256::digest(b"body")), ready],
        )
        .unwrap();
    format!(
        "observation/conversation-content/blobs/managed-{:x}-0",
        Sha256::digest(b"ref")
    )
}

#[test]
fn inventory_and_stream_verify_managed_body_and_detect_same_size_tampering() {
    let (directory, connection, _authority) = fixture();
    let path = managed_ref(&connection, true, "complete", 100);
    std::fs::write(directory.path().join(&path), b"body").unwrap();
    let assets = collect_observation_assets(
        directory.path(),
        &connection,
        &ObservationVerifier,
        [7; 32],
        50,
    )
    .unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].availability, AssetAvailability::Present);
    let mut output = Vec::new();
    stream_asset(directory.path(), &assets[0], &mut output).unwrap();
    assert_eq!(output, b"body");
    std::fs::write(directory.path().join(path), b"evil").unwrap();
    assert!(stream_asset(directory.path(), &assets[0], &mut Vec::new()).is_err());
    assert!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [7; 32],
            50
        )
        .is_err()
    );
}

#[test]
fn absent_live_body_blocks_capture_and_deleted_body_retains_gc_journal() {
    let (directory, connection, _authority) = fixture();
    managed_ref(&connection, true, "complete", 100);
    assert!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [7; 32],
            50
        )
        .is_err()
    );
    connection
        .execute("UPDATE managed_text_refs SET state='deleted'", [])
        .unwrap();
    let assets = collect_observation_assets(
        directory.path(),
        &connection,
        &ObservationVerifier,
        [7; 32],
        50,
    )
    .unwrap();
    assert_eq!(assets[0].availability, AssetAvailability::PendingGc);
    assert_eq!(assets[0].sha256, None);
    assert!(stream_asset(directory.path(), &assets[0], &mut Vec::new()).is_err());
}

#[test]
fn fixed_capture_cutoff_preserves_expired_gc_and_pending_write_states() {
    let (directory, connection, _authority) = fixture();
    let path = managed_ref(&connection, false, "pending", 100);
    let absent = collect_observation_assets(
        directory.path(),
        &connection,
        &ObservationVerifier,
        [7; 32],
        50,
    )
    .unwrap();
    assert_eq!(absent[0].availability, AssetAvailability::PendingWrite);
    std::fs::write(directory.path().join(&path), b"bo").unwrap();
    let partial = collect_observation_assets(
        directory.path(),
        &connection,
        &ObservationVerifier,
        [7; 32],
        50,
    )
    .unwrap();
    assert_eq!(partial[0].byte_count, 2);
    assert_eq!(partial[0].availability, AssetAvailability::Present);
    connection
        .execute("UPDATE managed_text_chunks SET ready=1", [])
        .unwrap();
    connection
        .execute("UPDATE managed_text_refs SET chunk_count=1", [])
        .unwrap();
    assert!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [7; 32],
            50
        )
        .is_err()
    );
    std::fs::remove_file(directory.path().join(path)).unwrap();
    let expired = collect_observation_assets(
        directory.path(),
        &connection,
        &ObservationVerifier,
        [7; 32],
        100,
    )
    .unwrap();
    assert_eq!(expired[0].availability, AssetAvailability::PendingGc);
}

#[test]
fn producer_hmac_is_verified_before_publishing_blob_inventory() {
    let (directory, connection, _authority) = fixture();
    let relative = "conversation-content/blobs/blob";
    let expected = _authority.content_blob_digest("text/plain", b"body");
    std::fs::write(directory.path().join("observation").join(relative), b"body").unwrap();
    connection
        .execute(
            "INSERT INTO content_blobs_v2(workspace_id,blob_digest,object_path,byte_count,
             media_type,state,created_at_unix_nanos) VALUES('workspace',?1,?2,4,'text/plain','complete',1)",
            params![expected.as_str(), relative],
        )
        .unwrap();
    assert_eq!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [7; 32],
            50
        )
        .unwrap()
        .len(),
        1
    );
    assert!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [8; 32],
            50
        )
        .is_err()
    );
}

#[test]
fn a_chunk_already_unlinked_by_committed_capacity_retirement_remains_gc_only() {
    let (directory, connection, _authority) = fixture();
    connection.execute_batch("INSERT INTO content_instances_v2(workspace_id,content_id,message_instance_id,request_id,direction,fork_id,part_ordinal,content_kind,canonical_media_type,content_blob_digest,has_content_ref,accumulated_byte_count,state,created_at_unix_nanos) VALUES('workspace','content','message','retired','request_input','fork',0,'text','text/plain','',0,4,'aborted',1);
      INSERT INTO content_chunks_v2 VALUES('workspace','content',0,'conversation-content/staging/retired',0,4,'event');
      INSERT INTO observation_capacity_pending_v5 VALUES('workspace','retired','session',0);
      INSERT INTO observation_request_tombstones_v2 VALUES('workspace','retired',1);").unwrap();
    let assets = collect_observation_assets(
        directory.path(),
        &connection,
        &ObservationVerifier,
        [7; 32],
        50,
    )
    .unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].availability, AssetAvailability::PendingGc);
    assert!(assets[0].sha256.is_none());
    assert!(stream_asset(directory.path(), &assets[0], &mut Vec::new()).is_err());
    for mutation in [
        "DELETE FROM observation_request_tombstones_v2",
        "UPDATE observation_capacity_pending_v5 SET step=1",
        "INSERT INTO logical_requests(workspace_id,request_id,session_id,turn_id,started_at_ms) VALUES('workspace','retired','session','turn',1)",
    ] {
        connection.execute_batch("SAVEPOINT invalid").unwrap();
        connection.execute_batch(mutation).unwrap();
        assert!(
            collect_observation_assets(
                directory.path(),
                &connection,
                &ObservationVerifier,
                [7; 32],
                50
            )
            .is_err()
        );
        connection
            .execute_batch("ROLLBACK TO invalid; RELEASE invalid")
            .unwrap();
    }
}

#[test]
fn inline_progress_body_corruption_blocks_capture() {
    let (directory, connection, _authority) = fixture();
    connection
        .execute_batch(
            "INSERT INTO managed_text_scopes(scope) VALUES('scope');
             INSERT INTO managed_text_progress(scope,created_ms,segment,head,end)
               VALUES('scope',1,0,0,4);
             INSERT INTO managed_text_progress_blocks(scope,segment,start,end,bytes,digest,order_seq)
               VALUES('scope',0,0,4,X'626f6479','wrong',0);",
        )
        .unwrap();
    assert!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [7; 32],
            50
        )
        .is_err()
    );
}

#[test]
fn locators_reject_escape_and_normalize_owned_absolute_paths() {
    let (directory, _, _) = fixture();
    let root = directory.path().join("observation");
    let owned = root.join("conversation-content/blobs/body");
    assert_eq!(
        content_locator(&root, owned.to_str().unwrap()).unwrap(),
        "observation/conversation-content/blobs/body"
    );
    for locator in [
        "../outside",
        "conversation-content/../../outside",
        "conversation-content/blobs/../body",
        "conversation-content/blobs/C:body",
    ] {
        assert!(content_locator(&root, locator).is_err());
    }
    #[cfg(windows)]
    assert_eq!(
        content_locator(&root, r"conversation-content\blobs\body").unwrap(),
        "observation/conversation-content/blobs/body"
    );
    #[cfg(unix)]
    assert!(content_locator(&root, r"conversation-content\blobs\body").is_err());
}

#[cfg(unix)]
#[test]
fn linked_body_is_rejected_without_reading_the_external_target() {
    let (directory, connection, _authority) = fixture();
    let path = managed_ref(&connection, true, "complete", 100);
    let outside = directory.path().join("outside");
    std::fs::write(&outside, b"body").unwrap();
    std::os::unix::fs::symlink(&outside, directory.path().join(path)).unwrap();
    assert!(
        collect_observation_assets(
            directory.path(),
            &connection,
            &ObservationVerifier,
            [7; 32],
            50
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn producer_root_alias_is_resolved_without_following_object_links() {
    let (directory, _, _) = fixture();
    let aliases = crate::test_tempdir().unwrap();
    let alias = aliases.path().join("source");
    std::os::unix::fs::symlink(directory.path(), &alias).unwrap();
    let locator = alias.join("observation/conversation-content/blobs/body");
    assert_eq!(
        content_locator(
            &directory.path().join("observation"),
            locator.to_str().unwrap()
        )
        .unwrap(),
        "observation/conversation-content/blobs/body"
    );
}

#[test]
fn control_inventory_accepts_absent_owned_directories_without_creating_them() {
    let directory = crate::test_tempdir().unwrap();
    let _stores = crate::LocalStorageSet::open_for_daemon_startup(directory.path()).unwrap();
    let inventory =
        collect_control_assets(directory.path(), &directory.path().join("live/control.db"))
            .unwrap();
    assert!(inventory.assets.is_empty());
    assert_eq!(inventory.restore_key_id, None);
    assert!(!directory.path().join("managed-artifacts").exists());
    assert!(!directory.path().join("artifact-restores").exists());
}

#[test]
fn control_inventory_preserves_owned_files_and_reports_only_key_fingerprint() {
    let directory = crate::test_tempdir().unwrap();
    let stores = crate::LocalStorageSet::open_for_daemon_startup(directory.path()).unwrap();
    let artifacts = stores
        .open_managed_artifacts(
            directory.path().join("managed-artifacts"),
            directory.path().join("artifact-restores"),
        )
        .unwrap();
    drop(artifacts);
    std::fs::write(
        directory.path().join("managed-artifacts/current"),
        b"private publication bytes",
    )
    .unwrap();
    // An optional old marker is copied intact and is not migrated on source read.
    std::fs::write(
        directory.path().join("artifact-restores/old.json"),
        b"old marker",
    )
    .unwrap();
    std::fs::write(
        directory.path().join("artifact-restores/old.before"),
        b"ciphertext",
    )
    .unwrap();
    let inventory =
        collect_control_assets(directory.path(), &directory.path().join("live/control.db"))
            .unwrap();
    assert_eq!(inventory.assets.len(), 4);
    assert!(inventory.restore_key_id.is_some());
    let paths = inventory
        .assets
        .iter()
        .map(|asset| asset.relative_path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        vec![
            "artifact-restores/.restore-key",
            "artifact-restores/old.before",
            "artifact-restores/old.json",
            "managed-artifacts/current",
        ]
    );
    let encoded = serde_json::to_string(&inventory).unwrap();
    assert!(!encoded.contains("private publication bytes"));
    let asset = inventory.assets.last().unwrap();
    let mut bytes = Vec::new();
    stream_asset(directory.path(), asset, &mut bytes).unwrap();
    assert_eq!(bytes, b"private publication bytes");
    std::fs::remove_file(directory.path().join("artifact-restores/.restore-key")).unwrap();
    assert!(matches!(
        collect_control_assets(directory.path(), &directory.path().join("live/control.db")),
        Err(LocalStorageError::Locked)
    ));
}

#[cfg(unix)]
#[test]
fn control_inventory_rejects_linked_owned_directory() {
    let directory = crate::test_tempdir().unwrap();
    let _stores = crate::LocalStorageSet::open_for_daemon_startup(directory.path()).unwrap();
    let outside = crate::test_tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), directory.path().join("managed-artifacts")).unwrap();
    assert!(
        collect_control_assets(directory.path(), &directory.path().join("live/control.db"))
            .is_err()
    );
}
