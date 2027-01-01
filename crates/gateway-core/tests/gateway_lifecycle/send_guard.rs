use crate::fixture::*;
use hiroute_gateway_core::runtime::attempt::{AttemptError, RequestSendCommit, RequestSendGuard};

#[derive(Debug)]
struct ExpiryGuard {
    expired: Arc<AtomicBool>,
    checks: Arc<AtomicUsize>,
}

impl RequestSendGuard for ExpiryGuard {
    fn check(&self) -> Result<(), AttemptError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if self.expired.load(Ordering::SeqCst) {
            Err(AttemptError::SendGuardRejected)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Default)]
struct BudgetCommit {
    reject: bool,
    prepares: AtomicUsize,
    cancellations: AtomicUsize,
}

#[async_trait::async_trait]
impl RequestSendCommit for BudgetCommit {
    async fn prepare(&self) -> Result<(), AttemptError> {
        self.prepares.fetch_add(1, Ordering::SeqCst);
        if self.reject {
            Err(AttemptError::SendCommitRejected)
        } else {
            Ok(())
        }
    }

    fn cancel_unsent(&self) {
        self.cancellations.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn retries_and_fallback_recheck_guard_without_upstream_requests_or_usage()
-> Result<(), TestError> {
    let _network_guard = NETWORK_TEST_LOCK.lock().await;
    let first_listener = TcpListener::bind("127.0.0.1:0").await?;
    let second_listener = TcpListener::bind("127.0.0.1:0").await?;
    let plan = PlanRevision(7519);
    let first = ResolvedTargetBindingId::new(plan, 1);
    let second = ResolvedTargetBindingId::new(plan, 2);
    let publications = install_publication(
        BootstrapPublicationBuilder::new(plan.0, 519)
            .route(
                "gateway.test",
                "/send-guard",
                1,
                plain_target(first_listener.local_addr()?, 519),
            )?
            .route(
                "gateway.test",
                "/send-guard-fallback",
                2,
                plain_target(second_listener.local_addr()?, 520),
            )?
            .route_candidates(1, [1, 2])?,
    )?;
    let selection = TestSelection::new([first, first, second]);
    let checks = Arc::new(AtomicUsize::new(0));
    let provider = PassthroughProvider {
        send_guard: Some(Arc::new(ExpiryGuard {
            expired: Arc::new(AtomicBool::new(true)),
            checks: Arc::clone(&checks),
        })),
        ..PassthroughProvider::default()
    };
    let materialized = Arc::clone(&provider.materialized_attempts);
    let gateway = lifecycle_with_provider(
        publications,
        selection.clone(),
        provider,
        TrackingFilters::default(),
    )?;
    let mut session = RecordingSession::new(
        "gateway.test",
        "/send-guard",
        Bytes::from_static(b"prompt"),
        HttpProtocol::Http1,
    );
    gateway.process(&mut session).await?;
    assert_eq!(checks.load(Ordering::SeqCst), 3);
    assert_eq!(materialized.load(Ordering::SeqCst), 3);
    assert_eq!(
        selection.failures(),
        vec![AttemptFailureClass::Credential; 3]
    );
    let completed = selection.completed();
    assert_eq!(completed.len(), 3);
    for attempt in &completed {
        assert_eq!(attempt.commits.upstream_request, CommitFence::Clear);
        assert!(!attempt.failure.as_ref().unwrap().request_committed);
        assert!(
            attempt
                .failure
                .as_ref()
                .unwrap()
                .is_unsent_admission_rejection()
        );
        assert!(
            attempt
                .failure
                .as_ref()
                .unwrap()
                .is_unsent_guard_rejection()
        );
        assert_eq!(
            attempt
                .failure
                .as_ref()
                .unwrap()
                .termination_reason
                .as_str(),
            "request_send_guard_rejected"
        );
        assert!(
            attempt
                .provider
                .as_ref()
                .and_then(|facts| facts.usage)
                .is_none()
        );
        assert_eq!(attempt.transport.upstream_body_bytes, 0);
    }
    for listener in [&first_listener, &first_listener, &second_listener] {
        let (mut socket, _) =
            tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
        let mut byte = [0u8; 1];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), socket.read(&mut byte)).await??,
            0
        );
    }
    assert!(matches!(
        session.response_head.as_ref().map(|head| head.status),
        Some(StatusCode::BAD_GATEWAY)
    ));
    Ok(())
}

