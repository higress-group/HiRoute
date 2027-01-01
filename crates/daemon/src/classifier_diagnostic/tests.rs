//! Real loopback exchanges through the management adapter and the role-all control.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hiroute_application::control::{ClassifierDiagnosticPort, ControlReadError};
use hiroute_application_api::{
    CLASSIFIER_DECISION_TEST_SCHEMA_V1, ClassifierDecisionTestOutcomeV1,
    ClassifierDecisionTestRequestV1, DecisionFailureCodeV2, DecisionTestOutcomeV2,
};
use hiroute_diagnostics::runtime::{DiagnosticRuntime, RuntimeConfig};
use hiroute_domain::{CanonicalDigest, DecisionServiceRecord};
use hiroute_gateway::ports::{ExecutionScope, HeaderSecretLeaseRequest};
use hiroute_gateway::server::composition::{CredentialResolver, PortError, ProductionPorts};
use hiroute_gateway::server::core_runtime::ProductionGatewayRuntime;
use hiroute_gateway::server::core_runtime::observation::{
    GatewayObservation, GatewayObservationSinks, OtelContentPolicy,
};
use hiroute_gateway::server::publication::GatewayPublicationInstaller;
use serde_json::{Value, json};

use super::ProcessClassifierDiagnostic;

const MODEL: &str = "synthetic-decision-model";
const AUTHORIZATION: &str = "Bearer synthetic-management-probe-secret";

struct FixtureCredentials;

struct RejectingCredentials(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl CredentialResolver for RejectingCredentials {
    fn acquire(
        &self,
        _: &str,
    ) -> Result<hiroute_gateway::server::composition::CredentialLease, PortError> {
        panic!("classifier probes must use their header-secret lease");
    }

    async fn lease_header_secret(
        &self,
        _: HeaderSecretLeaseRequest<'_>,
        _: &ExecutionScope,
    ) -> Result<Option<hiroute_gateway::ports::CredentialLease>, PortError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(PortError::Unavailable("synthetic credential authority"))
    }
}

#[async_trait::async_trait]
impl CredentialResolver for FixtureCredentials {
    fn acquire(
        &self,
        _: &str,
    ) -> Result<hiroute_gateway::server::composition::CredentialLease, PortError> {
        Err(PortError::Rejected)
    }

    async fn lease_header_secret(
        &self,
        request: HeaderSecretLeaseRequest<'_>,
        _: &ExecutionScope,
    ) -> Result<Option<hiroute_gateway::ports::CredentialLease>, PortError> {
        assert_eq!(request.secret_ref, "decision/probe/authorization");
        assert!(request.header_name.eq_ignore_ascii_case("authorization"));
        Ok(Some(
            hiroute_gateway::ports::CredentialLease::new(
                request.secret_ref,
                "key/probe",
                1,
                AUTHORIZATION,
            )
            .unwrap(),
        ))
    }
}

fn ports(root: &Path) -> ProductionPorts {
    let publications =
        Arc::new(GatewayPublicationInstaller::open(root.join("unused-publication.json")).unwrap());
    let mut ports = ProductionPorts::fail_closed(publications);
    ports.credentials = Arc::new(FixtureCredentials);
    ports
}

fn rejecting_ports(root: &Path, leases: Arc<AtomicUsize>) -> ProductionPorts {
    let mut ports = ports(root);
    ports.credentials = Arc::new(RejectingCredentials(leases));
    ports
}

fn draft(record: &DecisionServiceRecord) -> ClassifierDecisionTestRequestV1 {
    let DecisionServiceRecord::V2(service) = record else {
        panic!("fixture uses the versioned native connection");
    };
    ClassifierDecisionTestRequestV1 {
        schema: CLASSIFIER_DECISION_TEST_SCHEMA_V1.into(),
        classifier: hiroute_domain::ComplexityClassifierModeV1::DecisionServiceV2 {
            service: Box::new(service.clone()),
        },
    }
}

