//! Direct receipt messages, independent of the Gateway's delivery implementation.
use hiroute_control_protocol::v1::UsageRecord;
use prost::Message;

/// The fixture is a JSON array of protobuf-encoded `UsageRecord` byte arrays.
pub fn captured() -> Vec<UsageRecord> {
    let path = std::env::var("HIROUTE_USAGE_CAPTURE")
        .expect("HIROUTE_USAGE_CAPTURE must name direct UsageRecord messages");
    let messages: Vec<Vec<u8>> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(!messages.is_empty(), "direct usage capture is empty");
    messages
        .into_iter()
        .map(|bytes| UsageRecord::decode(bytes.as_slice()).unwrap())
        .collect()
}
