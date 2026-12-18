//! Pure admission regressions; TokenReview and PG effects remain separate gates.
use super::*;
use hiroute_control_protocol::v1::BundleVersion;
use serde_json::json;
use tonic::Code;

fn pod(uid: &str) -> WorkloadIdentity {
    WorkloadIdentity {
        namespace: "gateway".into(),
        service_account: "gateway-sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: uid.into(),
    }
}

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

fn assignment(holder: WorkloadIdentity) -> Tier2ProducerAssignment {
    Tier2ProducerAssignment {
        channel: Tier2Channel::ConversationContent,
        producer_id: "gateway-content".into(),
        producer_epoch: "producer-original".into(),
        stream_id: "stream-original".into(),
        holder,
    }
}

#[test]
fn producer_admission_needs_the_exact_registered_holder_scope_and_stream() {
    let authority =
        Authority::new("workspace", "accounting", vec![assignment(pod("uid-a"))]).unwrap();
    let valid = record(
        "workspace",
        "accounting",
        "producer-original",
        "stream-original",
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    authority
        .authorize(&pod("uid-a"), &[valid], deadline)
        .unwrap();
    for (caller, rejected, code) in [
        (
            pod("uid-b"),
            record(
                "workspace",
                "accounting",
                "producer-original",
                "stream-original",
            ),
            Code::PermissionDenied,
        ),
        (
            pod("uid-a"),
            record(
                "workspace",
                "accounting",
                "producer-other",
                "stream-original",
            ),
            Code::PermissionDenied,
        ),
        (
            pod("uid-a"),
            record(
                "workspace",
                "accounting",
                "producer-original",
                "stream-other",
            ),
            Code::PermissionDenied,
        ),
        (
            pod("uid-a"),
            record(
                "foreign",
                "accounting",
                "producer-original",
                "stream-original",
            ),
            Code::FailedPrecondition,
        ),
        (
            pod("uid-a"),
            record(
                "workspace",
                "old-accounting",
                "producer-original",
                "stream-original",
            ),
            Code::FailedPrecondition,
        ),
    ] {
        assert_eq!(
            authority
                .authorize(&caller, &[rejected], deadline)
                .unwrap_err()
                .code(),
            code
        );
    }
    let mut lifecycle = assignment(pod("uid-a"));
    lifecycle.channel = Tier2Channel::Lifecycle;
    let wrong_channel = Authority::new("workspace", "accounting", vec![lifecycle]).unwrap();
    assert_eq!(
        wrong_channel
            .authorize(
                &pod("uid-a"),
                &[record(
                    "workspace",
                    "accounting",
                    "producer-original",
                    "stream-original"
                )],
                deadline
            )
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
}

#[test]
fn ambiguous_assignments_and_mismatched_instance_are_refused() {
    assert!(
        Authority::new(
            "workspace",
            "accounting",
            vec![assignment(pod("uid-a")), assignment(pod("uid-b"))]
        )
        .is_err()
    );
    let caller = pod("uid-a");
    let mut instance = InstanceIdentity {
        namespace: caller.namespace.clone(),
        service_account: caller.service_account.clone(),
        pod_name: caller.pod_name.clone(),
        pod_uid: caller.pod_uid.clone(),
        process_epoch: "process-a".into(),
    };
    check_instance(&caller, &instance).unwrap();
    instance.pod_uid = "uid-b".into();
    assert_eq!(
        check_instance(&caller, &instance).unwrap_err().code(),
        Code::PermissionDenied
    );
    instance.pod_uid = caller.pod_uid.clone();
    instance.process_epoch.clear();
    assert_eq!(
        check_instance(&caller, &instance).unwrap_err().code(),
        Code::PermissionDenied
    );
}

#[test]
fn holder_grants_limit_channels_and_do_not_override_another_exact_owner() {
    let caller = pod("uid-a");
    let mut authority =
        Authority::new("workspace", "accounting", vec![assignment(pod("uid-b"))]).unwrap();
    let grant = Tier2HolderGrant {
        authorization_id: "operator-grant-a".into(),
        claim_uid: "wal-volume-a".into(),
        namespace: caller.namespace.clone(),
        service_account: caller.service_account.clone(),
        pod_name: caller.pod_name.clone(),
        pod_uid: caller.pod_uid.clone(),
        channels: vec![Tier2Channel::Lifecycle],
    };
    authority.holders.insert(
        (
            caller.namespace.clone(),
            caller.service_account.clone(),
            caller.pod_name.clone(),
            caller.pod_uid.clone(),
            Tier2Channel::Lifecycle,
        ),
        grant,
    );
    assert!(
        authority
            .authorize_or_holder(
                &caller,
                Tier2Channel::Lifecycle,
                "lifecycle-producer",
                "process-random",
                "stream-random"
            )
            .unwrap()
            .is_some()
    );
    assert!(
        authority
            .authorize_or_holder(
                &pod("uid-other"),
                Tier2Channel::Lifecycle,
                "lifecycle-producer",
                "process-random",
                "stream-random"
            )
            .is_err()
    );
    assert!(
        authority
            .authorize_or_holder(
                &caller,
                Tier2Channel::ConversationContent,
                "content-producer",
                "process-random",
                "stream-random"
            )
            .is_err()
    );
    assert!(
        authority
            .authorize_or_holder(
                &caller,
                Tier2Channel::ConversationContent,
                "gateway-content",
                "producer-original",
                "stream-original"
            )
            .is_err()
    );
    assert!(authority.assignments.len() == 1); // Holder lookup never installs a tuple grant.
}

fn managed_authority(uid: Option<&str>) -> Authority {
    let mounts: Vec<_> = uid
        .map(|uid| WalMount {
            volume: crate::usage::registration::WalVolume {
                workspace_id: "workspace".into(),
                control_epoch: "accounting".into(),
                claim_uid: "claim-a".into(),
            },
            holder: pod(uid),
        })
        .into_iter()
        .collect();
    let grants = managed_grants("workspace", "accounting", &mounts).unwrap();
    let mut authority = Authority::new("workspace", "accounting", Vec::new()).unwrap();
    authority.set_holders(&grants).unwrap();
    authority
}

fn check_holder<'a>(admission: &'a Admission, uid: &str) -> Result<&'a str, Code> {
    admission
        .authority()
        .and_then(|authority| {
            authority.authorize_or_holder(
                &pod(uid),
                Tier2Channel::Lifecycle,
                "producer",
                "producer-epoch",
                "stream",
            )
        })
        .map(|grant| grant.unwrap().authorization_id.as_str())
        .map_err(|status| status.code())
}