pub(crate) fn diagnostics(root: &Path) -> DiagnosticRuntime {
    let runtime = DiagnosticRuntime::start(RuntimeConfig {
        root: root.join("diagnostics"),
        role: hiroute_diagnostics::event::ProcessRole::Daemon,
        component: hiroute_diagnostics::record::Component::Daemon,
        parent_session_id: None,
        level_override: Some(hiroute_diagnostics::DiagnosticLevel::Debug),
    });
    assert!(runtime.owns_role());
    runtime
}

fn role_all_adapter(
    ports: ProductionPorts,
    root: &Path,
    diagnostics: &DiagnosticRuntime,
) -> Arc<dyn ClassifierDiagnosticPort> {
    let observation = Arc::new(
        GatewayObservation::with_sinks_and_policy(
            false,
            0,
            GatewayObservationSinks::discard(),
            OtelContentPolicy::Disabled,
        )
        .with_diagnostics(diagnostics.port()),
    );
    let runtime = Arc::new(ProductionGatewayRuntime::compose_with_replay_root(
        ports,
        Arc::new(hiroute_gateway::server::composition::PublicationPlannerInputAuthority),
        observation,
        Some(root.join("replay")),
    ));
    Arc::new(ProcessClassifierDiagnostic::role_all(
        runtime,
        diagnostics.port(),
    ))
}

pub(crate) fn service(endpoint: &str) -> DecisionServiceRecord {
    serde_json::from_value(json!({
        "schema": "hiroute.decision-service/v2",
        "id": "decision/probe", "revision": 4, "name": "Synthetic probe",
        "connection": {
            "kind": "native", "provider": "openai", "model": MODEL,
            "wire_protocol": "openai_decisions", "endpoint": endpoint,
            "timeout_ms": 3000,
            "authentication": {
                "kind": "independent",
                "auth_header": {
                    "name": "Authorization",
                    "value_secret_ref": "decision/probe/authorization"
                }
            }
        }
    }))
    .unwrap()
}

fn synthetic_answer(question: &Value) -> Value {
    if question["type"] == "choice" {
        let choices = question["choices"].as_array().unwrap();
        let probabilities: Vec<Value> = choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                json!({
                    "value": choice["value"],
                    "probability": if index == 0 { 1.0 } else { 0.0 }
                })
            })
            .collect();
        json!({
            "name": question["name"],
            "type": "choice",
            "choice": choices[0]["value"],
            "probabilities": probabilities
        })
    } else {
        let probabilities: Vec<Value> = question["levels"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, level)| {
                json!({
                    "value": index,
                    "label": level["label"],
                    "probability": if index == 0 { 1.0 } else { 0.0 }
                })
            })
            .collect();
        json!({
            "name": question["name"],
            "type": "score",
            "score": 0.0,
            "probabilities": probabilities
        })
    }
}

pub(crate) fn server(
    source: &'static str,
    status: u16,
    malformed: bool,
) -> (String, JoinHandle<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    server_on_listener(listener, source, status, malformed)
}

