//! The production HTTP stack over an in-memory connection. Socket acceptance is a host gate.
use super::*;
use hiroute_application_api::{CanonicalDigest, ComputeCandidateRefV2, RevisionSetV1};
use hiroute_client_core::{Client, LocalEndpoint};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

const PRIMARY: &str = "127.0.0.1:5838";
const COMPANION: &str = "127.0.0.1:5839";
const EXTERNAL: &str = "https://console.enterprise.test";

struct UnusedAuthority;
impl HostAuthority for UnusedAuthority {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn has_authority(&self) -> bool {
        true
    }
    fn register_operation(
        &self,
        _: &CanonicalDigest,
        _: &RevisionSetV1,
        _: &'static str,
    ) -> Result<Zeroizing<String>, String> {
        panic!("authentication must not register a protected operation")
    }
    fn register_input(
        &self,
        _: &ComputeCandidateRefV2,
        _: Zeroizing<String>,
    ) -> Result<(), String> {
        panic!("authentication must not register a protected input")
    }
    fn release_model_input(&self, _: &ComputeCandidateRefV2) -> Result<(), String> {
        panic!("authentication must not release a protected input")
    }
}

mod online;
pub(crate) use online::exercise_online_test;

struct Fixture {
    console: ConsoleService,
    runtime: tokio::runtime::Runtime,
    _directory: tempfile::TempDir,
}
impl Fixture {
    fn new(role: ConsoleRole) -> Self {
        let directory = crate::test_support::private_tempdir();
        let layout = StandaloneLayout::from_values(
            false,
            Some(directory.path().to_path_buf()),
            None,
            None,
            None,
        )
        .unwrap();
        ConsoleListenerStore::new(layout.gateway_config_root())
            .configure(ConsoleListenerDesiredV1::default())
            .unwrap();
        let assets = directory.path().join("assets");
        std::fs::create_dir(&assets).unwrap();
        std::fs::write(
            assets.join("index.html"),
            b"<!doctype html><title>HiRoute</title>",
        )
        .unwrap();
        let control = Arc::new(ConsoleControl::open(&layout.data_root).unwrap());
        let client = Client::new(
            "console-proxy-regression",
            LocalEndpoint::from_runtime_root(&layout.runtime_root),
        );
        let console = ConsoleService::start_with_client(
            client,
            Arc::new(UnusedAuthority),
            control,
            layout,
            assets,
            None,
            role,
        )
        .unwrap();
        // Populate only the live-listener facts the actual accept loop supplies.
        // The off configuration above keeps this regression independent of socket permission.
        *console.server.endpoints.lock().unwrap() = Endpoints {
            primary: Some(PRIMARY.parse().unwrap()),
            loopback: Some(PRIMARY.parse().unwrap()),
        };
        Self {
            console,
            runtime: tokio::runtime::Runtime::new().unwrap(),
            _directory: directory,
        }
    }

    fn management() -> Self {
        Self::new(ConsoleRole::Management(
            ProxyOrigin::parse_list(
                "https://console.enterprise.test,https://other.enterprise.test,http://console.enterprise.test:8080",
            )
            .unwrap(),
            None,
        ))
    }

    fn request(
        &self,
        local: &str,
        method: &str,
        path: &str,
        headers: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let body = body.map(|value| value.to_string()).unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        let server = self.console.server.clone();
        let local = local.parse().unwrap();
        let bytes = self.runtime.block_on(async move {
            tokio::time::timeout(Duration::from_secs(5), async move {
                let (mut client, stream) = tokio::io::duplex(64 * 1024);
                let connection = tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        super::super::http::handle(
                            server.clone(),
                            request,
                            "127.0.0.1:40000".parse().unwrap(),
                            local,
                        )
                    });
                    super::super::transport::serve(stream, service)
                        .await
                        .unwrap();
                });
                client.write_all(request.as_bytes()).await.unwrap();
                let mut response = Vec::new();
                client.read_to_end(&mut response).await.unwrap();
                connection.await.unwrap();
                response
            })
            .await
            .expect("console HTTP response timed out")
        });
        let response = String::from_utf8(bytes).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }
}

