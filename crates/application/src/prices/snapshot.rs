//! Control-owned publication slot; requests retain immutable domain price handles.
use arc_swap::ArcSwapOption;
use hiroute_domain::{
    ComputeContractError, PriceGenerationRefV1, PriceSnapshot, PriceSnapshotHandle,
    PriceUnknownReasonV1,
};
use std::sync::Arc;

#[derive(Default)]
pub struct PriceSnapshotSlot {
    current: ArcSwapOption<PriceSnapshot>,
}
impl PriceSnapshotSlot {
    /// Withdraw only the current index. Existing LogicalRequests keep their captured handle.
    pub fn invalidate_current(&self) {
        self.current.store(None);
    }
    pub fn capture_current_price_snapshot(&self) -> PriceSnapshotHandle {
        self.current.load_full().map_or(
            PriceSnapshotHandle::Unavailable(PriceUnknownReasonV1::SnapshotUnavailable),
            PriceSnapshotHandle::Available,
        )
    }
    /// Existing control writer/recovery must serialize this with commit and Operation completion.
    /// CAS additionally prevents stale concurrent installers from overwriting another generation.
    pub fn install(
        &self,
        snapshot: PriceSnapshot,
        expected: Option<&PriceGenerationRefV1>,
    ) -> Result<(), ComputeContractError> {
        let old = self.current.load_full();
        if old.as_ref().map(|s| s.generation_ref()) != expected
            || old.as_ref().is_some_and(|s| {
                s.generation_ref().configuration_revision
                    > snapshot.generation_ref().configuration_revision
            })
        {
            return Err(ComputeContractError::GenerationConflict);
        }
        let previous = self
            .current
            .compare_and_swap(&old, Some(Arc::new(snapshot)));
        let unchanged = match (&*previous, &old) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if unchanged {
            Ok(())
        } else {
            Err(ComputeContractError::GenerationConflict)
        }
    }
}
