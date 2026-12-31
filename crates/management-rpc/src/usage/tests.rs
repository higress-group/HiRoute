use super::*;
use UsageStream::{ExecutionFact, NativeContinuation, RunRelation};
use hiroute_control_protocol::v1::{InstanceIdentity, UsageRecord, UsageStream};
use tonic::Code;
fn pod(uid: &str) -> WorkloadIdentity {
    WorkloadIdentity {
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: uid.into(),
        workspace_id: None,
        binding_generation: 0,
    }
}

fn report(caller: &WorkloadIdentity) -> ReportUsageBatchRequest {
    let records = [ExecutionFact, RunRelation, NativeContinuation]
        .map(|stream| UsageRecord {
            bundle_version: Some(BundleVersion {
                workspace_id: "workspace".into(),
                control_epoch: "accounting-epoch".into(),
                ..Default::default()
            }),
            producer_epoch: "original-producer".into(),
            stream: stream as i32,
            // This suite exercises admission before the T94 full envelope validation.
            envelope: match stream {
                ExecutionFact => {
                    br#"{"producer":{"producer_id":"producer","stream_id":"registered-stream"}}"#
                        .to_vec()
                }
                NativeContinuation => {
                    br#"{"producer_id":"producer","stream_id":"registered-stream"}"#.to_vec()
                }
                _ => vec![],
            },
            ..Default::default()
        })
        .into();
    ReportUsageBatchRequest {
        instance: Some(InstanceIdentity {
            namespace: caller.namespace.clone(),
            service_account: caller.service_account.clone(),
            pod_name: caller.pod_name.clone(),
            pod_uid: caller.pod_uid.clone(),
            process_epoch: "unrelated-new-process".into(),
        }),
        control_epoch: "accounting-epoch".into(),
        batch_id: "batch".into(),
        records,
    }
}

#[test]
fn direct_admission_requires_reviewed_instance_identity_and_bounded_process_epoch() {
    let caller = pod("direct-pod");
    let mut batch = report(&caller);
    authorize_direct(&caller, &batch, "workspace", "accounting-epoch").unwrap();

    // Mixed-workspace batch must be rejected with PermissionDenied.
    batch.records[1]
        .bundle_version
        .as_mut()
        .unwrap()
        .workspace_id = "other-workspace".into();
    assert_eq!(
        authorize_direct(&caller, &batch, "workspace", "accounting-epoch")
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    batch.records[1]
        .bundle_version
        .as_mut()
        .unwrap()
        .workspace_id = "workspace".into();

    batch.instance.as_mut().unwrap().pod_uid = "other-pod".into();
    assert_eq!(
        authorize_direct(&caller, &batch, "workspace", "accounting-epoch")
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    batch.instance.as_mut().unwrap().pod_uid = caller.pod_uid.clone();
    for process_epoch in [String::new(), "x".repeat(257)] {
        batch.instance.as_mut().unwrap().process_epoch = process_epoch;
        assert_eq!(
            authorize_direct(&caller, &batch, "workspace", "accounting-epoch")
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
    }
    for process_epoch in ["x".repeat(256), "process with space".into()] {
        batch.instance.as_mut().unwrap().process_epoch = process_epoch;
        authorize_direct(&caller, &batch, "workspace", "accounting-epoch").unwrap();
    }
    batch.instance.as_mut().unwrap().process_epoch = "process".into();
    batch.control_epoch = "old-epoch".into();
    assert_eq!(
        authorize_direct(&caller, &batch, "workspace", "accounting-epoch")
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
}

#[test]
fn direct_batch_validation_failures_are_invalid_arguments() {
    assert_eq!(
        direct_report_status(ReportError::InvalidRecord).code(),
        Code::InvalidArgument
    );
    assert_eq!(
        direct_report_status(ReportError::DataLoss).code(),
        Code::AlreadyExists
    );
}
