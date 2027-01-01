use super::*;
use serde_json::json;

fn service() -> DecisionServiceRecord {
    DecisionServiceRecord::V2(DecisionServiceV2 {
        schema: DecisionServiceSchemaV2::V2,
        id: "decision/saved".into(),
        revision: 1,
        name: "Saved before publication".into(),
        connection: DecisionConnectionV2::Custom {
            endpoint: "https://decision.example/test".into(),
            timeout_ms: 3000,
            auth_header: None,
        },
    })
}

#[test]
fn canonical_saved_record_checks_exact_identity_and_digest() {
    let record = service();
    assert!(record.validate());
    let encoded = encode(&record).unwrap();
    let digest = CanonicalDigest::of(&record).unwrap();
    assert_eq!(
        decode_record(record.id(), 1, &encoded, digest.as_str()).unwrap(),
        record
    );
    assert!(decode_record("decision/other", 1, &encoded, digest.as_str()).is_err());
    assert!(decode_record(record.id(), 2, &encoded, digest.as_str()).is_err());
    assert!(
        decode_record(
            record.id(),
            1,
            &encoded,
            CanonicalDigest::of_bytes(b"other").as_str()
        )
        .is_err()
    );
}

#[test]
fn saved_version_operation_reuses_the_registered_v2_carrier() {
    let DecisionServiceRecord::V2(service) = service() else {
        unreachable!()
    };
    let control = json!({"decision_service_operation_v2": {
        "schema": DECISION_SERVICE_OPERATION_SCHEMA_V2,
        "input": {"change": {"id": service.id,"expected_revision":0,"service":service,"expected_source_revisions":[]}},
        "sources": []
    }});
    let parsed = parse(&control).unwrap().unwrap();
    assert_eq!(parsed.input.change.id, "decision/saved");
    assert_eq!(parsed.input.change.expected_revision, 0);
    assert_eq!(parsed.input.change.service.unwrap().revision(), 1);
    assert!(
        parse(&json!({"decision_service_operation_v2":{},"decision_service_operation_v3":{}}))
            .is_err()
    );
}

#[test]
fn reference_check_uses_typed_service_identity_not_names_or_endpoints() {
    let id = "decision/saved";
    assert!(contains_service(
        &json!({"kind":"decision_service_v2","service":{"id":id}}),
        id
    ));
    assert!(contains_service(
        &json!({"nested":[{"kind":"decision_service_v3","service":{"id":id}}]}),
        id
    ));
    assert!(!contains_service(&json!({"name":id,"endpoint":id}), id));
    assert!(!contains_service(
        &json!({"kind":"other","service":{"id":id}}),
        id
    ));
}
