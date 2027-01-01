use super::*;
use crate::runtime_fingerprint::strong_tests::replay;
use crate::server::core_runtime::adapters::decode_ingress_request;
use crate::server::core_runtime::model_ir::ResponseItemStatus;
use crate::server::request_plan::IngressProtocol;
use serde_json::json;

#[test]
fn shared_fingerprints_boundary_matches_original_accepted_text_and_spilled_input() {
    let (root, manager, replay) = replay();
    let mode = FingerprintMode::shared(1, [9; 32]);
    let text = "完整已接收回复".repeat(500);
    let mut capture = BoundaryCapture::with_mode(&mode);
    for chunk in text.chars().collect::<Vec<_>>().chunks(17) {
        capture.accept(&ModelEvent::TextDelta {
            index: 0,
            text: chunk.iter().collect(),
        });
    }
    capture.accept(&ModelEvent::TextFinished {
        index: 0,
        text: text.clone(),
        annotations: vec![],
        status: ResponseItemStatus::Completed,
        final_phase: None,
    });
    let mut request = decode_ingress_request(
        IngressProtocol::Responses,
        &json!({"model":"route","input":[
            {"role":"assistant","content":text},{"role":"user","content":"next"}
        ]}),
    )
    .unwrap();
    crate::content_ref::externalize_model_request(&mut request, &replay, 0).unwrap();
    let measure = |mode: &FingerprintMode| {
        incoming_evidence_with_mode(
            &request,
            0,
            &replay,
            &mut FingerprintBudget::default(),
            mode,
        )
        .unwrap()
    };
    assert_eq!(
        capture.evidence().unwrap().matches(measure(&mode)),
        Some(false)
    );
    assert_eq!(replay.runtime_fingerprint_computations(), 0);
    assert_eq!(
        capture
            .evidence()
            .unwrap()
            .matches(measure(&FingerprintMode::shared(2, [9; 32]))),
        None
    );
    assert_eq!(
        capture
            .evidence()
            .unwrap()
            .matches(measure(&FingerprintMode::Local)),
        None
    );
    let encoded = serde_json::to_vec(&capture.evidence().unwrap()).unwrap();
    let decoded: BoundaryEvidence = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.matches(measure(&mode)), Some(false));
    drop(request);
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shared_fingerprints_boundary_never_accepts_erased_or_budget_truncated_output() {
    let mode = FingerprintMode::shared(1, [9; 32]);
    let mut capture = BoundaryCapture::with_mode(&mode);
    capture.accept(&ModelEvent::TextDelta {
        index: 0,
        text: "accepted".into(),
    });
    capture.accept(&ModelEvent::TextFinished {
        index: 0,
        text: String::new(),
        annotations: vec![],
        status: ResponseItemStatus::Completed,
        final_phase: None,
    });
    assert!(capture.evidence().is_none());
    let mut budget = FingerprintBudget::default();
    budget
        .bytes(crate::context_hold::fingerprint::MAX_BYTES)
        .unwrap();
    assert!(text_digest("not a complete proof", None, &mut budget, &mode).is_none());
}

#[test]
fn shared_fingerprints_tool_arguments_and_function_encoding_are_canonical_and_keyed() {
    let mode = FingerprintMode::shared(1, [9; 32]);
    let digest = |args: &serde_json::Value, name: &str| {
        tool_digest(
            "call-1",
            ToolKindV1::Function,
            Some("namespace"),
            name,
            args,
            None,
            &mut FingerprintBudget::default(),
            &mode,
        )
        .unwrap()
    };
    assert_eq!(
        digest(&json!({"a":1,"z":"value"}), "run"),
        digest(&json!({"z":"value","a":1}), "run")
    );
    assert_ne!(
        digest(&json!({"a":1}), "run"),
        digest(&json!({"a":"1"}), "run")
    );
    assert_ne!(
        digest(&json!({"a":1}), "run"),
        digest(&json!({"a":1}), "other")
    );
    let base = digest(&json!({"a":1}), "run");
    assert_ne!(
        base,
        function_encoding_digest(
            base,
            Some(&["/a".into()]),
            &mut FingerprintBudget::default(),
            &mode
        )
        .unwrap()
    );
}

#[test]
fn shared_fingerprints_serialization_refuses_local_or_unknown_proof_versions() {
    let accepted = |mode: &FingerprintMode| {
        let mut capture = BoundaryCapture::with_mode(mode);
        capture.accept(&ModelEvent::TextDelta {
            index: 0,
            text: "accepted".into(),
        });
        capture.evidence().unwrap()
    };
    assert!(serde_json::to_vec(&accepted(&FingerprintMode::Local)).is_err());
    let strong = accepted(&FingerprintMode::shared(1, [9; 32]));
    let mut json = serde_json::to_value(strong).unwrap();
    json["stamp"]["input_version"] = json!(999);
    assert!(serde_json::from_value::<BoundaryEvidence>(json).is_err());
    let mut json = serde_json::to_value(strong).unwrap();
    json["stamp"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<BoundaryEvidence>(json).is_err());
}
