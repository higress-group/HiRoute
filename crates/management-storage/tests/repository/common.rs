use hiroute_domain::*;
use hiroute_management_storage::{PgConfig, PgPool, repository::PgControlRepository};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub struct Fixture {
    pub root: PathBuf,
    pub manifest: Value,
}
impl Fixture {
    pub fn load() -> Self {
        let path =
            std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST").expect("explicit owned PG fixture");
        let manifest: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-management-pg-fixture"))
                .unwrap()
                .trim(),
            "hiroute-management-pg-fixture-1"
        );
        Self { root, manifest }
    }
    /// Qualify a T91 native manifest before running publication vectors or fault injection.
    pub fn load_native() -> Self {
        let fixture = Self::load();
        let root = &fixture.root;
        let manifest_path = PathBuf::from(std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST").unwrap());
        assert!(manifest_path.is_absolute());
        assert_eq!(root.canonicalize().unwrap(), *root);
        assert_eq!(
            manifest_path.canonicalize().unwrap(),
            root.join("manifest.json")
        );
        assert_eq!(fixture.manifest["format_version"], 1);
        assert_eq!(fixture.manifest["backend"], "native");
        assert_eq!(fixture.manifest["provisioned"], true);
        assert_eq!(fixture.manifest["database"], "hiroute_enterprise");
        assert_eq!(fixture.manifest["schema"], "hiroute");
        for (field, directory) in [("data_dir", "data"), ("socket_dir", "socket")] {
            assert_eq!(
                Path::new(fixture.manifest[field].as_str().unwrap()),
                root.join(directory)
            );
        }
        for role in ["migrate", "runtime"] {
            let path = Path::new(fixture.manifest["configs"][role].as_str().unwrap());
            assert_eq!(
                path.canonicalize().unwrap(),
                root.join(format!("{role}.json"))
            );
            let config = fixture.config(role);
            assert_eq!(config.username, format!("hiroute_{role}"));
            assert_eq!(config.database, "hiroute_enterprise");
            assert_eq!(config.schema, "hiroute");
            assert_eq!(config.host, "localhost");
            assert_eq!(
                u64::from(config.port),
                fixture.manifest["port"].as_u64().unwrap()
            );
            assert_eq!(
                config.password_file,
                root.join(format!("secrets/{role}.password"))
            );
            assert_eq!(config.ca_file, root.join("tls/ca.pem"));
        }
        fixture
    }
    pub fn config(&self, role: &str) -> PgConfig {
        serde_json::from_slice(
            &std::fs::read(self.manifest["configs"][role].as_str().unwrap()).unwrap(),
        )
        .unwrap()
    }
    pub fn control(&self, operation: &str) {
        let output = std::process::Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/management-pg-fixture.py"),
            )
            .arg("--root")
            .arg(&self.root)
            .arg(operation)
            .output()
            .unwrap();
        assert!(output.status.success(), "owned PG control failed");
    }
    pub fn runtime(&self) -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }
    pub fn bootstrap(&self) {
        self.control("start");
        self.runtime().block_on(async {
            let pool = PgPool::open(self.config("migrate")).await.unwrap();
            pool.bootstrap_control_repository("hiroute_runtime")
                .await
                .unwrap();
        });
    }
    pub fn repository(&self, workspace: WorkspaceId) -> PgControlRepository {
        PgControlRepository::open(self.config("runtime"), workspace).unwrap()
    }
    pub fn operator_sql(&self, statement: &str) {
        use std::io::Write;
        let mut command = std::process::Command::new(
            Path::new(self.manifest["bin_dir"].as_str().unwrap()).join("psql"),
        );
        command
            .args([
                "-X",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                self.manifest["socket_dir"].as_str().unwrap(),
                "-p",
                &self.manifest["port"].to_string(),
                "-U",
                "hiroute_operator",
                "-d",
                "hiroute_enterprise",
                "-At",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("PG") {
                command.env_remove(name);
            }
        }
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(statement.as_bytes())
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "owned operator statement failed"
        );
    }

    pub fn evidence(&self, name: &str, value: &Value) {
        let root = std::env::var_os("HIROUTE_PG_EVIDENCE")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.join("evidence"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(name), serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }
}

