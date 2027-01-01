use super::*;
use hiroute_domain::ComputeManagementSourceV2;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
    time::Instant,
};

fn reply_once(
    listener: &TcpListener,
    path: &str,
    model: &str,
    key: &str,
    status: u16,
    reply: Value,
) {
    let start = Instant::now();
    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed() < Duration::from_secs(5) =>
            {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) => panic!("no test request: {error}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, format!("POST {path} HTTP/1.1\r\n"));
    let mut size = None;
    let mut auth = 0;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        let (k, v) = line.trim_end().split_once(": ").unwrap();
        match k.to_ascii_lowercase().as_str() {
            "content-length" => size = Some(v.parse::<usize>().unwrap()),
            "authorization" => {
                assert!(v == format!("Bearer {key}"));
                auth += 1;
            }
            "cookie" | "x-hiroute-context" | "x-api-key" => panic!("unexpected header"),
            _ => (),
        }
    }
    assert_eq!(auth, 1);
    let mut bytes = vec![0; size.unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["model"], model);
    assert!(body.get("tools").is_none() && body.get("client_key").is_none());
    let messages = if path == "/v1/responses" {
        &body["input"]
    } else {
        &body["messages"]
    };
    assert_eq!(messages, &json!([{"role":"user","content":"hello"}]));
    let content = reply.to_string();
    write!(socket,"HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{content}",content.len()).unwrap();
}

pub(crate) fn exercise_online_test(
    runtime: &crate::control::enterprise::EnterpriseRuntime,
    trap: &TcpListener,
    saved: &ComputeManagementSourceV2,
    restricted: bool,
) {
    let workspace = ContentCapture::new(runtime, None, None);
    thread::scope(|scope| {
        scope.spawn(move || exercise(workspace, trap, saved, restricted));
    });
}

fn exercise(
    workspace: ContentCapture,
    trap: &TcpListener,
    saved: &ComputeManagementSourceV2,
    restricted: bool,
) {
    let gateway = TcpListener::bind("127.0.0.1:0").unwrap();
    gateway.set_nonblocking(true).unwrap();
    workspace.set_test_gateway_origin_for(
        workspace.default_workspace(),
        format!("http://{}", gateway.local_addr().unwrap()),
    );
    let repo = &workspace.repository;
    let plan = repo.plan_heads(repo.workspace()).unwrap().pop().unwrap();
    let fixture = Fixture::new(ConsoleRole::Management(vec![], Some(Box::new(workspace))));
    let headers = "Host: 127.0.0.1:5838\r\nOrigin: http://127.0.0.1:5838\r\n";
    let token = fixture
        .console
        .server
        .control
        .auth
        .lock()
        .unwrap()
        .create_token("model-test".into(), Some(1))
        .unwrap();
    let (status, exchange) = fixture.request(
        PRIMARY,
        "POST",
        "/api/console/v1/session/token",
        headers,
        Some(json!({"token":token.token})),
    );
    assert_eq!(status, 200);
    let bearer = exchange["bearer"].as_str().unwrap();
    let headers = format!(
        "{headers}Authorization: Bearer {bearer}\r\nX-HiRoute-Context: 00000000000000000000000000000000\r\n"
    );
    let post = |value: Value| {
        let (code, result) = fixture.request(
            PRIMARY,
            "POST",
            "/api/console/v1/workspace/model-test",
            &headers,
            Some(value),
        );
        assert_eq!(code, 200);
        result
    };
    let model = &saved.models[1];
    let mut upstream = json!({"kind":"upstream","source_id":saved.source_id,"expected_source_revision":saved.revision,
        "binding_id":model.binding_id,"expected_model_revision":model.revision,"message":"hello"});
    if restricted {
        assert_eq!(post(upstream), json!({"error":"budget"}));
        assert!(trap.accept().is_err());
        return;
    }
    upstream["expected_model_revision"] = json!(model.revision + 1);
    assert_eq!(post(upstream.clone()), json!({"error":"stale"}));
    assert!(trap.accept().is_err());
    upstream["expected_model_revision"] = json!(model.revision);
    thread::scope(|s| {
        s.spawn(|| reply_once(trap,"/v1/responses",&model.upstream_model_id,"synthetic-native-budget-key",200,
            json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"pong"}]}],
            "usage":{"input_tokens":2,"output_tokens":1},"model":"reported"})));
        assert_eq!(
            post(upstream),
            json!({"reply":"pong","inputTokens":2,"outputTokens":1,"model":"reported"})
        );
    });
    let mut request = json!({"kind":"gateway","agent_plan_id":plan.reference.plan_id,"head_revision":plan.head_revision,
        "model_alias":"stale","protocol":"chat_completions","client_key":"temporary-client","message":"hello"});
    assert_eq!(post(request.clone()), json!({"error":"stale"}));
    assert!(gateway.accept().is_err());
    request["model_alias"] = json!(plan.model_alias);
    for status in [401, 200] {
        thread::scope(|s| {
            s.spawn(|| {
                reply_once(
                    &gateway,
                    "/v1/chat/completions",
                    plan.model_alias.as_str(),
                    "temporary-client",
                    status,
                    if status == 401 {
                        json!({"error":"temporary-client"})
                    } else {
                        json!({"choices":[{"message":{"role":"assistant","content":"passed"}}]})
                    },
                )
            });
            let result = post(request.clone());
            if status == 401 {
                assert_eq!(result, json!({"error":"authorization"}));
            } else {
                assert_eq!(result["reply"], "passed");
            }
        });
    }
    assert!(trap.accept().is_err() && gateway.accept().is_err());
}
