use super::*;
use serde_json::{Value, json};

fn registered() -> Value {
    let volume = json!({"workspace_id":"workspace","control_epoch":"committed-epoch","claim_uid":"operator-pvc-uid"});
    json!({"schema":SCHEMA,"workspace_id":"workspace","control_epoch":"committed-epoch",
        "mounts":[{"volume":volume,"holder":{"namespace":"gateway-system","service_account":"gateway","pod_name":"gateway-0","pod_uid":"reviewed-pod-uid"}}],
        "producers":[{"volume":volume,"producer":{"producer_epoch":"original-startup-epoch","stream":"execution_fact","producer_id":"original-producer","stream_id":"original-stream"}}]})
}
fn construct(value: Value) -> Result<UsageAuthority, String> {
    let value =
        serde_json::from_value(value).map_err(|_| "configuration decode refused".to_owned())?;
    authority(
        value,
        "workspace",
        "committed-epoch",
        "gateway-system",
        "gateway",
    )
}

#[test]
fn operator_file_is_explicit_and_closes_without_current_generation() {
    assert!(construct(registered()).is_ok());
    for field in ["workspace_id", "control_epoch", "schema"] {
        let mut value = registered();
        value[field] = json!("untrusted-or-stale");
        assert!(construct(value).is_err(), "{field}");
    }
}

#[test]
fn original_volume_scope_is_never_rewritten_from_the_outer_generation() {
    for section in ["mounts", "producers"] {
        for field in ["workspace_id", "control_epoch", "claim_uid"] {
            let mut value = registered();
            value[section][0]["volume"][field] = json!("different-origin");
            assert!(construct(value).is_err(), "{section}/{field}");
        }
    }
    for field in ["namespace", "service_account"] {
        let mut value = registered();
        value["mounts"][0]["holder"][field] = json!("another-workload");
        assert!(construct(value).is_err(), "{field}");
    }
}

#[test]
fn ambiguous_or_self_asserted_records_cannot_create_a_receiver_authority() {
    for section in ["mounts", "producers"] {
        let mut value = registered();
        let first = value[section][0].clone();
        value[section].as_array_mut().unwrap().push(first);
        assert!(construct(value).is_err());
    }
    let mut value = registered();
    value["mounts"] = json!([]);
    assert!(construct(value).is_err());
    let mut value = registered();
    value["producers"][0]["producer"]["stream"] = json!("unknown_stream");
    assert!(construct(value).is_err());
    let mut value = registered();
    value["report_claim"] = json!({"pod_uid":"reviewed-pod-uid"});
    assert!(construct(value).is_err());
    assert!(
        construct(json!({"schema":"hiroute.gateway-wal-producers/v1","producers":[]})).is_err()
    );
}

#[test]
fn mounted_trusted_input_requires_an_absolute_regular_current_file() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("management-registrations.json");
    std::fs::write(&path, serde_json::to_vec(&registered()).unwrap()).unwrap();
    assert!(
        read_authority(
            &path,
            "workspace",
            "committed-epoch",
            "gateway-system",
            "gateway"
        )
        .is_ok()
    );
    assert!(
        read_authority(
            Path::new("management-registrations.json"),
            "workspace",
            "committed-epoch",
            "gateway-system",
            "gateway"
        )
        .is_err()
    );
    assert!(
        read_authority(
            root.path(),
            "workspace",
            "committed-epoch",
            "gateway-system",
            "gateway"
        )
        .is_err()
    );
    std::fs::write(&path, b"not valid protected input").unwrap();
    assert!(
        read_authority(
            &path,
            "workspace",
            "committed-epoch",
            "gateway-system",
            "gateway"
        )
        .is_err()
    );
}
