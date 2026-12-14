use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    ports::ExecutionScope,
    shared_redis::{RedisScript, RedisValue, SharedRedis},
};
use hiroute_management_storage::quota_provision::QuotaProvisionClaim;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Error {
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
    let mut keys = vec![
        account.clone(),
        format!("{account}:pending"),
        format!("{account}:reservations"),
    ];
    let mut args = vec![
        policy.as_str().to_owned(),
        claim.opening_micros.to_string(),
        claim.budget.expires_at_unix_ms.to_string(),
        u8::from(claim.first_use).to_string(),
        claim.grant_digest.clone(),
    ];
    let imported = claim.imported.as_ref();
    if let Some(opening) = imported {
        let holds=opening.holds.iter().map(|h|{
            keys.push(format!("{account}:import-hold:{}",h.token));
            json!({"token":h.token,"reservation_id":h.reservation_id,"source_budget_epoch":h.source_budget_epoch.to_string(),"source_state":h.source_state,"amount_micros":h.amount_micros.to_string(),"current_period":h.current_period})
        }).collect::<Vec<_>>();
        args.extend([
            opening
                .digest()
                .map_err(|_| Error::InvalidInput)?
                .to_string(),
            opening.available_micros.to_string(),
            opening.occupied_micros.to_string(),
            opening.spent_micros.to_string(),
            opening.lifetime_spent_micros.to_string(),
            opening.renewal_index.to_string(),
            opening.source_id.clone(),
            opening.manifest_digest.to_string(),
            serde_json::to_string(&holds).map_err(|_| Error::InvalidInput)?,
        ]);
    }
    let args = args.into_iter().map(String::into_bytes).collect::<Vec<_>>();
    static SCRIPT: OnceLock<RedisScript> = OnceLock::new();
    static IMPORT: OnceLock<RedisScript> = OnceLock::new();
    let script = if imported.is_some() {
        IMPORT.get_or_init(|| RedisScript::new(include_str!("import.lua")))
    } else {
        SCRIPT.get_or_init(|| RedisScript::new(include_str!("provision.lua")))
    };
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
