//! Capture the control-owned slot before entering the Gateway pricing adapter.
use hiroute_application::prices::PriceSnapshotSlot;
use hiroute_gateway::server::core_runtime::observation::{
    RequestPriceSnapshot, RequestPriceSource, capture_price_snapshot,
};
use hiroute_gateway::server::request_plan::RequestPriceBindingV1;
use std::sync::Arc;

pub struct GatewayRequestPriceSource {
    slot: Arc<PriceSnapshotSlot>,
}

impl GatewayRequestPriceSource {
    pub fn new(slot: Arc<PriceSnapshotSlot>) -> Self {
        Self { slot }
    }
}

impl RequestPriceSource for GatewayRequestPriceSource {
    fn capture_request(
        &self,
        workspace_id: &str,
        bindings: &[RequestPriceBindingV1],
        captured_at_ms: i64,
    ) -> Arc<dyn RequestPriceSnapshot> {
        capture_price_snapshot(
            self.slot.capture_current_price_snapshot(),
            workspace_id,
            bindings,
            captured_at_ms,
        )
    }
}

#[cfg(test)]
mod tests;
