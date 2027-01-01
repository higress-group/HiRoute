use super::*;
use hiroute_control_protocol::{
    billing::{BillingKind, CallKind},
    v1::{BundleVersion, InstanceIdentity},
};
use tonic::Code;

fn caller() -> NodeIdentity {
    NodeIdentity {
        node_id: "ab".repeat(32),
        workspace_id: "billing-workspace".into(),
        node_generation: 1,
    }
}

fn request(caller: &NodeIdentity) -> AppendBillingEventRequest {
    let event = BillingEvent {
        request_id: "billing-request".into(),
        attempt_id: "billing-attempt".into(),
        session_id: None,
        occurred_at_ms: 1,
        model: "synthetic-model".into(),
        provider_id: "synthetic-provider".into(),
        provider_request_id: None,
        usage_complete: false,
        key_id: None,
        reservation_id: None,
        pricing: None,
        call: CallKind::Model,
        kind: BillingKind::Intent,
    };
    AppendBillingEventRequest {
        instance: Some(InstanceIdentity {
            node_id: caller.node_id.clone(),
            process_epoch: "billing-process".into(),
        }),
        bundle_version: Some(BundleVersion {
            workspace_id: caller.workspace_id.clone(),
            control_epoch: "billing-epoch".into(),
            bundle_revision: 1,
            bundle_sha256: vec![],
        }),
        event: serde_json::to_vec(&event).unwrap(),
    }
}

fn rejection(caller: &NodeIdentity, request: &AppendBillingEventRequest) -> Code {
    match validate(caller, request) {
        Err(status) => status.code(),
        Ok(_) => panic!("expected billing admission failure"),
    }
}

#[test]
fn billing_admission_binds_the_live_process_workspace_and_bundle() {
    let caller = caller();
    let original = request(&caller);
    let (_, _, event) = validate(&caller, &original).unwrap();
    assert_eq!(event.attempt_id, "billing-attempt");
    let mut request = original.clone();
    request.instance = None;
    assert_eq!(rejection(&caller, &request), Code::PermissionDenied);
    for forged in ["ff".repeat(32), "".into()] {
        request = original.clone();
        request.instance.as_mut().unwrap().node_id = forged;
        assert_eq!(rejection(&caller, &request), Code::PermissionDenied);
    }
    for process in ["".into(), "bad process".into(), "x".repeat(257)] {
        request = original.clone();
        request.instance.as_mut().unwrap().process_epoch = process;
        assert_eq!(rejection(&caller, &request), Code::PermissionDenied);
    }
    request = original.clone();
    request.bundle_version.as_mut().unwrap().workspace_id = "another-workspace".into();
    assert_eq!(rejection(&caller, &request), Code::PermissionDenied);
    request = original.clone();
    request.bundle_version.as_mut().unwrap().bundle_revision = 0;
    assert_eq!(rejection(&caller, &request), Code::InvalidArgument);
    request = original.clone();
    request
        .bundle_version
        .as_mut()
        .unwrap()
        .control_epoch
        .clear();
    assert_eq!(rejection(&caller, &request), Code::InvalidArgument);
    request = original;
    request.bundle_version = None;
    assert_eq!(rejection(&caller, &request), Code::InvalidArgument);
}

#[test]
fn billing_admission_rejects_invalid_event_before_any_append() {
    let caller = caller();
    let mut request = request(&caller);
    for payload in [vec![], b"not-json".to_vec(), b"{}".to_vec()] {
        request.event = payload;
        assert_eq!(rejection(&caller, &request), Code::InvalidArgument);
    }
}