pub(crate) fn server_on_listener(
    listener: TcpListener,
    source: &'static str,
    status: u16,
    malformed: bool,
) -> (String, JoinHandle<Value>) {
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1/decisions", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "probe never reached its upstream"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("upstream accept failed: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut headers = Vec::new();
        let mut byte = [0];
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 16 * 1024, "unbounded probe headers");
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        let headers = std::str::from_utf8(&headers).unwrap();
        assert!(headers.starts_with("POST /v1/decisions HTTP/1.1\r\n"));
        let header = |name: &str| {
            headers.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then(|| value.trim())
            })
        };
        assert_eq!(header("authorization"), Some(AUTHORIZATION));
        assert_eq!(header("content-type"), Some("application/json"));
        let length: usize = header("content-length").unwrap().parse().unwrap();
        assert!(length < 64 * 1024);
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["model"], MODEL);
        assert_eq!(request["input"].as_array().unwrap().len(), 1);
        assert_eq!(
            request["input"][0]["content"][0]["data"]["state"]["latest_user"][0]["text"],
            hiroute_application_api::CLASSIFIER_DECISION_TEST_LATEST_USER,
        );
        assert!(request["questions"].is_array());
        let body_digest = CanonicalDigest::of_bytes(&body);
        eprintln!(
            "T21 synthetic_upstream_observation source={source} method=POST path=/v1/decisions protocol=openai_decisions model={MODEL} response_status={status} request_body_digest={}",
            body_digest.as_str()
        );
        let response = if malformed {
            json!({"answers": "synthetic malformed response"})
        } else if status != 200 {
            // Rejected bodies can echo credentials. Diagnostic output must exclude them.
            json!({"error": {"message": AUTHORIZATION}})
        } else {
            let answers: Vec<Value> = request["questions"]
                .as_array()
                .unwrap()
                .iter()
                .map(synthetic_answer)
                .collect();
            json!({"answers": answers})
        };
        let bytes = serde_json::to_vec(&response).unwrap();
        write!(stream, "HTTP/1.1 {status} Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
        stream.write_all(&bytes).unwrap();
        request
    });
    (endpoint, handle)
}

fn read_receipt(root: &Path, diagnostics: &DiagnosticRuntime, source: &str, passed: bool) {
    diagnostics.shutdown();
    let log = std::fs::read_to_string(root.join("diagnostics/daemon/current.jsonl")).unwrap();
    assert!(!log.contains(AUTHORIZATION));
    assert!(!log.contains("synthetic malformed response"));
    assert!(!log.contains(hiroute_application_api::CLASSIFIER_DECISION_TEST_LATEST_USER));
    let records: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let receipts: Vec<&Value> = records
        .iter()
        .filter(|record| record["event"].get("decision_probe_end").is_some())
        .collect();
    assert_eq!(receipts.len(), 1, "{log}");
    let receipt_record = receipts[0];
    let receipt = &receipt_record["event"]["decision_probe_end"];
    assert_eq!(receipt["source"], source, "{receipt}");
    assert_eq!(receipt["provider"], "openai", "{receipt}");
    assert_eq!(receipt["model"], MODEL, "{receipt}");
    assert_eq!(receipt["passed"], passed, "{receipt}");
    assert!(receipt["service_token"].as_str().is_some(), "{receipt}");
    assert!(
        receipt_record["span_id"].as_str().is_some(),
        "{receipt_record}"
    );
    let exchanges: Vec<&Value> = records
        .iter()
        .filter(|record| record["event"].get("upstream_wire").is_some())
        .collect();
    assert!(
        !exchanges.is_empty(),
        "outbound exchange was not recorded: {log}"
    );
    for exchange in exchanges {
        assert_eq!(
            exchange["parent_span_id"], receipt_record["span_id"],
            "{exchange}"
        );
        eprintln!("T21 diagnostic_exchange record={exchange}");
    }
    eprintln!(
        "T21 synthetic result source={source} provider=openai model={MODEL} passed={passed} record={receipt_record}"
    );
}

#[test]
fn management_outbound_matches_role_all_native_protocol_and_reports_source() {
    let mut requests = Vec::new();
    for source in ["management", "role_all"] {
        let root = tempfile::tempdir().unwrap();
        let diagnostics = diagnostics(root.path());
        let (endpoint, upstream) = server(source, 200, false);
        let service = service(&endpoint);
        let digest = CanonicalDigest::of(&service).unwrap();
        let adapter: Arc<dyn ClassifierDiagnosticPort> = if source == "management" {
            let expected_digest = digest.clone();
            crate::management::classifier_diagnostic(
                ports(root.path()),
                root.path().join("replay"),
                diagnostics.port(),
                move |id, revision| {
                    assert_eq!((id, revision), ("decision/probe", 4));
                    Ok(Some(expected_digest.clone()))
                },
            )
        } else {
            role_all_adapter(ports(root.path()), root.path(), &diagnostics)
        };
        let result = adapter.test_decision_service_v3(&service, &digest).unwrap();
        assert_eq!(result.check.outcome, DecisionTestOutcomeV2::Passed);
        assert_eq!(result.check.tested_configuration_digest, digest);
        assert_eq!(result.check.failure_code, None);
        eprintln!(
            "T21 product_result source={source} entry=saved_v3 result={}",
            serde_json::to_string(&result).unwrap()
        );
        requests.push(upstream.join().unwrap());
        read_receipt(root.path(), &diagnostics, source, true);
    }
    assert_eq!(
        requests[0], requests[1],
        "management and role-all wire requests diverged"
    );
}

