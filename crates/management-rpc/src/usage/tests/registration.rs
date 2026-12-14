use super::*;
use crate::usage::registration::{ProducerBinding, WalMount, WalVolume};

const CURRENT: &str = "accounting-epoch";

fn volume(uid: &str) -> WalVolume {
    WalVolume {
        workspace_id: "workspace".into(),
        control_epoch: CURRENT.into(),
        claim_uid: uid.into(),
    }
}

fn mount(volume: WalVolume, pod_uid: &str) -> WalMount {
    WalMount {
        volume,
        holder: pod(pod_uid),
    }
}

fn bindings(volume: &WalVolume, producer_epoch: &str) -> Vec<ProducerBinding> {
    [ExecutionFact, RunRelation, NativeContinuation]
        .map(|stream| ProducerBinding {
            volume: volume.clone(),
            producer: WalProducer {
                stream,
                producer_epoch: producer_epoch.into(),
                producer_id: "producer".into(),
                stream_id: "registered-stream".into(),
            },
        })
        .into()
}

fn assemble(
    mounts: Vec<WalMount>,
    bindings: Vec<ProducerBinding>,
) -> Result<UsageAuthority, InvalidAssignment> {
    UsageAuthority::from_management_registrations(
        "workspace".into(),
        CURRENT.into(),
        mounts,
        bindings,
    )
}

#[test]
fn replacement_needs_new_mount_for_the_original_pvc() {
    let wal = volume("retained-pvc");
    let original = pod("uid-a");
    let replacement = pod("uid-b"); // Same namespace, SA and StatefulSet Pod name.
    let before = assemble(
        vec![mount(wal.clone(), "uid-a")],
        bindings(&wal, "original-producer"),
    )
    .unwrap();
    before.authorize(&original, &report(&original)).unwrap();
    assert_eq!(
        before
            .authorize(&replacement, &report(&replacement))
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );

    let mut registered = bindings(&wal, "original-producer");
    registered.extend(bindings(&wal, "second-producer"));
    let after = assemble(vec![mount(wal, "uid-b")], registered).unwrap();
    after
        .authorize(&replacement, &report(&replacement))
        .unwrap();
    let mut second_batch = report(&replacement);
    for record in &mut second_batch.records {
        record.producer_epoch = "second-producer".into();
    }
    after.authorize(&replacement, &second_batch).unwrap();
    assert_eq!(
        after
            .authorize(&original, &report(&original))
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        after
            .authorize(&original, &report(&replacement))
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
}

#[test]
fn producers_follow_their_own_volume_even_when_both_mounts_are_valid() {
    let a = volume("pvc-a");
    let b = volume("pvc-b");
    let mut registrations = bindings(&b, "other-producer");
    registrations.extend(bindings(&a, "original-producer"));
    let mut second_mount = mount(b, "uid-b");
    second_mount.holder.pod_name = "gateway-1".into();
    let caller = second_mount.holder.clone();
    let authority = assemble(vec![mount(a, "uid-a"), second_mount], registrations).unwrap();
    let mut batch = report(&caller);
    assert_eq!(
        authority.authorize(&caller, &batch).unwrap_err().code(),
        Code::PermissionDenied
    );
    for record in &mut batch.records {
        record.producer_epoch = "other-producer".into();
    }
    authority.authorize(&caller, &batch).unwrap();
}

#[test]
fn mismatched_or_ambiguous_material_rejects_the_snapshot() {
    let wal = volume("retained-pvc");
    for unmatched in [
        volume("recreated-pvc"),
        WalVolume {
            control_epoch: "old".into(),
            ..wal.clone()
        },
        WalVolume {
            workspace_id: "foreign".into(),
            ..wal.clone()
        },
    ] {
        let mut mixed = bindings(&wal, "original-producer");
        mixed.extend(bindings(&unmatched, "other-producer"));
        assert!(assemble(vec![mount(wal.clone(), "uid")], mixed).is_err());
    }
    let stale = WalVolume {
        control_epoch: "old".into(),
        ..wal.clone()
    };
    assert!(
        assemble(
            vec![mount(stale.clone(), "uid")],
            bindings(&stale, "original-producer")
        )
        .is_err()
    );
    assert!(
        assemble(
            vec![mount(wal.clone(), "old"), mount(wal.clone(), "new")],
            vec![]
        )
        .is_err()
    );
    let mut duplicate = bindings(&wal, "original-producer");
    duplicate.extend(bindings(&wal, "original-producer"));
    assert!(assemble(vec![mount(wal, "uid")], duplicate).is_err());
}

#[test]
fn mount_alone_or_self_reported_producer_grants_nothing() {
    let wal = volume("retained-pvc");
    let caller = pod("uid");
    let mut batch = report(&caller);
    batch.instance.as_mut().unwrap().process_epoch = "original-producer".into();
    for mounts in [vec![], vec![mount(wal, "uid")]] {
        let authority = assemble(mounts, vec![]).unwrap();
        assert_eq!(
            authority.authorize(&caller, &batch).unwrap_err().code(),
            Code::PermissionDenied
        );
    }
}

#[test]
fn active_mount_cannot_relabel_an_old_accounting_batch_or_record() {
    let wal = volume("retained-pvc");
    let authority = assemble(
        vec![mount(wal.clone(), "uid")],
        bindings(&wal, "original-producer"),
    )
    .unwrap();
    let caller = pod("uid");
    let mut batch = report(&caller);
    authority.authorize(&caller, &batch).unwrap();
    batch.control_epoch = "old".into();
    assert_eq!(
        authority.authorize(&caller, &batch).unwrap_err().code(),
        Code::FailedPrecondition
    );
    batch.control_epoch = CURRENT.into();
    batch.records[1]
        .bundle_version
        .as_mut()
        .unwrap()
        .control_epoch = "old".into();
    assert_eq!(
        authority.authorize(&caller, &batch).unwrap_err().code(),
        Code::FailedPrecondition
    );
}

#[test]
fn live_registration_requires_exact_session_for_new_and_retained_producers() {
    let wal = volume("pvc");
    let holder = pod("uid-a");
    let old = report(&holder);
    let mut new = old.clone();
    new.instance.as_mut().unwrap().process_epoch = "trusted-restarted-process".into();
    let mut producers = bindings(&wal, "original-producer");
    producers.extend(bindings(&wal, "restarted-producer"));
    let authority = UsageAuthority::from_live_registrations(
        "workspace".into(),
        CURRENT.into(),
        vec![mount(wal, "uid-a")],
        producers,
        [("pvc".into(), "trusted-restarted-process".into())].into(),
    )
    .unwrap();
    assert_eq!(
        authority.authorize(&holder, &old).unwrap_err().code(),
        Code::PermissionDenied
    );
    authority.authorize(&holder, &new).unwrap();
    for record in &mut new.records {
        record.producer_epoch = "restarted-producer".into();
    }
    authority.authorize(&holder, &new).unwrap();
    let old_uid = pod("replaced-pod-uid");
    assert_eq!(
        authority.authorize(&old_uid, &new).unwrap_err().code(),
        Code::PermissionDenied
    );
    new.control_epoch = "old-accounting-epoch".into();
    assert_eq!(
        authority.authorize(&holder, &new).unwrap_err().code(),
        Code::FailedPrecondition
    );
}
