//! Synthetic identity/time variations of direct usage records isolate deletion
//! barrier behavior. These are not another captured production request.
use hiroute_control_protocol::v1::UsageRecord;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub fn new_request(
    original: &[UsageRecord],
    source: &str,
    id: &str,
    first_at_ms: i64,
) -> Vec<UsageRecord> {
    let selected = original
        .iter()
        .filter(|r| r.request_id == source)
        .collect::<Vec<_>>();
    let first = selected
        .iter()
        .map(|r| {
            serde_json::from_slice::<Value>(&r.envelope).unwrap()["occurred_at_unix_nanos"]
                .as_u64()
                .unwrap()
        })
        .min()
        .unwrap();
    selected
        .into_iter()
        .enumerate()
        .map(|(index, r)| {
            let mut row = r.clone();
            let mut body: Value = serde_json::from_slice(&r.envelope).unwrap();
            let sequence = index as u64 + 1;
            let event = format!("{id}-event-{sequence}");
            let producer = format!("{id}-producer");
            body["correlation"]["request_id"] = json!(id);
            body["sequence"] = json!(sequence);
            body["event_id"] = json!(event);
            body["producer"]["producer_epoch"] = json!(producer);
            let elapsed = body["occurred_at_unix_nanos"].as_u64().unwrap() - first;
            body["occurred_at_unix_nanos"] = json!(first_at_ms as u64 * 1_000_000 + elapsed);
            if let Some(attempt) = body["attempt_id"].as_str() {
                body["attempt_id"] = json!(format!("{id}-{attempt}"));
            }
            row.request_id = id.into();
            row.producer_epoch = producer;
            row.sequence = sequence;
            row.event_id = event;
            row.envelope = serde_json::to_vec(&body).unwrap();
            row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
            row
        })
        .collect()
}
