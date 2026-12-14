//! Source-written workspace isolation cases; native PG execution is deferred.
use super::*;
use crate::test_common as common;
use hiroute_local_storage::LocalStorageSet;
use hiroute_observation::{DigestAuthority, LocalObservationStore};
use std::time::{SystemTime, UNIX_EPOCH};

fn provider_source() -> (ComputeManagementSourceV2, CredentialRefV1, SecretMutationV1) {
    let mut source = common::source("provider-workspace-source");
    source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let credential = CredentialRefV1::new(
        "provider-workspace-key",
        format!("source/{}", source.source_id),
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        1,
    )
    .unwrap();
    source.credentials = vec![ComputeManagedCredentialV2 {
        key_id: credential.credential_id().into(),
        credential: credential.clone(),
        fingerprint: CanonicalDigest::of_bytes(b"source-keyed-fingerprint"),
        ordinal: 0,
        enabled: true,
    }];
    source.validate().unwrap();
    let before = CredentialRefV1::new(
        credential.credential_id(),
        credential.owner_scope(),
        credential.subject(),
        credential.purpose(),
        credential.allowed_destinations().iter().cloned(),
        0,
    )
    .unwrap();
    let mutation = SecretMutationV1::upsert(
        before,
        0,
        "provider-key",
        Some(source.credentials[0].fingerprint.clone()),
    )
    .unwrap();
    (source, credential, mutation)
}
fn plan(source: &ComputeManagementSourceV2, secrets: Vec<SecretMutationV1>) -> TransactionPlanV1 {
    TransactionPlanV1::from_compute_management_planner(
        ChangeSpecV1 {
            schema_version: CHANGE_SPEC_SCHEMA_V1,
            command_id: "compute.connection.apply".into(),
            resource_id: Some(source.source_id.clone()),
            desired_state: serde_json::json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
        },
        None,
        source.clone(),
        secrets,
    )
    .unwrap()
}

#[test]
fn source_secret_scope_never_becomes_an_implicit_workspace() {
    let (source, credential, _) = provider_source();
    assert!(ProviderWorkspaceClosure::new(&credential).finish().is_err());
    let mut closure = ProviderWorkspaceClosure::new(&credential);
    closure.source("workspace/one", &source).unwrap();
    assert_eq!(
        closure.finish().unwrap(),
        BTreeSet::from(["workspace/one".into()])
    );
    let mut closure = ProviderWorkspaceClosure::new(&credential);
    closure.source("workspace/one", &source).unwrap();
    closure.source("workspace/two", &source).unwrap();
    assert_eq!(
        closure.finish().unwrap(),
        BTreeSet::from(["workspace/one".into(), "workspace/two".into()])
    );
    let changed = CredentialRefV1::new(
        credential.credential_id(),
        "source/another",
        credential.subject(),
        credential.purpose(),
        credential.allowed_destinations().iter().cloned(),
        credential.generation(),
    )
    .unwrap();
    let mut closure = ProviderWorkspaceClosure::new(&changed);
    assert!(closure.source("workspace/one", &source).is_err());
}

#[test]
fn original_pending_secret_input_binds_only_its_exact_before_and_produced_reference() {
    let (source, credential, mutation) = provider_source();
    let workspace = WorkspaceId::parse("workspace/original-operation").unwrap();
    let operation = common::operation_from_plan(
        &workspace,
        "provider-pending",
        0,
        plan(&source, vec![mutation]),
    );
    let mut closure = ProviderWorkspaceClosure::new(&credential);
    closure.pending(&operation).unwrap();
    assert_eq!(
        closure.finish().unwrap(),
        BTreeSet::from([workspace.to_string()])
    );
    let changed = CredentialRefV1::new(
        credential.credential_id(),
        credential.owner_scope(),
        credential.subject(),
        credential.purpose(),
        ["destination/other".into()],
        credential.generation(),
    )
    .unwrap();
    let mut closure = ProviderWorkspaceClosure::new(&changed);
    assert!(closure.pending(&operation).is_err());
    let later = CredentialRefV1::new(
        credential.credential_id(),
        credential.owner_scope(),
        credential.subject(),
        credential.purpose(),
        credential.allowed_destinations().iter().cloned(),
        credential.generation() + 1,
    )
    .unwrap();
    let mut closure = ProviderWorkspaceClosure::new(&later);
    closure.pending(&operation).unwrap();
    assert!(closure.finish().is_err());
}

