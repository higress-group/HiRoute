use crate::fixture::*;
use hiroute_gateway_core::runtime::attempt::{RequestSendCommit, RequestSendGuard};

#[derive(Debug, Default)]
struct Admission {
    expired: AtomicBool,
    reject_prepare: bool,
    wait_prepare: bool,
    expire_during_prepare: bool,
    checks: AtomicUsize,
    prepares: AtomicUsize,
    cancellations: AtomicUsize,
}

impl RequestSendGuard for Admission {
    fn check(&self) -> Result<(), AttemptError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        if self.expired.load(Ordering::SeqCst) {
            Err(AttemptError::SendGuardRejected)
        } else {
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl RequestSendCommit for Admission {
    async fn prepare(&self) -> Result<(), AttemptError> {
        self.prepares.fetch_add(1, Ordering::SeqCst);
        if self.wait_prepare {
            std::future::pending::<()>().await
        }
        if self.expire_during_prepare {
            self.expired.store(true, Ordering::SeqCst);
        }
        if self.reject_prepare {
            Err(AttemptError::SendCommitRejected)
        } else {
            Ok(())
        }
    }

    fn cancel_unsent(&self) {
        self.cancellations.fetch_add(1, Ordering::SeqCst);
    }
}

fn admitted_exchange(
    admission: Arc<Admission>,
    stats: Arc<Mutex<TransportStats>>,
    leases: &RequestLeaseBook,
    deadline: Instant,
) -> AttemptExchange<MockTransport> {
    let budgets = BudgetTree::new(1024 * 1024, 1024 * 1024).unwrap();
    let budget = budgets.stream(512 * 1024).unwrap();
    let mut prepared = request(leases, &budget, b"pending-request");
    prepared.send_guard = Some(admission.clone());
    prepared.send_commit = Some(admission);
    AttemptExchange::new(
        RequestId(1),
        AttemptId(2),
        AttemptGeneration(3),
        PlanRevision(4),
        plain_target("127.0.0.1:8080".parse().unwrap(), 9),
        MockTransport {
            stats,
            connect_failures: 0,
            write_head_fails: false,
            reset_hangs: false,
            events: VecDeque::new(),
            protocol: HttpProtocol::Http1,
        },
        prepared,
        plans(),
        timeouts(),
        deadline,
        16,
        budget,
        4,
    )
    .unwrap()
}

fn assert_unsent(exchange: &AttemptExchange<MockTransport>, stats: &Arc<Mutex<TransportStats>>) {
    let snapshot = exchange.snapshot();
    assert_eq!(snapshot.upstream_request_fence, CommitFence::Clear);
    assert_eq!(snapshot.semantic_upstream_calls, 0);
    assert_eq!(snapshot.writer_state, WriterState::NotStarted);
    assert_eq!(snapshot.connection_sub_attempts, 1);
    let stats = stats.lock().unwrap();
    assert_eq!(stats.heads, 0);
    assert_eq!(stats.body_bytes, 0);
}

#[tokio::test]
async fn initial_guard_rejection_never_prepares_durable_admission() {
    let admission = Arc::new(Admission {
        expired: AtomicBool::new(true),
        ..Admission::default()
    });
    let stats = Arc::new(Mutex::new(TransportStats::default()));
    let leases = RequestLeaseBook::new();
    let mut exchange = admitted_exchange(
        admission.clone(),
        stats.clone(),
        &leases,
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(
        exchange.drive_writer_once().await.unwrap_err(),
        AttemptError::SendGuardRejected
    );
    assert_unsent(&exchange, &stats);
    assert_eq!(admission.checks.load(Ordering::SeqCst), 1);
    assert_eq!(admission.prepares.load(Ordering::SeqCst), 0);
    assert_eq!(admission.cancellations.load(Ordering::SeqCst), 0);
    exchange.finish_or_abort().await.unwrap();
    assert_eq!(leases.outstanding(), 0);
}

#[tokio::test]
async fn failed_durable_admission_is_cancelled_before_any_request_write() {
    let admission = Arc::new(Admission {
        reject_prepare: true,
        ..Admission::default()
    });
    let stats = Arc::new(Mutex::new(TransportStats::default()));
    let leases = RequestLeaseBook::new();
    let mut exchange = admitted_exchange(
        admission.clone(),
        stats.clone(),
        &leases,
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(
        exchange.drive_writer_once().await.unwrap_err(),
        AttemptError::SendCommitRejected
    );
    assert_unsent(&exchange, &stats);
    assert_eq!(admission.checks.load(Ordering::SeqCst), 1);
    assert_eq!(admission.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(admission.cancellations.load(Ordering::SeqCst), 1);
    exchange.finish_or_abort().await.unwrap();
    assert_eq!(leases.outstanding(), 0);
}

#[tokio::test]
async fn expiry_during_durable_admission_is_rechecked_and_cancelled_unsent() {
    let admission = Arc::new(Admission {
        expire_during_prepare: true,
        ..Admission::default()
    });
    let stats = Arc::new(Mutex::new(TransportStats::default()));
    let leases = RequestLeaseBook::new();
    let mut exchange = admitted_exchange(
        admission.clone(),
        stats.clone(),
        &leases,
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(
        exchange.drive_writer_once().await.unwrap_err(),
        AttemptError::SendGuardRejected
    );
    assert_unsent(&exchange, &stats);
    assert_eq!(admission.checks.load(Ordering::SeqCst), 2);
    assert_eq!(admission.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(admission.cancellations.load(Ordering::SeqCst), 1);
    exchange.finish_or_abort().await.unwrap();
    assert_eq!(leases.outstanding(), 0);
}

#[tokio::test]
async fn pending_durable_admission_respects_the_attempt_deadline_without_exposing_bytes() {
    let admission = Arc::new(Admission {
        wait_prepare: true,
        ..Admission::default()
    });
    let stats = Arc::new(Mutex::new(TransportStats::default()));
    let leases = RequestLeaseBook::new();
    let mut exchange = admitted_exchange(
        admission.clone(),
        stats.clone(),
        &leases,
        Instant::now() + Duration::from_millis(100),
    );
    assert_eq!(
        exchange.drive_writer_once().await.unwrap_err(),
        AttemptError::DeadlineExceeded
    );
    assert_unsent(&exchange, &stats);
    assert_eq!(admission.cancellations.load(Ordering::SeqCst), 1);
    exchange.finish_or_abort().await.unwrap();
    assert_eq!(leases.outstanding(), 0);
}
