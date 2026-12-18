use super::*;
use hiroute_control_protocol::loss::v1::ReportLossEvidenceRequest;
use hiroute_management_storage::tier1::loss::{LossError, StorageLossError};

fn evidence(caller: &WorkloadIdentity) -> ReportLossEvidenceRequest {
    let identities = ["execution_fact", "run_relation", "native_continuation"].map(|channel| {
        serde_json::json!({
            "channel": channel,
            "producer_id": "producer",
            "producer_epoch": "original-producer",
            "stream_id": "registered-stream"
        })
    });
    ReportLossEvidenceRequest {
        instance: report(caller).instance,
        workspace_id: "workspace".into(),
        control_epoch: "accounting-epoch".into(),
        batch_id: "loss-batch".into(),
        registration: serde_json::to_vec(&serde_json::json!({
            "schema_version": "hiroute.gateway.tier1-producers/v1",
            "possible_tail_gap": true,
            "identities": identities
        }))
        .unwrap(),
        declarations: vec![],
    }
}

#[test]
fn registration_without_ordinary_records_resolves_only_trusted_original_scope() {
    let caller = pod("replacement");
    let request = evidence(&caller);
    let assigned = authority("replacement");
    let scope = assigned.authorize_loss(&caller, &request).unwrap();
    assert_eq!(scope.workspace, "workspace");
    assert_eq!(scope.control_epoch, "accounting-epoch");
    assert_eq!(scope.claim_uid, "pvc-uid");
    assert_eq!(scope.identities.len(), 3);

    let mut stale = evidence(&caller);
    stale.control_epoch = "before-restore".into();
    assert_eq!(
        assigned.authorize_loss(&caller, &stale).unwrap_err().code(),
        Code::FailedPrecondition
    );
    let empty = UsageAuthority::new("workspace".into(), "accounting-epoch".into(), vec![]).unwrap();
    assert_eq!(
        empty.authorize_loss(&caller, &request).unwrap_err().code(),
        Code::FailedPrecondition
    );
}

#[test]
fn producer_registration_cannot_borrow_other_claims_or_pod_ownership() {
    let caller = pod("current");
    let request = evidence(&caller);
    assert_eq!(
        authority("previous")
            .authorize_loss(&caller, &request)
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let mut first = claim("current");
    let third = first.producers.pop().unwrap();
    let second = WalClaim {
        claim_uid: "other-pvc".into(),
        holder: caller.clone(),
        producers: vec![third],
    };
    let assigned = UsageAuthority::new(
        "workspace".into(),
        "accounting-epoch".into(),
        vec![first, second],
    )
    .unwrap();
    assert_eq!(
        assigned
            .authorize_loss(&caller, &request)
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
}

#[test]
fn loss_evidence_checks_workload_scope_and_registration_before_storage() {
    let caller = pod("current");
    let assigned = authority("current");
    let mut request = evidence(&caller);
    request.instance.as_mut().unwrap().pod_uid = "other".into();
    assert_eq!(
        assigned
            .authorize_loss(&caller, &request)
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let mut request = evidence(&caller);
    request.workspace_id = "other".into();
    assert_eq!(
        assigned
            .authorize_loss(&caller, &request)
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let mut request = evidence(&caller);
    request.registration = br#"{"possible_tail_gap":true}"#.to_vec();
    assert_eq!(
        assigned
            .authorize_loss(&caller, &request)
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
}

#[test]
fn loss_authority_bounds_both_batch_dimensions() {
    let caller = pod("current");
    let assigned = authority("current");
    let mut request = evidence(&caller);
    request
        .declarations
        .resize(PgPool::MAX_TIER1_LOSS_DECLARATIONS, vec![]);
    // Trailing JSON whitespace keeps the same registration at the exact byte limit.
    request
        .registration
        .resize(PgPool::MAX_TIER1_LOSS_REGISTRATION_BYTES, b' ');
    assert!(assigned.authorize_loss(&caller, &request).is_ok());

    request.declarations.push(vec![]);
    let error = assigned.authorize_loss(&caller, &request).unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("declarations"));

    request.declarations.pop();
    request.registration.push(b' ');
    let error = assigned.authorize_loss(&caller, &request).unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("registration"));
}

#[test]
fn loss_commit_failures_cannot_become_evidence_acknowledgements() {
    for (error, code) in [
        (StorageLossError::WrongScope, Code::FailedPrecondition),
        (StorageLossError::Conflict, Code::DataLoss),
        (
            StorageLossError::Evidence(LossError::Conflict),
            Code::DataLoss,
        ),
        (
            StorageLossError::Evidence(LossError::Digest),
            Code::InvalidArgument,
        ),
        (
            StorageLossError::Storage(PgError::Database),
            Code::Unavailable,
        ),
    ] {
        assert_eq!(loss_status(error).code(), code);
    }
}
