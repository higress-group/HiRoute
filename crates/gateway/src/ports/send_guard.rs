use std::fmt;
use std::sync::Arc;

use hiroute_gateway_core::runtime::attempt::{AttemptError, RequestSendGuard};

use crate::server::remote::bundle::RequestSnapshot;

struct OutboundGuard {
    snapshot: Option<Arc<RequestSnapshot>>,
    credential: Option<Arc<dyn RequestSendGuard>>,
}

impl fmt::Debug for OutboundGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutboundGuard")
            .finish_non_exhaustive()
    }
}

impl RequestSendGuard for OutboundGuard {
    fn check(&self) -> Result<(), AttemptError> {
        if let Some(snapshot) = &self.snapshot {
            snapshot.check()?;
        }
        if let Some(credential) = &self.credential {
            credential.check()?;
        }
        Ok(())
    }
}

pub(crate) fn outbound_guard(
    snapshot: Option<Arc<RequestSnapshot>>,
    credential: Option<Arc<dyn RequestSendGuard>>,
) -> Option<Arc<dyn RequestSendGuard>> {
    if snapshot.is_none() && credential.is_none() {
        return None;
    }
    Some(Arc::new(OutboundGuard {
        snapshot,
        credential,
    }))
}
