//! Control-side index construction; request-side capture/freeze have no storage or authority port.
mod control;
mod dispatch;
pub use control::*;
pub(crate) use dispatch::dispatch;
mod snapshot;
pub use hiroute_domain::{
    CatalogPriceRuleV2, MAX_PRICE_RULES_PER_TARGET, MAX_PRICE_TARGETS, PriceIndexEntryV1,
    PriceSnapshot, PriceSnapshotHandle,
};
pub use snapshot::*;
#[cfg(test)]
mod tests;