#[test]
fn configured_proxy_uses_existing_token_sessions_and_rejects_conflicting_origins() {
    let fixture = Fixture::management();
    let headers = format!(
        "Host: console.enterprise.test\r\nOrigin: {EXTERNAL}\r\nSec-Fetch-Site: same-origin\r\n"
    );
    assert_eq!(fixture.request(PRIMARY, "GET", "/", &headers, None).0, 200);
    for allowed in [
        "Host: console.enterprise.test:443\r\nOrigin: https://console.enterprise.test\r\n",
        "Host: console.enterprise.test\r\n",
        "Host: console.enterprise.test:8080\r\nOrigin: http://console.enterprise.test:8080\r\n",
    ] {
        assert_eq!(fixture.request(PRIMARY, "GET", "/", allowed, None).0, 200);
    }
    assert_eq!(
        fixture
            .request(PRIMARY, "GET", "/api/console/v1/session", &headers, None)
            .0,
        401,
    );
    for rejected in [
        "Host: unconfigured.enterprise.test\r\nOrigin: https://unconfigured.enterprise.test\r\n",
        "Host: console.enterprise.test\r\nOrigin: https://other.enterprise.test\r\n",
        "Host: console.enterprise.test\r\nOrigin: http://console.enterprise.test\r\n",
        "Host: console.enterprise.test:444\r\nOrigin: https://console.enterprise.test:444\r\n",
        "Host: console.enterprise.test\r\nOrigin: https://console.enterprise.test\r\nOrigin: https://console.enterprise.test\r\n",
        "Host: console.enterprise.test\r\nOrigin: https://console.enterprise.test\r\nSec-Fetch-Site: cross-site\r\n",
        "Host: unconfigured.enterprise.test\r\nForwarded: host=console.enterprise.test;proto=https\r\nX-Forwarded-Host: console.enterprise.test\r\nX-Forwarded-Proto: https\r\n",
    ] {
        assert_eq!(fixture.request(PRIMARY, "GET", "/", rejected, None).0, 403);
    }
    let created = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_token("proxy-regression".into(), Some(1))
        .unwrap();
    let (status, exchange) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/token",
        &headers,
        Some(json!({"token": created.token})),
    );
    assert_eq!(status, 200);
    assert_eq!(exchange["session"]["credential_kind"], "token");
    eprintln!(
        "proxy token receipt {}",
        json!({"status": status, "credential_kind": exchange["session"]["credential_kind"],
            "expires": exchange["session"]["expires"]})
    );
    let bearer = exchange["bearer"].as_str().unwrap();
    assert_eq!(bearer.len(), 64);
    let authenticated = format!("{headers}Authorization: Bearer {bearer}\r\n");
    let (status, session) = fixture.request(
        PRIMARY,
        "GET",
        "/api/console/v1/session",
        &authenticated,
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(session["session"]["id"], exchange["session"]["id"]);
    assert_eq!(session["session"]["token_id"], created.metadata.id);
    assert_eq!(session["assets_available"], true);
    fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .revoke_token(&created.metadata.id)
        .unwrap();
    assert_eq!(
        fixture
            .request(
                PRIMARY,
                "GET",
                "/api/console/v1/session",
                &authenticated,
                None,
            )
            .0,
        401,
    );
}

