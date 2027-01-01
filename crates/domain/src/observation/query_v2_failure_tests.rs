use super::*;
use serde_json::{Value, json};

#[test]
fn released_safe_fact_and_default_facts_query_keep_their_wire_shape() {
    // Field order and omissions from the v0.6.5 (5ff9126ad88e) safe fact DTO.
    let legacy = r#"{"event_id":"finish","sequence":1,"original_digest":"fixture","occurred_at_ms":100,"event_kind":"request_finished","attempt_ordinal":null,"native_model":null,"input_tokens":null,"output_tokens":null,"cache_read_tokens":null,"cache_write_tokens":null,"reasoning_tokens":null,"outcome":"failed","sensitive_fields_deleted":false}"#;
    let mut fact: ObservationSafeFactV2 = serde_json::from_str(legacy).unwrap();
    assert_eq!(fact.failure_reason, None);
    assert_eq!(fact.attempt_failure, None);
    assert_eq!(serde_json::to_string(&fact).unwrap(), legacy);

    fact.failure_reason = Some(ObservationRequestFailureReasonV1::RequestSendGuardRejected);
    let encoded = serde_json::to_value(&fact).unwrap();
    assert_eq!(encoded["failure_reason"], "request_send_guard_rejected");
    assert_eq!(
        serde_json::from_value::<ObservationSafeFactV2>(encoded).unwrap(),
        fact
    );
    fact.omit_failure_evidence();
    assert_eq!(serde_json::to_string(&fact).unwrap(), legacy);

    let query = json!({"request_id":"request-1", "limit":50, "cursor":null});
    let mut explicit_false = query.clone();
    explicit_false["include_failure_evidence"] = json!(false);
    for input in [query.clone(), explicit_false] {
        let decoded: ObservationFactsQueryV2 = serde_json::from_value(input).unwrap();
        assert!(!decoded.include_failure_evidence);
        assert_eq!(serde_json::to_value(decoded).unwrap(), query);
    }
    let mut explicit_true = query;
    explicit_true["include_failure_evidence"] = json!(true);
    let decoded: ObservationFactsQueryV2 = serde_json::from_value(explicit_true.clone()).unwrap();
    assert!(decoded.include_failure_evidence);
    assert_eq!(serde_json::to_value(decoded).unwrap(), explicit_true);
}

#[test]
fn safe_failure_codes_match_execution_contract_and_drop_unrecognized_text() {
    let contract: Value = serde_json::from_str(super::super::EXECUTION_PRODUCT_CONTRACT).unwrap();
    for code in contract["request_failure_evidence"]["values"]
        .as_array()
        .unwrap()
    {
        let reason = ObservationRequestFailureReasonV1::from_code(code.as_str().unwrap()).unwrap();
        assert_eq!(serde_json::to_value(reason).unwrap(), *code);
    }
    for unknown in ["future_code", "private diagnostic details", "unknown"] {
        assert_eq!(ObservationRequestFailureReasonV1::from_code(unknown), None);
        let reason: ObservationRequestFailureReasonV1 =
            serde_json::from_value(json!(unknown)).unwrap();
        assert_eq!(reason, ObservationRequestFailureReasonV1::Unknown);
        assert_eq!(serde_json::to_value(reason).unwrap(), "unknown");
    }
}
