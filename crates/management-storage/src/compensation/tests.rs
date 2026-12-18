use super::*;

// Output of the original T34 vectors.py input command on the synthetic preview.
const VECTOR: &str = include_str!("../../tests/compensation/vector-input.json");
const ACTIVE: Scope<'static> = Scope {
    workspace: "test-workspace",
    control_epoch: "test-epoch",
};

#[test]
fn original_vector_binds_serving_scope_and_rejects_stale_epoch() {
    let deletion: Deletion = serde_json::from_str(VECTOR).unwrap();
    deletion.validate(ACTIVE).unwrap();
    for scope in [
        Scope {
            control_epoch: "restored",
            ..ACTIVE
        },
        Scope {
            workspace: "another-workspace",
            ..ACTIVE
        },
    ] {
        assert!(matches!(deletion.validate(scope), Err(Error::WrongScope)));
    }
}

#[test]
fn same_id_requires_the_original_authorized_effect() {
    let deletion: Deletion = serde_json::from_str(VECTOR).unwrap();
    let digest = deletion.accepted_change_digest.as_str();
    let session = deletion.spec.session_id.as_str();
    assert!(deletion.matches_record(session, true, false, 100, digest));
    for (s, content, rollups, cutoff, accepted) in [
        ("other", true, false, 100, digest),
        (session, false, false, 100, digest),
        (session, true, true, 100, digest),
        (session, true, false, 101, digest),
        (session, true, false, 100, "another-digest"),
    ] {
        assert!(!deletion.matches_record(s, content, rollups, cutoff, accepted));
    }
}

#[test]
fn invalid_wire_values_are_rejected_before_local_deletion() {
    for (path, bad) in [
        ("/scope/operation_id", serde_json::json!("A".repeat(64))),
        ("/scope/operation_id", serde_json::json!("a".repeat(63))),
        ("/spec/session_id", serde_json::json!("")),
        ("/through_ms", serde_json::json!(-1)),
        ("/accepted_change_digest", serde_json::json!("sha256:short")),
    ] {
        let mut json: serde_json::Value = serde_json::from_str(VECTOR).unwrap();
        *json.pointer_mut(path).unwrap() = bad;
        let deletion: Deletion = serde_json::from_value(json).unwrap();
        assert!(
            matches!(deletion.validate(ACTIVE), Err(Error::Invalid)),
            "{path}"
        );
    }
}