#[test]
fn management_probe_preserves_http_and_invalid_output_failures() {
    for (status, malformed, expected) in [
        (
            401,
            false,
            DecisionFailureCodeV2::DecisionAuthenticationRejected,
        ),
        (200, true, DecisionFailureCodeV2::DecisionMalformedOutput),
    ] {
        let root = tempfile::tempdir().unwrap();
        let diagnostics = diagnostics(root.path());
        let (endpoint, upstream) = server("management", status, malformed);
        let service = service(&endpoint);
        let digest = CanonicalDigest::of(&service).unwrap();
        let saved_digest = digest.clone();
        let adapter = crate::management::classifier_diagnostic(
            ports(root.path()),
            root.path().join("replay"),
            diagnostics.port(),
            move |_, _| Ok(Some(saved_digest.clone())),
        );
        let result = adapter.test_decision_service_v3(&service, &digest).unwrap();
        assert_eq!(result.check.outcome, DecisionTestOutcomeV2::Failed);
        assert_eq!(result.check.failure_code, Some(expected));
        eprintln!(
            "T21 product_result source=management entry=saved_v3 result={}",
            serde_json::to_string(&result).unwrap()
        );
        if status == 401 {
            assert_eq!(result.decision_failure.unwrap().http_status, Some(401));
        }
        upstream.join().unwrap();
        read_receipt(root.path(), &diagnostics, "management", false);
    }
}

