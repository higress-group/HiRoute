use super::*;

#[test]
fn legacy_request_finished_without_failure_reason_keeps_exact_bytes() {
    // Frozen from v0.6.5 revision 5ff9126ad88e, execution.rs RequestFinished.
    let legacy = r#"{"kind":"request_finished","outcome":"failed","attempts_started":0,"attempts_finished":0,"accepted_attempt_ordinal":null,"facts_completeness":"complete"}"#;
    let fact: ExecutionFactV1 = serde_json::from_str(legacy).unwrap();
    fact.validate().unwrap();
    assert!(matches!(
        &fact,
        ExecutionFactV1::RequestFinished {
            failure_reason: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_string(&fact).unwrap(), legacy);
}

#[test]
fn preattempt_failure_reason_roundtrips_with_execution_envelope() {
    let fact = ExecutionFactV1::RequestFinished {
        outcome: ExecutionRequestOutcomeV1::Failed,
        attempts_started: 0,
        attempts_finished: 0,
        accepted_attempt_ordinal: None,
        facts_completeness: FactsCompleteness::Complete,
        failure_reason: Some("dns_failed".into()),
        content_capture_enabled: None,
    };
    let mut envelope = envelope(1, fact, None);
    envelope.schema_digest =
        CanonicalDigest::parse(EXECUTION_FACT_PORT_DIGEST_WITH_FAILURE_REASON).unwrap();
    envelope.validate().unwrap();
    let bytes = serde_json::to_vec(&envelope).unwrap();
    let decoded: ExecutionFactEnvelopeV1 = serde_json::from_slice(&bytes).unwrap();
    decoded.validate().unwrap();
    assert_eq!(decoded, envelope);
}

#[test]
fn preattempt_failure_reason_rejects_free_form_and_inconsistent_evidence() {
    let valid = serde_json::json!({
        "kind": "request_finished", "outcome": "failed",
        "attempts_started": 0, "attempts_finished": 0,
        "accepted_attempt_ordinal": null, "facts_completeness": "complete",
        "failure_reason": "dns_failed"
    });
    for (field, value) in [
        (
            "failure_reason",
            serde_json::json!("secret credential detail"),
        ),
        ("outcome", serde_json::json!("accepted")),
        ("attempts_started", serde_json::json!(1)),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        let fact: ExecutionFactV1 = serde_json::from_value(invalid).unwrap();
        assert_eq!(fact.validate(), Err(ExecutionFactError::InvalidFact));
    }
    let fact: ExecutionFactV1 = serde_json::from_value(valid).unwrap();
    let mut envelope = envelope(1, fact, None);
    for digest in [
        EXECUTION_FACT_PORT_DIGEST_V2,
        EXECUTION_FACT_PORT_DIGEST_WITH_CONTENT_CAPTURE,
    ] {
        envelope.schema_digest = CanonicalDigest::parse(digest).unwrap();
        assert_eq!(envelope.validate(), Err(ExecutionFactError::InvalidFact));
        assert_eq!(
            envelope.validate_persisted_contract(),
            Err(ExecutionFactError::InvalidFact)
        );
    }
}
