use super::*;

fn sql(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn version(workspace: &WorkspaceId) -> PlanVersionV1 {
    let publication: GatewayPublicationV1 = serde_json::from_slice(include_bytes!(
        "../../../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap();
    let compiled = publication
        .into_current()
        .unwrap()
        .plans
        .into_iter()
        .find(|plan| {
            matches!(
                plan.body.materialized.request_owned,
                RequestOwnedRouteV1::Classified { .. }
            )
        })
        .unwrap();
    let mut configuration =
        PlanVersionV1::from_unversioned_compiled_recovery(workspace.clone(), compiled.clone())
            .unwrap()
            .configuration;
    let mode = ComplexityClassifierModeV1::DecisionServiceV2 {
        service: Box::new(record(1)),
    };
    let mut body = compiled.body.as_ref().clone();
    let RequestOwnedRouteV1::Classified {
        classifier,
        judgment,
        native_protocol,
        ..
    } = &mut body.materialized.request_owned
    else {
        unreachable!()
    };
    // A custom decision extension cannot retain LocalRules/native judgment policy.
    *classifier = ComplexityClassifierV1::with_mode(Vec::new(), mode.clone()).unwrap();
    *judgment = None;
    *native_protocol = None;
    let AgentPlanStrategyV2::SmartSaving {
        classifier,
        complex_keywords,
        native_protocol,
        ..
    } = &mut configuration.strategy
    else {
        unreachable!()
    };
    *classifier = mode;
    complex_keywords.clear();
    *native_protocol = None;
    body.materialized_route_digest = body.materialized.route_digest().unwrap();
    let compiled = CompiledAgentPlanV1::seal_current(body).unwrap();
    PlanVersionV1::new(workspace.clone(), configuration, compiled).unwrap()
}

fn seed_version(fixture: &Fixture, workspace: &WorkspaceId, version: &PlanVersionV1) {
    let r = &version.reference;
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.plan_versions(workspace_id,plan_id,content_revision,content_digest,version_json,state,owner_operation_id) VALUES({w},{p},{rev},{d},{body},'published','retained-history'); INSERT INTO hiroute.plan_version_recovery(workspace_id,ready) VALUES({w},true)",
        w=sql(workspace.as_str()),p=sql(r.plan_id.as_str()),rev=r.content_revision,d=sql(r.content_digest.as_str()),body=sql(&serde_json::to_string(version).unwrap()),
    ));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_decision_removal_ignores_unheld_history_and_deleted_heads() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    for deleted in [false, true] {
        let workspace = common::workspace();
        let repository = fixture.repository(workspace.clone());
        let mut create = change(&workspace, "decision-history-create", 0, 0, Some(record(1)));
        let effect = stage(&repository, &create).unwrap();
        repository.activate_control(&effect).unwrap();
        terminal(&repository, &mut create, OperationState::Succeeded);
        let version = version(&workspace);
        seed_version(&fixture, &workspace, &version);
        let head = PlanHeadV1 {
            reference: version.reference.clone(),
            head_revision: version.reference.content_revision,
            model_alias: version.compiled.model_alias().clone(),
            status: PlanLifecycleV1::Deleted,
        };
        if deleted {
            fixture.operator_sql(&format!(
                "INSERT INTO hiroute.plan_heads VALUES({},{},{},{})",
                sql(workspace.as_str()),
                sql(head.reference.plan_id.as_str()),
                head.head_revision,
                sql(&serde_json::to_string(&head).unwrap())
            ));
        }
        let (_, blockers) = repository
            .decision_removal_preview(&workspace, &record(1).id, 1)
            .unwrap();
        assert!(blockers.is_empty());
        let mut remove = change(&workspace, "decision-history-remove", 1, 1, None);
        let effect = stage(&repository, &remove).unwrap();
        repository.activate_control(&effect).unwrap();
        terminal(&repository, &mut remove, OperationState::Succeeded);
        let reopened = fixture.repository(workspace.clone());
        assert!(reopened.saved_decision_services().unwrap().is_empty());
        assert_eq!(
            reopened
                .lookup_exact_plan_version(&version.reference)
                .unwrap(),
            version
        );
        fixture.operator_sql(&format!("DO $check$ BEGIN IF NOT EXISTS(SELECT 1 FROM hiroute.plan_versions WHERE workspace_id={} AND plan_id={} AND content_revision={} AND content_digest={} AND version_json={}) THEN RAISE EXCEPTION 'historical bytes changed'; END IF; END $check$",sql(workspace.as_str()),sql(version.reference.plan_id.as_str()),version.reference.content_revision,sql(version.reference.content_digest.as_str()),sql(&serde_json::to_string(&version).unwrap())));
        if deleted {
            assert_eq!(
                reopened
                    .plan_head(&workspace, &head.reference.plan_id)
                    .unwrap(),
                Some(head)
            );
        }
    }
}

fn saved(fixture: &Fixture, workspace: &WorkspaceId) -> PgControlRepository {
    let repository = fixture.repository(workspace.clone());
    let mut operation = change(
        workspace,
        "decision-protected-create",
        0,
        0,
        Some(record(1)),
    );
    let effect = stage(&repository, &operation).unwrap();
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut operation, OperationState::Succeeded);
    repository
}

