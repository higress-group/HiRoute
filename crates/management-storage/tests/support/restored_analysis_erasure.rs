//! Observe the authorized deletion separately from the pure-serving invariant.
use super::{NOW, SESSION, common::Fixture};
use hiroute_domain::*;
use hiroute_management_storage::PgPool;
use serde_json::{Value, json};

pub(super) fn snapshot(f: &Fixture, w: &WorkspaceId, epoch: &str) -> Value {
    f.runtime().block_on(async {
        let pool=PgPool::open(f.config("runtime")).await.unwrap();
        let db=pool.get().await.unwrap();
        let mut result=serde_json::Map::new();
        for (name,table) in [
            ("requests","observation_query_request"),("numeric","observation_query_numeric_version"),
            ("meta","observation_query_meta"),("content","observation_query_content"),
            ("chunks","observation_query_content_chunk"),("reason","observation_analysis_reason_decision"),
            ("request_tombstones","observation_query_tombstone"),
            ("session_tombstones","observation_query_session_tombstone"),
            ("sessions","observation_query_legacy_session"),
        ] {
            let raw:String=db.query_one(&format!("SELECT COALESCE(jsonb_agg(body ORDER BY body->>'request_id',body::text),'[]'::jsonb)::text FROM(SELECT to_jsonb(t) AS body FROM {table} t WHERE workspace=$1 AND control_epoch=$2) selected"),&[&w.as_str(),&epoch]).await.unwrap().get(0);
            result.insert(name.into(),serde_json::from_str(&raw).unwrap());
        }
        Value::Object(result)
    })
}

pub(super) fn table_digests(state: &Value) -> Value {
    Value::Object(
        state
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, rows)| (name.clone(), json!(CanonicalDigest::of(rows).unwrap())))
            .collect(),
    )
}

fn rows<'a>(state: &'a Value, name: &str) -> &'a [Value] {
    state[name].as_array().unwrap()
}

fn sessions(state: &Value) -> std::collections::BTreeMap<String, Value> {
    let values = rows(state, "sessions")
        .iter()
        .map(|row| (row["session_id"].as_str().unwrap().to_owned(), row.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(values.len(), rows(state, "sessions").len());
    values
}

fn assert_meta_step(before: &Value, after: &Value, cleared_attribution: bool) {
    assert_eq!(rows(before, "meta").len(), 1);
    let mut expected = before["meta"].clone();
    for field in ["revision", "visibility", "quality_revision"] {
        let attribution = i64::from(field == "revision" && cleared_attribution);
        expected[0][field] = json!(before["meta"][0][field].as_i64().unwrap() + 1 + attribution);
    }
    assert_eq!(
        after["meta"], expected,
        "only the authorized erasure fence and a proven attribution-clear event advance this epoch"
    );
}

fn assert_tombstones(
    before: &Value,
    after: &Value,
    workspace: &WorkspaceId,
    epoch: &str,
    through: i64,
    content_only: bool,
    rollups: bool,
) {
    let mut expected = Vec::new();
    for request in rows(before, "requests") {
        expected.push(json!({"workspace":workspace,"control_epoch":epoch,
            "request_id":request["request_id"],"session_id":SESSION,
            "content_only":content_only,"delete_rollups":rollups,"deleted_at_ms":NOW}));
    }
    assert_eq!(after["request_tombstones"], json!(expected));
    assert_eq!(
        after["session_tombstones"],
        json!([{"workspace":workspace,"control_epoch":epoch,
        "session_id":SESSION,"content_only":content_only,"delete_rollups":rollups,
        "deleted_at_ms":NOW,"through_ms":through}])
    );
}

pub(super) fn assert_content_only(
    before: &Value,
    after: &Value,
    workspace: &WorkspaceId,
    epoch: &str,
    through: i64,
) {
    assert_eq!(rows(before, "requests").len(), 2);
    assert!(rows(before, "request_tombstones").is_empty());
    assert!(rows(before, "session_tombstones").is_empty());
    let mut expected = before["requests"].clone();
    for request in expected.as_array_mut().unwrap() {
        // These seeded facts have no inlined sensitive reasons. All safe facts,
        // settlement, models and original IDs must remain byte-for-byte equal.
        assert!(request["quality"].is_null() && request["timeline_facts"].is_null());
        assert!(!request["finished_at_ms"].is_null());
        request["receipt"] = Value::Null;
        request["content_completeness"] = json!("partial");
    }
    assert_eq!(
        after["requests"], expected,
        "content-only preserves every other request column"
    );
    assert_eq!(
        after["numeric"], before["numeric"],
        "content-only preserves the original safe E inputs"
    );
    for name in ["content", "chunks", "reason"] {
        assert!(
            rows(after, name).is_empty(),
            "{epoch}: {name} remains after erasure"
        );
    }
    let mut expected_sessions = sessions(before);
    let selected = expected_sessions
        .get_mut(SESSION)
        .expect("selected session exists");
    selected["content_completeness"] = json!("deleted");
    selected["tombstone_reason"] = json!("user_deleted");
    selected["updated_at_ms"] = json!(NOW);
    assert_eq!(
        sessions(after),
        expected_sessions,
        "only the selected session changes; every unrelated session column is preserved"
    );
    assert_meta_step(before, after, false);
    assert_tombstones(before, after, workspace, epoch, through, true, false);
}

pub(super) fn assert_full(
    before: &Value,
    after: &Value,
    workspace: &WorkspaceId,
    epoch: &str,
    through: i64,
) {
    assert_eq!(rows(before, "requests").len(), 2);
    for name in ["requests", "content", "chunks", "reason"] {
        assert!(
            rows(after, name).is_empty(),
            "{epoch}: {name} survives full deletion"
        );
    }
    assert!(
        rows(before, "requests")
            .iter()
            .all(|r| r["session_id"] == SESSION)
    );
    let mut untouched_sessions = sessions(before);
    let selected = untouched_sessions
        .remove(SESSION)
        .expect("selected session existed");
    // After the final selected request is removed, the existing retention
    // cleanup clears its legacy agent attribution before removing the session.
    // A nonempty -> empty change fires numeric_session_attribution exactly once;
    // its general revision is separate from the final erasure visibility fence.
    let cleared_attribution = !selected["agent_id"].as_str().unwrap().is_empty();
    assert_eq!(
        sessions(after),
        untouched_sessions,
        "full deletion removes only the selected session and preserves all unrelated rows"
    );
    assert_meta_step(before, after, cleared_attribution);
    assert_tombstones(before, after, workspace, epoch, through, false, true);
}