#[test]
fn workspace_capture_requires_console_owner_context_and_management_role() {
    let fixture = Fixture::new(ConsoleRole::Local);
    let headers = "Host: 127.0.0.1:5838\r\nOrigin: http://127.0.0.1:5838\r\n";
    let set = "/api/console/v1/workspace/content-capture/set";
    let input = || Some(json!({"expected_revision": "0", "enabled": true}));
    assert_eq!(
        fixture.request(PRIMARY, "POST", set, headers, input()).0,
        401
    );

    let created = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_token("capture-scope".into(), Some(1))
        .unwrap();
    let (status, exchange) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/token",
        headers,
        Some(json!({"token": created.token})),
    );
    assert_eq!(status, 200);
    let bearer = exchange["bearer"].as_str().unwrap();
    let authenticated = format!("{headers}Authorization: Bearer {bearer}\r\n");
    assert_eq!(
        fixture
            .request(PRIMARY, "POST", set, &authenticated, input())
            .0,
        400
    );
    let contextual =
        format!("{authenticated}X-HiRoute-Context: 00000000000000000000000000000000\r\n");
    let (status, failure) = fixture.request(PRIMARY, "POST", set, &contextual, input());
    assert_eq!(status, 403);
    assert_eq!(failure["code"], "CONTENT_CAPTURE_DENIED");
    let test_path = "/api/console/v1/workspace/model-test";
    let test = json!({"kind":"upstream","source_id":"source","expected_source_revision":1,"binding_id":"b","expected_model_revision":1,"message":"one"});
    let mut injected = test.clone();
    injected["endpoint"] = json!("http://invalid.invalid");
    for (context, body, status) in [
        (headers, test.clone(), 401),
        (&authenticated, test.clone(), 400),
        (&contextual, injected, 400),
        (&contextual, test, 403),
    ] {
        assert_eq!(
            fixture
                .request(PRIMARY, "POST", test_path, context, Some(body))
                .0,
            status
        );
    }
    for path in [
        "/api/console/v1/workspace/gateway-instances/read",
        "/api/console/v1/workspace/gateway-instances/pool",
    ] {
        for (headers, body, expected) in [
            (headers, json!({}), 401),
            (&authenticated, json!({}), 400),
            (&contextual, json!({"workspace_id":"other"}), 400),
            (&contextual, json!({}), 403),
        ] {
            assert_eq!(
                fixture
                    .request(PRIMARY, "POST", path, headers, Some(body))
                    .0,
                expected
            );
        }
    }
    for (action, input) in [
        ("read", json!({})),
        (
            "set",
            json!({"expected_revision":"0","capacity_bytes":1073741824_u64,"retention_days":7}),
        ),
        ("cleanup", json!({"expected_revision":"0"})),
    ] {
        let path = format!("/api/console/v1/workspace/capture-storage/{action}");
        assert_eq!(
            fixture
                .request(PRIMARY, "POST", &path, headers, Some(input.clone()))
                .0,
            401
        );
        assert_eq!(
            fixture
                .request(PRIMARY, "POST", &path, &authenticated, Some(input.clone()))
                .0,
            400
        );
        let (status, failure) = fixture.request(PRIMARY, "POST", &path, &contextual, Some(input));
        assert_eq!(status, 403);
        assert_eq!(failure["code"], "CAPTURE_STORAGE_DENIED");
    }
}

#[test]
fn proxy_cannot_redeem_local_launch_and_companion_keeps_local_scope() {
    let fixture = Fixture::management();
    let target = fixture.console.server.launch_target(true).unwrap();
    assert_eq!(target.origin, "http://127.0.0.1:5838");
    let code = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_launch(target)
        .unwrap();
    let external = format!("Host: console.enterprise.test\r\nOrigin: {EXTERNAL}\r\n");
    assert_eq!(
        fixture
            .request(
                PRIMARY,
                "POST",
                "/api/console/v1/session/launch",
                &external,
                Some(json!({"code": code.as_str()})),
            )
            .0,
        401,
    );
    let local = format!("Host: {PRIMARY}\r\nOrigin: http://{PRIMARY}\r\n");
    let (status, exchange) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/launch",
        &local,
        Some(json!({"code": code.as_str()})),
    );
    assert_eq!(status, 200);
    assert_eq!(exchange["session"]["credential_kind"], "launch");
    eprintln!(
        "local launch receipt {}",
        json!({"status": status, "credential_kind": exchange["session"]["credential_kind"],
            "expires": exchange["session"]["expires"]})
    );
    assert_eq!(
        fixture.request(COMPANION, "GET", "/", &external, None).0,
        403,
    );
    let companion = format!("Host: {COMPANION}\r\nOrigin: http://{COMPANION}\r\n");
    assert_eq!(
        fixture.request(COMPANION, "GET", "/", &companion, None).0,
        200,
    );
}

