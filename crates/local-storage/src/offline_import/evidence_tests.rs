use super::*;
use hiroute_domain::{AliasRegistryV1, GatewayPublicationRevision, WorkspaceId};
use rusqlite::params;

fn publication_fixture() -> GatewayPublicationV1 {
    serde_json::from_slice(include_bytes!(
        "../../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap()
}

fn secret_fixture() -> (Connection, CredentialRefV1) {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE secret_entries(credential_id TEXT,owner_scope TEXT,subject TEXT,
         purpose TEXT,allowed_destinations_json TEXT,generation INTEGER,
         ciphertext BLOB,nonce BLOB,kind TEXT,aad_schema TEXT);
         INSERT INTO secret_entries VALUES('credential/test','source/test','hirouted',
         'provider-auth','[\"destination/test\"]',7,zeroblob(16),zeroblob(12),'provider-api-key','hiroute.secret-entry/v2');
         CREATE TABLE secret_generation_heads(credential_id TEXT,generation INTEGER);
         INSERT INTO secret_generation_heads VALUES('credential/test',7);",
    )
    .unwrap();
    let reference = CredentialRefV1::new(
        "credential/test",
        "source/test",
        "hirouted",
        "provider-auth",
        ["destination/test".to_owned()],
        7,
    )
    .unwrap();
    (db, reference)
}

#[test]
fn credential_closure_checks_generation_scope_destinations_and_ciphertext_shape() {
    let (db, reference) = secret_fixture();
    exact_credential(&db, &reference).unwrap();
    for mutation in [
        "UPDATE secret_entries SET generation=8",
        "UPDATE secret_entries SET owner_scope='source/other'",
        "UPDATE secret_entries SET allowed_destinations_json='[]'",
        "UPDATE secret_entries SET ciphertext=X'00'",
        "UPDATE secret_entries SET nonce=X'00'",
        "DELETE FROM secret_entries",
    ] {
        db.execute_batch("SAVEPOINT corrupt").unwrap();
        db.execute_batch(mutation).unwrap();
        assert!(exact_credential(&db, &reference).is_err(), "{mutation}");
        db.execute_batch("ROLLBACK TO corrupt; RELEASE corrupt")
            .unwrap();
    }
}

#[test]
fn typed_classifier_records_require_header_secret_authority() {
    let (db, _) = secret_fixture();
    db.execute_batch(
        "UPDATE secret_entries SET purpose='http-header',allowed_destinations_json='[]'",
    )
    .unwrap();
    let service = DecisionServiceRecord::V1(hiroute_domain::DecisionServiceV1 {
        id: "decision/test".into(),
        revision: 1,
        name: "Test".into(),
        connection: hiroute_domain::DecisionConnectionV1::Custom {
            endpoint: "https://example.test/decision".into(),
            timeout_ms: 3000,
            auth_header: Some(ClassifierAuthHeaderV1 {
                name: "Authorization".into(),
                value_secret_ref: "credential/test".into(),
            }),
        },
    });
    let control = Connection::open_in_memory().unwrap();
    let mut ids = BTreeSet::new();
    service_credentials(&control, &db, "personal/default", &service, &mut ids).unwrap();
    assert_eq!(ids, BTreeSet::from(["credential/test".to_owned()]));
    db.execute_batch("UPDATE secret_entries SET purpose='provider-auth'")
        .unwrap();
    assert!(service_credentials(&control, &db, "personal/default", &service, &mut ids).is_err());
}

#[test]
fn retained_publication_bytes_and_head_digests_are_verified() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE gateway_publications(workspace_id TEXT,publication_revision INTEGER,
         digest TEXT,publication_bytes BLOB,state TEXT);
         CREATE TABLE publication_heads(workspace_id TEXT,generation INTEGER,
         active_revision INTEGER,lkg_revision INTEGER);
         CREATE TABLE publication_grant_proofs(workspace_id TEXT,publication_revision INTEGER,
         grant_id TEXT,generation INTEGER,material_sha256 TEXT);",
    )
    .unwrap();
    let publication = GatewayPublicationV1::new(
        WorkspaceId::default(),
        GatewayPublicationRevision::new(1).unwrap(),
        AliasRegistryV1::default(),
        Vec::new(),
    )
    .unwrap();
    let bytes = publication.canonical_bytes().unwrap();
    let digest = CanonicalDigest::of_bytes(&bytes).as_str().to_owned();
    db.execute(
        "INSERT INTO gateway_publications VALUES(?1,1,?2,?3,'active')",
        params![publication.workspace_id.as_str(), digest, bytes],
    )
    .unwrap();
    db.execute(
        "INSERT INTO publication_heads VALUES(?1,4,1,NULL)",
        [publication.workspace_id.as_str()],
    )
    .unwrap();
    let evidence = publications(&db, &db, &mut BTreeSet::new(), &mut BTreeSet::new()).unwrap();
    assert_eq!(evidence.count, 1);
    assert_eq!(
        evidence.heads[0].active_digest.as_deref(),
        Some(digest.as_str())
    );
    assert_eq!(evidence.heads[0].generation, 4);
    db.execute(
        "INSERT INTO publication_grant_proofs VALUES(?1,1,'forged',1,'forged')",
        [publication.workspace_id.as_str()],
    )
    .unwrap();
    assert!(publications(&db, &db, &mut BTreeSet::new(), &mut BTreeSet::new()).is_err());
    db.execute("DELETE FROM publication_grant_proofs", [])
        .unwrap();
    db.execute("UPDATE publication_heads SET active_revision=2", [])
        .unwrap();
    assert!(publications(&db, &db, &mut BTreeSet::new(), &mut BTreeSet::new()).is_err());
    db.execute("UPDATE publication_heads SET active_revision=1", [])
        .unwrap();
    db.execute(
        "UPDATE gateway_publications SET digest=?1",
        [CanonicalDigest::of_bytes(b"changed").as_str()],
    )
    .unwrap();
    assert!(publications(&db, &db, &mut BTreeSet::new(), &mut BTreeSet::new()).is_err());
}