#[test]
fn management_saved_probe_rejects_missing_and_stale_configuration_before_outbound() {
    for (admitted, expected_error) in [
        (None, ControlReadError::Denied),
        (
            Some(CanonicalDigest::of_bytes(b"changed configuration")),
            ControlReadError::SnapshotChanged,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let leases = Arc::new(AtomicUsize::new(0));
        let service = service("http://127.0.0.1:1/v1/decisions");
        let digest = CanonicalDigest::of(&service).unwrap();
        let adapter = crate::management::classifier_diagnostic(
            rejecting_ports(root.path(), leases.clone()),
            root.path().join("replay"),
            Default::default(),
            move |_, _| Ok(admitted.clone()),
        );
        assert_eq!(
            adapter.test_decision_service_v3(&service, &digest),
            Err(expected_error)
        );
        assert_eq!(
            adapter.test_classifier_decision(&draft(&service)),
            Err(expected_error)
        );
        assert_eq!(leases.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn management_saved_probe_rejects_caller_digest_mismatch_before_execution() {
    let root = tempfile::tempdir().unwrap();
    let leases = Arc::new(AtomicUsize::new(0));
    let service = service("http://127.0.0.1:1/v1/decisions");
    let digest = CanonicalDigest::of(&service).unwrap();
    let adapter = crate::management::classifier_diagnostic(
        rejecting_ports(root.path(), leases.clone()),
        root.path().join("replay"),
        Default::default(),
        move |_, _| Ok(Some(digest.clone())),
    );
    let wrong_digest = CanonicalDigest::of_bytes(b"caller supplied wrong digest");
    assert_eq!(
        adapter.test_decision_service_v3(&service, &wrong_digest),
        Err(ControlReadError::SnapshotChanged)
    );
    assert_eq!(
        adapter.test_decision_service_v2(&service, &wrong_digest),
        Err(ControlReadError::SnapshotChanged)
    );
    assert_eq!(leases.load(Ordering::SeqCst), 0);
}

#[test]
fn management_valid_configuration_records_credential_failure_without_network() {
    for entry in ["saved_v3", "saved_v2", "draft", "role_all_v3"] {
        let root = tempfile::tempdir().unwrap();
        let diagnostics = diagnostics(root.path());
        let leases = Arc::new(AtomicUsize::new(0));
        let service = service("http://127.0.0.1:1/v1/decisions");
        let digest = CanonicalDigest::of(&service).unwrap();
        let saved_digest = digest.clone();
        let source = if entry == "role_all_v3" {
            "role_all"
        } else {
            "management"
        };
        let adapter = if source == "role_all" {
            role_all_adapter(
                rejecting_ports(root.path(), leases.clone()),
                root.path(),
                &diagnostics,
            )
        } else {
            crate::management::classifier_diagnostic(
                rejecting_ports(root.path(), leases.clone()),
                root.path().join("replay"),
                diagnostics.port(),
                move |_, _| Ok(Some(saved_digest.clone())),
            )
        };
        match entry {
            "saved_v3" | "role_all_v3" => {
                let result = adapter.test_decision_service_v3(&service, &digest).unwrap();
                assert_eq!(result.check.outcome, DecisionTestOutcomeV2::Failed);
                assert_eq!(
                    result.check.failure_code,
                    Some(DecisionFailureCodeV2::DecisionTransportUnavailable)
                );
                assert_eq!(result.check.tested_configuration_digest, digest);
                assert!(result.network.is_none());
                eprintln!(
                    "T21 product_result source={source} entry={entry} result={}",
                    serde_json::to_string(&result).unwrap()
                );
            }
            "saved_v2" => {
                let result = adapter.test_decision_service_v2(&service, &digest).unwrap();
                assert_eq!(result.outcome, DecisionTestOutcomeV2::Failed);
                assert_eq!(
                    result.failure_code,
                    Some(DecisionFailureCodeV2::DecisionTransportUnavailable)
                );
                assert_eq!(result.tested_configuration_digest, digest);
                eprintln!(
                    "T21 product_result source=management entry={entry} result={}",
                    serde_json::to_string(&result).unwrap()
                );
            }
            "draft" => {
                let result = adapter.test_classifier_decision(&draft(&service)).unwrap();
                assert_eq!(result.outcome, ClassifierDecisionTestOutcomeV1::Failed);
                assert_eq!(
                    result.failure_code.as_deref(),
                    Some("CLASSIFIER_UNAVAILABLE")
                );
                assert!(result.branch_id.is_none());
                eprintln!(
                    "T21 product_result source=management entry={entry} result={}",
                    serde_json::to_string(&result).unwrap()
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(leases.load(Ordering::SeqCst), 1);
        read_receipt(root.path(), &diagnostics, source, false);
        let log =
            std::fs::read_to_string(root.path().join("diagnostics/daemon/current.jsonl")).unwrap();
        for line in log.lines() {
            let record: Value = serde_json::from_str(line).unwrap();
            if let Some(wire) = record["event"].get("upstream_wire") {
                assert_eq!(wire["phase"], "failure", "{wire}");
                assert!(wire["http_status"].is_null(), "{wire}");
            }
        }
    }
}

#[test]
fn management_probe_propagates_enterprise_configuration_unavailability() {
    let root = tempfile::tempdir().unwrap();
    let service = service("http://127.0.0.1:1/v1/decisions");
    let digest = CanonicalDigest::of(&service).unwrap();
    let adapter = crate::management::classifier_diagnostic(
        ports(root.path()),
        root.path().join("replay"),
        Default::default(),
        |_, _| Err(ControlReadError::Unavailable),
    );
    assert_eq!(
        adapter.test_decision_service_v3(&service, &digest),
        Err(ControlReadError::Unavailable)
    );
}
