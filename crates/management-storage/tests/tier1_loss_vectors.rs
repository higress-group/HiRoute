//! Replay the frozen T37 contract captures through the receiver component.
//! Ordinary coordinates represent records already validated and recovered from a
//! verified T13 WAL. T94 may have committed only a subset. This component does not admit or account those records.
use hiroute_management_storage::tier1::loss::{Alert, Identity, LossReceiver};
use serde_json::Value;
use sha2::{Digest, Sha256};

const MIXED: &str = include_str!("fixtures/tier1-loss/mixed-before-report.jsonl");
const REGISTRATION_ONLY: &str = include_str!("fixtures/tier1-loss/registration-only.jsonl");

fn input(capture: &str) -> (Vec<Value>, Vec<Value>) {
    let mut lines = capture.lines();
    let registrations = serde_json::from_str(lines.next().unwrap()).unwrap();
    let rows = lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (registrations, rows)
}

fn register(receiver: &mut LossReceiver, registrations: &[Value]) {
    for registration in registrations {
        receiver
            .register(&serde_json::to_vec(registration).unwrap())
            .unwrap();
    }
}

fn identity(row: &Value) -> Identity {
    serde_json::from_value(row["identity"].clone()).unwrap()
}

fn replay(receiver: &mut LossReceiver, rows: &[Value]) {
    for row in rows {
        if row["gap"] == true {
            receiver.declare(&serde_json::to_vec(row).unwrap()).unwrap();
        } else {
            receiver
                .observe_durable(
                    &identity(row),
                    row["sequence"].as_u64().unwrap(),
                    row["event_id"].as_str().unwrap(),
                    row["envelope_sha256"].as_str().unwrap(),
                )
                .unwrap();
        }
    }
}

fn boot_a(rows: &[Value]) -> Identity {
    identity(
        rows.iter()
            .find(|row| row["identity"]["producer_epoch"] == "boot-a-run_relation")
            .unwrap(),
    )
}

fn exact(receiver: &LossReceiver, identity: &Identity) -> Vec<(Vec<(u64, u64)>, u64)> {
    receiver
        .projection(identity)
        .unwrap()
        .alerts
        .into_iter()
        .filter_map(|alert| match alert {
            Alert::Exact { ranges, count } => Some((ranges, count)),
            Alert::PossibleTail => None,
        })
        .collect()
}

fn assert_tail(receiver: &LossReceiver, identity: &Identity) {
    assert!(
        receiver
            .projection(identity)
            .unwrap()
            .alerts
            .iter()
            .any(|alert| matches!(alert, Alert::PossibleTail))
    );
}

#[test]
fn frozen_mixed_capture_retains_declaration_and_subtracts_recovered_records() {
    assert_eq!(
        format!("{:x}", Sha256::digest(MIXED.as_bytes())),
        "376005453d9089b73e5de7aec593d48e5b126f46029c37f923c7ecdd1a7f2f78"
    );
    let (registrations, rows) = input(MIXED);
    let mut receiver = LossReceiver::default();
    register(&mut receiver, &registrations);
    replay(&mut receiver, &rows);
    let owner = boot_a(&rows);

    assert_eq!(exact(&receiver, &owner), vec![(vec![(2, 2), (4, 4)], 2)]);
    assert_tail(&receiver, &owner);
    let declarations = receiver.projection(&owner).unwrap().declarations;
    assert_eq!(declarations.len(), 1);
    let declaration = declarations[0];
    assert_eq!(
        declaration.event_id,
        "gap:run_relation-stream:2:4:sink_failed"
    );
    assert_eq!(declaration.first_sequence, 2);
    assert_eq!(declaration.last_sequence, 4);
    assert_eq!(declaration.reason, "sink_failed");
    assert_eq!(
        declaration.envelope_sha256,
        "dabdaface530483f6260d007b1f0725cb0576019a23054f95701985accf51fc7"
    );
    println!(
        "{}",
        serde_json::to_string(&receiver.projection(&owner).unwrap()).unwrap()
    );
}

