//! Request-owned shadow accounting, independent of optional observation queues.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hiroute_control_protocol::billing::{BillingEvent, BillingKind};
use hiroute_gateway_core::runtime::attempt::{AttemptError, RequestSendCommit};

/// The configured implementation owns transport authentication and persistence.
/// An error is observable by the sink but does not change shadow-mode admission.
#[async_trait]
pub trait BillingSink: Send + Sync {
    async fn record(
        &self,
        workspace: &str,
        control_epoch: &str,
        bundle_revision: u64,
        event: &BillingEvent,
    ) -> Result<(), ()>;
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub(crate) fn random_id() -> Option<String> {
    let mut value = [0u8; 16];
    getrandom::fill(&mut value).ok()?;
    Some(value.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Composes the actual send boundary with the existing spending authority.
/// Each real attempt owns one guard and one immutable intent.
pub(crate) struct BillingGuard {
    sink: Arc<dyn BillingSink>,
    workspace: String,
    control_epoch: String,
    bundle_revision: u64,
    intent: BillingEvent,
    spending: Option<Arc<crate::ports::KeySpendGuard>>,
    begun: AtomicBool,
    finished: AtomicBool,
    unsent: AtomicBool,
    terminal: parking_lot::Mutex<Option<BillingEvent>>,
}

impl std::fmt::Debug for BillingGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BillingGuard").finish_non_exhaustive()
    }
}

impl BillingGuard {
    pub(crate) fn new(
        sink: Arc<dyn BillingSink>,
        workspace: String,
        control_epoch: String,
        bundle_revision: u64,
        intent: BillingEvent,
        spending: Option<Arc<crate::ports::KeySpendGuard>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            sink,
            workspace,
            control_epoch,
            bundle_revision,
            intent,
            spending,
            begun: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            unsent: AtomicBool::new(false),
            terminal: parking_lot::Mutex::new(None),
        })
    }

    async fn record(&self, event: &BillingEvent) {
        // Independent from client cancellation and bounded even if the transport stalls.
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            self.sink.record(
                &self.workspace,
                &self.control_epoch,
                self.bundle_revision,
                event,
            ),
        )
        .await;
    }

    pub(crate) async fn finish(&self, kind: BillingKind, complete: bool, provider: Option<String>) {
        if !self.begun.load(Ordering::Acquire) {
            return;
        }
        let mut event = self.intent.clone();
        event.kind = if self.unsent.load(Ordering::Acquire) {
            BillingKind::Unsent
        } else {
            kind
        };
        event.usage_complete = complete && matches!(event.kind, BillingKind::Usage(_));
        event.provider_request_id = provider.filter(|id| {
            !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
        });
        event.occurred_at_ms = now_ms();
        {
            let mut terminal = self.terminal.lock();
            if terminal.is_some() {
                return;
            }
            *terminal = Some(event.clone());
        }
        self.record(&event).await;
        self.finished.store(true, Ordering::Release);
    }
}

#[async_trait]
impl RequestSendCommit for BillingGuard {
    async fn prepare(&self) -> Result<(), AttemptError> {
        if !self.begun.swap(true, Ordering::AcqRel) {
            self.record(&self.intent).await;
        }
        if let Some(spending) = &self.spending
            && let Err(error) = spending.prepare().await
        {
            self.unsent.store(true, Ordering::Release);
            self.finish(BillingKind::Unsent, false, None).await;
            return Err(error);
        }
        Ok(())
    }

    fn cancel_unsent(&self) {
        self.unsent.store(true, Ordering::Release);
        if let Some(spending) = &self.spending {
            spending.cancel_unsent();
        }
    }
}

impl Drop for BillingGuard {
    fn drop(&mut self) {
        if !self.begun.load(Ordering::Acquire) || self.finished.load(Ordering::Acquire) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let sink = Arc::clone(&self.sink);
        let workspace = self.workspace.clone();
        let epoch = self.control_epoch.clone();
        let revision = self.bundle_revision;
        let event = self.terminal.get_mut().clone().unwrap_or_else(|| {
            let mut event = self.intent.clone();
            event.kind = if self.unsent.load(Ordering::Acquire) {
                BillingKind::Unsent
            } else {
                BillingKind::Unknown
            };
            event.occurred_at_ms = now_ms();
            event
        });
        runtime.spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                sink.record(&workspace, &epoch, revision, &event),
            )
            .await;
        });
    }
}

pub(crate) fn send_commit(
    billing: Option<&Arc<BillingGuard>>,
    spending: Option<&Arc<crate::ports::KeySpendGuard>>,
) -> Option<Arc<dyn RequestSendCommit>> {
    if let Some(billing) = billing {
        Some(Arc::clone(billing) as Arc<dyn RequestSendCommit>)
    } else {
        spending.map(|guard| Arc::clone(guard) as Arc<dyn RequestSendCommit>)
    }
}

#[cfg(test)]
#[path = "billing/tests.rs"]
mod tests;
