use super::*;
use crate::agent_turn_history::ToolDeliveryHandoff;
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::adapters::continuation::{
    ActiveResponseDelivery, with_active_response_delivery,
};
use crate::server::core_runtime::profiles::fixed_reasoning;
use serde_json::json;

#[tokio::test(flavor = "current_thread")]
async fn shared_fingerprints_native_projector_captures_original_completed_tool_bytes() {
    let protocol = IngressProtocol::Responses;
    let profile = CandidateProtocolProfile::exact_portable_path(
        protocol,
        protocol,
        "physical",
        fixed_reasoning("fixed"),
    );
    let budget = BudgetTree::new(1024 * 1024, 1024 * 1024)
        .unwrap()
        .stream(1024 * 1024)
        .unwrap();
    let handoff = Arc::new(ToolDeliveryHandoff::default());
    let active =
        ActiveResponseDelivery::new(protocol, budget.clone()).with_tool_handoff(Some(handoff));
    let mode = FingerprintMode::shared(7, [2; 32]);
    let mut projector =
        NativeResponseProjector::new_for_attempt(&profile, false, "alias".into(), None, budget)
            .unwrap()
            .with_fingerprint_mode(&mode);
    let call = json!({"type":"function_call","id":"fc-1","call_id":"call-1","name":"run","arguments":"{\"a\":1,\"z\":2}","status":"completed"});
    let body = serde_json::to_vec(
        &json!({"id":"response-1","model":"physical","status":"completed","output":[call.clone()]}),
    )
    .unwrap();
    assert!(projector.take_tool_batch().is_none());
    let units =
        with_active_response_delivery(active, async { projector.feed(&body, true).unwrap() }).await;
    assert_eq!(
        units.last().unwrap().terminal,
        Some(NativeTerminalOutcome::Complete)
    );
    let (batch, _charge) = projector.take_tool_batch().unwrap();
    assert_eq!(batch.fingerprint_stamp(), mode.stamp());
    let expected =
        DeliveredToolBatch::from_completed_output_with_mode(&[call], |_| true, &mode).unwrap();
    assert_eq!(
        serde_json::to_value(&*batch).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
}
