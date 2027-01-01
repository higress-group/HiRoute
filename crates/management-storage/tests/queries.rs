//! Production Operation/Control ports against an explicitly owned real PostgreSQL fixture.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use common::*;
use hiroute_domain::*;
use hiroute_management_storage::repository::PgControlRepository;
use serde_json::json;

#[path = "queries/common.rs"]
mod queries_support;
use queries_support::*;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_price_identity_cas_activation_compensation_and_read_ports() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    let workspace = workspace();
    let repository = fixture.repository(workspace.clone());
    let source = source("queries-source");
    let mut create = operation(&workspace, "queries-source-create", 0, None, source.clone());
    let effect = apply(&repository, &create);
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut create, OperationState::Succeeded);
    let target = PriceTargetV1 {
        workspace_id: workspace.clone(),
        source_id: source.source_id.clone(),
        source_identity_digest: source.lineage_digest.clone(),
        model_identity: PriceModelIdentityV1::LocalModel(source.models[0].model_ref.clone()),
        currency: "USD".into(),
        valuation_kind: PriceValuationKindV1::UsageEstimate,
    };
    let mut change = SourcePriceChangeV2 {
        schema: SOURCE_PRICE_CHANGE_SCHEMA_V2.into(),
        target: target.clone(),
        binding_id: source.models[0].binding_id.clone(),
        expected_binding_revision: 1,
        expected_source_revision: 1,
        before: None,
        after: SourcePriceOverrideV1 {
            target: target.clone(),
            revision: 1,
            setting: SourcePriceSettingV1::Set {
                rates: TokenRatesV1::from_legacy(1_200_001, 4_800_001),
            },
        },
    };
    let mut first = operation_from_plan(&workspace, "queries-price-first", 1, price_plan(&change));
    let effect = apply(&repository, &first);
    let read: &dyn SourcePriceReadPort = &repository;
    assert!(
        read.source_price_override(&target).unwrap().is_none(),
        "staging cannot expose the price"
    );
    repository.activate_control(&effect).unwrap();
    assert_eq!(
        read.source_price_override(&target).unwrap(),
        Some(change.after.clone())
    );
    assert_eq!(
        read.source_price_overrides(&workspace).unwrap(),
        vec![change.after.clone()]
    );
    assert_eq!(
        repository.compensate_control(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    assert!(read.source_price_override(&target).unwrap().is_none());
    terminal(&repository, &mut first, OperationState::RolledBack);
    // Rollback advances the workspace revision; the price override's own revision restarts at one.
    let mut second =
        operation_from_plan(&workspace, "queries-price-second", 3, price_plan(&change));
    let effect = apply(&repository, &second);
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut second, OperationState::Succeeded);
    change.before = Some(change.after.clone());
    change.after.revision = 2;
    change.after.setting = SourcePriceSettingV1::FollowCatalog;
    let mut third = operation_from_plan(&workspace, "queries-price-follow", 4, price_plan(&change));
    let effect = apply(&repository, &third);
    repository.activate_control(&effect).unwrap();
    assert_eq!(
        read.source_price_override(&target).unwrap(),
        Some(change.after.clone())
    );
    repository.compensate_control(&effect).unwrap();
    assert_eq!(read.source_price_override(&target).unwrap(), change.before);
    terminal(&repository, &mut third, OperationState::RolledBack);
    let mut stale = change.clone();
    stale.expected_source_revision = 2;
    let mut rejected = operation_from_plan(
        &workspace,
        "queries-price-stale-source",
        6,
        price_plan(&stale),
    );
    let permission = authorize(&repository, &rejected, "queries-price-stale-source");
    repository.begin_operation(&rejected, &permission).unwrap();
    assert_eq!(
        repository
            .apply_control(
                &rejected.operation_id,
                &workspace,
                6,
                rejected.plan.control()
            )
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(
        read.source_price_override(&target).unwrap(),
        change.before,
        "identity CAS rejection leaves the original price intact"
    );
    terminal(&repository, &mut rejected, OperationState::RolledBack);
    let mut race_change = change.clone();
    race_change.expected_source_revision = 1;
    let mut race = operation_from_plan(
        &workspace,
        "queries-price-activation-race",
        6,
        price_plan(&race_change),
    );
    let race_effect = apply(&repository, &race);
    let mut raced_source = source.clone();
    raced_source.revision = 2;
    // Inject an external identity race after staging, then invoke the production activation.
    fixture.runtime().block_on(async {
        let pool = hiroute_management_storage::PgPool::open(fixture.config("runtime")).await.unwrap();
        let client = pool.get().await.unwrap();
        client.execute("UPDATE hiroute.compute_management_sources SET revision=$3,source_json=$4,source_digest=$5 WHERE workspace_id=$1 AND source_id=$2", &[&workspace.as_str(),&source.source_id,&2_i64,&serde_json::to_string(&raced_source).unwrap(),&CanonicalDigest::of(&raced_source).unwrap().as_str()]).await.unwrap();
    });
    assert_eq!(
        repository.activate_control(&race_effect).unwrap_err().code,
        PortErrorCode::Conflict
    );
    assert_eq!(read.source_price_override(&target).unwrap(), change.before);
    fixture.runtime().block_on(async {
        let pool = hiroute_management_storage::PgPool::open(fixture.config("runtime")).await.unwrap();
        let client = pool.get().await.unwrap();
        client.execute("UPDATE hiroute.compute_management_sources SET revision=$3,source_json=$4,source_digest=$5 WHERE workspace_id=$1 AND source_id=$2", &[&workspace.as_str(),&source.source_id,&1_i64,&serde_json::to_string(&source).unwrap(),&CanonicalDigest::of(&source).unwrap().as_str()]).await.unwrap();
    });
    terminal(&repository, &mut race, OperationState::RolledBack);
    let mut missing = race_change.clone();
    missing.target.source_id = "queries-source-missing".into();
    missing.before = None;
    missing.after.target = missing.target.clone();
    missing.after.revision = 1;
    let mut absent = operation_from_plan(
        &workspace,
        "queries-price-missing-source",
        6,
        price_plan(&missing),
    );
    let permission = authorize(&repository, &absent, "queries-price-missing-source");
    repository.begin_operation(&absent, &permission).unwrap();
    assert_eq!(
        repository
            .apply_control(&absent.operation_id, &workspace, 6, absent.plan.control())
            .unwrap_err()
            .code,
        PortErrorCode::NotFound
    );
    terminal(&repository, &mut absent, OperationState::RolledBack);
    let foreign = repository.for_workspace(common::workspace());
    assert_eq!(
        foreign.source_price_override(&target).unwrap_err().code,
        PortErrorCode::PermissionDenied
    );
    let reopened = fixture.repository(workspace.clone());
    assert_eq!(
        SourcePriceReadPort::source_price_override(&reopened, &target).unwrap(),
        change.before
    );
    fixture.evidence("queries-prices-receipt.json",&json!({"workspace":workspace,"assertions":["real protected operation stages price without visibility","activation checks current management source and binding identity","exact integer rates survive PG roundtrip","compensation removes initial price and restores owned previous price","follow catalog stays explicit","stale source revision rejects without changing price","workspace authority and reopen preserve values"],"verdict":"pass"}));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_plan_alias_rename_keeps_plan_id_and_prior_version() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    let workspace = workspace();
    let repository = fixture.repository(workspace.clone());
    let read: &dyn PlanManagementReadPort = &repository;
    repository
        .reconcile_plan_versions(&workspace, &[], 1)
        .unwrap();
    let initial = content_plan(&workspace);
    let content = initial.plan_content_control().unwrap().unwrap();
    let original: PublicationRecordV1 =
        serde_json::from_value(initial.external()[0].desired()["publication_record"].clone())
            .unwrap();
    let active = original.verify_current().unwrap();
    let mut create = operation_from_plan(&workspace, "queries-alias-create", 0, initial);
    let effect = apply(&repository, &create);
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut create, OperationState::Succeeded);

    let before = &content.plan_head;
    let id = &before.reference.plan_id;
    let alias = ModelAlias::parse_custom("pg-renamed").unwrap();
    let mut registry = active.alias_registry.clone();
    registry
        .rename(id, &before.model_alias, alias.clone())
        .unwrap();
    let mut body = content.plan_version.compiled.body.as_ref().clone();
    body.identity.model_alias = alias.clone();
    body.agent_plan_revision += 1;
    let version = PlanVersionV1::new(
        workspace.clone(),
        content.plan_version.configuration.clone(),
        CompiledAgentPlanV1::seal_current(body).unwrap(),
    )
    .unwrap();
    let mut head = before.clone();
    head.reference = version.reference.clone();
    head.head_revision += 1;
    head.model_alias = alias;
    let mut heads = active.plan_heads.clone();
    *heads
        .iter_mut()
        .find(|h| &h.reference.plan_id == id)
        .unwrap() = head.clone();
    let next = active
        .next_with_plan_content(
            GatewayPublicationRevision::new(2).unwrap(),
            registry,
            version.compiled.clone(),
            heads,
        )
        .unwrap();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "routing.apply".into(),
        resource_id: Some(format!("agent-plan/{}", id.as_str())),
        desired_state: json!({
            "schema":"hiroute.plan-content-change/v2",
            "target":{"intent":"update","plan_id":id,"expected_head_revision":before.head_revision},
            "editor":version.configuration.editor(Some(head.model_alias.as_str().into())).unwrap(),
            "consumed_draft":null
        }),
    };
    let record = PublicationRecordV1::from_publication(workspace.clone(), &next).unwrap();
    let plan = TransactionPlanV1::from_plan_content_planner(
        spec,
        version.clone(),
        head.clone(),
        Some(before.clone()),
        None,
        record,
        Some(active.digest().unwrap()),
    )
    .unwrap();
    let mut rename = operation_from_plan(&workspace, "queries-alias-rename", 1, plan);
    let effect = apply(&repository, &rename);
    assert_eq!(
        read.plan_head(&workspace, id).unwrap().as_ref(),
        Some(before)
    );
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut rename, OperationState::Succeeded);
    assert_eq!(read.plan_heads(&workspace).unwrap(), vec![head]);
    assert_eq!(
        read.lookup_exact_plan_version(&version.reference).unwrap(),
        version
    );
    assert_eq!(
        read.lookup_exact_plan_version(&before.reference).unwrap(),
        content.plan_version
    );
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_plan_draft_terminal_cas_content_reference_and_recovery_queries() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    let workspace = workspace();
    let repository = fixture.repository(workspace.clone());
    let initial = draft(&workspace);
    initial.validate().unwrap();
    let mut save = operation_from_plan(
        &workspace,
        "queries-draft-save",
        0,
        draft_plan(&initial, None),
    );
    let effect = apply(&repository, &save);
    repository.activate_control(&effect).unwrap();
    let read: &dyn PlanManagementReadPort = &repository;
    assert!(
        read.plan_draft(&workspace, &initial.draft_id)
            .unwrap()
            .is_none()
    );
    terminal(&repository, &mut save, OperationState::Succeeded);
    assert_eq!(
        read.plan_draft(&workspace, &initial.draft_id).unwrap(),
        Some(initial.clone())
    );
    assert_eq!(read.plan_drafts(&workspace).unwrap(), vec![initial.clone()]);
    let mut newer = initial.clone();
    newer.revision = 2;
    newer.editor.purpose = "newer input".into();
    let mut save_new = operation_from_plan(
        &workspace,
        "queries-draft-save-new",
        1,
        draft_plan(&newer, Some(1)),
    );
    let effect = apply(&repository, &save_new);
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut save_new, OperationState::Succeeded);
    let mut stale = operation_from_plan(
        &workspace,
        "queries-draft-stale",
        2,
        draft_plan(&initial, None),
    );
    let effect = apply(&repository, &stale);
    repository.activate_control(&effect).unwrap();
    stale.state = OperationState::Succeeded;
    assert_eq!(
        repository.finish_operation(&mut stale).unwrap_err().code,
        PortErrorCode::Conflict
    );
    assert!(
        !repository
            .load_operation(&stale.operation_id)
            .unwrap()
            .unwrap()
            .state
            .is_terminal(),
        "failed draft CAS rolls back terminal journal too"
    );
    assert_eq!(
        read.plan_draft(&workspace, &initial.draft_id).unwrap(),
        Some(newer.clone())
    );
    repository.compensate_control(&effect).unwrap();
    terminal(&repository, &mut stale, OperationState::RolledBack);
    repository
        .reconcile_plan_versions(&workspace, &[], 1)
        .unwrap();
    let plan = content_plan(&workspace);
    let content = plan.plan_content_control().unwrap().unwrap();
    let mut publish = operation_from_plan(&workspace, "queries-content-publish", 4, plan);
    let effect = apply(&repository, &publish);
    assert!(
        read.plan_head(&workspace, &content.plan_head.reference.plan_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        read.lookup_exact_plan_version(&content.plan_version.reference),
        Err(PlanVersionError::Unavailable)
    );
    let binding = content
        .plan_version
        .compiled
        .body
        .materialized
        .attempt_owned
        .groups[0]
        .candidates[0]
        .binding_id
        .clone();
    assert_eq!(
        repository
            .compute_management_references(&workspace, std::slice::from_ref(&binding))
            .unwrap(),
        vec![content.plan_version.reference.plan_id.as_str().to_owned()]
    );
    assert!(
        repository
            .plan_has_retained_versions(&workspace, &content.plan_version.reference.plan_id)
            .unwrap(),
        "prepared content protects references"
    );
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut publish, OperationState::Succeeded);
    assert_eq!(
        read.lookup_exact_plan_version(&content.plan_version.reference)
            .unwrap(),
        content.plan_version
    );
    assert_eq!(
        read.plan_heads(&workspace).unwrap(),
        vec![content.plan_head.clone()]
    );
    assert_eq!(
        read.published_plan_versions(&workspace).unwrap(),
        vec![content.plan_version.clone()]
    );
    let hold = VersionReservationV1 {
        owner: VersionOwnerRefV1 {
            kind: VersionOwnerKindV1::Run,
            owner_id: "run/pg-query".into(),
            purpose: VersionOwnerPurposeV1::Continuation,
        },
        reference: content.plan_version.reference.clone(),
        expires_at_unix: 2,
    };
    repository.acquire_exact_plan_version(&hold).unwrap();
    assert!(
        repository
            .plan_has_retained_versions(&workspace, &content.plan_version.reference.plan_id)
            .unwrap(),
        "expiration alone cannot free a durable owner"
    );
    repository
        .reconcile_plan_versions(&workspace, std::slice::from_ref(&hold), 100)
        .unwrap();
    assert!(
        repository
            .plan_has_retained_versions(&workspace, &content.plan_version.reference.plan_id)
            .unwrap()
    );
    repository
        .reconcile_plan_versions(&workspace, &[], 100)
        .unwrap();
    assert!(
        !repository
            .plan_has_retained_versions(&workspace, &content.plan_version.reference.plan_id)
            .unwrap()
    );
    let mut bad_hold = hold.clone();
    bad_hold.reference.content_digest = CanonicalDigest::of_bytes(b"wrong-plan-content");
    assert!(
        repository
            .reconcile_plan_versions(&workspace, &[bad_hold], 100)
            .is_err()
    );
    assert_eq!(
        repository
            .compute_management_references(&workspace, std::slice::from_ref(&binding))
            .unwrap_err()
            .code,
        PortErrorCode::Conflict,
        "failed recovery cannot claim references are empty"
    );
    repository
        .reconcile_plan_versions(&workspace, &[], 100)
        .unwrap();
    let mut disable = operation_from_plan(
        &workspace,
        "queries-plan-disable",
        5,
        lifecycle_plan(
            &workspace,
            &content.plan_head,
            &content.plan_version,
            PlanLifecycleV1::Disabled,
        ),
    );
    let effect = apply(&repository, &disable);
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut disable, OperationState::Succeeded);
    let disabled = repository
        .plan_head(&workspace, &content.plan_head.reference.plan_id)
        .unwrap()
        .unwrap();
    assert_eq!(disabled.status, PlanLifecycleV1::Disabled);
    assert_eq!(
        repository
            .compute_management_references(&workspace, std::slice::from_ref(&binding))
            .unwrap(),
        vec![content.plan_head.reference.plan_id.as_str().to_owned()],
        "disabled current heads still protect bindings"
    );
    let mut delete = operation_from_plan(
        &workspace,
        "queries-plan-delete",
        6,
        lifecycle_plan(
            &workspace,
            &disabled,
            &content.plan_version,
            PlanLifecycleV1::Deleted,
        ),
    );
    let effect = apply(&repository, &delete);
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut delete, OperationState::Succeeded);
    assert!(
        repository
            .compute_management_references(&workspace, std::slice::from_ref(&binding))
            .unwrap()
            .is_empty(),
        "published history without a current head or hold cannot block connection removal"
    );
    let reopened = fixture.repository(workspace.clone());
    assert_eq!(
        PlanManagementReadPort::lookup_exact_plan_version(
            &reopened,
            &content.plan_version.reference
        )
        .unwrap(),
        content.plan_version
    );
    assert_eq!(
        reopened.plan_draft(&workspace, &newer.draft_id).unwrap(),
        Some(newer)
    );
    let foreign = repository.for_workspace(common::workspace());
    assert_eq!(
        foreign.plan_heads(&workspace).unwrap_err().code,
        PortErrorCode::PermissionDenied
    );
    let rollback_workspace = common::workspace();
    let rollback_repository = fixture.repository(rollback_workspace.clone());
    rollback_repository
        .reconcile_plan_versions(&rollback_workspace, &[], 1)
        .unwrap();
    let rollback_plan = content_plan(&rollback_workspace);
    let rollback_content = rollback_plan.plan_content_control().unwrap().unwrap();
    let mut rollback = operation_from_plan(
        &rollback_workspace,
        "queries-content-abort",
        0,
        rollback_plan,
    );
    let effect = apply(&rollback_repository, &rollback);
    rollback_repository.activate_control(&effect).unwrap();
    rollback_repository.compensate_control(&effect).unwrap();
    terminal(
        &rollback_repository,
        &mut rollback,
        OperationState::RolledBack,
    );
    assert!(
        rollback_repository
            .published_plan_versions(&rollback_workspace)
            .unwrap()
            .is_empty()
    );
    assert!(
        rollback_repository
            .compute_management_references(&rollback_workspace, &[binding])
            .unwrap()
            .is_empty()
    );
    assert!(
        rollback_repository
            .lookup_exact_plan_version(&rollback_content.plan_version.reference)
            .is_err()
    );
    fixture.evidence("queries-plans-receipt.json",&json!({"workspace":workspace,"assertions":["protected draft mutation appears only with successful terminal journal","stale draft revision atomically rejects terminal journal and preserves newer draft","prepared Plan protects binding but exact published lookup stays unavailable","terminal head and published immutable content agree","durable owner expiry is not reclamation authority","failed complete-owner recovery closes reference reads","domain read traits work with PG and workspace isolation","reopen reads exact Plan and newer draft"],"verdict":"pass"}));
}
