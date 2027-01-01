//! Retirement is shared by Management and the maintenance CLI. Only the CLI
//! owns the code that can initialize a ledger or publish a period.
mod prune;
pub(crate) mod sweep;
pub use prune::{Receipt, prune_retired};
pub use sweep::{Summary, run as sweep_retired};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    #[error("invalid management quota provisioning input")]
    InvalidInput,
    #[error("quota provisioning outcome is unavailable")]
    Unavailable,
    #[error("quota provisioning authority or ledger state was rejected")]
    Rejected,
    #[error("consumed quota grant requires ledger reconciliation")]
    LedgerMissing,
    #[error("quota ledger policy conflicts with the authorized definition")]
    PolicyConflict,
    #[error("quota ledger belongs to another issuance authority")]
    AuthorityConflict,
}
