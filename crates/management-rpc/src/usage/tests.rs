mod loss;
mod registration;

use hiroute_control_protocol::v1::{
    BundleVersion, InstanceIdentity, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_management_storage::{PgError, tier1::ReportError};
use tonic::Code;

use super::*;
use UsageStream::{ExecutionFact, NativeContinuation, RunRelation};

fn pod(uid: &str) -> WorkloadIdentity {
    WorkloadIdentity {
        namespace: "gateway".into(),
        service_account: "sa".into(),
        pod_name: "gateway-0".into(),
        pod_uid: uid.into(),
    }
}

fn claim(holder: &str) -> WalClaim {
    WalClaim {
        claim_uid: "pvc-uid".into(),
        holder: pod(holder),
        producers: [ExecutionFact, RunRelation, NativeContinuation]
            .map(|stream| WalProducer {
                producer_epoch: "original-producer".into(),
                stream,
                producer_id: "producer".into(),
                stream_id: "registered-stream".into(),
            })
            .into(),
    }
}

fn authority(holder: &str) -> UsageAuthority {
    UsageAuthority::new(
        "workspace".into(),
        "accounting-epoch".into(),
        vec![claim(holder)],
    )
    .unwrap()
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
fn only_explicit_attachment_authorizes_replay_after_pod_replacement() {
    let old = pod("original");
    let new = pod("replacement");
    let replay = report(&new);
    assert_eq!(
        authority("original")
            .authorize(&new, &replay)
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let reassigned = authority("replacement");
    reassigned.authorize(&new, &replay).unwrap();
    assert_eq!(
        reassigned
            .authorize(&old, &report(&old))
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        reassigned.authorize(&old, &replay).unwrap_err().code(),
        Code::PermissionDenied
    );
}

#[test]
fn process_epoch_and_other_streams_do_not_grant_producer_ownership() {
    let caller = pod("current");
    let mut wal = claim("current");
    wal.producers.pop();
    let assigned =
        UsageAuthority::new("workspace".into(), "accounting-epoch".into(), vec![wal]).unwrap();
    let mut batch = report(&caller);
    batch.instance.as_mut().unwrap().process_epoch = "original-producer".into();
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::PermissionDenied
    );
    batch.records.pop();
    assigned.authorize(&caller, &batch).unwrap();
    batch.records.last_mut().unwrap().producer_epoch = "other-pvc-producer".into();
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::PermissionDenied
    );
}

#[test]
fn recovery_keeps_outer_and_mixed_record_epochs_out_of_current_accounting() {
    let caller = pod("current");
    let assigned = authority("current");
    let mut batch = report(&caller);
    batch.control_epoch = "before-restore".into();
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::FailedPrecondition
    );
    batch.control_epoch = "accounting-epoch".into();
    let last = batch
        .records
        .last_mut()
        .unwrap()
        .bundle_version
        .as_mut()
        .unwrap();
    last.control_epoch = "before-restore".into();
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::FailedPrecondition
    );
    let last = batch
        .records
        .last_mut()
        .unwrap()
        .bundle_version
        .as_mut()
        .unwrap();
    last.control_epoch = "accounting-epoch".into();
    last.workspace_id = "other".into();
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::PermissionDenied
    );
}

#[test]
fn registered_stream_and_producer_must_match_both_envelopes_that_carry_them() {
    let caller = pod("current");
    let assigned = authority("current");
    for (index, envelope) in [
        (
            0,
            br#"{"producer":{"producer_id":"different","stream_id":"registered-stream"}}"#
                .as_slice(),
        ),
        (
            2,
            br#"{"producer_id":"producer","stream_id":"different"}"#.as_slice(),
        ),
    ] {
        let mut batch = report(&caller);
        batch.records[index].envelope = envelope.to_vec();
        assert_eq!(
            assigned.authorize(&caller, &batch).unwrap_err().code(),
            Code::PermissionDenied
        );
        batch.records[index].envelope.clear();
        assert_eq!(
            assigned.authorize(&caller, &batch).unwrap_err().code(),
            Code::InvalidArgument
        );
    }
}

