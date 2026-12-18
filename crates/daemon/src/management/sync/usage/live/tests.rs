use super::*;
use serde_json::{Value, json};

fn scope() -> Scope {
    Scope {
        workspace: "workspace".into(),
        epoch: "epoch".into(),
        namespace: "gateway-ns".into(),
        service_account: "gateway-sa".into(),
    }
}

fn projection(revision: u64) -> Value {
    let volume = json!({"workspace_id":"workspace","control_epoch":"epoch","claim_uid":"claim-a"});
    json!({
        "schema": SCHEMA,
        "revision": revision,
        "registrations": {
            "schema": super::super::SCHEMA,
            "workspace_id":"workspace",
            "control_epoch":"epoch",
            "mounts":[{"volume":volume,"holder":{
                "namespace":"gateway-ns","service_account":"gateway-sa","pod_name":"gateway-0","pod_uid":"uid-a"
            }}],
            "producers":[{"volume":volume,"producer":{
                "stream":"execution_fact","producer_epoch":"producer-a","producer_id":"producer","stream_id":"stream"
            }}]
        },
        "sessions":[{"claim_uid":"claim-a","process_epoch":"process-a"}],
        "revoked_producers":[]
    })
}

fn parsed(value: &Value) -> Snapshot {
    decode(&serde_json::to_vec(value).unwrap()).unwrap()
}

#[test]
fn revision_history_preserves_origins_and_revocations() {
    let initial = projection(1);
    let prior = parsed(&initial);
    prior.compile(&scope()).unwrap();
    prior.check_history(&prior).unwrap();

    let mut restarted = projection(2);
    restarted["sessions"][0]["process_epoch"] = json!("process-b");
    let mut add = restarted["registrations"]["producers"][0].clone();
    add["producer"]["producer_epoch"] = json!("producer-b");
    restarted["registrations"]["producers"]
        .as_array_mut()
        .unwrap()
        .push(add);
    let updated = parsed(&restarted);
    updated.check_history(&prior).unwrap();
    updated.compile(&scope()).unwrap();
    assert!(prior.check_history(&updated).is_err());

    let mut takeover = restarted.clone();
    takeover["revision"] = json!(3);
    takeover["registrations"]["mounts"][0]["holder"]["pod_uid"] = json!("uid-b");
    assert!(parsed(&takeover).check_history(&updated).is_err());
    takeover["sessions"][0]["process_epoch"] = json!("process-c");
    parsed(&takeover).check_history(&updated).unwrap();

    let mut changed_binding = restarted.clone();
    changed_binding["revision"] = json!(3);
    changed_binding["registrations"]["producers"][0]["producer"]["stream_id"] =
        json!("another-stream");
    assert!(parsed(&changed_binding).check_history(&updated).is_err());
    let mut foreign_epoch = restarted.clone();
    foreign_epoch["registrations"]["control_epoch"] = json!("foreign");
    assert!(parsed(&foreign_epoch).compile(&scope()).is_err());

    let mut withdrawn = restarted.clone();
    withdrawn["revision"] = json!(3);
    withdrawn["revoked_producers"] =
        json!([{"stream":"execution_fact","producer_epoch":"producer-a"}]);
    withdrawn["sessions"][0]["process_epoch"] = Value::Null;
    let withdrawn = parsed(&withdrawn);
    withdrawn.check_history(&updated).unwrap();
    assert!(withdrawn.compile(&scope()).unwrap().1.is_empty());
    restarted["revision"] = json!(4);
    assert!(parsed(&restarted).check_history(&withdrawn).is_err());
    restarted["sessions"][0]["process_epoch"] = Value::Null;
    assert!(parsed(&restarted).check_history(&withdrawn).is_err());
}

#[test]
#[cfg(unix)]
fn reload_checks_projected_replacements_and_persists_the_revision_floor() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let source = root.join("projection.json");
    let checkpoint = root.join("checkpoint.json");
    let config = || WalAuthorityReloadDeployment {
        interval_ms: 50,
        checkpoint_file: checkpoint.clone(),
    };
    let write = |value: &Value| {
        durable::write_private_atomic(&source, &serde_json::to_vec(value).unwrap()).unwrap();
    };
    write(&projection(1));
    let (mut running, _, mounts) = Refresh::open(config(), source.clone(), scope()).unwrap();
    assert_eq!(mounts.len(), 1);
    assert!(Refresh::open(config(), source.clone(), scope()).is_err());
    assert!(running.refresh().unwrap().is_none());
    write(&projection(2));
    assert_eq!(running.refresh().unwrap().unwrap().2, 2);
    std::fs::remove_file(&source).unwrap();
    assert!(running.refresh().is_err());
    write(&projection(1));
    assert!(running.refresh().is_err());
    let mut reused = projection(2);
    reused["sessions"][0]["process_epoch"] = json!("different");
    write(&reused);
    assert!(running.refresh().is_err());
    drop(running);

    write(&projection(1));
    assert!(Refresh::open(config(), source.clone(), scope()).is_err());
    write(&projection(2));
    Refresh::open(config(), source, scope()).unwrap();
}

#[test]
#[cfg(unix)]
fn live_snapshots_replace_managed_tier2_mounts_and_drop_revoked_claims_on_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let source = root.join("projection.json");
    let config = || WalAuthorityReloadDeployment {
        interval_ms: 50,
        checkpoint_file: root.join("checkpoint.json"),
    };
    let write = |value: &Value| {
        durable::write_private_atomic(&source, &serde_json::to_vec(value).unwrap()).unwrap();
    };
    write(&projection(1));
    let (mut refresh, _, initial) = Refresh::open(config(), source.clone(), scope()).unwrap();
    assert_eq!(initial[0].holder.pod_uid, "uid-a");

    let mut replacement = projection(2);
    replacement["registrations"]["mounts"][0]["holder"]["pod_uid"] = json!("uid-b");
    replacement["sessions"][0]["process_epoch"] = json!("process-b");
    write(&replacement);
    let (_, mounts, revision) = refresh.refresh().unwrap().unwrap();
    assert_eq!(revision, 2);
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0].volume.claim_uid, initial[0].volume.claim_uid);
    assert_eq!(mounts[0].holder.pod_uid, "uid-b");

    replacement["revision"] = json!(3);
    replacement["sessions"][0]["process_epoch"] = Value::Null;
    write(&replacement);
    assert!(refresh.refresh().unwrap().unwrap().1.is_empty());
    drop(refresh);
    assert!(
        Refresh::open(config(), source, scope())
            .unwrap()
            .2
            .is_empty()
    );
}

#[test]
fn malformed_sessions_cannot_implicitly_revoke_or_merge_claims() {
    let mut missing = projection(1);
    missing["sessions"][0]
        .as_object_mut()
        .unwrap()
        .remove("process_epoch");
    assert!(decode(&serde_json::to_vec(&missing).unwrap()).is_err());
    let mut duplicate = projection(1);
    duplicate["sessions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"claim_uid":"claim-a","process_epoch":"different"}));
    assert!(parsed(&duplicate).compile(&scope()).is_err());
}
