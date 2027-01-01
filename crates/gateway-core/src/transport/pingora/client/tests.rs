use super::*;
use crate::core::execution_plan::{
    AtomicityGroupId, CaPolicy, ConfigBindingPolicy, ConfigBundle, ConfigCellDescriptor,
    ConfigCellGroup, ConfigCellId, ConfigGeneration, ImmutableConfig, PoolEpoch,
};
use crate::test_support::{plain_target, tls_target};
use pingora_core::upstreams::peer::Peer;
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct ActiveTask(Arc<AtomicUsize>);

#[test]
fn h2_authority_preserves_port_path_and_auth_without_duplicate_host() {
    for authority in ["provider.test:8443", "[::1]:8080"] {
        let head = PreparedRequestHead {
            method: http::Method::POST,
            path_and_query: "/compatible-mode/v1/systemone?test=1".into(),
            headers: http::HeaderMap::from_iter([
                (http::header::HOST, authority.parse().unwrap()),
                (
                    http::header::AUTHORIZATION,
                    "Bearer test-only".parse().unwrap(),
                ),
            ]),
        };
        let h1 = build_request_header(&head).unwrap();
        assert_eq!(h1.headers[http::header::HOST], authority);
        for tls in [false, true] {
            let h2 = request::build_h2_request_header(&head, tls).unwrap();
            assert_eq!(h2.uri.authority().unwrap().as_str(), authority);
            assert_eq!(
                h2.uri.scheme_str(),
                Some(if tls { "https" } else { "http" })
            );
            assert_eq!(
                h2.uri.path_and_query().unwrap().as_str(),
                head.path_and_query.as_ref()
            );
            assert!(!h2.headers.contains_key(http::header::HOST));
            assert_eq!(h2.headers[http::header::AUTHORIZATION], "Bearer test-only");
        }
    }
    let head = PreparedRequestHead {
        method: http::Method::POST,
        path_and_query: "/".into(),
        headers: http::HeaderMap::new(),
    };
    assert!(request::build_h2_request_header(&head, true).is_err());
}