#[tokio::test]
async fn managed_reload_replaces_pod_uid_and_withdraws_revoked_claim() {
    let mut admission = Admission::Active(managed_authority(Some("uid-a")));
    let original = check_holder(&admission, "uid-a").unwrap().to_owned();
    assert_eq!(
        check_holder(&admission, "uid-b"),
        Err(Code::PermissionDenied)
    );

    admission
        .refresh(async { Ok(Some(managed_authority(Some("uid-b")))) })
        .await
        .unwrap();
    assert_eq!(
        check_holder(&admission, "uid-a"),
        Err(Code::PermissionDenied)
    );
    assert_ne!(check_holder(&admission, "uid-b").unwrap(), original);

    admission
        .refresh(async { Ok(Some(managed_authority(None))) })
        .await
        .unwrap();
    assert_eq!(
        check_holder(&admission, "uid-b"),
        Err(Code::PermissionDenied)
    );
}

#[tokio::test]
async fn managed_reload_fences_on_invalid_projection_or_install_and_can_recover() {
    let mut admission = Admission::Active(managed_authority(Some("uid-a")));
    admission.refresh(async { Ok(None) }).await.unwrap();
    assert_eq!(
        check_holder(&admission, "uid-a"),
        Err(Code::FailedPrecondition)
    );
    admission
        .refresh(async { Ok(Some(managed_authority(Some("uid-a")))) })
        .await
        .unwrap();
    assert!(check_holder(&admission, "uid-a").is_ok());

    assert!(
        admission
            .refresh(async { Err(InvalidTier2Configuration) })
            .await
            .is_err()
    );
    assert_eq!(
        check_holder(&admission, "uid-a"),
        Err(Code::FailedPrecondition)
    );

    admission
        .refresh(async { Ok(Some(managed_authority(Some("uid-b")))) })
        .await
        .unwrap();
    assert!(check_holder(&admission, "uid-b").is_ok());

    admission = Admission::Fenced;
    assert!(
        admission
            .refresh(async { Ok(Some(managed_authority(Some("uid-b")))) })
            .await
            .is_err()
    );
    assert_eq!(
        check_holder(&admission, "uid-b"),
        Err(Code::FailedPrecondition)
    );
}

#[tokio::test]
async fn cancelled_managed_reload_leaves_the_previous_holder_fenced() {
    let mut admission = Admission::Active(managed_authority(Some("uid-a")));
    {
        let refresh = admission.refresh(std::future::pending());
        tokio::pin!(refresh);
        assert!(futures::poll!(&mut refresh).is_pending());
    }
    assert_eq!(
        check_holder(&admission, "uid-a"),
        Err(Code::FailedPrecondition)
    );
}
