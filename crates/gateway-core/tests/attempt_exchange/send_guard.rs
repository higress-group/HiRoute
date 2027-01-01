use crate::fixture::*;
use hiroute_gateway_core::runtime::attempt::RequestSendGuard;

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

struct ExpiringConnectTransport {
    inner: MockTransport,
    expired: Arc<AtomicBool>,
}

#[async_trait]
impl AttemptTransport for ExpiringConnectTransport {
    async fn connect(
        &mut self,
        target: &hiroute_gateway_core::core::execution_plan::TransportTarget,
        address: SocketAddr,
    ) -> Result<(), AttemptError> {
        assert!(!self.expired.load(Ordering::SeqCst));
        self.inner.connect(target, address).await?;
        tokio::task::yield_now().await;
        self.expired.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn write_request_head(&mut self, head: &PreparedRequestHead) -> Result<(), AttemptError> {
        self.inner.write_request_head(head).await
    }

    async fn write_request_body(
        &mut self,
        body: Bytes,
        end_stream: bool,
    ) -> Result<(), AttemptError> {
        self.inner.write_request_body(body, end_stream).await
    }

    async fn finish_request_body(&mut self) -> Result<(), AttemptError> {
        self.inner.finish_request_body().await
    }

    fn poll_precommit(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Result<Option<TransportPrecommitEvent>, AttemptError>> {
        self.inner.poll_precommit(context)
    }

    async fn cancel_reset(&mut self) -> Result<(), AttemptError> {
        self.inner.cancel_reset().await
    }

    fn protocol(&self) -> HttpProtocol {
        self.inner.protocol()
    }
}

#[tokio::test]
async fn authority_expiring_while_connecting_is_rejected_before_commit_or_call_count() {
    let expired = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(AtomicUsize::new(0));
    let stats = Arc::new(Mutex::new(TransportStats::default()));
    let transport = ExpiringConnectTransport {
        expired: Arc::clone(&expired),
        inner: MockTransport {
            stats: Arc::clone(&stats),
            connect_failures: 0,
            write_head_fails: false,
            reset_hangs: false,
            events: VecDeque::new(),
            protocol: HttpProtocol::Http1,
        },
    };
    let leases = RequestLeaseBook::new();
    let budgets = BudgetTree::new(1024 * 1024, 1024 * 1024).unwrap();
    let budget = budgets.stream(512 * 1024).unwrap();
    let mut prepared = request(&leases, &budget, b"pending-request");
    prepared.send_guard = Some(Arc::new(ExpiryGuard {
        expired: Arc::clone(&expired),
        checks: Arc::clone(&checks),
    }));
    let mut exchange = AttemptExchange::new(
        RequestId(1),
        AttemptId(2),
        AttemptGeneration(3),
        PlanRevision(4),
        plain_target("127.0.0.1:8080".parse().unwrap(), 9),
        transport,
        prepared,
        plans(),
        timeouts(),
        Instant::now() + Duration::from_secs(5),
        16,
        budget.clone(),
        4,
    )
    .unwrap();

    assert_eq!(
        exchange.drive_writer_once().await.unwrap_err(),
        AttemptError::SendGuardRejected
    );
    let snapshot = exchange.snapshot();
    assert_eq!(snapshot.upstream_request_fence, CommitFence::Clear);
    assert_eq!(snapshot.writer_state, WriterState::NotStarted);
    assert_eq!(snapshot.semantic_upstream_calls, 0);
    assert_eq!(snapshot.connection_sub_attempts, 1);
    assert_eq!(checks.load(Ordering::SeqCst), 1);
    assert_eq!(stats.lock().unwrap().heads, 0);
    assert_eq!(stats.lock().unwrap().body_bytes, 0);
    assert!(exchange.transport_facts().request_write_elapsed.is_none());
    exchange.finish_or_abort().await.unwrap();
    assert_eq!(leases.outstanding(), 0);
    assert_eq!(
        budget.snapshot().unwrap().role_live[MemoryRole::AttemptWire as usize],
        0
    );
}
