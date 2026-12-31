//! Pure admission regressions; TokenReview and PG effects remain separate gates.
use super::*;
use hiroute_control_protocol::v1::BundleVersion;
use serde_json::json;
use tonic::Code;

fn record(workspace: &str, epoch: &str, producer: &str, stream: &str) -> Tier2Record {
    let wire = serde_json::to_vec(&json!({
        "schema_version":hiroute_domain::CONVERSATION_CONTENT_SCHEMA_V2,
        "schema_digest":hiroute_domain::CONVERSATION_CONTENT_PORT_DIGEST_V2,
        "channel":"conversation_content",
        "producer":{"component":"gateway","revision":"test","producer_id":"gateway-content",
          "producer_epoch":producer,"stream_id":stream},
        "sequence":1,"event_id":"event-content-begin",
        "correlation":{"workspace_id":workspace,"conversation_id":"session","session_scope":"conversation",
          "correlation_provenance":"agent_supplied","turn_id":"turn","request_id":"request"},
        "direction":"request_input","phase":"begin","fork_id":"fork","occurred_at_unix_nanos":1
    })).unwrap();
    Tier2Record::from_gateway_payload(
        &wire,
        BundleVersion {
            workspace_id: workspace.into(),
            control_epoch: epoch.into(),
            bundle_revision: 1,
            bundle_sha256: vec![7; 32],
        },
    )
    .unwrap()
}

#[test]
fn direct_managed_validation_checks_scope_and_producer_coordinates() {
    let authority = Authority::new("workspace", "accounting").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let valid = record("workspace", "accounting", "prod-1", "stream-1");
    authority
        .validate_direct_records(&[valid], deadline)
        .unwrap();

    let wrong_epoch = record("workspace", "other-epoch", "prod-1", "stream-1");
    assert_eq!(
        authority
            .validate_direct_records(&[wrong_epoch], deadline)
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    let wrong_workspace = record("other-ws", "accounting", "prod-1", "stream-1");
    assert_eq!(
        authority
            .validate_direct_records(&[wrong_workspace], deadline)
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    let bad_coords = record("workspace", "accounting", "bad producer", "stream-1");
    assert_eq!(
        authority
            .validate_direct_records(&[bad_coords], deadline)
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
}

#[test]
fn direct_tier2_still_requires_the_reviewed_pod_identity() {
    let caller = WorkloadIdentity {
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "uid".into(),
        workspace_id: None,
        binding_generation: 0,
    };
    let mut instance = InstanceIdentity {
        namespace: caller.namespace.clone(),
        service_account: caller.service_account.clone(),
        pod_name: caller.pod_name.clone(),
        pod_uid: caller.pod_uid.clone(),
        process_epoch: "process".into(),
    };
    check_instance(&caller, &instance).unwrap();
    for process_epoch in [
        String::new(),
        "x".repeat(257),
        "process with space".into(),
        "process\n".into(),
    ] {
        instance.process_epoch = process_epoch;
        assert_eq!(
            check_instance(&caller, &instance).unwrap_err().code(),
            Code::PermissionDenied
        );
    }
    instance.process_epoch = "x".repeat(256);
    check_instance(&caller, &instance).unwrap();
    instance.pod_uid = "another".into();
    assert_eq!(
        check_instance(&caller, &instance).unwrap_err().code(),
        Code::PermissionDenied
    );
}

#[test]
fn direct_grant_cache_bounds_entries_and_supports_invalidation() {
    let mut cache = DirectGrantCache::default();
    let sample_grant = |pod_uid: &str, channel: Tier2Channel| Tier2HolderGrant {
        authorization_id: format!("direct:{pod_uid}:{}", channel.as_str()),
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: pod_uid.into(),
        channels: vec![channel],
    };
    let sample_key = |pod_uid: &str, channel: Tier2Channel| DirectGrantKey {
        workspace_id: "enterprise/dev".into(),
        binding_generation: 1,
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: pod_uid.into(),
        channel,
    };

    for i in 0..=MAX_CACHED_DIRECT_GRANTS {
        let uid = format!("uid-{i}");
        cache.insert(
            sample_key(&uid, Tier2Channel::ConversationContent),
            sample_grant(&uid, Tier2Channel::ConversationContent),
        );
    }
    assert_eq!(cache.entries.len(), MAX_CACHED_DIRECT_GRANTS);
    assert!(
        cache
            .get(&sample_key("uid-0", Tier2Channel::ConversationContent))
            .is_none()
    );
    let newest = sample_key(
        &format!("uid-{MAX_CACHED_DIRECT_GRANTS}"),
        Tier2Channel::ConversationContent,
    );
    assert!(cache.get(&newest).is_some());
    cache.remove(&newest);
    assert!(cache.get(&newest).is_none());
}

#[test]
fn direct_grant_cache_isolates_workspace_and_binding_generation() {
    let mut cache = DirectGrantCache::default();
    let grant = Tier2HolderGrant {
        authorization_id: "direct:uid:content".into(),
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "uid".into(),
        channels: vec![Tier2Channel::ConversationContent],
    };
    let key_dev_g1 = DirectGrantKey {
        workspace_id: "enterprise/dev".into(),
        binding_generation: 1,
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "uid".into(),
        channel: Tier2Channel::ConversationContent,
    };
    cache.insert(key_dev_g1.clone(), grant);
    assert!(cache.get(&key_dev_g1).is_some());
    let key_dev_g2 = DirectGrantKey {
        binding_generation: 2,
        ..key_dev_g1.clone()
    };
    let key_support_g1 = DirectGrantKey {
        workspace_id: "enterprise/support".into(),
        ..key_dev_g1
    };
    assert!(cache.get(&key_dev_g2).is_none());
    assert!(cache.get(&key_support_g1).is_none());

    let authority = Authority::new("enterprise/dev", "epoch-1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let forged = record("enterprise/support", "epoch-1", "prod-1", "stream-1");
    assert_eq!(
        authority
            .validate_direct_records_with_mode(&[forged], deadline, true)
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
}
