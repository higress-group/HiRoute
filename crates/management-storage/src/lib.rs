//! Management is the only product owner of this PostgreSQL boundary.
//! Gateway configuration and runtime dependencies never contain a PG connection.
#[cfg(any(test, feature = "test-support"))]
extern crate self as hiroute_management_storage;
#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/repository/common.rs"]
pub mod test_support;

pub mod backup_gate;
pub mod compensation;
mod config;
mod migration;
mod node_identity;
mod observation_projection;
pub mod observation_query;
mod pool;
pub mod provider_secrets;
pub mod quota_provision;
pub mod repository;
mod schema;
pub use repository::snapshot;
pub mod tier1;
pub mod workspace_directory;

pub use config::PgConfig;
pub use migration::RollbackRange;
pub use pool::{PgPool, PgPoolMetrics, PgSession, ServerIdentity};
pub use repository::ContentCapturePolicy;
pub use repository::snapshot::GatewayEpochStatus;
pub use schema::BootstrapReceipt;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum PgError {
    #[error("invalid management PostgreSQL configuration")]
    Configuration,
    #[error("management PostgreSQL secret file is unavailable or invalid")]
    Secret,
    #[error("management PostgreSQL CA file is unavailable or invalid")]
    Tls,
    #[error("management PostgreSQL connection could not be established")]
    Connection,
    #[error("management PostgreSQL identity was rejected")]
    Authentication,
    #[error("management PostgreSQL connection acquisition timed out")]
    AcquireTimeout,
    #[error("management PostgreSQL query timed out")]
    QueryTimeout,
    #[error("management PostgreSQL operation was not permitted")]
    Permission,
    #[error("management PostgreSQL server version is unsupported")]
    UnsupportedServer,
    #[error("management PostgreSQL schema is absent or incompatible")]
    Schema,
    #[error("management PostgreSQL operation failed")]
    Database,
}

impl PgError {
    pub(crate) fn database(error: tokio_postgres::Error) -> Self {
        match error.code().map(tokio_postgres::error::SqlState::code) {
            Some("28P01" | "28000") => Self::Authentication,
            Some("42501") => Self::Permission,
            Some("57014") => Self::QueryTimeout,
            Some("3F000" | "42P01") => Self::Schema,
            _ if error.is_closed() => Self::Connection,
            _ => Self::Database,
        }
    }
}
