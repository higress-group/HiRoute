use hiroute_domain::{CanonicalDigest, PortError, PortErrorCode, PortResult};
use serde::{Serialize, de::DeserializeOwned};

pub(super) fn error(code: PortErrorCode, context: &'static str) -> PortError {
    PortError::new(code, context)
}
pub(super) fn invalid(context: &'static str) -> PortError {
    error(PortErrorCode::InvalidData, context)
}
pub(super) fn corrupt(context: &'static str) -> PortError {
    error(PortErrorCode::Corrupt, context)
}
pub(super) fn conflict(context: &'static str) -> PortError {
    error(PortErrorCode::Conflict, context)
}
pub(super) fn unavailable(context: &'static str) -> PortError {
    error(PortErrorCode::Unavailable, context)
}
pub(super) fn database(value: tokio_postgres::Error) -> PortError {
    match value.code().map(tokio_postgres::error::SqlState::code) {
        Some("23505" | "40001" | "40P01") => conflict("control.pg.concurrent_write"),
        _ => unavailable("control.pg.database"),
    }
}
pub(super) fn encode<T: Serialize + ?Sized>(value: &T) -> PortResult<String> {
    serde_json::to_value(value)
        .map(hiroute_domain::canonicalize_json)
        .map(|value| value.to_string())
        .map_err(|_| invalid("control.pg.encode"))
}
pub(super) fn decode<T: DeserializeOwned>(value: &str) -> PortResult<T> {
    serde_json::from_str(value).map_err(|_| corrupt("control.pg.decode"))
}
pub(super) fn revision(value: u64) -> PortResult<i64> {
    i64::try_from(value).map_err(|_| invalid("control.pg.revision_range"))
}
pub(super) fn unsigned(value: i64) -> PortResult<u64> {
    u64::try_from(value).map_err(|_| corrupt("control.pg.revision_range"))
}
pub(super) fn digest(value: &str) -> PortResult<CanonicalDigest> {
    CanonicalDigest::parse(value).map_err(|_| corrupt("control.pg.digest"))
}
pub(super) fn field<T>(row: &tokio_postgres::Row, index: usize) -> PortResult<T>
where
    for<'a> T: tokio_postgres::types::FromSql<'a>,
{
    row.try_get(index).map_err(|_| corrupt("control.pg.row"))
}
