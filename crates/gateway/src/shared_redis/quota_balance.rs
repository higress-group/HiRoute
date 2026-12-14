//! Management's bounded, read-only view of an already authorized quota account.
//! The caller obtains the period and grant from PostgreSQL; Redis never selects
//! an account, creates missing credit, or supplies its own authority bindings.
use super::SharedRedis;
use crate::ports::ExecutionScope;
use hiroute_control_protocol::snapshots::KeySpendingBudgetV1;
use hiroute_domain::{MAX_KEY_BUDGET_MICROS, WorkspaceId};
use std::sync::Arc;

const FIELDS: [&str; 8] = [
    "policy",
    "grant_digest",
    "provision_schema",
    "opening_micros",
    "available",
    "occupied",
    "spent",
    "reconciliation_required",
];

#[derive(Clone)]
pub struct RedisQuotaBalanceReader {
    redis: Arc<SharedRedis>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuotaBalance {
    /// Redis available already excludes occupied reservations and may be negative.
    pub available_micros: i64,
    pub occupied_micros: u64,
    pub spent_micros: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum QuotaBalanceError {
    #[error("quota balance authority is invalid")]
    InvalidAuthority,
    #[error("quota balance is unavailable")]
    Unavailable,
    #[error("quota account is missing, expired, corrupt or incorrectly bound")]
    InvalidAccount,
    #[error("quota account requires reconciliation")]
    ReconciliationRequired,
}

impl RedisQuotaBalanceReader {
    /// Reuses the configured TLS, ACL credentials, bounded concurrency and
    /// multiplexed connection. No background monitoring or writes are started.
    pub fn new(redis: Arc<SharedRedis>) -> Self {
        Self { redis }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn read(
        &self,
        workspace: &WorkspaceId,
        control_epoch: &str,
        budget: &KeySpendingBudgetV1,
        grant_digest: &str,
        opening_micros: u64,
        scope: &ExecutionScope,
    ) -> Result<QuotaBalance, QuotaBalanceError> {
        self.read_period(
            workspace,
            control_epoch,
            budget,
            grant_digest,
            opening_micros,
            scope,
            false,
        )
        .await
    }

    /// Read a PostgreSQL-authorized historical period for lifetime accounting.
    /// Business expiry stops new admissions, not settlement or retention of the
    /// permanent ledger. All account identity and accounting checks still apply.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_historical(
        &self,
        workspace: &WorkspaceId,
        control_epoch: &str,
        budget: &KeySpendingBudgetV1,
        grant_digest: &str,
        opening_micros: u64,
        scope: &ExecutionScope,
    ) -> Result<QuotaBalance, QuotaBalanceError> {
        self.read_period(
            workspace,
            control_epoch,
            budget,
            grant_digest,
            opening_micros,
            scope,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_period(
        &self,
        workspace: &WorkspaceId,
        control_epoch: &str,
        budget: &KeySpendingBudgetV1,
        grant_digest: &str,
        opening_micros: u64,
        scope: &ExecutionScope,
        historical: bool,
    ) -> Result<QuotaBalance, QuotaBalanceError> {
        let invalid = QuotaBalanceError::InvalidAuthority;
        budget.definition.validate().map_err(|_| invalid)?;
        if !identifier(control_epoch)
            || !identifier(&budget.period_id)
            || budget.budget_epoch == 0
            || budget.expires_at_unix_ms == 0
            || budget.expires_at_unix_ms > 9_007_199_254_740_991
            || opening_micros > MAX_KEY_BUDGET_MICROS
            || !digest(grant_digest)
        {
            return Err(invalid);
        }
        let policy = budget.ledger_policy_digest().map_err(|_| invalid)?;
        let key = format!(
            "{}quota:{}",
            self.redis.prefix(),
            budget.ledger_address(workspace.as_str(), control_epoch)
        );
        // HMGET is one atomic observation of the accounting tuple. Subsequent
        // checks neither reap expired reservations nor alter retained evidence.
        let account = self
            .redis
            .execute(
                || {
                    let mut command = redis::cmd("HMGET");
                    command.arg(&key).arg(&FIELDS);
                    command
                },
                None,
                false,
                scope,
            )
            .await
            .map_err(|_| QuotaBalanceError::Unavailable)?;
        let ttl = self
            .redis
            .execute(
                || {
                    let mut command = redis::cmd("PTTL");
                    command.arg(&key);
                    command
                },
                None,
                false,
                scope,
            )
            .await
            .map_err(|_| QuotaBalanceError::Unavailable)?;
        if ttl != redis::Value::Int(-1) {
            return Err(QuotaBalanceError::InvalidAccount);
        }
        if !historical {
            let now = self
                .redis
                .execute(|| redis::cmd("TIME"), None, false, scope)
                .await
                .map_err(|_| QuotaBalanceError::Unavailable)?;
            if server_time_ms(now)? >= budget.expires_at_unix_ms {
                return Err(QuotaBalanceError::InvalidAccount);
            }
        }
        decode(account, policy.as_str(), grant_digest, opening_micros)
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn bytes(value: &redis::Value) -> Result<&str, QuotaBalanceError> {
    let redis::Value::BulkString(value) = value else {
        return Err(QuotaBalanceError::InvalidAccount);
    };
    std::str::from_utf8(value).map_err(|_| QuotaBalanceError::InvalidAccount)
}

fn integer(value: &redis::Value, low: i64, high: i64) -> Result<i64, QuotaBalanceError> {
    let text = bytes(value)?;
    let number = text
        .parse::<i64>()
        .map_err(|_| QuotaBalanceError::InvalidAccount)?;
    if number < low || number > high || number.to_string() != text {
        return Err(QuotaBalanceError::InvalidAccount);
    }
    Ok(number)
}

fn server_time_ms(value: redis::Value) -> Result<u64, QuotaBalanceError> {
    let redis::Value::Array(parts) = value else {
        return Err(QuotaBalanceError::InvalidAccount);
    };
    if parts.len() != 2 {
        return Err(QuotaBalanceError::InvalidAccount);
    }
    let seconds = integer(&parts[0], 0, i64::MAX)? as u64;
    let micros = integer(&parts[1], 0, 999_999)? as u64;
    seconds
        .checked_mul(1000)
        .and_then(|v| v.checked_add(micros / 1000))
        .ok_or(QuotaBalanceError::InvalidAccount)
}

fn decode(
    value: redis::Value,
    policy: &str,
    grant: &str,
    opening: u64,
) -> Result<QuotaBalance, QuotaBalanceError> {
    use QuotaBalanceError::InvalidAccount;
    let redis::Value::Array(fields) = value else {
        return Err(InvalidAccount);
    };
    if fields.len() != FIELDS.len()
        || bytes(&fields[0])? != policy
        || bytes(&fields[1])? != grant
        || !matches!(
            bytes(&fields[2])?,
            "hiroute.management-quota-provision/v1" | "hiroute.offline-quota-opening/v1"
        )
    {
        return Err(InvalidAccount);
    }
    let maximum = MAX_KEY_BUDGET_MICROS as i64;
    if integer(&fields[3], 0, maximum)? as u64 != opening {
        return Err(InvalidAccount);
    }
    // Concurrent settlements can accumulate debt beyond the admission and
    // per-charge limits. Match the Gateway Lua script's exact integer range.
    const MAX_SETTLED_BALANCE: i64 = (1 << 53) - 1;
    let available = integer(&fields[4], -MAX_SETTLED_BALANCE, maximum)?;
    let occupied = integer(&fields[5], 0, maximum)? as u64;
    let spent = integer(&fields[6], 0, MAX_SETTLED_BALANCE)? as u64;
    if i128::from(available) + i128::from(occupied) + i128::from(spent) != i128::from(opening) {
        return Err(InvalidAccount);
    }
    match &fields[7] {
        redis::Value::Nil => {}
        flag if bytes(flag)? == "1" => return Err(QuotaBalanceError::ReconciliationRequired),
        _ => return Err(InvalidAccount),
    }
    Ok(QuotaBalance {
        available_micros: available,
        occupied_micros: occupied,
        spent_micros: spent,
    })
}

#[cfg(test)]
mod tests;
