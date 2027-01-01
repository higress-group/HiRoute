use hiroute_daemon::quota_provision::Error;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    ports::ExecutionScope,
    shared_redis::{RedisScript, RedisValue, SharedRedis},
};
use hiroute_management_storage::quota_provision::QuotaProvisionClaim;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

/// A consumed durable grant may verify an existing account, but cannot recreate
/// it after loss. Only the management database's committed claim enters here.
pub(crate) async fn apply(
    redis: &Arc<SharedRedis>,
    scope: &ExecutionScope,
    workspace: &WorkspaceId,
    claim: QuotaProvisionClaim,
) -> Result<Value, Error> {
    let address = claim
        .budget
        .ledger_address(workspace.as_str(), &claim.control_epoch);
    let policy = claim
        .budget
        .ledger_policy_digest()
        .map_err(|_| Error::InvalidInput)?;
    let account = format!("{}quota:{address}", redis.prefix());
    let keys = vec![
        account.clone(),
        format!("{account}:pending"),
        format!("{account}:reservations"),
    ];
    let args = [
        policy.as_str().to_owned(),
        claim.opening_micros.to_string(),
        claim.budget.expires_at_unix_ms.to_string(),
        u8::from(claim.first_use).to_string(),
        claim.grant_digest.clone(),
    ]
    .map(String::into_bytes);
    static SCRIPT: OnceLock<RedisScript> = OnceLock::new();
    let script = SCRIPT.get_or_init(|| RedisScript::new(include_str!("provision.lua")));
    let outcome = match redis.eval(script, &keys, &args, &address, scope).await {
        Ok(RedisValue::Integer(1)) => "created",
        Ok(RedisValue::Integer(2)) => "existing",
        Ok(RedisValue::Integer(-1)) => return Err(Error::Rejected),
        Ok(RedisValue::Integer(-2)) => return Err(Error::LedgerMissing),
        Ok(RedisValue::Integer(-3)) => return Err(Error::PolicyConflict),
        Ok(RedisValue::Integer(-4)) => return Err(Error::AuthorityConflict),
        _ => return Err(Error::Unavailable),
    };
    Ok(json!({
        "outcome": outcome, "ledger_address": address,
        "ledger_policy_digest": policy, "grant_digest": claim.grant_digest,
    }))
}
