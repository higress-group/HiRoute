#[path = "adapter.rs"]
mod adapter;

use adapter::authenticated_identity;
use hiroute_control_protocol::v1::{InstanceIdentity, SyncConfigRequest};
use hiroute_management_rpc::WorkloadIdentity;
use tonic::Code;

fn inputs() -> (WorkloadIdentity, SyncConfigRequest) {
    (
        WorkloadIdentity {
            namespace: "gateways".into(),
            service_account: "gateway".into(),
            pod_name: "gateway-a".into(),
            pod_uid: "uid-a".into(),
        },
        SyncConfigRequest {
            workspace_id: "workspace-a".into(),
            instance: Some(InstanceIdentity {
                namespace: "gateways".into(),
                service_account: "gateway".into(),
                pod_name: "gateway-a".into(),
                pod_uid: "uid-a".into(),
                process_epoch: "0123456789abcdef0123456789abcdef".into(),
            }),
            ..Default::default()
        },
    )
}

#[test]
fn reviewed_identity_keeps_the_request_process_scope() {
    let _fence_entry = adapter::fence_authenticated_sync;
    let (caller, request) = inputs();
    let identity = authenticated_identity(&caller, &request, "workspace-a").unwrap();
    assert_eq!(identity.process_epoch, "0123456789abcdef0123456789abcdef");
    assert!(std::ptr::eq(identity, request.instance.as_ref().unwrap()));
}

#[test]
fn each_identity_field_and_workspace_are_bound_before_database_access() {
    for field in 0..5 {
        let (caller, mut request) = inputs();
        let identity = request.instance.as_mut().unwrap();
        match field {
            0 => identity.namespace = "other".into(),
            1 => identity.service_account = "other".into(),
            2 => identity.pod_name = "other".into(),
            3 => identity.pod_uid = "other".into(),
            4 => request.workspace_id = "other".into(),
            _ => unreachable!(),
        }
        assert_eq!(
            authenticated_identity(&caller, &request, "workspace-a")
                .err()
                .unwrap()
                .code(),
            Code::PermissionDenied,
        );
    }
    let (caller, mut request) = inputs();
    request.instance = None;
    assert_eq!(
        authenticated_identity(&caller, &request, "workspace-a")
            .err()
            .unwrap()
            .code(),
        Code::Unauthenticated,
    );
}
