use super::*;
use crate::runtime_fingerprint::strong_tests::replay;
use crate::server::core_runtime::adapters::decode_ingress_request;
use crate::server::request_plan::IngressProtocol;
use serde_json::json;

#[test]
fn shared_fingerprints_history_normalizes_spill_json_and_ignores_local_nonce() {
    let (root, manager, replay) = replay();
    let body = json!({"model":"route", "instructions":"long instructions ".repeat(500),
        "tools":[{"type":"function","name":"run","parameters":{"type":"object","properties":{"z":{"type":"string"},"a":{"type":"integer"}}}}],
        "input":[{"role":"user","content":"history 中文 ".repeat(500)},
            {"role":"assistant","content":"accepted"}]});
    let inline = decode_ingress_request(IngressProtocol::Responses, &body).unwrap();
    let mut spilled = inline.clone();
    crate::content_ref::externalize_model_request(&mut spilled, &replay, 0).unwrap();
    let mode = FingerprintMode::shared(5, [7; 32]);
    let a = observed_history_with_mode(&inline, &[1; 32], None, &mode).unwrap();
    let b = observed_history_with_mode(&spilled, &[2; 32], Some(&replay), &mode).unwrap();
    assert_eq!(a.instruction_digest, b.instruction_digest);
    assert_eq!(
        a.measure(Some(1)).unwrap().complete_digest,
        b.measure(Some(1)).unwrap().complete_digest
    );
    assert_eq!(
        a.measure(Some(1)).unwrap().prefix_digest,
        b.measure(Some(1)).unwrap().prefix_digest
    );
    let a = branch_anchors_with_mode(&inline, &[1; 32], None, &[1], &mode).unwrap();
    let b = branch_anchors_with_mode(&spilled, &[2; 32], Some(&replay), &[1], &mode).unwrap();
    assert_eq!(a.complete, b.complete);
    assert_eq!(a.prefixes, b.prefixes);
    assert_eq!(replay.runtime_fingerprint_computations(), 0);
    let rotated = observed_history_with_mode(
        &inline,
        &[1; 32],
        None,
        &FingerprintMode::shared(6, [7; 32]),
    )
    .unwrap();
    assert_ne!(
        rotated.instruction_digest,
        observed_history_with_mode(&inline, &[1; 32], None, &mode)
            .unwrap()
            .instruction_digest
    );
    assert!(rotated.fingerprint_stamp().is_some());
    drop(spilled);
    drop(inline);
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shared_fingerprints_cannot_promote_raw_json_or_missing_originals() {
    let (root, manager, replay) = replay();
    let reference = replay.store_content(br#"{ "x": 1 }"#).unwrap();
    let mode = FingerprintMode::shared(1, [3; 32]);
    let value = reference.json_marker();
    let mut strong = Encoder::with_mode(&[1; 32], b"tool", Some(&replay), &mode).unwrap();
    assert!(strong.json(&value).is_none());
    let mut absent = Encoder::with_mode(&[1; 32], b"text", None, &mode).unwrap();
    absent.string(&crate::content_ref::ContentRef::new(99999, 0, 5, 5).wire_marker());
    assert!(absent.finish().is_none());
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}
