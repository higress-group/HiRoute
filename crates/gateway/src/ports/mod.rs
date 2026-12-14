//! Exact side-effect ports used by the production Provider adapter.

mod credential;
mod runtime_state;
mod scope;
mod send_guard;
pub(crate) mod spending;

pub use credential::*;
pub use runtime_state::*;
pub use scope::*;
pub(crate) use send_guard::outbound_guard;
pub use spending::*;

// T71 measures cancellation/await boundaries before replacing production ports.
#[cfg(test)]
mod async_migration_tests;
