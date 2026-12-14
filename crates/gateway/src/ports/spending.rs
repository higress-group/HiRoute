//! Async Gateway accounting boundary. The domain authority remains the Local adapter.
use super::ExecutionScope;
use async_trait::async_trait;
use hiroute_domain::{
    KeyBudgetGateErrorV1, KeySpendEstimateV1, KeySpendReservationV1,
    KeySpendSettlementV1 as Settlement, PortError, PortErrorCode, PortResult,
};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[async_trait]
pub trait AsyncKeySpendAuthority: Send + Sync {
    /// Frozen configuration only; never performs network I/O.
    fn currency(&self, key: &str) -> PortResult<Option<String>>;
    fn reservation_id(&self, _: &str) -> PortResult<String> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| unavailable())?;
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }
    async fn reserve(
        &self,
        id: &str,
        key: &str,
        generation: u64,
        estimate: Option<&KeySpendEstimateV1>,
        scope: &ExecutionScope,
    ) -> Result<Option<KeySpendReservationV1>, KeyBudgetGateErrorV1>;
    async fn mark_sent(&self, id: &str, scope: &ExecutionScope) -> PortResult<()>;
    async fn settle(
        &self,
        id: &str,
        settlement: &Settlement,
        scope: &ExecutionScope,
    ) -> PortResult<()>;
    /// Local-only, bounded handoff. Failure keeps durable occupancy conservative.
    fn client_locator_is_durable(&self) -> bool {
        true
    }
    fn start_cleanup(&self);
    fn abandoned(self: Arc<Self>, id: String, settlement: Settlement);
}

pub(crate) fn unavailable() -> PortError {
    PortError::new(PortErrorCode::Unavailable, "key_spend.authority")
}