#[test]
fn publication_selectors_and_header_consumers_keep_their_original_authority() {
    let (_, credential, _) = provider_source();
    let publication: GatewayPublicationV1 = serde_json::from_slice(include_bytes!(
        "../../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap();
    let mut candidate = publication.aliases[0].candidates[0].clone();
    candidate.connector_runtime = ConnectorRuntimeKind::BuiltinNative;
    candidate.credential_refs = vec![credential.credential_id().into()];
    candidate.credential_destination_ref =
        credential.allowed_destinations().first().unwrap().clone();
    for profile in &mut candidate.protocol_profiles {
        profile.connector.authentication =
            GatewayCriticalFactV1::Exact(GatewayAuthenticationSemanticsV1::Bearer);
        if let Some(target) = &mut profile.native_target {
            target.credential_destination_ref = candidate.credential_destination_ref.clone();
        }
    }
    let mut closure = ProviderWorkspaceClosure::new(&credential);
    closure
        .candidate("workspace/published", &candidate, &[])
        .unwrap();
    assert_eq!(
        closure.finish().unwrap(),
        BTreeSet::from(["workspace/published".into()])
    );
    candidate.connector_runtime = ConnectorRuntimeKind::CpaBridge;
    let mut closure = ProviderWorkspaceClosure::new(&credential);
    closure
        .candidate("workspace/published", &candidate, &[])
        .unwrap();
    assert!(closure.finish().is_err());
    let header = CredentialRefV1::new(
        "header/credential",
        "workspace/header",
        "hirouted",
        "http-header",
        Vec::<String>::new(),
        1,
    )
    .unwrap();
    let intent = ClassifierAuthHeaderV1 {
        name: "Authorization".into(),
        value_secret_ref: header.credential_id().into(),
    };
    let mut closure = ProviderWorkspaceClosure::new(&header);
    closure.header("workspace/header", &intent).unwrap();
    assert_eq!(
        closure.finish().unwrap(),
        BTreeSet::from(["workspace/header".into()])
    );
    let mut closure = ProviderWorkspaceClosure::new(&header);
    assert!(closure.header("workspace/other", &intent).is_err());
}

#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn imports_provider_material_into_its_consumer_workspace_and_serves_the_original_reference() {
    let fixture = common::Fixture::load_native();
    let mut config = fixture.config("migrate");
    config.schema = format!(
        "t96_provider_scope_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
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
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("source");
    let scratch = temporary.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let stores = LocalStorageSet::open_for_daemon_startup(&root).unwrap();
    let workspace = WorkspaceId::parse("workspace/provider-consumer").unwrap();
    let other = WorkspaceId::parse("workspace/unrelated").unwrap();
    let (mut source_config, credential, _) = provider_source();
    let secret = ProtectedSecret::new(b"provider-workspace-secret".to_vec()).unwrap();
    let fingerprint = stores.secrets().fingerprint(&secret).unwrap();
    source_config.credentials[0].fingerprint = fingerprint.clone();
    let before = CredentialRefV1::new(
        credential.credential_id(),
        credential.owner_scope(),
        credential.subject(),
        credential.purpose(),
        credential.allowed_destinations().iter().cloned(),
        0,
    )
    .unwrap();
    let mutation =
        SecretMutationV1::upsert(before, 0, "provider-key", Some(fingerprint.clone())).unwrap();
    complete_source(
        &stores,
        &workspace,
        plan(&source_config, vec![mutation]),
        Some(&secret),
    );
    let unrelated = common::source("unrelated-without-provider-key");
    complete_source(&stores, &other, plan(&unrelated, vec![]), None);
    drop(stores);
    hiroute_platform::durable::write_private_new(&root.join("observation-hmac-key"), &[7; 32])
        .unwrap();
    drop(
        LocalObservationStore::open(root.join("observation"), DigestAuthority::new([7; 32]))
            .unwrap(),
    );
    let source =
        OfflineImportSource::open(&root, &scratch, 1_700_000_000_000, &ObservationVerifier)
            .unwrap();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap();
    let target = OfflineImportTarget::open(config.clone(), key.clone()).unwrap();
    target.stage(&source).unwrap();
    target.map_control(&source).unwrap();
    target.map_content(&source, &[7; 32]).unwrap();
    let mut db = target.runtime.block_on(target.pool.get()).unwrap();
    let tx = target.runtime.block_on(db.transaction()).unwrap();
    let rows = target.runtime.block_on(tx.query(&format!("SELECT workspace_id,reference_json FROM {}.gateway_protected_materials WHERE kind='provider'", target.quoted_schema()), &[])).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>(0), workspace.as_str());
    assert_eq!(
        serde_json::from_str::<CredentialRefV1>(&rows[0].get::<_, String>(1)).unwrap(),
        credential
    );
    // An otherwise valid row copied under an unrelated workspace is rejected,
    // including when no configuration/projection counts changed.
    target.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.gateway_protected_materials SELECT $1,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM {s}.gateway_protected_materials WHERE workspace_id=$2 AND kind='provider'", s=target.quoted_schema()), &[&other.as_str(), &workspace.as_str()])).unwrap();
    assert!(target.reconcile_credentials(&tx, &source).is_err());
    target.runtime.block_on(tx.rollback()).unwrap();
    let result = target.reconcile(&source, true).unwrap();
    assert!(result.ready, "{:?}", result.blockers);
    drop(target);
    let repository =
        crate::repository::PgControlRepository::open(config.clone(), workspace.clone()).unwrap();
    let snapshots = crate::snapshot::PgGatewaySnapshots::open(repository, key.clone()).unwrap();
    let actual = snapshots
        .configured_credential_material(&credential, &fingerprint)
        .unwrap();
    assert_eq!(actual.reference, credential);
    assert_eq!(actual.secret.expose(), secret.expose());
    let repository = crate::repository::PgControlRepository::open(config, other).unwrap();
    let snapshots = crate::snapshot::PgGatewaySnapshots::open(repository, key).unwrap();
    assert!(snapshots.credential_material(&credential).is_err());
}

fn complete_source(
    stores: &LocalStorageSet,
    workspace: &WorkspaceId,
    plan: TransactionPlanV1,
    secret: Option<&ProtectedSecret>,
) {
    let scope = IdempotencyScopeV1::new(
        "interactive-user",
        "ComputeManagementApply",
        "provider-scope",
    )
    .unwrap();
    let request = CanonicalDigest::of(plan.spec()).unwrap();
    let accepted = CanonicalDigest::of(plan.control()).unwrap();
    let mut operation = OperationV1::new(
        OperationId::derive(workspace, &scope, &request),
        workspace.clone(),
        scope,
        request,
        accepted,
        RevisionSetV1 {
            target: 0,
            dependencies: Default::default(),
        },
        plan,
    )
    .unwrap();
    stores.control().begin_local_operation(&operation).unwrap();
    let mut control = None;
    let mut secret_effect = None;
    for kind in OperationStepKind::ALL {
        operation.transition(kind.state()).unwrap();
        operation.step_mut(kind).status = OperationStepStatus::Started;
        operation.step_mut(kind).attempts += 1;
        stores.control().save_operation(&mut operation).unwrap();
        if kind == OperationStepKind::ApplySecrets
            && let Some(mutation) = operation.plan.secrets().first()
        {
            let effect = stores
                .secrets()
                .apply_secret(&operation.operation_id, mutation, secret)
                .unwrap();
            operation.step_mut(kind).effects.push(effect.clone());
            secret_effect = Some(effect);
        }
        if kind == OperationStepKind::MaterializeSources {
            let effect = stores
                .control()
                .apply_control(
                    &operation.operation_id,
                    workspace,
                    0,
                    operation.plan.control(),
                )
                .unwrap();
            operation.step_mut(kind).effects.push(effect.clone());
            control = Some(effect);
        }
        if kind == OperationStepKind::Activate {
            if let Some(effect) = &secret_effect {
                stores.secrets().activate_secret(effect).unwrap();
            }
            stores
                .control()
                .activate_control(control.as_ref().unwrap())
                .unwrap();
        }
        operation.step_mut(kind).status = OperationStepStatus::Applied;
        stores.control().save_operation(&mut operation).unwrap();
    }
    operation.transition(OperationState::Succeeded).unwrap();
    stores.control().finish_operation(&mut operation).unwrap();
    stores
        .control()
        .complete_operation_finalization(&operation)
        .unwrap();
}