#[test]
fn reject_ambiguous_claims_or_duplicate_stream_coordinates_even_with_different_holders() {
    for same_claim in [true, false] {
        let mut second = claim("other");
        if !same_claim {
            second.claim_uid = "other-claim".into();
        } else {
            second.producers.clear();
        }
        assert!(
            UsageAuthority::new(
                "workspace".into(),
                "epoch".into(),
                vec![claim("pod"), second]
            )
            .is_err()
        );
    }
    let mut unknown = claim("pod");
    unknown.producers[0].stream = UsageStream::Unspecified;
    assert!(UsageAuthority::new("workspace".into(), "epoch".into(), vec![unknown]).is_err());
}

#[test]
fn absent_scope_or_unsupported_stream_is_rejected() {
    let caller = pod("current");
    let assigned = authority("current");
    let mut batch = report(&caller);
    for stream in [0, 99] {
        batch.records[1].stream = stream;
        assert_eq!(
            assigned.authorize(&caller, &batch).unwrap_err().code(),
            Code::InvalidArgument
        );
    }
    batch.records[1].stream = RunRelation as i32;
    batch.records[1].bundle_version = None;
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::InvalidArgument
    );
    batch.instance = None;
    assert_eq!(
        assigned.authorize(&caller, &batch).unwrap_err().code(),
        Code::Unauthenticated
    );
}

#[test]
fn durable_writer_errors_are_rpc_failures() {
    for (error, expected) in [
        (ReportError::DataLoss, Code::DataLoss),
        (ReportError::Storage(PgError::Database), Code::Unavailable),
        (ReportError::WrongScope, Code::FailedPrecondition),
        (ReportError::InvalidRecord, Code::InvalidArgument),
    ] {
        assert_eq!(report_status(error).code(), expected);
    }
}

#[test]
fn wire_capture_requires_the_committed_producer_owner_even_for_an_allowed_pod() {
    let owner = pod("owner");
    let other = pod("other");
    let batch = report(&owner);
    let record = &batch.records[0];
    let instance = batch.instance.as_ref().unwrap();
    let mut owner_claim = claim("owner");
    owner_claim.claim_uid = "owner-volume".into();
    let mut other_claim = claim("other");
    other_claim.claim_uid = "other-volume".into();
    for producer in &mut other_claim.producers {
        producer.producer_epoch = "other-producer".into();
    }
    let allowed = UsageAuthority::new(
        "workspace".into(),
        "accounting-epoch".into(),
        vec![owner_claim, other_claim],
    )
    .unwrap();
    allowed
        .authorize_wire_origin(&owner, instance, record)
        .unwrap();
    let other_instance = report(&other).instance.unwrap();
    assert_eq!(
        allowed
            .authorize_wire_origin(&other, &other_instance, record)
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    // Restarting the current holder changes the process, not WAL ownership.
    let mut restarted = instance.clone();
    restarted.process_epoch = "restarted-process".into();
    allowed
        .authorize_wire_origin(&owner, &restarted, record)
        .unwrap();
    // Only a trusted mount reassignment authorizes the replacement Pod.
    authority("other")
        .authorize_wire_origin(&other, &other_instance, record)
        .unwrap();
    let mut unrelated_stream = record.clone();
    unrelated_stream.stream = UsageStream::RunRelation as i32;
    assert!(
        allowed
            .authorize_wire_origin(&owner, instance, &unrelated_stream)
            .is_err()
    );
}

#[test]
fn refusal_diagnostics_match_wal_hashes_and_never_echo_input() {
    let mut batch = report(&pod("private-pod"));
    batch.records[0].producer_epoch = "abc".into();
    assert_eq!(
        DeniedReport::Usage(&batch).diagnostic(),
        "rpc=ReportUsageBatch first_producer_epoch_sha256=ba7816bf8f01"
    );
    let mut loss = ReportLossEvidenceRequest {
        registration: b"abc".to_vec(),
        batch_id: "private-batch".into(),
        ..Default::default()
    };
    assert_eq!(
        DeniedReport::Loss(&loss).diagnostic(),
        "rpc=ReportLossEvidence registration_sha256=ba7816bf8f01"
    );
    loss.registration = b"secret\ncode=OK".to_vec();
    let line = DeniedReport::Loss(&loss).diagnostic();
    assert!(!line.contains("secret") && !line.contains('\n'));
    batch.records.clear();
    loss.registration.clear();
    assert_eq!(
        DeniedReport::Usage(&batch).diagnostic(),
        "rpc=ReportUsageBatch"
    );
    assert_eq!(
        DeniedReport::Loss(&loss).diagnostic(),
        "rpc=ReportLossEvidence"
    );
}
