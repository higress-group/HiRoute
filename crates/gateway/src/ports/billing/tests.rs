use super::*;
use hiroute_control_protocol::billing::CallKind;
use hiroute_domain::KeySpendUsageV1;

#[derive(Default)]
struct Sink {
    events: parking_lot::Mutex<Vec<BillingEvent>>,
    fail: AtomicBool,
    hold_result: AtomicBool,
    entered: tokio::sync::Notify,
}
#[async_trait]
impl BillingSink for Sink {
    async fn record(
        &self,
        workspace: &str,
        epoch: &str,
        revision: u64,
        event: &BillingEvent,
    ) -> Result<(), ()> {
        assert_eq!((workspace, epoch, revision), ("workspace", "epoch", 7));
        self.events.lock().push(event.clone());
        self.entered.notify_one();
        if self.hold_result.load(Ordering::Relaxed) && !matches!(event.kind, BillingKind::Intent) {
            std::future::pending::<()>().await;
        }
        if self.fail.load(Ordering::Relaxed) {
            Err(())
        } else {
            Ok(())
        }
    }
}
fn guard(sink: &Arc<Sink>) -> Arc<BillingGuard> {
    BillingGuard::new(
        sink.clone(),
        "workspace".into(),
        "epoch".into(),
        7,
        BillingEvent {
            request_id: "request".into(),
            attempt_id: "request:1".into(),
            session_id: Some("session".into()),
            model: "model".into(),
            provider_id: "provider".into(),
            key_id: None,
            reservation_id: None,
            pricing: None,
            call: CallKind::Model,
            kind: BillingKind::Intent,
            occurred_at_ms: 1,
            provider_request_id: None,
            usage_complete: false,
        },
        None,
    )
}
fn known() -> BillingKind {
    BillingKind::Usage(KeySpendUsageV1 {
        input_tokens: Some(100),
        output_tokens: Some(20),
        ..Default::default()
    })
}

#[tokio::test]
async fn unlimited_attempt_awaits_intent_and_records_one_terminal_with_original_identity() {
    let sink = Arc::new(Sink::default());
    let guard = guard(&sink);
    guard.prepare().await.unwrap();
    assert_eq!(sink.events.lock().len(), 1);
    guard
        .finish(known(), true, Some("provider-receipt".into()))
        .await;
    guard.finish(BillingKind::Unknown, false, None).await;
    let events = sink.events.lock();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, BillingKind::Intent);
    assert_eq!(events[1].kind, known());
    assert_eq!(events[0].attempt_id, events[1].attempt_id);
    assert_eq!(events[0].session_id, events[1].session_id);
    assert!(events[1].usage_complete);
    assert_eq!(
        events[1].provider_request_id.as_deref(),
        Some("provider-receipt")
    );
}

#[tokio::test]
async fn failed_shadow_transport_does_not_reject_send_or_erase_partial_usage() {
    let sink = Arc::new(Sink::default());
    sink.fail.store(true, Ordering::Relaxed);
    let guard = guard(&sink);
    guard.prepare().await.unwrap();
    guard.finish(known(), false, None).await;
    let events = sink.events.lock();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].kind, known());
    assert!(!events[1].usage_complete);
}

#[tokio::test]
async fn proven_unsent_overrides_a_late_unknown_and_prepared_but_unused_emits_nothing() {
    let sink = Arc::new(Sink::default());
    drop(guard(&sink));
    assert!(sink.events.lock().is_empty());
    let guard = guard(&sink);
    guard.prepare().await.unwrap();
    guard.cancel_unsent();
    guard.finish(BillingKind::Unknown, false, None).await;
    assert_eq!(sink.events.lock()[1].kind, BillingKind::Unsent);
}

#[tokio::test]
async fn cancellation_preserves_exact_terminal_for_bounded_cleanup() {
    let sink = Arc::new(Sink::default());
    let guard = guard(&sink);
    guard.prepare().await.unwrap();
    sink.hold_result.store(true, Ordering::Relaxed);
    let completed =
        tokio::time::timeout(Duration::from_millis(5), guard.finish(known(), true, None)).await;
    assert!(completed.is_err());
    let original = sink.events.lock()[1].clone();
    sink.hold_result.store(false, Ordering::Relaxed);
    drop(guard);
    tokio::task::yield_now().await;
    let events = sink.events.lock();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2], original);
}

#[tokio::test]
async fn stalled_shadow_terminal_has_a_bounded_wait() {
    let sink = Arc::new(Sink::default());
    let guard = guard(&sink);
    guard.prepare().await.unwrap();
    sink.hold_result.store(true, Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    guard.finish(known(), true, None).await;
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[derive(Default)]
struct SpendingAuthority {
    fail: AtomicBool,
    marks: std::sync::atomic::AtomicUsize,
}
#[async_trait]
impl crate::ports::AsyncKeySpendAuthority for SpendingAuthority {
    fn currency(&self, _: &str) -> hiroute_domain::PortResult<Option<String>> {
        Ok(None)
    }
    fn start_cleanup(&self) {}
    fn abandoned(self: Arc<Self>, _: String, _: hiroute_domain::KeySpendSettlementV1) {}
    async fn reserve(
        &self,
        _: &str,
        _: &str,
        _: u64,
        _: Option<&hiroute_domain::KeySpendEstimateV1>,
        _: &crate::ports::ExecutionScope,
    ) -> Result<Option<hiroute_domain::KeySpendReservationV1>, hiroute_domain::KeyBudgetGateErrorV1>
    {
        unreachable!()
    }
    async fn mark_sent(
        &self,
        _: &str,
        _: &crate::ports::ExecutionScope,
    ) -> hiroute_domain::PortResult<()> {
        self.marks.fetch_add(1, Ordering::Relaxed);
        if self.fail.load(Ordering::Relaxed) {
            Err(crate::ports::spending::unavailable())
        } else {
            Ok(())
        }
    }
    async fn settle(
        &self,
        _: &str,
        _: &hiroute_domain::KeySpendSettlementV1,
        _: &crate::ports::ExecutionScope,
    ) -> hiroute_domain::PortResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn existing_quota_send_rejection_is_preserved_and_shadow_intent_gets_unsent() {
    let sink = Arc::new(Sink::default());
    let authority = Arc::new(SpendingAuthority::default());
    authority.fail.store(true, Ordering::Relaxed);
    let spending = Arc::new(
        crate::ports::KeySpendGuard::new(
            authority.clone(),
            crate::ports::ExecutionScope::new(
                std::time::Instant::now() + Duration::from_secs(2),
                tokio_util::sync::CancellationToken::new(),
            ),
            "reservation".into(),
            None,
        )
        .unwrap(),
    );
    let mut guard = guard(&sink);
    Arc::get_mut(&mut guard).unwrap().spending = Some(spending);
    assert!(matches!(
        guard.prepare().await,
        Err(AttemptError::SendCommitRejected)
    ));
    assert_eq!(authority.marks.load(Ordering::Relaxed), 1);
    let events = sink.events.lock();
    assert_eq!(
        events.iter().map(|event| &event.kind).collect::<Vec<_>>(),
        [&BillingKind::Intent, &BillingKind::Unsent]
    );
}
