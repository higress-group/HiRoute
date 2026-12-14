//! Trusted T95 operator fixture: real PG source/material/price and query schema, no listener.
//! Plans are still published through the actual management console/IPC endpoints.
use hiroute_domain::*;
use hiroute_management_storage::{
    PgConfig, PgPool,
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use serde::Deserialize;
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};
#[allow(dead_code)]
#[path = "../tests/repository/common.rs"]
mod common;
#[derive(Deserialize)]
struct Config {
    mode: String,
    runtime: PathBuf,
    migrate: PathBuf,
    workspace: String,
    protection_key_file: PathBuf,
    provider_token_file: PathBuf,
    client_token_file: PathBuf,
    authority: String,
    port: u16,
    upstream_model: String,
    source_id: String,
    #[serde(default)]
    plan_id: Option<String>,
}
fn pg(path: &std::path::Path) -> PgConfig {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn apply(repository: &PgControlRepository, plan: TransactionPlanV1, key: &str) {
    let revisions = repository
        .current_revisions(repository.workspace())
        .unwrap();
    let mut operation =
        common::operation_from_plan(repository.workspace(), key, revisions.target, plan);
    operation.expected_revisions = revisions;
    let auth = common::authorize(repository, &operation, key);
    assert!(matches!(
        repository.begin_operation(&operation, &auth).unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(
            &operation.operation_id,
            repository.workspace(),
            operation.expected_revisions.target,
            operation.plan.control(),
        )
        .unwrap();
    repository.activate_control(&effect).unwrap();
    common::terminal(repository, &mut operation, OperationState::Succeeded);
}

fn source(
    store: &PgGatewaySnapshots,
    id: &str,
    generation: u64,
    before: Option<&ComputeManagementSourceV2>,
    config: &Config,
) -> ComputeManagementSourceV2 {
    let mut source = before.cloned().unwrap_or_else(|| common::source(id));
    if before.is_some() {
        source.revision += 1;
    }
    source.target.authority = config.authority.clone();
    source.target.port = config.port;
    source.target.request_path = "/v1/responses".into();
    source.models[0].upstream_model_id = config.upstream_model.clone();
    source.lineage_digest = CanonicalDigest::of_bytes(
        &serde_json::to_vec(&(
            &source.source_id,
            &source.target,
            &source.models[0].upstream_model_id,
        ))
        .unwrap(),
    );
    source.provenance = ComputeManagementProvenanceV2::UserConfigured {
        configuration_revision: 1,
        evidence_digest: source.lineage_digest.clone(),
    };
    source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let reference = CredentialRefV1::new(
        "key-t07",
        format!("source/{id}"),
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        generation,
    )
    .unwrap();
    let secret = ProtectedSecret::new(std::fs::read(&config.provider_token_file).unwrap()).unwrap();
    let fingerprint = store.credential_fingerprint(&secret).unwrap();
    source.credentials = vec![ComputeManagedCredentialV2 {
        key_id: "key-t07".into(),
        credential: reference.clone(),
        fingerprint: fingerprint.clone(),
        ordinal: 0,
        enabled: true,
    }];
    source.validate().unwrap();
    store
        .put_credential(&reference, &secret, before.map(|_| generation - 1), None)
        .unwrap();
    let old = CredentialRefV1::new(
        "key-t07",
        format!("source/{id}"),
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        generation - 1,
    )
    .unwrap();
    let mutation =
        SecretMutationV1::upsert(old, generation - 1, "slot/t07", Some(fingerprint)).unwrap();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(id.into()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    let network = NativeSourceNetworkRecordV1::initial(&source).unwrap();
    let plan = TransactionPlanV1::from_compute_management_planner(
        spec,
        before,
        source.clone(),
        vec![mutation],
    )
    .unwrap()
    .with_source_network(NativeNetworkMutationV1 {
        schema: NATIVE_NETWORK_MUTATION_SCHEMA_V1.into(),
        before: before.map(|source| NativeSourceNetworkRecordV1::initial(source).unwrap()),
        after: Some(network),
    })
    .unwrap();
    apply(
        store.control_repository(),
        plan,
        &format!("source-{generation}"),
    );
    source
}

fn price(
    repository: &PgControlRepository,
    source: &ComputeManagementSourceV2,
    before: Option<SourcePriceOverrideV1>,
    rate: u64,
) -> SourcePriceOverrideV1 {
    let target = PriceTargetV1 {
        workspace_id: repository.workspace().clone(),
        source_id: source.source_id.clone(),
        source_identity_digest: source.lineage_digest.clone(),
        model_identity: PriceModelIdentityV1::LocalModel(source.models[0].model_ref.clone()),
        currency: "USD".into(),
        valuation_kind: PriceValuationKindV1::UsageEstimate,
    };
    let after = SourcePriceOverrideV1 {
        target: target.clone(),
        revision: before.as_ref().map_or(1, |value| value.revision + 1),
        setting: SourcePriceSettingV1::Set {
            rates: TokenRatesV1::from_legacy(rate, rate * 2),
        },
    };
    let change = SourcePriceChangeV2 {
        schema: SOURCE_PRICE_CHANGE_SCHEMA_V2.into(),
        target,
        binding_id: source.models[0].binding_id.clone(),
        expected_binding_revision: 1,
        expected_source_revision: source.revision,
        before,
        after: after.clone(),
    };
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "prices.override.apply".into(),
        resource_id: Some(source.source_id.clone()),
        desired_state: serde_json::to_value(change).unwrap(),
    };
    apply(
        repository,
        TransactionPlanV1::from_source_price_planner(spec).unwrap(),
        &format!("price-{}", after.revision),
    );
    after
}

fn grant(repository: &PgControlRepository, config: &Config) {
    let before = repository
        .active_publication(repository.workspace())
        .unwrap()
        .unwrap();
    let publication = before.verify_current().unwrap();
    let selected = if let Some(id) = &config.plan_id {
        publication
            .plans
            .iter()
            .find(|p| p.agent_plan_id().as_str() == id)
            .unwrap()
    } else {
        assert_eq!(publication.plans.len(), 1);
        publication.plans.first().unwrap()
    };
    let plan_id = selected.agent_plan_id().clone();
    let selection = AgentModelSelectionV2::CodexDefault {
        native_model_mode: CodexNativeModelModeV2::PreserveAvailable,
        fixed_models: vec![],
        allowed_plan_ids: [plan_id.clone()].into(),
        default_selection: AgentModelDefaultSelectionV2::Plan { plan_id },
    };
    let grant = GatewayAccessGrantV1::new(
        "t07-access",
        before.publication_revision.get(),
        CanonicalDigest::of_bytes(&std::fs::read(&config.client_token_file).unwrap()),
        AgentIngressProtocolV1::Responses,
        AgentModelGrantV2::derive(
            AgentIngressProtocolV1::Responses,
            &selection,
            &publication,
            &BTreeMap::new(),
        )
        .unwrap(),
    )
    .unwrap();
    let next = publication
        .next_with_access_grant(
            GatewayPublicationRevision::new(before.publication_revision.get() + 1).unwrap(),
            grant,
        )
        .unwrap();
    let record =
        PublicationRecordV1::from_publication(repository.workspace().clone(), &next).unwrap();
    repository
        .prepare_publication(&record, Some(before.publication_revision))
        .unwrap();
    repository
        .mark_publication_active(
            repository.workspace(),
            record.publication_revision,
            &record.digest,
        )
        .unwrap();
}

fn main() {
    let config: Config = serde_json::from_slice(
        &std::fs::read(std::env::args_os().nth(1).expect("operator fixture config")).unwrap(),
    )
    .unwrap();
    let workspace = WorkspaceId::parse(config.workspace.clone()).unwrap();
    if config.mode == "prepare" {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let pool = PgPool::open(pg(&config.migrate)).await.unwrap();
            pool.bootstrap_control_repository("hiroute_runtime")
                .await
                .unwrap();
            pool.bootstrap_gateway_sync("hiroute_runtime")
                .await
                .unwrap();
            pool.install_tier1_schema().await.unwrap();
            pool.install_observation_query_schema().await.unwrap();
        });
    }
    let repository = PgControlRepository::open(pg(&config.runtime), workspace.clone()).unwrap();
    let key = SnapshotProtectionKey::read(&config.protection_key_file).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), key).unwrap();
    store.initialize_workspace().unwrap();
    if config.mode == "prepare" {
        let value = source(&store, &config.source_id, 1, None, &config);
        let price = price(&repository, &value, None, 1_000_000);
        println!(
            "{}",
            json!({"prepared":true,"workspace":workspace,"source_id":value.source_id,
            "binding_id":value.models[0].binding_id,"target":value.target,"price":price})
        );
    } else if config.mode == "grant" {
        grant(&repository, &config);
        println!(
            "{}",
            json!({"granted":true,"workspace":workspace,"head":repository.active_publication(&workspace).unwrap().map(|v|v.publication_revision.get())})
        );
    } else {
        panic!("unknown operator fixture mode");
    }
}