pub fn workspace() -> WorkspaceId {
    WorkspaceId::parse(format!(
        "ws-pg-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
    .unwrap()
}
pub fn operation(
    workspace: &WorkspaceId,
    key: &str,
    target: u64,
    source: Option<&ComputeManagementSourceV2>,
    desired: ComputeManagementSourceV2,
) -> OperationV1 {
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(desired.source_id.clone()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2,"edit":{"action":"rename","display_name":desired.display_name}}),
    };
    let plan =
        TransactionPlanV1::from_compute_management_planner(spec, source, desired, vec![]).unwrap();
    operation_from_plan(workspace, key, target, plan)
}
pub fn operation_from_plan(
    workspace: &WorkspaceId,
    key: &str,
    target: u64,
    plan: TransactionPlanV1,
) -> OperationV1 {
    let request = CanonicalDigest::of(&plan.spec()).unwrap();
    let accepted = CanonicalDigest::of(plan.control()).unwrap();
    let scope = IdempotencyScopeV1::new("enterprise-admin", "ComputeManagementApply", key).unwrap();
    OperationV1::new(
        OperationId::derive(workspace, &scope, &request),
        workspace.clone(),
        scope,
        request,
        accepted,
        RevisionSetV1 {
            target,
            dependencies: BTreeMap::new(),
        },
        plan,
    )
    .unwrap()
}
pub fn authorize(
    repository: &PgControlRepository,
    operation: &OperationV1,
    key: &str,
) -> VerifiedApplyAuthorizationV1 {
    let capability = ProtectedApplyCapability::new(format!(
        "protected-apply-capability-{key}-{}",
        operation.operation_id
    ))
    .unwrap();
    let digest = CanonicalDigest::of_bytes(capability.expose());
    let expires = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
        + 60;
    repository
        .grant_apply_capability(
            &digest,
            &operation.idempotency.principal,
            &operation.idempotency.operation_kind,
            &operation.accepted_digest,
            &operation.expected_revisions,
            expires,
        )
        .unwrap();
    repository
        .verify_apply_authorization(
            &capability,
            &operation.workspace_id,
            &operation.idempotency.principal,
            &operation.idempotency.operation_kind,
            &operation.accepted_digest,
            &operation.expected_revisions,
        )
        .unwrap()
}
pub fn source(id: &str) -> ComputeManagementSourceV2 {
    let fact = || ComputeManagementFactValueV2 {
        value: Some(true),
        basis: ComputeManagementFactBasisV2::UserDeclared,
    };
    ComputeManagementSourceV2 {
        schema: COMPUTE_MANAGEMENT_SOURCE_SCHEMA_V2.into(),
        source_id: id.into(),
        revision: 1,
        lineage_digest: CanonicalDigest::of_bytes(id.as_bytes()),
        display_name: "Enterprise source".into(),
        provenance: ComputeManagementProvenanceV2::UserConfigured {
            configuration_revision: 1,
            evidence_digest: CanonicalDigest::of_bytes(b"checked-user-config"),
        },
        target: ComputeManagementTargetV2 {
            scheme: "https".into(),
            authority: "provider.example".into(),
            port: 443,
            request_path: "/v1/responses".into(),
            upstream_protocol: UpstreamProtocol::Responses,
            protocol_profile_id: "native.responses".into(),
            protocol_profile_revision: 1,
        },
        authentication: GatewayAuthenticationSemanticsV1::None,
        state: MaterializationState::Ready,
        models: vec![ComputeManagedModelV2 {
            model_ref: "model-1".into(),
            binding_id: format!("binding-{id}"),
            revision: 1,
            upstream_model_id: "provider-model".into(),
            display_name: "Provider model".into(),
            catalog_configuration_id: None,
            membership: ComputeManagementMembershipV2::UserDeclared,
            execution_eligible: true,
            capabilities: ComputeManagedCapabilitiesV2 {
                tool: fact(),
                vision: fact(),
                streaming: fact(),
                context_tokens: ComputeManagementFactValueV2 {
                    value: Some(8192),
                    basis: ComputeManagementFactBasisV2::UserDeclared,
                },
                max_output_tokens: ComputeManagementFactValueV2 {
                    value: Some(1024),
                    basis: ComputeManagementFactBasisV2::UserDeclared,
                },
                native_reasoning: ComputeManagementFactValueV2 {
                    value: Some(NativeReasoningCapabilityV1::Fixed {
                        profile: "fixed".into(),
                    }),
                    basis: ComputeManagementFactBasisV2::UserDeclared,
                },
            },
            capability_evidence_digest: CanonicalDigest::of_bytes(b"model-capabilities"),
        }],
        native_recheck: None,
        additional_native_endpoints: vec![],
        decision_targets: vec![],
        credentials: vec![],
        validation: None,
        last_candidate_ref: "candidate-1".into(),
        last_candidate_revision: 1,
    }
}
pub fn terminal(
    repository: &PgControlRepository,
    operation: &mut OperationV1,
    state: OperationState,
) {
    operation.state = state;
    repository.finish_operation(operation).unwrap();
    assert!(
        repository
            .operation_finalization_pending(operation)
            .unwrap()
    );
    repository
        .complete_operation_finalization(operation)
        .unwrap();
    assert!(
        !repository
            .operation_finalization_pending(operation)
            .unwrap()
    );
}