#[tokio::test]
async fn real_h2_upstream_receives_one_authority_from_production_client() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let (request, mut respond) = connection.accept().await.unwrap().unwrap();
        assert_eq!(
            request.uri().authority().unwrap().as_str(),
            "provider.test:8443"
        );
        assert_eq!(
            request.uri().path_and_query().unwrap().as_str(),
            "/systemone?test=1"
        );
        assert!(!request.headers().contains_key(http::header::HOST));
        respond
            .send_response(http::Response::new(()), true)
            .unwrap();
        while connection.accept().await.is_some() {}
    });
    let mut target = plain_target(address, 87);
    target.alpn = Arc::from([Arc::from("h2")]);
    target = target.with_derived_connection_fingerprint();
    let mut client =
        PingoraClientSession::new(Arc::new(PingoraConnectorRegistry::default()), [0; 32]);
    tokio::time::timeout(Duration::from_secs(3), async {
        client.connect(&target, address).await.unwrap();
        assert_eq!(client.protocol(), HttpProtocol::Http2);
        client
            .write_request_head(&PreparedRequestHead {
                method: http::Method::POST,
                path_and_query: "/systemone?test=1".into(),
                headers: http::HeaderMap::from_iter([(
                    http::header::HOST,
                    "provider.test:8443".parse().unwrap(),
                )]),
            })
            .await
            .unwrap();
        client.finish_request_body().await.unwrap();
        assert!(matches!(
            client.read_response_head().await.unwrap(),
            TransportPrecommitEvent::ResponseHead {
                status: http::StatusCode::OK,
                ..
            }
        ));
        client.cancel_reset().await;
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
}

impl Drop for ActiveTask {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn wait_for_active_tasks(active: &AtomicUsize, expected: usize) {
    tokio::time::timeout(Duration::from_millis(100), async {
        while active.load(Ordering::Acquire) != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background task count converged");
}

fn hanging_task(active: Arc<AtomicUsize>) -> AbortOnDropTask<()> {
    AbortOnDropTask::spawn(async move {
        active.fetch_add(1, Ordering::AcqRel);
        let _active = ActiveTask(active);
        std::future::pending::<()>().await;
    })
}

#[tokio::test]
async fn cleanup_future_drop_aborts_owned_task_without_detaching() {
    let active = Arc::new(AtomicUsize::new(0));
    let task = hanging_task(Arc::clone(&active));
    wait_for_active_tasks(&active, 1).await;
    drop(task);
    wait_for_active_tasks(&active, 0).await;
}

#[tokio::test]
async fn accepted_finish_join_completes_and_clears_task_owner() {
    let active = Arc::new(AtomicUsize::new(0));
    let task_active = Arc::clone(&active);
    let mut task = AbortOnDropTask::spawn(async move {
        task_active.fetch_add(1, Ordering::AcqRel);
        let _active = ActiveTask(task_active);
        7_u8
    });
    assert_eq!((&mut task).await.expect("normal reader join"), 7);
    assert_eq!(active.load(Ordering::Acquire), 0);
    drop(task);
}

#[tokio::test]
async fn cleanup_timeout_aborts_then_boundedly_joins_owned_task() {
    let active = Arc::new(AtomicUsize::new(0));
    let mut task = hanging_task(Arc::clone(&active));
    wait_for_active_tasks(&active, 1).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), &mut task)
            .await
            .is_err()
    );
    task.abort();
    let joined = tokio::time::timeout(Duration::from_millis(100), &mut task)
        .await
        .expect("aborted task join is bounded");
    assert!(
        joined
            .expect_err("aborted task must not produce a value")
            .is_cancelled()
    );
    assert_eq!(active.load(Ordering::Acquire), 0);
}

#[test]
fn reuse_key_covers_epoch_and_custom_ca_fingerprint() {
    let address: SocketAddr = "127.0.0.1:8443".parse().expect("test address");
    let first = tls_target(address, "upstream.test", "upstream.test", 41);
    let mut next_epoch = first.clone();
    next_epoch.pool_epoch = PoolEpoch(2);
    next_epoch = next_epoch.with_derived_connection_fingerprint();
    assert_ne!(
        first.connection_fingerprint,
        next_epoch.connection_fingerprint
    );
    assert_ne!(
        first.connection_reuse_key(),
        next_epoch.connection_reuse_key()
    );

    let mut custom_ca = first.clone();
    custom_ca.ca = CaPolicy::Pem(Arc::from(&b"different trust root"[..]));
    custom_ca = custom_ca.with_derived_connection_fingerprint();
    assert_ne!(
        first.connection_fingerprint,
        custom_ca.connection_fingerprint
    );
    assert_ne!(
        first.connection_reuse_key(),
        custom_ca.connection_reuse_key()
    );

    let mut different_h2_flow_control = first.clone();
    different_h2_flow_control.h2_stream_window_bytes *= 2;
    different_h2_flow_control.h2_connection_window_bytes *= 2;
    different_h2_flow_control.h2_max_concurrent_streams *= 2;
    different_h2_flow_control = different_h2_flow_control.with_derived_connection_fingerprint();
    assert_ne!(
        first.connection_fingerprint,
        different_h2_flow_control.connection_fingerprint,
    );
    assert_ne!(
        first.connection_reuse_key(),
        different_h2_flow_control.connection_reuse_key(),
    );

    let peer = build_peer(&different_h2_flow_control, address, [0; 32])
        .expect("peer with explicit H2 flow-control settings");
    assert_eq!(
        peer.options.h2_stream_window_size,
        Some(different_h2_flow_control.h2_stream_window_bytes),
    );
    assert_eq!(
        peer.options.h2_connection_window_size,
        Some(different_h2_flow_control.h2_connection_window_bytes),
    );
    assert_eq!(
        peer.options.max_h2_streams,
        different_h2_flow_control.h2_max_concurrent_streams,
    );
}

#[test]
fn connection_pinned_config_generation_segregates_pingora_pool_and_peer_key() {
    let id = ConfigCellId(44);
    let bundle = |generation| {
        Arc::new(ConfigBundle::new(
            AtomicityGroupId(44),
            HashMap::from([(
                id,
                ImmutableConfig {
                    generation: ConfigGeneration(generation),
                    compatibility_hash: [4; 32],
                    bytes: Arc::from([generation as u8]),
                },
            )]),
        ))
    };
    let group = ConfigCellGroup::new(
        [ConfigCellDescriptor {
            id,
            compatibility_hash: [4; 32],
            atomicity_group: AtomicityGroupId(44),
            binding_policy: ConfigBindingPolicy::ConnectionPinned,
        }],
        bundle(1),
    )
    .expect("connection config group");
    let first = group
        .acquire_connection_snapshot()
        .expect("first connection snapshot");
    group.publish(bundle(2)).expect("rotate connection config");
    let second = group
        .acquire_connection_snapshot()
        .expect("second connection snapshot");
    let adapter = PingoraConnectorAdapter::new();
    let first_transport = adapter.create_transport(&first);
    let second_transport = adapter.create_transport(&second);
    assert_ne!(
        first_transport.connection_config_fingerprint,
        second_transport.connection_config_fingerprint
    );

    let target = plain_target("127.0.0.1:8080".parse().expect("target"), 44);
    let first_peer = build_peer(
        &target,
        target.addresses[0],
        first_transport.connection_config_fingerprint,
    )
    .expect("first peer");
    let second_peer = build_peer(
        &target,
        target.addresses[0],
        second_transport.connection_config_fingerprint,
    )
    .expect("second peer");
    assert_ne!(first_peer.group_key, second_peer.group_key);
}

#[test]
fn connector_registry_rotates_forward_and_never_rolls_back() {
    let registry = PingoraConnectorRegistry::default();
    let first_target = plain_target("127.0.0.1:8080".parse().expect("test address"), 42);
    let first = registry
        .connector_for(&first_target, [0; 32])
        .expect("first connector");
    let same = registry
        .connector_for(&first_target, [0; 32])
        .expect("same connector");
    assert!(Arc::ptr_eq(&first, &same));

    let mut next_target = first_target.clone();
    next_target.pool_epoch = PoolEpoch(2);
    next_target = next_target.with_derived_connection_fingerprint();
    let next = registry
        .connector_for(&next_target, [0; 32])
        .expect("next connector");
    assert!(!Arc::ptr_eq(&first, &next));

    let stale = registry
        .connector_for(&first_target, [0; 32])
        .expect("isolated stale connector");
    assert!(!Arc::ptr_eq(&first, &stale));
    assert!(!Arc::ptr_eq(&next, &stale));
    let still_next = registry
        .connector_for(&next_target, [0; 32])
        .expect("current connector");
    assert!(Arc::ptr_eq(&next, &still_next));
}

#[test]
fn connector_registry_accepts_new_dns_addresses_without_reusing_the_old_peer() {
    let first_address: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let second_address: SocketAddr = "127.0.0.2:8080".parse().unwrap();
    let mut unresolved = plain_target(first_address, 43);
    unresolved.authority = TransportTarget::mark_resolution_required("provider.test:8080");
    unresolved.addresses = Arc::from([]);
    unresolved = unresolved.with_derived_connection_fingerprint();
    let first = unresolved
        .clone()
        .with_resolved_addresses(Arc::from([first_address]))
        .unwrap();
    let second = unresolved
        .with_resolved_addresses(Arc::from([second_address]))
        .unwrap();
    assert_ne!(first.connection_fingerprint, second.connection_fingerprint);

    let registry = PingoraConnectorRegistry::default();
    let first_connector = registry.connector_for(&first, [0; 32]).unwrap();
    let second_connector = registry.connector_for(&second, [0; 32]).unwrap();
    assert!(Arc::ptr_eq(&first_connector, &second_connector));
    let first_peer = build_peer(&first, first_address, [0; 32]).unwrap();
    let second_peer = build_peer(&second, second_address, [0; 32]).unwrap();
    assert_eq!(first_peer.group_key, second_peer.group_key);
    assert_ne!(first_peer.reuse_hash(), second_peer.reuse_hash());

    let mut incompatible = second.clone();
    incompatible.h2_stream_window_bytes *= 2;
    incompatible = incompatible.with_derived_connection_fingerprint();
    assert!(registry.connector_for(&incompatible, [0; 32]).is_err());
}

#[test]
fn peer_reuse_key_stays_stable_for_same_socket_when_other_dns_answers_change() {
    let chosen: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let previous_other: SocketAddr = "127.0.0.2:8080".parse().unwrap();
    let next_other: SocketAddr = "127.0.0.3:8080".parse().unwrap();
    let mut unresolved = plain_target(chosen, 44);
    unresolved.authority = TransportTarget::mark_resolution_required("provider.test:8080");
    unresolved.addresses = Arc::from([]);
    unresolved = unresolved.with_derived_connection_fingerprint();
    let previous = unresolved
        .clone()
        .with_resolved_addresses(Arc::from([chosen, previous_other]))
        .unwrap();
    let next = unresolved
        .clone()
        .with_resolved_addresses(Arc::from([chosen, next_other]))
        .unwrap();
    assert_ne!(previous.connection_fingerprint, next.connection_fingerprint);
    assert_eq!(previous.connection_reuse_key(), next.connection_reuse_key());

    let previous_peer = build_peer(&previous, chosen, [0; 32]).unwrap();
    let next_peer = build_peer(&next, chosen, [0; 32]).unwrap();
    assert_eq!(previous_peer.group_key, next_peer.group_key);
    assert_eq!(previous_peer.reuse_hash(), next_peer.reuse_hash());

    let new_ip_only = unresolved
        .with_resolved_addresses(Arc::from([next_other]))
        .unwrap();
    let different_socket_peer = build_peer(&new_ip_only, next_other, [0; 32]).unwrap();
    assert_eq!(next_peer.group_key, different_socket_peer.group_key);
    assert_ne!(next_peer.reuse_hash(), different_socket_peer.reuse_hash());
}

#[tokio::test]
async fn same_selected_socket_reuses_a_real_h1_connection_after_dns_answer_change() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chosen = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        for _ in 0..2 {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
                assert!(head.len() < 8192);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                )
                .await
                .unwrap();
        }
    });

    let mut unresolved = plain_target(chosen, 45);
    unresolved.authority =
        TransportTarget::mark_resolution_required(format!("provider.test:{}", chosen.port()));
    unresolved.addresses = Arc::from([]);
    unresolved = unresolved.with_derived_connection_fingerprint();
    let first = unresolved
        .clone()
        .with_resolved_addresses(Arc::from([chosen]))
        .unwrap();
    let next = unresolved
        .with_resolved_addresses(Arc::from([
            chosen,
            SocketAddr::new("127.0.0.2".parse().unwrap(), chosen.port()),
        ]))
        .unwrap();
    let registry = PingoraConnectorRegistry::default();
    for (target, expected_reused) in [(&first, false), (&next, true)] {
        let connector = registry.connector_for(target, [0; 32]).unwrap();
        let peer = build_peer(target, chosen, [0; 32]).unwrap();
        let (mut session, reused) =
            tokio::time::timeout(Duration::from_secs(2), connector.get_http_session(&peer))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(reused, expected_reused);
        let ClientSession::H1(ref mut h1) = session else {
            panic!("plain HTTP target must use H1");
        };
        let mut request = Box::new(RequestHeader::build("GET", b"/", None).unwrap());
        request.append_header("Host", "provider.test").unwrap();
        h1.write_request_header(request).await.unwrap();
        h1.read_response().await.unwrap();
        assert_eq!(h1.get_status().unwrap(), 200);
        while h1.read_body_bytes().await.unwrap().is_some() {}
        connector.release_http_session(session, &peer, None).await;
    }
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn accepted_early_terminal_drains_queued_eos_and_reuses_the_real_upstream_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // Every request must arrive on this single accepted connection.
        let (mut socket, _) = listener.accept().await.unwrap();
        for _ in 0..16 {
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
                assert!(head.len() < 8192);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                )
                .await
                .unwrap();
        }
    });
    let target = plain_target(address, 46);
    let mut client =
        PingoraClientSession::new(Arc::new(PingoraConnectorRegistry::default()), [0; 32]);
    let mut headers = http::HeaderMap::new();
    headers.insert("Host", "provider.test".parse().unwrap());
    let head = PreparedRequestHead {
        method: http::Method::GET,
        path_and_query: "/".into(),
        headers,
    };
    for index in 0..16 {
        client.connect(&target, address).await.unwrap();
        assert_eq!(
            client.reused(),
            index != 0,
            "request {index} lost the upstream pool entry"
        );
        client.write_request_head(&head).await.unwrap();
        client.finish_request_body().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = std::future::poll_fn(|cx| client.poll_precommit(cx))
                    .await
                    .unwrap();
                if matches!(event, Some(TransportPrecommitEvent::Body(_))) {
                    break;
                }
            }
            // Model protocol completion has been consumed, but transport EOS has not.
            // Make both JoinHandle and its final mailbox receipt ready before cleanup.
            while !client
                .connected
                .as_ref()
                .unwrap()
                .reader
                .as_ref()
                .unwrap()
                .task
                .task
                .as_ref()
                .unwrap()
                .is_finished()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!client.response_eos_emitted);
        assert_eq!(
            client
                .connected
                .as_ref()
                .unwrap()
                .reader
                .as_ref()
                .unwrap()
                .events
                .len(),
            1
        );
        client.finish_accepted(true).await.unwrap();
        assert!(
            client.response_eos_emitted,
            "completed reader lost queued EOS"
        );
    }
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn unresolved_authority_never_reaches_the_native_connector() {
    let provider = std::net::TcpListener::bind("127.0.0.1:0").expect("provider sentinel");
    provider
        .set_nonblocking(true)
        .expect("nonblocking sentinel");
    let address = provider.local_addr().expect("provider address");
    let mut target = plain_target(address, 77);
    target.authority =
        TransportTarget::mark_resolution_required(format!("localhost:{}", address.port()));
    target.addresses = Arc::from([]);
    target = target.with_derived_connection_fingerprint();
    target.validate().expect("unresolved target shape");

    let error = match PingoraConnectorAdapter::new()
        .connect(&target, address)
        .await
    {
        Ok(_) => panic!("unresolved authority must be non-executable"),
        Err(error) => error,
    };
    assert!(matches!(error, AttemptError::InvalidTarget(_)));
    assert_eq!(
        provider.accept().expect_err("no connect syscall").kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[derive(Debug, Default)]
struct RawEntityObserver {
    statuses: Mutex<Vec<u16>>,
    bytes: Mutex<Vec<u8>>,
    ends: AtomicUsize,
}

impl crate::runtime::attempt::AttemptResponseObserver for RawEntityObserver {
    fn response_head(&self, status: u16) {
        self.statuses.lock().unwrap().push(status);
    }
    fn response_body(&self, bytes: &[u8]) {
        self.bytes.lock().unwrap().extend_from_slice(bytes);
    }
    fn response_end(&self) {
        self.ends.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn raw_entity_observer_retains_exact_stream_and_error_bytes_once() {
    for (status, body) in [
        (200, b"data: { malformed }\n\ndata: [DONE]\n\n".as_slice()),
        (503, b"upstream error\x00\xff".as_slice()),
        (204, b"".as_slice()),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            for chunk in body.chunks(7) {
                socket.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        let observer = Arc::new(RawEntityObserver::default());
        let mut client =
            PingoraClientSession::new(Arc::new(PingoraConnectorRegistry::default()), [0; 32]);
        client.configure_response_observer(Some(observer.clone()));
        tokio::time::timeout(Duration::from_secs(3), async {
            client
                .connect(&plain_target(address, 778), address)
                .await
                .unwrap();
            client
                .write_request_head(&PreparedRequestHead {
                    method: http::Method::POST,
                    path_and_query: "/v1/responses".into(),
                    headers: http::HeaderMap::from_iter([
                        (http::header::HOST, address.to_string().parse().unwrap()),
                        (http::header::CONTENT_LENGTH, "0".parse().unwrap()),
                    ]),
                })
                .await
                .unwrap();
            client.finish_request_body().await.unwrap();
            assert!(matches!(
                client.read_response_head().await.unwrap(),
                TransportPrecommitEvent::ResponseHead { .. }
            ));
            let mut received = Vec::new();
            while let Some(chunk) = client.read_response_body().await.unwrap() {
                received.extend_from_slice(&chunk);
            }
            assert_eq!(received, body);
            assert_eq!(*observer.statuses.lock().unwrap(), [status]);
            assert_eq!(*observer.bytes.lock().unwrap(), body);
            assert_eq!(observer.ends.load(Ordering::Relaxed), 1);
            client.cancel_reset().await;
        })
        .await
        .unwrap();
        server.await.unwrap();
    }
}