#[test]
fn local_role_preserves_loopback_hosts_and_default_origin_rejection() {
    let fixture = Fixture::new(ConsoleRole::Local);
    for host in [PRIMARY, "localhost:5838", "[::1]:5838"] {
        let headers = format!("Host: {host}\r\nOrigin: http://{host}\r\n");
        assert_eq!(fixture.request(PRIMARY, "GET", "/", &headers, None).0, 200);
    }
    let external = format!("Host: console.enterprise.test\r\nOrigin: {EXTERNAL}\r\n");
    assert_eq!(fixture.request(PRIMARY, "GET", "/", &external, None).0, 403);
    let wrong_port = "Host: localhost:5839\r\nOrigin: http://localhost:5839\r\n";
    assert_eq!(
        fixture.request(PRIMARY, "GET", "/", wrong_port, None).0,
        403
    );
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
fn management_pool_read_works_while_every_connection_is_held() {
    use hiroute_management_storage::test_support as common;
    let db = common::Fixture::load_native();
    db.bootstrap();
    let repository = db.repository(common::workspace());
    let pool = repository.usage_pool().unwrap();
    let fixture = Fixture::new(ConsoleRole::Management(
        Vec::new(),
        Some(Box::new(ContentCapture::from_repository(repository))),
    ));
    let headers = "Host: 127.0.0.1:5838\r\nOrigin: http://127.0.0.1:5838\r\n";
    let created = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_token("pool-test".into(), Some(1))
        .unwrap();
    let (status, exchange) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/token",
        headers,
        Some(json!({"token": created.token})),
    );
    assert_eq!(status, 200);
    let bearer = exchange["bearer"].as_str().unwrap();
    let headers = format!(
        "{headers}Authorization: Bearer {bearer}\r\nX-HiRoute-Context: 00000000000000000000000000000000\r\n"
    );
    let held = fixture.runtime.block_on(async {
        let mut held = Vec::new();
        for _ in 0..pool.status().max_size {
            held.push(pool.get().await.unwrap());
        }
        assert!(matches!(
            pool.get().await,
            Err(hiroute_management_storage::PgError::AcquireTimeout)
        ));
        held
    });
    let path = "/api/console/v1/workspace/gateway-instances/pool";
    let prior = pool.metrics();
    let (status, result) = fixture.request(PRIMARY, "POST", path, &headers, Some(json!({})));
    assert_eq!(status, 200);
    assert_eq!(result["available"], 0);
    assert_eq!(result["size"], held.len());
    assert_eq!(result["timeouts"], 1);
    assert_eq!(result["last_failure"]["error"], "acquire_timeout");
    assert_eq!(pool.metrics().completed, prior.completed);
    fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .revoke_token(&created.metadata.id)
        .unwrap();
    assert_eq!(
        fixture
            .request(PRIMARY, "POST", path, &headers, Some(json!({})))
            .0,
        401
    );
    drop(held);
}

#[test]
fn local_console_rejects_cluster_endpoints_and_workspace_header() {
    let fixture = Fixture::new(ConsoleRole::Local);
    let headers = "Host: 127.0.0.1:5838\r\nOrigin: http://127.0.0.1:5838\r\n";
    let created = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_token("cluster-gate".into(), Some(1))
        .unwrap();
    let (status, exchange) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/token",
        headers,
        Some(json!({"token": created.token})),
    );
    assert_eq!(status, 200);
    let bearer = exchange["bearer"].as_str().unwrap();
    let auth_headers = format!(
        "{headers}Authorization: Bearer {bearer}\r\nX-HiRoute-Context: 00000000000000000000000000000000\r\n"
    );
    let (status, body) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/cluster/workspaces/read",
        &auth_headers,
        Some(json!({})),
    );
    assert_eq!(status, 404);
    assert_eq!(body["code"], "COMMAND_UNKNOWN");

    let with_workspace = format!("{auth_headers}X-HiRoute-Workspace: ws-alpha\r\n");
    let (status, body) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/command/stop_observing",
        &with_workspace,
        Some(json!({})),
    );
    assert_eq!(status, 400);
    assert_eq!(body["code"], "WORKSPACE_INVALID");

    let duplicate_workspace =
        format!("{auth_headers}X-HiRoute-Workspace: ws-a\r\nX-HiRoute-Workspace: ws-b\r\n");
    let (status, body) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/command/stop_observing",
        &duplicate_workspace,
        Some(json!({})),
    );
    assert_eq!(status, 400);
    assert_eq!(body["code"], "WORKSPACE_INVALID");
}

/// Real Console routing and session admission with the management PG directory.
/// The HTTP transport uses the same local duplex fixture as the proxy tests.
pub(crate) fn node_access_console(
    runtime: &crate::control::enterprise::EnterpriseRuntime,
) -> impl Fn(&str, Value) -> (u16, Value) + use<> {
    let capture = ContentCapture::new(runtime, None, None);
    let fixture = Fixture::new(ConsoleRole::Management(vec![], Some(Box::new(capture))));
    let headers = "Host: 127.0.0.1:5838\r\nOrigin: http://127.0.0.1:5838\r\n";
    let token = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_token("node-access".into(), Some(1))
        .unwrap();
    let (status, session) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/token",
        headers,
        Some(json!({"token":token.token})),
    );
    assert_eq!(status, 200);
    let bearer = session["bearer"].as_str().unwrap();
    let auth = format!(
        "{headers}Authorization: Bearer {bearer}\r\nX-HiRoute-Context: 00000000000000000000000000000000\r\n"
    );
    move |action, input| {
        fixture.request(
            PRIMARY,
            "POST",
            &format!("/api/console/v1/cluster/{action}"),
            &auth,
            Some(input),
        )
    }
}
