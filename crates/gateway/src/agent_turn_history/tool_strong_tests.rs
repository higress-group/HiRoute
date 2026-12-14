use super::*;
use crate::runtime_fingerprint::strong_tests::replay;
use crate::server::core_runtime::adapters::decode_ingress_request;
use crate::server::request_plan::IngressProtocol;
use serde_json::json;

#[test]
fn shared_fingerprints_tool_batch_requires_confirmed_delivery_and_matching_generation() {
    let (root, manager, replay) = replay();
    let mode = FingerprintMode::shared(1, [5; 32]);
    let call = json!({"type":"function_call","call_id":"call-1","name":"run","arguments":"{\"z\":\"value\",\"a\":1}","status":"completed"});
    let batch = DeliveredToolBatch::from_completed_output_with_mode(
        std::slice::from_ref(&call),
        |_| true,
        &mode,
    )
    .unwrap();
    assert!(
        DeliveredToolBatch::from_completed_output_with_mode(
            std::slice::from_ref(&call),
            |_| false,
            &mode
        )
        .is_none()
    );
    let mut request = decode_ingress_request(
        IngressProtocol::Responses,
        &json!({"model":"route","input":[
            call,{"type":"function_call_output","call_id":"call-1","output":"ok"}
        ]}),
    )
    .unwrap();
    crate::content_ref::externalize_model_request(&mut request, &replay, 0).unwrap();
    let measure = |mode: &FingerprintMode| {
        ToolResultSuffix::measure_with_mode(
            &request,
            request.native_history_layout().unwrap(),
            0,
            &replay,
            &mut FingerprintBudget::default(),
            mode,
        )
        .unwrap()
    };
    assert!(batch.matches(&measure(&mode)));
    assert!(!batch.matches(&measure(&FingerprintMode::shared(2, [5; 32]))));
    assert_eq!(replay.runtime_fingerprint_computations(), 0);
    let retained = batch.retained_bytes();
    let batch: DeliveredToolBatch =
        serde_json::from_slice(&serde_json::to_vec(&batch).unwrap()).unwrap();
    let handoff = ToolDeliveryHandoff::default();
    handoff.prepare((
        Arc::new(batch),
        replay
            .budget()
            .reserve(
                hiroute_gateway_core::runtime::body::MemoryRole::SemanticState,
                retained,
            )
            .unwrap(),
    ));
    assert!(handoff.prepared_batch().is_some());
    assert!(handoff.delivered_batch().is_none());
    handoff.confirm();
    assert!(handoff.delivered_batch().unwrap().matches(&measure(&mode)));
    drop(handoff);
    drop(request);
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shared_fingerprints_tool_serialization_refuses_local_and_unknown_version() {
    let call = json!({"type":"function_call","call_id":"call-1","name":"run","arguments":"{}"});
    let local =
        DeliveredToolBatch::from_completed_output(std::slice::from_ref(&call), |_| true).unwrap();
    assert!(serde_json::to_vec(&local).is_err());
    let mut written = Vec::new();
    assert!(serde_json::to_writer(&mut written, &local).is_err());
    assert!(written.is_empty());
    let mode = FingerprintMode::shared(1, [5; 32]);
    let strong =
        DeliveredToolBatch::from_completed_output_with_mode(&[call], |_| true, &mode).unwrap();
    assert_eq!(strong.fingerprint_stamp(), mode.stamp());
    let mut json = serde_json::to_value(strong).unwrap();
    json[1]["input_version"] = json!(999);
    assert!(serde_json::from_value::<DeliveredToolBatch>(json).is_err());
}
