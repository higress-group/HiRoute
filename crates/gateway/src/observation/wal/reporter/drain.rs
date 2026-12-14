//! One final reporting pass is owned by the existing reporter runtime.
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{Notify, oneshot};

#[derive(Default)]
pub(crate) struct ReporterDrain {
    request: Mutex<Option<oneshot::Sender<bool>>>,
    pub(super) wake: Notify,
}

impl ReporterDrain {
    pub(crate) async fn drain(&self, duration: Duration) -> bool {
        let (reply, receive) = oneshot::channel();
        *self
            .request
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(reply);
        self.wake.notify_one();
        tokio::time::timeout(duration, receive)
            .await
            .is_ok_and(|result| result.unwrap_or(false))
    }

    pub(super) fn take(&self) -> Option<oneshot::Sender<bool>> {
        self.request
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    pub(super) fn pending(&self) -> bool {
        self.request
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }
}