pub(crate) struct Cleanup {
    authority: Arc<dyn AsyncKeySpendAuthority>,
    id: String,
    settlement: Settlement,
}
#[derive(Default)]
pub(crate) struct CleanupQueue {
    sender: OnceLock<mpsc::Sender<Cleanup>>,
    deferred: std::sync::atomic::AtomicU64,
}
impl CleanupQueue {
    pub(crate) fn start(&self) {
        self.sender.get_or_init(|| {
            let (sender, mut receiver) = mpsc::channel::<Cleanup>(256);
            tokio::spawn(async move {
                while let Some(cleanup) = receiver.recv().await {
                    for _ in 0..3 {
                        let scope = ExecutionScope::new(
                            Instant::now() + Duration::from_secs(2),
                            tokio_util::sync::CancellationToken::new(),
                        );
                        if cleanup
                            .authority
                            .settle(&cleanup.id, &cleanup.settlement, &scope)
                            .await
                            .is_ok()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    // A lost queue tail never releases a reservation: Redis retains
                    // reserved/sent/unknown state, including its reconciliation locator.
                }
            });
            sender
        });
    }
    pub(crate) fn submit(
        &self,
        authority: Arc<dyn AsyncKeySpendAuthority>,
        id: String,
        settlement: Settlement,
    ) {
        if let Some(sender) = self.sender.get()
            && sender
                .try_send(Cleanup {
                    authority,
                    id,
                    settlement,
                })
                .is_err()
        {
            self.deferred.fetch_add(1, Ordering::Relaxed);
            eprintln!("key spending cleanup deferred; durable reservation remains occupied");
        }
    }
}

struct Local {
    inner: Arc<dyn hiroute_domain::KeySpendAuthorityV1>,
    cleanup: CleanupQueue,
}
pub(crate) fn local_authority(
    inner: Arc<dyn hiroute_domain::KeySpendAuthorityV1>,
) -> Arc<dyn AsyncKeySpendAuthority> {
    Arc::new(Local {
        inner,
        cleanup: CleanupQueue::default(),
    })
}
#[async_trait]
impl AsyncKeySpendAuthority for Local {
    fn currency(&self, key: &str) -> PortResult<Option<String>> {
        self.inner.currency(key)
    }
    async fn reserve(
        &self,
        _: &str,
        key: &str,
        generation: u64,
        estimate: Option<&KeySpendEstimateV1>,
        scope: &ExecutionScope,
    ) -> Result<Option<KeySpendReservationV1>, KeyBudgetGateErrorV1> {
        scope.ensure_active().map_err(|_| unavailable())?;
        self.inner.reserve(key, generation, estimate)
    }
    async fn mark_sent(&self, id: &str, scope: &ExecutionScope) -> PortResult<()> {
        scope.ensure_active().map_err(|_| unavailable())?;
        self.inner.mark_sent(id)
    }
    async fn settle(&self, id: &str, value: &Settlement, _: &ExecutionScope) -> PortResult<()> {
        self.inner.settle(id, value)
    }
    fn client_locator_is_durable(&self) -> bool {
        false
    }
    fn start_cleanup(&self) {
        self.cleanup.start()
    }
    fn abandoned(self: Arc<Self>, id: String, value: Settlement) {
        self.cleanup.submit(self.clone(), id, value)
    }
}

/// Allocated before reserve I/O; cancellation cannot lose its remote locator.
/// A mark-sent attempt becomes conservative before awaiting its acknowledgement.
pub struct KeySpendGuard {
    authority: Arc<dyn AsyncKeySpendAuthority>,
    pub(super) id: String,
    scope: ExecutionScope,
    finished: AtomicBool,
    sent: AtomicBool,
    proven_unsent: AtomicBool,
    pending: parking_lot::Mutex<Option<Settlement>>,
}
impl KeySpendGuard {
    pub(super) fn new(
        authority: Arc<dyn AsyncKeySpendAuthority>,
        scope: ExecutionScope,
        id: String,
    ) -> PortResult<Self> {
        Ok(Self {
            authority,
            id,
            scope,
            finished: AtomicBool::new(false),
            sent: AtomicBool::new(false),
            proven_unsent: AtomicBool::new(false),
            pending: parking_lot::Mutex::new(None),
        })
    }
    pub(super) fn close(&self) {
        self.finished.store(true, Ordering::Release)
    }
    pub async fn mark_sent(&self) -> PortResult<()> {
        if self.finished.load(Ordering::Acquire) || self.proven_unsent.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        self.sent.store(true, Ordering::Release);
        self.authority.mark_sent(&self.id, &self.scope).await
    }
    pub async fn settle(&self, value: Settlement) {
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        if matches!(value, Settlement::Unsent) {
            self.proven_unsent.store(true, Ordering::Release)
        }
        let value = if self.proven_unsent.load(Ordering::Acquire) {
            Settlement::Unsent
        } else {
            value
        };
        let value = {
            let mut pending = self.pending.lock();
            if matches!(value, Settlement::Unsent)
                || !matches!(
                    pending.as_ref(),
                    Some(Settlement::Unsent | Settlement::Usage { .. })
                )
            {
                *pending = Some(value);
            }
            pending.clone().expect("settlement initialized")
        };
        // Settlement has an independent cleanup scope: cancelling a request cannot
        // cancel the only opportunity to record its final accounting disposition.
        let scope = ExecutionScope::new(
            Instant::now() + Duration::from_millis(500),
            tokio_util::sync::CancellationToken::new(),
        );
        if self
            .authority
            .settle(&self.id, &value, &scope)
            .await
            .is_ok()
        {
            self.close()
        }
    }
}
impl Drop for KeySpendGuard {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Acquire) {
            let value = self.pending.lock().clone().unwrap_or_else(|| {
                if self.proven_unsent.load(Ordering::Acquire) || !self.sent.load(Ordering::Acquire)
                {
                    Settlement::Unsent
                } else {
                    Settlement::Unknown
                }
            });
            self.authority.clone().abandoned(self.id.clone(), value);
        }
    }
}
impl std::fmt::Debug for KeySpendGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeySpendGuard").finish_non_exhaustive()
    }
}
#[async_trait]
impl hiroute_gateway_core::runtime::attempt::RequestSendCommit for KeySpendGuard {
    async fn prepare(&self) -> Result<(), hiroute_gateway_core::runtime::attempt::AttemptError> {
        self.mark_sent()
            .await
            .map_err(|_| hiroute_gateway_core::runtime::attempt::AttemptError::SendCommitRejected)
    }
    fn cancel_unsent(&self) {
        self.proven_unsent.store(true, Ordering::Release);
        *self.pending.lock() = Some(Settlement::Unsent);
        self.authority
            .clone()
            .abandoned(self.id.clone(), Settlement::Unsent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    #[derive(Default)]
    struct Authority {
        reserve_wait: AtomicBool,
        mark_wait: AtomicBool,
        entered: tokio::sync::Notify,
        calls: AtomicUsize,
        cleanup: parking_lot::Mutex<Vec<(String, Settlement)>>,
    }
    #[async_trait]
    impl AsyncKeySpendAuthority for Authority {
        fn currency(&self, _: &str) -> PortResult<Option<String>> {
            Ok(Some("USD".into()))
        }
        async fn reserve(
            &self,
            id: &str,
            _: &str,
            _: u64,
            _: Option<&KeySpendEstimateV1>,
            _: &ExecutionScope,
        ) -> Result<Option<KeySpendReservationV1>, KeyBudgetGateErrorV1> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if self.reserve_wait.load(Ordering::SeqCst) {
                std::future::pending::<()>().await
            }
            Ok(Some(KeySpendReservationV1 {
                reservation_id: id.into(),
                budget_id: "budget".into(),
                amount_micros: 1,
                budget_epoch: 1,
            }))
        }
        async fn mark_sent(&self, _: &str, _: &ExecutionScope) -> PortResult<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if self.mark_wait.load(Ordering::SeqCst) {
                std::future::pending::<()>().await
            }
            Ok(())
        }
        async fn settle(&self, _: &str, _: &Settlement, _: &ExecutionScope) -> PortResult<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(unavailable())
        }
        fn start_cleanup(&self) {}
        fn abandoned(self: Arc<Self>, id: String, value: Settlement) {
            self.cleanup.lock().push((id, value))
        }
    }
    fn scope() -> ExecutionScope {
        ExecutionScope::new(
            Instant::now() + Duration::from_secs(5),
            tokio_util::sync::CancellationToken::new(),
        )
    }
    #[tokio::test]
    async fn cancellation_during_reserve_keeps_the_preallocated_unsent_locator_without_drop_io() {
        let authority = Arc::new(Authority::default());
        authority.reserve_wait.store(true, Ordering::SeqCst);
        let lease = super::super::CredentialLease::new("credential", "key", 1, "Bearer synthetic")
            .unwrap()
            .with_async_spend_authority(Some(authority.clone()));
        let request = tokio::spawn(async move { lease.reserve_spending(None, &scope()).await });
        authority.entered.notified().await;
        request.abort();
        let _ = request.await;
        assert_eq!(authority.calls.load(Ordering::SeqCst), 1);
        let cleanup = authority.cleanup.lock();
        assert_eq!(cleanup.len(), 1);
        assert_eq!(cleanup[0].0.len(), 64);
        assert!(matches!(cleanup[0].1, Settlement::Unsent));
    }
    #[tokio::test]
    async fn cancellation_during_mark_sent_never_assumes_the_intent_was_not_persisted() {
        let authority = Arc::new(Authority::default());
        authority.mark_wait.store(true, Ordering::SeqCst);
        let guard = KeySpendGuard::new(authority.clone(), scope(), "locator".into()).unwrap();
        let request = tokio::spawn(async move { guard.mark_sent().await });
        authority.entered.notified().await;
        request.abort();
        let _ = request.await;
        assert_eq!(authority.calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(authority.cleanup.lock().as_slice(),[(id,Settlement::Unknown)] if id=="locator")
        );
    }
    #[tokio::test]
    async fn failed_usage_ack_retains_exact_usage_for_later_cleanup_instead_of_unknown() {
        let authority = Arc::new(Authority::default());
        let guard = KeySpendGuard::new(authority.clone(), scope(), "locator".into()).unwrap();
        let usage = Settlement::Usage {
            usage: hiroute_domain::KeySpendUsageV1 {
                input_tokens: Some(7),
                ..Default::default()
            },
        };
        guard.settle(usage.clone()).await;
        drop(guard);
        assert_eq!(authority.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            authority.cleanup.lock().as_slice(),
            [("locator".into(), usage)]
        );
    }
}