fn publication(
    workspace: &WorkspaceId,
    version: &PlanVersionV1,
    revision: u64,
    contains: bool,
) -> PublicationRecordV1 {
    let publication: GatewayPublicationV1 = serde_json::from_slice(include_bytes!(
        "../../../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap();
    let mut publication = publication.into_current().unwrap();
    publication.workspace_id = workspace.clone();
    publication.publication_revision = GatewayPublicationRevision::new(revision).unwrap();
    if contains {
        let plan = publication
            .plans
            .iter_mut()
            .find(|p| p.agent_plan_id() == version.compiled.agent_plan_id())
            .unwrap();
        *plan = version.compiled.clone();
    }
    publication.aliases.clear();
    publication.grants.clear();
    publication.plan_heads = publication
        .plans
        .iter()
        .map(|compiled| {
            let version = if compiled == &version.compiled {
                version.clone()
            } else {
                PlanVersionV1::from_unversioned_compiled_recovery(
                    workspace.clone(),
                    compiled.clone(),
                )
                .unwrap()
            };
            PlanHeadV1 {
                reference: version.reference.clone(),
                head_revision: version.reference.content_revision,
                model_alias: version.compiled.model_alias().clone(),
                status: PlanLifecycleV1::Enabled,
            }
        })
        .collect();
    PublicationRecordV1::from_publication(workspace.clone(), &publication).unwrap()
}

fn seed_publication(fixture: &Fixture, record: &PublicationRecordV1) {
    let bytes = record
        .bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    fixture.operator_sql(&format!("INSERT INTO hiroute.gateway_publications(workspace_id,publication_revision,digest,publication_bytes) VALUES({},{},{},decode('{}','hex'))",sql(record.workspace_id.as_str()),record.publication_revision.get(),sql(record.digest.as_str()),bytes));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_decision_removal_preview_and_writer_share_protected_references() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    for protection in [
        "enabled",
        "disabled",
        "prepared",
        "held",
        "draft",
        "active",
        "publication-prepared",
        "lkg",
    ] {
        let workspace = common::workspace();
        let repository = saved(&fixture, &workspace);
        let v = version(&workspace);
        seed_version(&fixture, &workspace, &v);
        let w = sql(workspace.as_str());
        let p = sql(v.reference.plan_id.as_str());
        let expected = match protection {
            "enabled" | "disabled" => {
                let status = if protection == "enabled" {
                    PlanLifecycleV1::Enabled
                } else {
                    PlanLifecycleV1::Disabled
                };
                let head = PlanHeadV1 {
                    reference: v.reference.clone(),
                    head_revision: v.reference.content_revision,
                    model_alias: v.compiled.model_alias().clone(),
                    status,
                };
                fixture.operator_sql(&format!(
                    "INSERT INTO hiroute.plan_heads VALUES({w},{p},{},{})",
                    head.head_revision,
                    sql(&serde_json::to_string(&head).unwrap())
                ));
                PlanReferenceProtectionV1::CurrentHead
            }
            "prepared" => {
                fixture.operator_sql(&format!(
                    "UPDATE hiroute.plan_versions SET state='prepared' WHERE workspace_id={w}"
                ));
                PlanReferenceProtectionV1::PreparedVersion
            }
            "held" => {
                fixture.operator_sql(&format!("INSERT INTO hiroute.plan_version_holds VALUES({w},'expired-unconfirmed',{p},{},{},1,false)",v.reference.content_revision,sql(v.reference.content_digest.as_str())));
                PlanReferenceProtectionV1::UnresolvedHold
            }
            "draft" => {
                let draft = PlanDraftV1 {
                    schema: PLAN_DRAFT_SCHEMA_V1.into(),
                    workspace_id: workspace.clone(),
                    draft_id: "draft/decision-removal".into(),
                    revision: 1,
                    plan_id: None,
                    base_head_revision: None,
                    editor: v.configuration.editor(None).unwrap(),
                };
                draft.validate().unwrap();
                fixture.operator_sql(&format!(
                    "INSERT INTO hiroute.plan_drafts VALUES({w},{},1,{})",
                    sql(&draft.draft_id),
                    sql(&serde_json::to_string(&draft).unwrap())
                ));
                PlanReferenceProtectionV1::Draft
            }
            "active" | "publication-prepared" | "lkg" => {
                for revision in 1..=3 {
                    seed_publication(
                        &fixture,
                        &publication(&workspace, &v, revision, revision == 1),
                    );
                }
                let (active, prepared, lkg, reason) = match protection {
                    "active" => (
                        "1",
                        "NULL",
                        "NULL",
                        PlanReferenceProtectionV1::ActivePublication,
                    ),
                    "publication-prepared" => (
                        "NULL",
                        "1",
                        "NULL",
                        PlanReferenceProtectionV1::PreparedPublication,
                    ),
                    _ => ("2", "3", "1", PlanReferenceProtectionV1::LkgPublication),
                };
                fixture.operator_sql(&format!("INSERT INTO hiroute.publication_heads(workspace_id,active_revision,prepared_revision,lkg_revision) VALUES({w},{active},{prepared},{lkg})"));
                reason
            }
            _ => unreachable!(),
        };
        let (_, blockers) = repository
            .decision_removal_preview(&workspace, &record(1).id, 1)
            .unwrap();
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.protection == expected),
            "{protection}: {blockers:?}"
        );
        let mut remove = change(&workspace, "decision-protected-remove", 1, 1, None);
        let error = stage(&repository, &remove).unwrap_err();
        assert_eq!(error.code, PortErrorCode::Conflict, "{protection}");
        assert_eq!(error.context, "decision.pg.in_use", "{protection}");
        terminal(&repository, &mut remove, OperationState::RolledBack);
        assert_eq!(
            repository.saved_decision_services().unwrap(),
            vec![DecisionServiceRecord::V2(record(1))]
        );
    }
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_decision_removal_fails_closed_on_recovery_and_new_activation_reference() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    for status in ["missing", "pending", "digest-mismatch"] {
        let workspace = common::workspace();
        let repository = saved(&fixture, &workspace);
        let v = version(&workspace);
        seed_version(&fixture, &workspace, &v);
        let w = sql(workspace.as_str());
        let statement = match status {
            "missing" => {
                format!("DELETE FROM hiroute.plan_version_recovery WHERE workspace_id={w}")
            }
            "pending" => format!(
                "UPDATE hiroute.plan_version_recovery SET ready=false WHERE workspace_id={w}"
            ),
            _ => format!(
                "INSERT INTO hiroute.plan_version_holds VALUES({w},'mismatched-hold',{},{},{},1,true)",
                sql(v.reference.plan_id.as_str()),
                v.reference.content_revision,
                sql(CanonicalDigest::of_bytes(b"wrong").as_str())
            ),
        };
        fixture.operator_sql(&statement);
        assert!(
            repository
                .decision_removal_preview(&workspace, &record(1).id, 1)
                .is_err(),
            "{status}"
        );
        let mut remove = change(&workspace, "decision-recovery-remove", 1, 1, None);
        assert!(stage(&repository, &remove).is_err(), "{status}");
        terminal(&repository, &mut remove, OperationState::RolledBack);
        assert_eq!(
            repository.lookup_exact_plan_version(&v.reference).unwrap(),
            v
        );
    }
    for phase in ["activation", "finish"] {
        let workspace = common::workspace();
        let repository = saved(&fixture, &workspace);
        let v = version(&workspace);
        seed_version(&fixture, &workspace, &v);
        assert!(
            repository
                .decision_removal_preview(&workspace, &record(1).id, 1)
                .unwrap()
                .1
                .is_empty()
        );
        let mut remove = change(&workspace, "decision-concurrent-remove", 1, 1, None);
        let effect = stage(&repository, &remove).unwrap();
        if phase == "finish" {
            repository.activate_control(&effect).unwrap();
        }
        // Inject the exact post-preview protection at the PG boundary. The production
        // writer barrier prevents normal editors from bypassing the operation owner.
        fixture.operator_sql(&format!(
        "INSERT INTO hiroute.plan_version_holds VALUES({},'new-after-preview',{},{},{},1,false)",
        sql(workspace.as_str()),
        sql(v.reference.plan_id.as_str()),
        v.reference.content_revision,
        sql(v.reference.content_digest.as_str())
    ));
        let error = if phase == "activation" {
            repository.activate_control(&effect).unwrap_err()
        } else {
            let mut terminal_attempt = remove.clone();
            terminal_attempt.state = OperationState::Succeeded;
            repository
                .finish_operation(&mut terminal_attempt)
                .unwrap_err()
        };
        assert_eq!(error.context, "decision.pg.in_use");
        repository.compensate_control(&effect).unwrap();
        terminal(&repository, &mut remove, OperationState::RolledBack);
        let reopened = fixture.repository(workspace.clone());
        assert_eq!(
            reopened.saved_decision_services().unwrap(),
            vec![DecisionServiceRecord::V2(record(1))]
        );
        assert_eq!(reopened.lookup_exact_plan_version(&v.reference).unwrap(), v);
    }
}