#[tokio::test]
async fn already_sent_response_finishes_after_guard_expires() -> Result<(), TestError> {
    let _network_guard = NETWORK_TEST_LOCK.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let expired = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(AtomicUsize::new(0));
    let commit = Arc::new(BudgetCommit::default());
    let requests = Arc::new(AtomicUsize::new(0));
    let server_expired = Arc::clone(&expired);
    let server_requests = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let head = read_h1_head(&mut socket).await?;
        let mut body = vec![0; content_length(&head)];
        socket.read_exact(&mut body).await?;
        server_requests.fetch_add(1, Ordering::SeqCst);
        server_expired.store(true, Ordering::SeqCst);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\nafter-expiry-ok").await?;
        socket.shutdown().await?;
        Ok::<(), TestError>(())
    });
    let plan = PlanRevision(7520);
    let binding = ResolvedTargetBindingId::new(plan, 1);
    let publications = install_publication(BootstrapPublicationBuilder::new(plan.0, 520).route(
        "gateway.test",
        "/finish-after-expiry",
        1,
        plain_target(address, 520),
    )?)?;
    let selection = TestSelection::new([binding]);
    let provider = PassthroughProvider {
        send_commit: Some(commit.clone()),
        send_guard: Some(Arc::new(ExpiryGuard {
            expired: Arc::clone(&expired),
            checks: Arc::clone(&checks),
        })),
        ..PassthroughProvider::default()
    };
    let gateway = lifecycle_with_provider(
        publications,
        selection.clone(),
        provider,
        TrackingFilters::default(),
    )?;
    let mut session = RecordingSession::new(
        "gateway.test",
        "/finish-after-expiry",
        Bytes::from_static(b"prompt"),
        HttpProtocol::Http1,
    );
    gateway.process(&mut session).await?;
    server.await??;
    assert!(expired.load(Ordering::SeqCst));
    assert_eq!(checks.load(Ordering::SeqCst), 2);
    assert_eq!(commit.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(commit.cancellations.load(Ordering::SeqCst), 0);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(session.response_body, b"after-expiry-ok");
    assert_eq!(selection.completed().len(), 1);
    assert_eq!(selection.completed()[0].disposition, Disposition::Accept);
    assert_eq!(
        selection.completed()[0].stream,
        AttemptStreamOutcome::CompletedEos
    );
    Ok(())
}

#[tokio::test]
async fn send_commit_rejection_is_typed_unsent_materialization_without_provider_facts()
-> Result<(), TestError> {
    let _network_guard = NETWORK_TEST_LOCK.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let plan = PlanRevision(7521);
    let binding = ResolvedTargetBindingId::new(plan, 1);
    let publications = install_publication(BootstrapPublicationBuilder::new(plan.0, 521).route(
        "gateway.test",
        "/commit-denied",
        1,
        plain_target(listener.local_addr()?, 521),
    )?)?;
    let selection = TestSelection::new([binding]);
    let commit = Arc::new(BudgetCommit {
        reject: true,
        ..BudgetCommit::default()
    });
    let provider = PassthroughProvider {
        send_commit: Some(commit.clone()),
        ..PassthroughProvider::default()
    };
    let gateway = lifecycle_with_provider(
        publications,
        selection.clone(),
        provider,
        TrackingFilters::default(),
    )?;
    let mut session = RecordingSession::new(
        "gateway.test",
        "/commit-denied",
        Bytes::from_static(b"prompt"),
        HttpProtocol::Http1,
    );
    gateway.process(&mut session).await?;
    let completed = selection.completed();
    assert_eq!(completed.len(), 1);
    let failure = completed[0].failure.as_ref().unwrap();
    assert_eq!(failure.class, AttemptFailureClass::Materialization);
    assert_eq!(
        failure.termination_reason.as_str(),
        "request_send_commit_rejected"
    );
    assert!(failure.provider.is_none());
    assert!(failure.is_unsent_admission_rejection());
    assert!(!failure.is_unsent_guard_rejection());
    assert_eq!(completed[0].commits.upstream_request, CommitFence::Clear);
    assert_eq!(commit.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(commit.cancellations.load(Ordering::SeqCst), 1);
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
    let mut byte = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), socket.read(&mut byte)).await??,
        0
    );
    let mut committed = failure.clone();
    committed.request_committed = true;
    assert!(!committed.is_unsent_admission_rejection());
    let mut connection = failure.clone();
    connection.class = AttemptFailureClass::Connect;
    assert!(!connection.is_unsent_admission_rejection());
    Ok(())
}
