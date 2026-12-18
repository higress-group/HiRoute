use super::*;
use crate::control::runtime::{ProductionControlRuntime, model_connections::trusted_draft};
use hiroute_application_api::{
    ModelConnectionAuthenticationStatusV1, NativeModelConnectionBaseKindV1,
    NativeModelConnectionCheckRequestV1, NativeUserModelConnectionDraftV1,
    NativeUserModelEndpointV1,
};
use hiroute_domain::UpstreamProtocol;

#[derive(Default)]
struct LocalDirectory(AtomicUsize);

impl ModelDirectoryTransportV1 for LocalDirectory {
    fn get(
        &self,
        target: &NormalizedModelConnectionTargetV1,
        _query: Option<&str>,
        credential: Option<ModelConnectionProbeCredentialV1<'_>>,
        _timeout: std::time::Duration,
        _response_limit: usize,
    ) -> Result<ModelDirectoryHttpResponseV1, ModelDirectoryTransportErrorV1> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(target.candidate_target.authority, "127.0.0.1");
        assert_eq!(target.candidate_target.port, 8_812);
        assert_eq!(target.inventory_path.as_deref(), Some("/custom/models"));
        assert_eq!(
            credential.unwrap().authentication,
            &GatewayAuthenticationSemanticsV1::Bearer
        );
        Ok(ModelDirectoryHttpResponseV1 {
            status: 200,
            body: br#"{"data":[]}"#.to_vec(),
            truncated: false,
        })
    }
}

#[test]
fn native_draft_checks_saved_destination_before_resolving_the_key() {
    const NAME: &str = "control::runtime::model_connections::saved::tests::native_draft::native_draft_checks_saved_destination_before_resolving_the_key";
    if crate::test_support::isolated_agent_home(NAME) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("storage");
    let transport = Arc::new(LocalDirectory::default());
    let catalog = crate::release_catalog::current_fixture_catalog();
    let open = || {
        ProductionControlRuntime::open_with_release_catalog_and_model_transport(
            &storage,
            catalog.clone(),
            transport.clone(),
        )
        .unwrap()
    };
    let runtime = open();
    let mut source = user_source();
    source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let draft = NativeUserModelConnectionDraftV1 {
        display_template_id: None,
        inference_model_id: None,
        candidate_ref: None,
        lineage_ref: "saved-user-edit".into(),
        display_name: source.display_name.clone(),
        existing_source_id: Some(source.source_id.clone()),
        expected_source_revision: Some(source.revision),
        edit_revision: 1,
        check_id: "check/saved-user-edit".into(),
        base_url: source_origin(&source),
        base_kind: NativeModelConnectionBaseKindV1::ApiRoot,
        request_path_override: Some(source.target.request_path.clone()),
        inventory_path_override: source
            .native_recheck
            .as_ref()
            .unwrap()
            .inventory_path
            .clone(),
        protocol: source.target.upstream_protocol,
        protocol_profile_id: source.target.protocol_profile_id.clone(),
        protocol_profile_revision: source.target.protocol_profile_revision,
        authentication: source.authentication.clone(),
        additional_endpoints: Vec::new(),
        configuration_revision: 6,
        models: Vec::new(),
    };
    source
        .native_recheck
        .as_mut()
        .unwrap()
        .protocol_header_semantics = trusted_draft(draft.clone(), None)
        .unwrap()
        .protocol_header_semantics;
    attach_saved_credential(&runtime, &mut source);
    let control = rusqlite::Connection::open(storage.join("live/control.db")).unwrap();
    persist_saved_source(&control, &source);
    drop(runtime);
    let runtime = open();

    let check = |draft| {
        runtime
            .adapter
            .check_native_model_connection(NativeModelConnectionCheckRequestV1 {
                draft,
                input_candidate: None,
            })
    };
    let unchanged = check(draft.clone()).unwrap();
    assert_eq!(
        unchanged.authentication,
        ModelConnectionAuthenticationStatusV1::Verified
    );
    assert_eq!(transport.0.load(Ordering::SeqCst), 1);

    // Keep the reference current and remove the test secret so resolution would return NotFound.
    let secrets = rusqlite::Connection::open(storage.join("live/secrets.db")).unwrap();
    assert_eq!(
        secrets
            .execute(
                "DELETE FROM secret_entries WHERE credential_id=?1",
                [source.credentials[0].credential.credential_id()],
            )
            .unwrap(),
        1
    );
    assert!(matches!(
        check(draft.clone()),
        Err(ComputeManagementControlError::NotFound)
    ));

    let assert_rejected = |field, edit: fn(&mut NativeUserModelConnectionDraftV1)| {
        let mut edited = draft.clone();
        edit(&mut edited);
        assert!(
            matches!(
                check(edited),
                Err(ComputeManagementControlError::ActionRequired)
            ),
            "{field}"
        );
    };
    assert_rejected("base URL authority", |draft| {
        draft.base_url = "http://127.0.0.2:8812".into();
    });
    assert_rejected("base URL port", |draft| {
        draft.base_url = "http://127.0.0.1:8813".into();
    });
    assert_rejected("request path", |draft| {
        draft.request_path_override = Some("/custom/other-responses".into());
    });
    assert_rejected("inventory path", |draft| {
        draft.inventory_path_override = Some("/custom/other-models".into());
    });
    assert_rejected("authentication header", |draft| {
        draft.authentication = GatewayAuthenticationSemanticsV1::ApiKeyHeader {
            header: "x-test-key".into(),
        };
    });
    assert_rejected("authentication removal", |draft| {
        draft.authentication = GatewayAuthenticationSemanticsV1::None;
    });
    assert_rejected("additional endpoints", |draft| {
        draft.additional_endpoints.push(NativeUserModelEndpointV1 {
            base_url: draft.base_url.clone(),
            base_kind: draft.base_kind,
            request_path_override: Some("/custom/chat/completions".into()),
            inventory_path_override: None,
            protocol: UpstreamProtocol::ChatCompletions,
            protocol_profile_id: "profile/custom-chat".into(),
            protocol_profile_revision: 1,
            authentication: draft.authentication.clone(),
        });
    });

    source
        .native_recheck
        .as_mut()
        .unwrap()
        .protocol_header_semantics
        .forbidden_forward_headers
        .push("x-test-version".into());
    source.validate().unwrap();
    control
        .execute(
            "UPDATE compute_management_sources SET source_json=?1 WHERE source_id=?2",
            rusqlite::params![serde_json::to_string(&source).unwrap(), source.source_id],
        )
        .unwrap();
    assert!(matches!(
        check(draft),
        Err(ComputeManagementControlError::ActionRequired)
    ));
    assert_eq!(transport.0.load(Ordering::SeqCst), 1);
}
