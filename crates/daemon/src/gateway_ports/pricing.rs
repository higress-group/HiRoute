//! Reuse the shared Gateway price adapter for the local control-owned slot.
pub use hiroute_gateway::server::core_runtime::observation::GatewayRequestPriceSource;

#[cfg(test)]
mod tests;
