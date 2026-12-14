//! Source regressions prepared for the unified-main validation lane.
use super::*;
use hiroute_control_protocol::v1::BundleVersion;
use prost::Message;
use serde_json::{Value, json};

fn source(workspace: &str) -> BundleVersion {
    BundleVersion {
        workspace_id: workspace.into(),
        control_epoch: "accounting".into(),
        bundle_revision: 7,
        bundle_sha256: vec![9; 32],
    }
}
fn begin() -> Value {
    json!({"schema_version":CONVERSATION_CONTENT_SCHEMA_V2,"schema_digest":CONVERSATION_CONTENT_PORT_DIGEST_V2,
        "channel":"conversation_content","producer":{"component":"gateway-content","revision":"test","producer_id":"gateway-content","producer_epoch":"producer-a","stream_id":"content-a"},
        "sequence":1,"event_id":"content-begin","correlation":{"workspace_id":"workspace","conversation_id":"session","session_scope":"conversation","correlation_provenance":"agent_supplied","turn_id":"turn","request_id":"request"},
        "direction":"request_input","phase":"begin","fork_id":"input-fork","occurred_at_unix_nanos":1000000})
}

#[test]
fn frozen_payload_admission_keeps_original_source_and_rejects_cross_scope() {
    let bytes = serde_json::to_vec(&begin()).unwrap();
    let record = Tier2Record::from_gateway_payload(&bytes, source("workspace")).unwrap();
    assert_eq!(
        record.encoded_bytes(),
        bytes.len() + source("workspace").encoded_len()
    );
    assert_eq!(record.source().bundle_revision, 7);
    assert_eq!(record.channel(), Tier2Channel::ConversationContent);
    assert_eq!(record.stream().producer_epoch.as_str(), "producer-a");
    assert!(Tier2Record::from_gateway_payload(&bytes, source("other")).is_err());
    let mut unknown = begin();
    unknown["producer_secret"] = json!("forbidden");
    assert!(
        Tier2Record::from_gateway_payload(
            &serde_json::to_vec(&unknown).unwrap(),
            source("workspace")
        )
        .is_err()
    );
}

#[test]
fn gap_heartbeat_does_not_become_a_lifecycle_or_content_body() {
    let mut heartbeat = json!({"schema_version":OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1,"channel":"conversation_content",
        "producer":begin()["producer"].clone(),"sequence":4,"event_id":"gap-four","loss_watermark":{"first_sequence":1,"last_sequence":4,"reason":"queue_full"},"completeness_delta":"partial"});
    let record = Tier2Record::from_gateway_payload(
        &serde_json::to_vec(&heartbeat).unwrap(),
        source("workspace"),
    )
    .unwrap();
    assert!(matches!(record.payload, record::Payload::Gap(_)));
    assert!(record.request_id().is_none());
    heartbeat["loss_watermark"]["last_sequence"] = json!(3);
    assert!(
        Tier2Record::from_gateway_payload(
            &serde_json::to_vec(&heartbeat).unwrap(),
            source("workspace")
        )
        .is_err()
    );
}
