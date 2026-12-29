use super::*;
use crate::compiler::test_fixtures::compilation_facts;
use crate::control::{ControlReadError, ControlStatePort, RoutingCompilationSnapshotV1};
use crate::routing::PlanAuthoringSnapshotV2;
use hiroute_domain::{OperationId, OperationV1};

struct WorkspaceFacts(WorkspaceId, Option<GatewayPublicationV1>);
impl RoutingFactsPort for WorkspaceFacts {
    fn routing_compilation_snapshot(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<RoutingCompilationSnapshotV1, ControlReadError> {
        assert_eq!(workspace, &self.0);
        Err(ControlReadError::Unavailable)
    }
    fn plan_authoring_snapshot(
        &self,
        workspace: &WorkspaceId,
        _: &PlanContentChangeV2,
    ) -> Result<PlanAuthoringSnapshotV2, ControlReadError> {
        assert_eq!(workspace, &self.0);
        Ok(PlanAuthoringSnapshotV2 {
            workspace: workspace.clone(),
            aliases: self
                .1
                .as_ref()
                .map(|p| p.alias_registry.clone())
                .unwrap_or_default(),
            active_publication: self.1.clone(),
            plan_heads: self
                .1
                .as_ref()
                .map(|p| p.plan_heads.clone())
                .unwrap_or_default(),
            current_head: self.1.as_ref().and_then(|p| p.plan_heads.first().cloned()),
            legacy_source: None,
            draft: None,
            facts: compilation_facts(),
            decision_service: None,
            decision_service_v2: None,
            decision_service_v3: None,
            decision_source: None,
            expected_revisions: RevisionSetV1 {
                target: 1,
                dependencies: Default::default(),
            },
        })
    }
}

#[test]
fn preview_and_writer_reproduction_use_the_enterprise_workspace_and_plan_identity() {
    let workspace = WorkspaceId::parse("enterprise/content-test").unwrap();
    let facts = WorkspaceFacts(workspace.clone(), None);
    let change: PlanContentChangeV2 = serde_json::from_value(serde_json::json!({
        "schema": PLAN_CONTENT_CHANGE_SCHEMA_V2,
        "target": {"intent":"create", "creation_key":"enterprise-key"},
        "editor": {
            "schema":"hiroute.plan-editor/v2", "display_name":"Enterprise", "purpose":"Scoped creation",
            "mode":"fixed_model", "candidates":[{"binding_id":"binding/free-b"}],
            "smart":{"economy":[],"primary":[],"judgment":hiroute_domain::JudgmentSettingsV1::default(),"reselect_on_user_message":false,"classifier":{"kind":"local_rules"},"complex_keywords":[]},
            "free":{"candidates":[],"primary":[],"primary_fallback":false},
            "delegation_enabled":false,"requirements":{},
            "limits":{"maximum_attempts":1,"request_timeout_ms":30000,"attempt_timeout_ms":30000}
        },
        "consumed_draft":null
    })).unwrap();
    let preview = preview(&facts, &workspace, &change).unwrap();
    let expected = crate::routing::created_plan_id(&workspace, "enterprise-key").unwrap();
    assert_eq!(preview.plan_head.reference.workspace_id, workspace);
    assert_eq!(preview.plan_head.reference.plan_id, expected);
    assert_ne!(
        expected,
        crate::routing::created_plan_id(&WorkspaceId::default(), "enterprise-key").unwrap()
    );
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "routing.apply".into(),
        resource_id: Some(format!("agent-plan/{}", expected.as_str())),
        desired_state: serde_json::to_value(&change).unwrap(),
    };
    let plan = reproduce_plan(
        &facts,
        &workspace,
        &PlanContentApplyRequestV2 {
            change: change.clone(),
            accept_digest: preview.change_digest,
            expected_revisions: preview.expected_revisions,
            idempotency_key: "enterprise-key".into(),
            include_model_budget_conflict: false,
        },
        &spec,
    )
    .unwrap();
    let control = plan.plan_content_control().unwrap().unwrap();
    assert_eq!(control.plan_head.reference.workspace_id, workspace);
    assert_eq!(control.plan_version.reference.plan_id, expected);

    // A second publication changes only the public name. Reproduce the editor
    // request through the writer, including the digest accepted by the user.
    let record: PublicationRecordV1 =
        serde_json::from_value(plan.external()[0].desired()["publication_record"].clone()).unwrap();
    let facts = WorkspaceFacts(workspace.clone(), Some(record.verify_current().unwrap()));
    let mut rename = change;
    rename.target = PlanContentTargetV2::Update {
        plan_id: expected.clone(),
        expected_head_revision: control.plan_head.head_revision,
    };
    rename.editor.custom_alias = Some("updated-model".into());
    let approved = super::preview(&facts, &workspace, &rename).unwrap();
    let spec = ChangeSpecV1 {
        desired_state: serde_json::to_value(&rename).unwrap(),
        ..spec
    };
    let mut request = PlanContentApplyRequestV2 {
        change: rename,
        accept_digest: approved.change_digest,
        expected_revisions: approved.expected_revisions,
        idempotency_key: "enterprise-rename".into(),
        include_model_budget_conflict: false,
    };
    let changed = reproduce_plan(&facts, &workspace, &request, &spec).unwrap();
    let after = changed.plan_content_control().unwrap().unwrap();
    assert_eq!(after.plan_head.reference.plan_id, expected);
    assert_eq!(after.plan_head.model_alias.as_str(), "updated-model");
    assert_eq!(after.before_head, Some(control.plan_head));
    assert_eq!(
        after.plan_version.configuration,
        control.plan_version.configuration
    );
    request.change.editor.custom_alias = Some("unconfirmed-model".into());
    assert!(matches!(
        reproduce_plan(&facts, &workspace, &request, &spec),
        Err(ErrorCode::ChangePreviewStale)
    ));
}

impl ControlStatePort for WorkspaceFacts {
    fn revisions(&self, _: &WorkspaceId) -> Result<RevisionSetV1, ControlReadError> {
        Err(ControlReadError::Unavailable)
    }
    fn snapshot(
        &self,
        _: &WorkspaceId,
    ) -> Result<crate::control::ControlStateSnapshotV1, ControlReadError> {
        Err(ControlReadError::Unavailable)
    }
    fn operation(&self, _: &OperationId) -> Result<Option<OperationV1>, ControlReadError> {
        Err(ControlReadError::Unavailable)
    }
    fn operation_for_idempotency(
        &self,
        workspace: &WorkspaceId,
        _: PrincipalKind,
        _: &str,
        _: &str,
    ) -> Result<Option<OperationV1>, ControlReadError> {
        assert_eq!(workspace, &self.0);
        Ok(None)
    }
    fn validate_protected_capability(
        &self,
        _: &str,
        _: &WorkspaceId,
        _: PrincipalKind,
        _: &str,
        _: &CanonicalDigest,
        _: &RevisionSetV1,
    ) -> Result<(), ControlReadError> {
        Err(ControlReadError::Denied)
    }
}

#[test]
fn early_apply_replay_uses_the_writer_workspace() {
    let workspace = WorkspaceId::parse("enterprise/replay-test").unwrap();
    assert!(
        replay_apply(
            &WorkspaceFacts(workspace.clone(), None),
            &workspace,
            PrincipalKind::InteractiveUser,
            "ApplyAgentPlanChange",
            "enterprise-replay",
            &CanonicalDigest::of_bytes(b"change"),
            "request",
        )
        .is_none()
    );
}
