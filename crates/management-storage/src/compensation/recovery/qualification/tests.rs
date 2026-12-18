use super::*;

fn plan() -> Value {
    let empty = Inventory {
        count: 0,
        sha256: CanonicalDigest::of_bytes(b"").as_str()[7..].into(),
    };
    json!({"workspace":"recovery-owned","next_epoch":"next","checkpoint_epoch":"checkpoint","recovery_id":"actual-recovery",
        "checkpoint_inventory_sha256":"a".repeat(64),"epoch_inputs":{"workspace_id":"recovery-owned","control_epoch":"next","checkpoint_control_epoch":"checkpoint",
            "deletion_head":0,"deletion_floor":0,"deletion_barriers":empty,"budget_periods":empty,"shared_state_ready":false,
            "compensation":{"status":"staged","head":0,"jobs":empty,"replicas":empty,"generation_floors":[],"shared_barriers_ready":false,"local_witnesses":{"count":0}}}})
}

#[test]
fn only_exact_unready_epoch_input_binding_is_accepted() {
    let valid = plan();
    assert!(parse(&valid).is_ok());
    for (path, value) in [
        ("/epoch_inputs/workspace_id", json!("foreign")),
        ("/epoch_inputs/control_epoch", json!("checkpoint")),
        ("/epoch_inputs/checkpoint_control_epoch", json!("unrelated")),
        ("/epoch_inputs/shared_state_ready", json!(true)),
        (
            "/epoch_inputs/compensation/shared_barriers_ready",
            json!(true),
        ),
        ("/epoch_inputs/compensation/status", json!("absent")),
        ("/epoch_inputs/compensation/head", json!(-1)),
        ("/epoch_inputs/compensation/local_witnesses/count", json!(1)),
        ("/epoch_inputs/deletion_floor", json!(1)),
        ("/checkpoint_inventory_sha256", json!("A".repeat(64))),
        ("/epoch_inputs/compensation/jobs/sha256", json!("short")),
    ] {
        let mut candidate = valid.clone();
        *candidate.pointer_mut(path).unwrap() = value;
        assert!(parse(&candidate).is_err(), "{path}");
    }
}

#[test]
fn global_deletion_frontier_keeps_the_existing_full_u64_domain() {
    let mut value = plan();
    value["epoch_inputs"]["deletion_head"] = json!(u64::MAX);
    value["epoch_inputs"]["deletion_floor"] = json!(u64::MAX);
    assert_eq!(parse(&value).unwrap().deletion_head, u64::MAX);
}

#[test]
fn actual_generation_rows_are_unique_positive_and_canonical() {
    let rows = vec![Generation {
        session_id: "session-original".into(),
        generation: "17".into(),
    }];
    assert_eq!(generations(&rows).unwrap()["session-original"], 17);
    assert!(generations(&[rows[0].clone(), rows[0].clone()]).is_err());
    for value in ["0", "-1", "01", "1.0", "18446744073709551616"] {
        assert!(
            generations(&[Generation {
                session_id: "session-original".into(),
                generation: value.into()
            }])
            .is_err()
        );
    }
    assert!(
        generations(&[Generation {
            session_id: String::new(),
            generation: "1".into()
        }])
        .is_err()
    );
    assert!(
        generations(&[Generation {
            session_id: "session-original".into(),
            generation: u64::MAX.to_string()
        }])
        .is_ok()
    );
}
