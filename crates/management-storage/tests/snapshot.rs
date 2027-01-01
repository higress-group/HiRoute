//! Real-PG repository vectors. Full management/source/Gateway assembly is a
//! separate product scenario; these vectors never establish that by fixtures alone.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use common::Fixture;
use hiroute_application::prices::PriceSnapshot;
use hiroute_control_protocol::{
    bundles::manifest_sha256,
    snapshots::{NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, NativeNetworkComponentV1, PricingSnapshotV1},
    v1::{self, sync_config_response::Configuration},
};
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use serde_json::json;
use sha2::{Digest, Sha256};

const NODE_ID: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const OTHER_NODE_ID: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const PEER_NODE_ID: &str = "3333333333333333333333333333333333333333333333333333333333333333";

// A publishable wire price generation needs a committed configuration revision.
// Opening a repository alone creates no head; use real capability admission,
// control stage/activation and terminal finalization for every fresh fixture.
fn commit_initial_configuration(
    repository: &hiroute_management_storage::repository::PgControlRepository,
    key: &str,
    source_id: &str,
) {
    let workspace = repository.workspace();
    let mut configuration = common::operation(workspace, key, 0, None, common::source(source_id));
    let authorization = common::authorize(repository, &configuration, key);
    assert!(matches!(
        repository
            .begin_operation(&configuration, &authorization)
            .unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(
            &configuration.operation_id,
            workspace,
            0,
            configuration.plan.control(),
        )
        .unwrap();
    repository.activate_control(&effect).unwrap();
    common::terminal(repository, &mut configuration, OperationState::Succeeded);
    assert_eq!(repository.current_revisions(workspace).unwrap().target, 1);
}

fn publication(workspace: &WorkspaceId, revision: u64) -> PublicationRecordV1 {
    PublicationRecordV1::from_publication(
        workspace.clone(),
        &GatewayPublicationV1::new(
            workspace.clone(),
            GatewayPublicationRevision::new(revision).unwrap(),
            AliasRegistryV1::default(),
            vec![],
        )
        .unwrap(),
    )
    .unwrap()
}

fn publish(store: &PgGatewaySnapshots, now: u64) -> v1::BundleVersion {
    publish_with_credentials(store, now, vec![]).unwrap()
}

fn publish_with_credentials(
    store: &PgGatewaySnapshots,
    now: u64,
    credentials: Vec<v1::CredentialLease>,
) -> PortResult<v1::BundleVersion> {
    let context = store.current_context().unwrap();
    let workspace = store.workspace();
    let payload =
        serde_json::to_vec(context.publication.gateway_snapshot().unwrap().as_ref()).unwrap();
    let prices = PriceSnapshot::build(context.stamp.configuration.target, vec![], vec![]).unwrap();
    let mut manifest = v1::BundleManifest {
        version: Some(v1::BundleVersion {
            workspace_id: workspace.to_string(),
            control_epoch: context.stamp.control_epoch.clone(),
            bundle_revision: context.stamp.active_bundle_revision.unwrap_or(0) + 1,
            bundle_sha256: vec![],
        }),
        validity: Some(v1::Validity {
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + 1000,
        }),
        publication: Some(v1::SnapshotComponent {
            schema_version: GATEWAY_SNAPSHOT_SCHEMA_V3.into(),
            sha256: Sha256::digest(&payload).to_vec(),
            payload,
        }),
        pricing: Some(
            PricingSnapshotV1::from_snapshot(workspace.clone(), &prices)
                .unwrap()
                .encode()
                .unwrap(),
        ),
        native_network: Some(
            NativeNetworkComponentV1 {
                schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
                workspace_id: workspace.clone(),
                sources: vec![],
            }
            .encode()
            .unwrap(),
        ),
        write_hmac_key: Some(v1::HmacKey {
            key_epoch: context.stamp.key_epoch,
            key: store
                .hmac_material(context.stamp.key_epoch)
                .unwrap()
                .expose()
                .to_vec(),
            validity: Some(v1::Validity {
                issued_at_unix_ms: now,
                expires_at_unix_ms: now + 100_000,
            }),
        }),
        managed_content_capture_enabled: context.stamp.content_capture_enabled.then_some(true),
        managed_upstream_capture_enabled: context.stamp.upstream_capture_enabled.then_some(true),
        upstream_capture_limits: context.stamp.upstream_capture_limits.to_wire(),
        credentials,
        ..Default::default()
    };
    manifest.version.as_mut().unwrap().bundle_sha256 = manifest_sha256(&manifest).to_vec();
    store.publish_bundle(&context.stamp, &manifest)
}

fn request(workspace: &WorkspaceId, process: &str) -> v1::SyncConfigRequest {
    v1::SyncConfigRequest {
        workspace_id: workspace.to_string(),
        instance: Some(v1::InstanceIdentity {
            node_id: NODE_ID.into(),
            process_epoch: process.into(),
        }),
        ..Default::default()
    }
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture"]
fn real_pg_frozen_bundle_process_ack_paging_outage_and_corruption() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        assert!(
            PgPool::open(fixture.config("runtime"))
                .await
                .unwrap()
                .bootstrap_gateway_sync("hiroute_runtime")
                .await
                .is_err()
        );
    });
    let workspace = WorkspaceId::parse("t07/repository").unwrap();
    let repository = fixture.repository(workspace.clone());
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let absent = pool.gateway_epoch("uninitialized-workspace").await.unwrap();
        assert_eq!(absent.workspace_id, "uninitialized-workspace");
        assert_eq!(absent.control_epoch, None);
        assert!(!absent.recovery_ready);
    });
    let protection =
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![19; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), protection.clone()).unwrap();
    let epoch = store.initialize_workspace().unwrap();
    assert_eq!(store.initialize_workspace().unwrap(), epoch);
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let current = pool.gateway_epoch(workspace.as_str()).await.unwrap();
        assert_eq!(current.control_epoch.as_deref(), Some(epoch.as_str()));
        assert!(current.recovery_ready);
        let missing = pool.gateway_epoch("uninitialized-workspace").await.unwrap();
        assert_eq!(missing.control_epoch, None);
        assert!(!missing.recovery_ready);
        assert!(pool.gateway_epoch("").await.is_err());
        let owner = PgPool::open(fixture.config("migrate")).await.unwrap();
        assert!(owner.gateway_epoch(workspace.as_str()).await.is_err());
    });
    let wrong = PgGatewaySnapshots::open(
        repository.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![20; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    assert!(wrong.initialize_workspace().is_err());
    fixture.operator_sql("UPDATE hiroute.workspace_revision_heads SET revision=1 WHERE workspace_id='t07/repository';");
    let secret = ProtectedSecret::new(b"t07-controlled-provider-material".to_vec()).unwrap();
    let reference = CredentialRefV1::new(
        "key-one",
        "source/source-one",
        "hirouted",
        "provider-auth",
        ["target/one".into()],
        1,
    )
    .unwrap();
    let cap = 100_000;
    store
        .put_credential(&reference, &secret, None, Some(cap))
        .unwrap();
    store
        .put_credential(&reference, &secret, None, Some(cap))
        .unwrap();
    assert!(
        store
            .credential_material(&reference)
            .unwrap()
            .secret
            .expose()
            == secret.expose()
    );
    let first = publication(&workspace, 1);
    repository.prepare_publication(&first, None).unwrap();
    assert!(store.current_context().is_err());
    repository
        .mark_publication_active(&workspace, first.publication_revision, &first.digest)
        .unwrap();
    let second_reference = CredentialRefV1::new(
        "key-two",
        "source/source-one",
        "hirouted",
        "provider-auth",
        ["target/one".into()],
        u64::MAX,
    )
    .unwrap();
    let lease = |reference: &CredentialRefV1, authorization_value| v1::CredentialLease {
        key_id: reference.credential_id().into(),
        generation: reference.generation(),
        authorization_value,
        validity: Some(v1::Validity {
            issued_at_unix_ms: 1000,
            expires_at_unix_ms: cap,
        }),
        ..Default::default()
    };
    // Wire order differs from verification order. The later missing row must
    // not mask an earlier material, validity, revocation or AAD error.
    let mut leases = vec![
        lease(&second_reference, secret.expose().to_vec()),
        lease(&reference, b"incorrect-material".to_vec()),
    ];
    let failure = |leases: &[v1::CredentialLease]| {
        publish_with_credentials(&store, 1000, leases.to_vec())
            .err()
            .expect("invalid material must prevent publication")
    };
    assert_eq!(
        failure(&leases),
        PortError::new(
            PortErrorCode::InvalidData,
            "snapshot.bundle.credential_material"
        )
    );
    leases[1].authorization_value = [b"Bearer ".as_slice(), secret.expose()].concat();
    leases[1].validity.as_mut().unwrap().expires_at_unix_ms = cap + 1;
    assert_eq!(
        failure(&leases),
        PortError::new(
            PortErrorCode::InvalidData,
            "snapshot.bundle.credential_validity"
        )
    );
    leases[1].validity.as_mut().unwrap().expires_at_unix_ms = cap;
    fixture.operator_sql("UPDATE hiroute.gateway_protected_materials SET reference_json=reference_json||'x', revoked=true WHERE workspace_id='t07/repository' AND kind='provider' AND material_id='key-one';");
    assert_eq!(
        failure(&leases),
        PortError::new(
            PortErrorCode::Unavailable,
            "snapshot.bundle.material_revoked"
        )
    );
    fixture.operator_sql("UPDATE hiroute.gateway_protected_materials SET revoked=false WHERE workspace_id='t07/repository' AND kind='provider' AND material_id='key-one';");
    assert_eq!(
        failure(&leases),
        PortError::new(PortErrorCode::Crypto, "snapshot.protected_material")
    );
    fixture.operator_sql("UPDATE hiroute.gateway_protected_materials SET reference_json=left(reference_json,-1) WHERE workspace_id='t07/repository' AND kind='provider' AND material_id='key-one';");
    assert_eq!(
        failure(&leases),
        PortError::new(
            PortErrorCode::Unavailable,
            "snapshot.bundle.material_missing"
        )
    );
    store
        .put_credential(&second_reference, &secret, None, Some(cap))
        .unwrap();
    let version = publish_with_credentials(&store, 1000, leases).unwrap();
    // Admission runs before the write transaction, including for direct PG callers.
    {
        let active = store.active_bundle().unwrap().unwrap();
        let mut oversized = active.manifest;
        oversized.version.as_mut().unwrap().bundle_revision += 1;
        oversized.publication.as_mut().unwrap().payload.resize(
            hiroute_control_protocol::bundles::MAX_CONTROL_RESPONSE_BYTES,
            0,
        );
        let error = store
            .publish_bundle(&active.current_stamp, &oversized)
            .err()
            .expect("oversized candidate must not replace the active version");
        assert_eq!(error.context, PgGatewaySnapshots::RESPONSE_TOO_LARGE);
        let retained = store.active_bundle().unwrap().unwrap();
        assert!(retained.manifest.version.as_ref() == Some(&version));
    }
    let mut req = request(&workspace, "process-1");
    req.confirmed_version = Some(version.clone());
    let initial = store.sync_reply(&req, NODE_ID, 1500, 2000, 2).unwrap();
    assert!(matches!(
        initial.configuration,
        Some(Configuration::FullBundle(_))
    ));
    let unchanged = store.sync_reply(&req, NODE_ID, 2000, 2000, 2).unwrap();
    assert!(matches!(
        unchanged.configuration,
        Some(Configuration::Unchanged(_))
    ));
    let mut next = request(&workspace, "process-2");
    next.confirmed_version = Some(version.clone());
    assert!(matches!(
        store
            .sync_reply(&next, NODE_ID, 2100, 2000, 2)
            .unwrap()
            .configuration,
        Some(Configuration::FullBundle(_))
    ));
    assert!(store.sync_reply(&req, NODE_ID, 2200, 2000, 2).is_err());
    for n in 1..=5 {
        let cursor = store
            .append_deletion(&epoch, &format!("session-{n}"), 1, &format!("deletion-{n}"))
            .unwrap();
        assert_eq!(cursor.sequence, n);
        assert_eq!(
            store
                .append_deletion(&epoch, &format!("session-{n}"), 1, &format!("deletion-{n}"))
                .unwrap()
                .sequence,
            n
        );
    }
    let first_page = store
        .sync_reply(&next, NODE_ID, 2300, 2000, 2)
        .unwrap()
        .deletions
        .unwrap();
    assert_eq!(
        first_page
            .barriers
            .iter()
            .map(|b| b.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(first_page.has_more);
    next.deletion_cursor = first_page.next;
    next.cleared_through = Some(v1::DeletionCursor {
        control_epoch: epoch.clone(),
        sequence: 5,
    });
    assert!(store.sync_reply(&next, NODE_ID, 2400, 2000, 2).is_err());
    next.cleared_through = Some(v1::DeletionCursor {
        control_epoch: epoch.clone(),
        sequence: 2,
    });
    let second_page = store
        .sync_reply(&next, NODE_ID, 2500, 2000, 2)
        .unwrap()
        .deletions
        .unwrap();
    assert_eq!(
        second_page
            .barriers
            .iter()
            .map(|b| b.sequence)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    next.deletion_cursor = second_page.next.clone();
    next.cleared_through = second_page.next;
    let third_page = store
        .sync_reply(&next, NODE_ID, 2600, 2000, 2)
        .unwrap()
        .deletions
        .unwrap();
    assert_eq!(third_page.barriers[0].sequence, 5);
    assert!(!third_page.has_more);
    next.deletion_cursor = third_page.next.clone();
    next.cleared_through = third_page.next;
    assert!(
        store
            .sync_reply(&next, NODE_ID, 2700, 2000, 2)
            .unwrap()
            .deletions
            .unwrap()
            .barriers
            .is_empty()
    );
    store
        .compact_deletions_through(&v1::DeletionCursor {
            control_epoch: epoch.clone(),
            sequence: 3,
        })
        .unwrap();
    next.deletion_cursor = Some(v1::DeletionCursor {
        control_epoch: epoch.clone(),
        sequence: 1,
    });
    next.cleared_through = None;
    let reset = store
        .sync_reply(&next, NODE_ID, 2800, 2000, 2)
        .unwrap()
        .deletions
        .unwrap();
    assert!(reset.reset_required);
    assert_eq!(reset.next.as_ref().unwrap().sequence, 5);
    next.deletion_cursor = reset.next;
    next.cleared_through = Some(v1::DeletionCursor {
        control_epoch: "old-control".into(),
        sequence: 500,
    });
    assert!(
        store
            .sync_reply(&next, NODE_ID, 2900, 2000, 2)
            .unwrap()
            .deletions
            .unwrap()
            .reset_required
    );
    next.cleared_through = next.deletion_cursor.clone();
    assert!(
        !store
            .sync_reply(&next, NODE_ID, 3000, 2000, 2)
            .unwrap()
            .deletions
            .unwrap()
            .reset_required
    );
    let second = publication(&workspace, 2);
    repository
        .prepare_publication(&second, Some(first.publication_revision))
        .unwrap();
    assert_eq!(
        store
            .active_bundle()
            .unwrap()
            .unwrap()
            .manifest
            .version
            .unwrap()
            .bundle_revision,
        1
    );
    repository
        .mark_publication_active(&workspace, second.publication_revision, &second.digest)
        .unwrap();
    assert!(store.active_bundle().unwrap().is_none());
    assert!(store.sync_reply(&next, NODE_ID, 3100, 2000, 2).is_err());
    let version2 = publish(&store, 3200);
    assert_eq!(version2.bundle_revision, 2);
    assert!(matches!(
        store
            .sync_reply(&next, NODE_ID, 3300, 2000, 2)
            .unwrap()
            .configuration,
        Some(Configuration::FullBundle(_))
    ));
    next.confirmed_version = Some(version2);
    assert!(matches!(
        store
            .sync_reply(&next, NODE_ID, 3400, 2000, 2)
            .unwrap()
            .configuration,
        Some(Configuration::Unchanged(_))
    ));
    fixture.control("stop");
    assert!(store.sync_reply(&next, NODE_ID, 3500, 2000, 2).is_err());
    fixture.control("start");
    assert_eq!(store.initialize_workspace().unwrap(), epoch);
    assert!(store.sync_reply(&next, NODE_ID, 3600, 2000, 2).is_ok());
    fixture.operator_sql("UPDATE hiroute.gateway_bundle_versions SET ciphertext=set_byte(ciphertext,0,(get_byte(ciphertext,0)+1)%256) WHERE workspace_id='t07/repository' AND bundle_revision=2;");
    assert!(store.active_bundle().is_err());
    assert!(store.sync_reply(&next, NODE_ID, 3700, 2000, 2).is_err());
    fixture.evidence("snapshot-repository.json",&json!({"status":"passed","scope":"real PG repository vectors; not full assembler/product acceptance","versions":[1,2],"first_process":"full","same_uid_new_process":"full","unchanged":"fresh PG only","deletion_pages":[[1,2],[3,4],[5]],"duplicate_ack":"idempotent","unoffered_ack":"refused","old_cursor":"reset","pg_outage":"no response/no TTL renewal","corruption":"preserved and refused","protection_key_replacement":"refused"}));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn unfinished_publication_finalization_fences_the_next_writer() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let source = common::source("finalization-source");
    let mut first = common::operation(&workspace, "finalization-first", 0, None, source.clone());
    let authorization = common::authorize(&repository, &first, "finalization-first");
    repository.begin_operation(&first, &authorization).unwrap();
    let effect = repository
        .apply_control(&first.operation_id, &workspace, 0, first.plan.control())
        .unwrap();
    repository.activate_control(&effect).unwrap();
    first.state = OperationState::Succeeded;
    repository.finish_operation(&mut first).unwrap();
    assert!(repository.operation_finalization_pending(&first).unwrap());
    let mut next_source = source.clone();
    next_source.revision = 2;
    next_source.display_name = "Next writer".into();
    let second = common::operation(
        &workspace,
        "finalization-second",
        1,
        Some(&source),
        next_source,
    );
    let authorization = common::authorize(&repository, &second, "finalization-second");
    assert_eq!(
        repository
            .begin_operation(&second, &authorization)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    repository.complete_operation_finalization(&first).unwrap();
    assert!(matches!(
        repository.begin_operation(&second, &authorization).unwrap(),
        BeginOperationOutcome::Created
    ));
    let mut second = second;
    common::terminal(&repository, &mut second, OperationState::RolledBack);
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn managed_content_capture_revisions_invalidate_the_active_bundle() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = WorkspaceId::parse("t07/content-capture-policy").unwrap();
    let repository = fixture.repository(workspace.clone());
    let store = PgGatewaySnapshots::open(
        repository.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![21; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let default = repository.content_capture_policy().unwrap();
    assert!(!default.enabled);
    assert_eq!(default.revision, 0);
    assert!(repository.set_content_capture_policy(0, true).is_err());
    store.initialize_workspace().unwrap();
    commit_initial_configuration(&repository, "capture-configuration", "capture-source");
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    assert_eq!(
        repository.set_content_capture_policy(0, false).unwrap(),
        default
    );
    let old = publish(&store, 1_000);
    let mut req = request(&workspace, "capture-policy");
    store.sync_reply(&req, NODE_ID, 1_100, 2_000, 2).unwrap();
    req.confirmed_version = Some(old);
    let enabled = repository.set_content_capture_policy(0, true).unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.revision, 1);
    assert_eq!(
        repository.set_content_capture_policy(0, true).unwrap(),
        enabled
    );
    assert_eq!(
        repository
            .set_content_capture_policy(0, false)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert!(store.sync_reply(&req, NODE_ID, 1_200, 2_000, 2).is_err());

    let version = publish(&store, 1_300);
    let on = store.sync_reply(&req, NODE_ID, 1_400, 2_000, 2).unwrap();
    let Some(Configuration::FullBundle(manifest)) = on.configuration else {
        panic!("policy change must produce a full manifest");
    };
    assert_eq!(manifest.managed_content_capture_enabled, Some(true));
    req.confirmed_version = Some(version);
    let disabled = repository.set_content_capture_policy(1, false).unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.revision, 2);
    assert!(store.sync_reply(&req, NODE_ID, 1_500, 2_000, 2).is_err());
    publish(&store, 1_600);
    let off = store.sync_reply(&req, NODE_ID, 1_700, 2_000, 2).unwrap();
    let Some(Configuration::FullBundle(manifest)) = off.configuration else {
        panic!("policy change must produce a full manifest");
    };
    assert_eq!(manifest.managed_content_capture_enabled, None);
}

#[path = "snapshot/instance_registry.rs"]
mod instance_registry;

#[path = "snapshot/tier2_permissions.rs"]
mod tier2_permissions;

#[path = "snapshot/upstream_policy.rs"]
mod upstream_policy;

#[path = "snapshot/sync_locks.rs"]
mod sync_locks;

#[path = "snapshot/lease_storage.rs"]
mod lease_storage;
