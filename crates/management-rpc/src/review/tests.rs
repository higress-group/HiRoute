use super::*;
use serde_json::{Value, json};
use tonic::Code;

fn allowed() -> AllowedServiceAccount {
    AllowedServiceAccount {
        namespace: "gateways".to_owned(),
        service_account: "gateway".to_owned(),
    }
}

fn claimed() -> InstanceIdentity {
    InstanceIdentity {
        namespace: "gateways".to_owned(),
        service_account: "gateway".to_owned(),
        pod_name: "gateway-1".to_owned(),
        pod_uid: "uid-1".to_owned(),
        process_epoch: "epoch-1".to_owned(),
    }
}

fn review() -> Value {
    json!({
        "apiVersion": "authentication.k8s.io/v1",
        "kind": "TokenReview",
        "status": {
            "authenticated": true,
            "audiences": [AUDIENCE],
            "user": {
                "username": "system:serviceaccount:gateways:gateway",
                "extra": {
                    POD_NAME: ["gateway-1"],
                    POD_UID: ["uid-1"]
                }
            }
        }
    })
}

fn result(value: Value, instance: Option<&InstanceIdentity>) -> Result<WorkloadIdentity, Status> {
    validate_review(serde_json::from_value(value).unwrap(), &allowed(), instance)
}

#[test]
fn establishes_only_reviewed_workload_identity() {
    let identity = result(review(), Some(&claimed())).unwrap();
    assert_eq!(identity.pod_uid, "uid-1");
    assert_eq!(identity.namespace, "gateways");
    assert_eq!(identity.service_account, "gateway");
    assert_eq!(identity.pod_name, "gateway-1");
}

#[test]
fn rejects_unauthenticated_error_and_missing_audience() {
    for change in [
        json!({"authenticated": false}),
        json!({"error": "token failure"}),
        json!({"audiences": []}),
        json!({"audiences": ["another-service"]}),
    ] {
        let mut response = review();
        for (key, value) in change.as_object().unwrap() {
            response["status"][key] = value.clone();
        }
        assert_eq!(
            result(response, Some(&claimed())).unwrap_err().code(),
            Code::Unauthenticated
        );
    }
}

#[test]
fn rejects_missing_empty_and_ambiguous_pod_extras() {
    for key in [POD_NAME, POD_UID] {
        for values in [json!([]), json!([""]), json!(["first", "second"])] {
            let mut response = review();
            response["status"]["user"]["extra"][key] = values;
            assert_eq!(
                result(response, Some(&claimed())).unwrap_err().code(),
                Code::Unauthenticated
            );
        }
        let mut response = review();
        response["status"]["user"]["extra"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert_eq!(
            result(response, Some(&claimed())).unwrap_err().code(),
            Code::Unauthenticated
        );
    }
}

#[test]
fn rejects_unapproved_service_account_and_unbound_claims() {
    let mut response = review();
    response["status"]["user"]["username"] = json!("system:serviceaccount:gateways:other");
    assert_eq!(
        result(response, Some(&claimed())).unwrap_err().code(),
        Code::PermissionDenied
    );
    for field in ["namespace", "service_account", "pod_name", "pod_uid"] {
        let mut value = serde_json::json!({
            "namespace": "gateways", "service_account": "gateway",
            "pod_name": "gateway-1", "pod_uid": "uid-1"
        });
        value[field] = json!("forged");
        let instance = InstanceIdentity {
            namespace: value["namespace"].as_str().unwrap().to_owned(),
            service_account: value["service_account"].as_str().unwrap().to_owned(),
            pod_name: value["pod_name"].as_str().unwrap().to_owned(),
            pod_uid: value["pod_uid"].as_str().unwrap().to_owned(),
            process_epoch: "epoch-1".to_owned(),
        };
        assert_eq!(
            result(review(), Some(&instance)).unwrap_err().code(),
            Code::PermissionDenied
        );
    }
    assert_eq!(
        result(review(), None).unwrap_err().code(),
        Code::Unauthenticated
    );
}

#[test]
fn rejects_wrong_response_type() {
    for (field, value) in [("apiVersion", "v1"), ("kind", "Pod")] {
        let mut response = review();
        response[field] = json!(value);
        assert_eq!(
            result(response, Some(&claimed())).unwrap_err().code(),
            Code::Unavailable
        );
    }
}

#[test]
fn rejects_cleartext_or_credential_bearing_api_origins() {
    for origin in [
        "http://kubernetes.default.svc",
        "https://user:secret@kubernetes.default.svc",
        "https://kubernetes.default.svc/path",
        "https://kubernetes.default.svc?token=secret",
        "https://kubernetes.default.svc#fragment",
    ] {
        assert!(matches!(
            KubeTokenReviewer::new(KubeReviewConfig {
                api_server: origin.to_owned(),
                ca_pem: Vec::new(),
                bearer_token_file: PathBuf::from("token"),
            }),
            Err(ReviewError::Configuration)
        ));
    }
}