#[test]
fn unauthenticated_and_cpa_candidates_keep_their_resolver_boundaries() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE compute_management_sources(workspace_id TEXT,source_json TEXT)")
        .unwrap();
    let mut candidate = publication_fixture().aliases[0].candidates[0].clone();
    candidate.connector_runtime = ConnectorRuntimeKind::BuiltinNative;
    candidate.credential_refs = vec!["credential/none/test".into()];
    for profile in &mut candidate.protocol_profiles {
        profile.connector.authentication =
            hiroute_domain::GatewayCriticalFactV1::Exact(GatewayAuthenticationSemanticsV1::None);
    }
    let mut ids = BTreeSet::new();
    let mut external = BTreeSet::new();
    candidate_credentials(
        &db,
        &db,
        "personal/default",
        &candidate,
        &mut ids,
        &mut external,
    )
    .unwrap();
    assert!(ids.is_empty());
    assert!(external.is_empty());
    candidate.connector_runtime = ConnectorRuntimeKind::CpaBridge;
    candidate.credential_refs = vec!["opaque/cpa-capability".into()];
    for profile in &mut candidate.protocol_profiles {
        profile.connector.authentication =
            hiroute_domain::GatewayCriticalFactV1::Exact(GatewayAuthenticationSemanticsV1::Bearer);
    }
    candidate_credentials(
        &db,
        &db,
        "personal/default",
        &candidate,
        &mut ids,
        &mut external,
    )
    .unwrap();
    assert!(ids.is_empty());
    assert!(
        external
            .iter()
            .all(|reference| reference.credential_ref == "opaque/cpa-capability")
    );
    assert!(!external.is_empty());
}

#[test]
fn unpublished_active_grants_require_a_pending_recovery_owner() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE agent_access_grant_heads(connection_id TEXT,active_version_generation INTEGER,owner_operation_id TEXT);
         CREATE TABLE agent_access_grant_versions(connection_id TEXT,generation INTEGER,grant_id TEXT,material_sha256 TEXT,scope_json TEXT);
         INSERT INTO agent_access_grant_heads VALUES('agent-connection/test',1,'pending-operation');",
    ).unwrap();
    let model_grant = publication_fixture().grants[0].model_grant.clone();
    let scope = AgentAccessGrantScopeV1::new("agent-connection/test", model_grant).unwrap();
    let material = CanonicalDigest::of_bytes(b"bearer").as_str().to_owned();
    db.execute("INSERT INTO agent_access_grant_versions VALUES('agent-connection/test',1,'grant/test',?1,?2)",
        params![material, serde_json::to_string(&scope).unwrap()]).unwrap();
    assert!(grant_heads(&db, &BTreeSet::new(), &[]).is_err());
    assert_eq!(
        grant_heads(&db, &BTreeSet::new(), &["pending-operation".into()]).unwrap(),
        vec!["grant/test"]
    );
    let publications = BTreeSet::from([(
        "grant/test".to_owned(),
        1,
        material,
        CanonicalDigest::of(scope.model_grant())
            .unwrap()
            .as_str()
            .to_owned(),
    )]);
    assert!(grant_heads(&db, &publications, &[]).unwrap().is_empty());
}

#[test]
fn inventory_preserves_completed_and_pending_rows_and_rejects_missing_tables() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE work(state TEXT); INSERT INTO work VALUES('done'),('pending');")
        .unwrap();
    let tables = inventory(&db, "control", &["work"]).unwrap();
    assert_eq!(tables[0].row_count, 2);
    assert!(inventory(&db, "control", &["missing"]).is_err());
}