#[test]
fn frozen_capture_replay_and_out_of_order_delivery_are_idempotent() {
    let (registrations, rows) = input(MIXED);
    let mut receiver = LossReceiver::default();
    register(&mut receiver, &registrations);
    replay(&mut receiver, &rows);
    register(&mut receiver, &registrations);
    replay(&mut receiver, &rows);
    let mut reversed = rows.clone();
    reversed.reverse();
    replay(&mut receiver, &reversed);
    let mut reverse_receiver = LossReceiver::default();
    register(&mut reverse_receiver, &registrations);
    replay(&mut reverse_receiver, &reversed);
    let owner = boot_a(&rows);
    assert_eq!(exact(&reverse_receiver, &owner), exact(&receiver, &owner));
    assert_eq!(exact(&receiver, &owner), vec![(vec![(2, 2), (4, 4)], 2)]);
    assert_eq!(receiver.projection(&owner).unwrap().declarations.len(), 1);

    let gap = rows.iter().find(|row| row["gap"] == true).unwrap();
    assert!(!receiver.declare(&serde_json::to_vec(gap).unwrap()).unwrap());
    let ordinary = rows.iter().find(|row| row["gap"] == false).unwrap();
    assert!(
        !receiver
            .observe_durable(
                &identity(ordinary),
                ordinary["sequence"].as_u64().unwrap(),
                ordinary["event_id"].as_str().unwrap(),
                ordinary["envelope_sha256"].as_str().unwrap(),
            )
            .unwrap()
    );
}

#[test]
fn missing_ordinary_coordinates_alone_do_not_declare_loss() {
    let (registrations, rows) = input(MIXED);
    let mut receiver = LossReceiver::default();
    register(&mut receiver, &registrations);
    let ordinary: Vec<_> = rows
        .iter()
        .filter(|row| row["gap"] == false)
        .cloned()
        .collect();
    replay(&mut receiver, &ordinary);
    let owner = boot_a(&rows);
    assert!(exact(&receiver, &owner).is_empty());
    assert!(receiver.projection(&owner).unwrap().declarations.is_empty());
    assert_tail(&receiver, &owner);
}

#[test]
fn frozen_registration_only_crash_capture_has_three_unknown_tails() {
    assert_eq!(
        format!("{:x}", Sha256::digest(REGISTRATION_ONLY.as_bytes())),
        "8198ae9437cd39abcc608c562c5811120e8732e2259fea83f164c0e1267b474c"
    );
    let (registrations, rows) = input(REGISTRATION_ONLY);
    assert!(rows.is_empty());
    let mut receiver = LossReceiver::default();
    register(&mut receiver, &registrations);
    register(&mut receiver, &registrations);
    let identities = registrations[0]["identities"].as_array().unwrap();
    assert_eq!(identities.len(), 3);
    for value in identities {
        let owner: Identity = serde_json::from_value(value.clone()).unwrap();
        let alerts = receiver.projection(&owner).unwrap().alerts;
        assert_eq!(alerts.len(), 1);
        assert!(matches!(alerts[0], Alert::PossibleTail));
        assert!(receiver.projection(&owner).unwrap().declarations.is_empty());
        println!(
            "{}",
            serde_json::to_string(&receiver.projection(&owner).unwrap()).unwrap()
        );
    }
}

#[test]
fn frozen_old_epoch_remains_separate_even_when_event_ids_repeat() {
    let (registrations, rows) = input(MIXED);
    let mut receiver = LossReceiver::default();
    register(&mut receiver, &registrations);
    replay(&mut receiver, &rows);
    let old_row = rows
        .iter()
        .find(|row| row["identity"]["producer_epoch"] == "boot-b-run_relation")
        .unwrap();
    assert_eq!(old_row["event_id"], "relation-1");
    assert_eq!(old_row["bundle_version"]["control_epoch"], "scope-old");
    let old_owner = identity(old_row);
    assert!(exact(&receiver, &old_owner).is_empty());
    assert!(
        receiver
            .projection(&old_owner)
            .unwrap()
            .declarations
            .is_empty()
    );
    assert_tail(&receiver, &old_owner);
    assert_eq!(
        exact(&receiver, &boot_a(&rows)),
        vec![(vec![(2, 2), (4, 4)], 2)]
    );
}
