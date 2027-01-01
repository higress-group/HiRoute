//! Shared limited-Key ledger. Management provisions an account; Gateways never
//! recreate a missing account or expire sent/unknown occupancy.
mod redis;
#[cfg(test)]
mod tests;
use crate::ports::spending::{CleanupQueue, unavailable};
use crate::ports::{AsyncKeySpendAuthority, ExecutionScope};
use crate::shared_redis::{RedisScript, RedisValue, SharedRedis};
use async_trait::async_trait;
use hiroute_domain::{
    KeyBudgetGateErrorV1, KeySpendEstimateV1, KeySpendReservationV1, KeySpendSettlementV1,
    PortResult,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

static SPENDING_SCRIPT: LazyLock<RedisScript> = LazyLock::new(|| RedisScript::new(redis::SCRIPT));
static ESTIMATE_SCRIPT: LazyLock<RedisScript> =
    LazyLock::new(|| RedisScript::new("return redis.call('HGET',KEYS[1],'estimate')"));

use hiroute_control_protocol::snapshots::{
    KEY_SPENDING_SNAPSHOT_SCHEMA_V1 as SCHEMA, KeySpendingBindingV1 as Binding,
    KeySpendingBudgetV1 as Budget, KeySpendingSnapshotV1 as Snapshot,
};
struct Account {
    budget: Budget,
    address: String,
    policy: String,
    base_key: String,
    pending_key: String,
    reservations_key: String,
}
pub(crate) struct Authority {
    redis: Option<Arc<SharedRedis>>,
    bindings: BTreeMap<String, Binding>,
    accounts: BTreeMap<String, Account>,
    by_budget: BTreeMap<String, String>,
    cleanup: CleanupQueue,
}
fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}
pub(crate) fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"hiroute-key-spend/v1");
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}
impl Authority {
    pub(crate) fn new(
        snapshot: Snapshot,
        workspace: &str,
        control_epoch: &str,
        redis: Option<Arc<SharedRedis>>,
    ) -> Result<Arc<Self>, ()> {
        if snapshot.schema_version != SCHEMA
            || snapshot.budgets.len() > 100_000
            || snapshot.bindings.len() > 100_000
        {
            return Err(());
        }
        let redis_prefix = redis.as_deref().map_or("", SharedRedis::prefix);
        let mut accounts = BTreeMap::new();
        let mut by_budget = BTreeMap::new();
        for budget in snapshot.budgets {
            budget.definition.validate().map_err(|_| ())?;
            if budget.budget_epoch == 0
                || !identifier(&budget.period_id)
                || budget.expires_at_unix_ms == 0
            {
                return Err(());
            }
            let id = &budget.definition.budget_id;
            let address = budget.ledger_address(workspace, control_epoch);
            let policy = budget
                .ledger_policy_digest()
                .map_err(|_| ())?
                .as_str()
                .to_owned();
            if by_budget.insert(id.clone(), address.clone()).is_some() {
                return Err(());
            }
            let base_key = format!("{redis_prefix}quota:{address}");
            let pending_key = format!("{base_key}:pending");
            let reservations_key = format!("{base_key}:reservations");
            accounts.insert(
                address.clone(),
                Account {
                    budget,
                    address,
                    policy,
                    base_key,
                    pending_key,
                    reservations_key,
                },
            );
        }
        let mut bindings = BTreeMap::new();
        for binding in snapshot.bindings {
            if !identifier(&binding.key_id)
                || !identifier(&binding.source_id)
                || binding.generation == 0
                || !by_budget.contains_key(&binding.budget_id)
            {
                return Err(());
            }
            if bindings.insert(binding.key_id.clone(), binding).is_some() {
                return Err(());
            }
        }
        Ok(Arc::new(Self {
            redis,
            bindings,
            accounts,
            by_budget,
            cleanup: CleanupQueue::default(),
        }))
    }
    fn account_for_key(&self, key: &str) -> Option<(&Account, &Binding)> {
        let binding = self.bindings.get(key)?;
        Some((
            self.accounts.get(self.by_budget.get(&binding.budget_id)?)?,
            binding,
        ))
    }
    fn locator(&self, id: &str) -> PortResult<&Account> {
        let (address, token) = id.split_once('.').ok_or_else(unavailable)?;
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(unavailable());
        }
        let account = self.accounts.get(address).ok_or_else(unavailable)?;
        Ok(account)
    }
    fn reservation_key(account: &Account, id: &str) -> String {
        format!(
            "{}:reservation:{}",
            account.base_key,
            id.split_once('.').unwrap().1
        )
    }
    fn keys(&self, account: &Account, id: &str, _redis: &SharedRedis) -> [String; 4] {
        [
            account.base_key.clone(),
            Self::reservation_key(account, id),
            account.pending_key.clone(),
            account.reservations_key.clone(),
        ]
    }
    // Keep the fixed Lua argument layout together rather than introducing an
    // intermediate request model solely to hide protocol fields.
    #[allow(clippy::too_many_arguments)]
    async fn apply(
        &self,
        id: &str,
        action: &str,
        amount: u64,
        priced: bool,
        estimate: &str,
        identity: &str,
        settlement: &str,
        charge: u64,
        scope: &ExecutionScope,
    ) -> PortResult<i64> {
        let account = self.locator(id)?;
        let redis = self.redis.as_ref().ok_or_else(unavailable)?;
        let args = [
            action.to_owned(),
            account.policy.clone(),
            amount.to_string(),
            estimate.into(),
            identity.into(),
            settlement.into(),
            charge.to_string(),
            "30000".into(),
            account.budget.expires_at_unix_ms.to_string(),
            u8::from(priced).to_string(),
            // Request metadata exists even when observation sinks are disabled.
            // This is a reconciliation locator, never a source of quota authority.
            scope
                .spending_request_id()
                .map(str::to_owned)
                .or_else(|| {
                    crate::server::core_runtime::observation::active_request()
                        .map(|request| request.metadata().request_id.clone())
                })
                .unwrap_or_default(),
        ];
        let args = args
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect::<Vec<_>>();
        let keys = self.keys(account, id, redis);
        let result = redis
            .eval(&SPENDING_SCRIPT, &keys, &args, id, scope)
            .await
            .map_err(|_| unavailable())?;
        match result {
            RedisValue::Integer(value) => Ok(value),
            _ => Err(unavailable()),
        }
    }
}
#[async_trait]
impl AsyncKeySpendAuthority for Authority {
    fn currency(&self, key: &str) -> PortResult<Option<String>> {
        Ok(self
            .account_for_key(key)
            .map(|(account, _)| account.budget.definition.policy.currency.clone()))
    }
    fn reservation_id(&self, key: &str) -> PortResult<String> {
        let (account, _) = self.account_for_key(key).ok_or_else(unavailable)?;
        let mut token = [0u8; 32];
        getrandom::fill(&mut token).map_err(|_| unavailable())?;
        Ok(format!(
            "{}.{token}",
            account.address,
            token = token.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ))
    }
    async fn reserve(
        &self,
        id: &str,
        key: &str,
        generation: u64,
        estimate: Option<&KeySpendEstimateV1>,
        scope: &ExecutionScope,
    ) -> Result<Option<KeySpendReservationV1>, KeyBudgetGateErrorV1> {
        let Some((account, binding)) = self.account_for_key(key) else {
            return Ok(None);
        };
        if binding.generation != generation
            || id
                .strip_prefix(&account.address)
                .is_none_or(|rest| !rest.starts_with('.'))
        {
            return Err(unavailable().into());
        }
        if estimate
            .and_then(|e| e.pricing.quote.as_ref())
            .is_some_and(|q| {
                q.actual_source_ref != binding.source_id
                    || q.exact_target.source_id != binding.source_id
            })
        {
            return Err(unavailable().into());
        }
        let priced = estimate.filter(|e| {
            e.pricing
                .quote
                .as_ref()
                .is_some_and(|q| q.currency == account.budget.definition.policy.currency)
        });
        let bound = priced.and_then(KeySpendEstimateV1::upper_bound_micros);
        let amount = bound.unwrap_or(0);
        if amount > hiroute_domain::MAX_KEY_BUDGET_MICROS {
            return Err(KeyBudgetGateErrorV1::Exhausted);
        }
        let encoded = serde_json::to_string(&priced).map_err(|_| unavailable())?;
        let identity = digest(&[key, &generation.to_string()]);
        match self
            .apply(
                id,
                "reserve",
                amount,
                bound.is_some(),
                &encoded,
                &identity,
                "",
                0,
                scope,
            )
            .await?
        {
            1 | 2 => Ok(Some(KeySpendReservationV1 {
                reservation_id: id.into(),
                budget_id: account.budget.definition.budget_id.clone(),
                amount_micros: amount,
                budget_epoch: account.budget.budget_epoch,
            })),
            -2 => Err(KeyBudgetGateErrorV1::Exhausted),
            _ => Err(unavailable().into()),
        }
    }
    async fn mark_sent(&self, id: &str, scope: &ExecutionScope) -> PortResult<()> {
        match self
            .apply(id, "sent", 0, false, "", "", "", 0, scope)
            .await?
        {
            1 | 2 => Ok(()),
            _ => Err(unavailable()),
        }
    }
    async fn settle(
        &self,
        id: &str,
        settlement: &KeySpendSettlementV1,
        scope: &ExecutionScope,
    ) -> PortResult<()> {
        self.settle_with_estimate(id, settlement, None, scope).await
    }
    async fn settle_with_estimate(
        &self,
        id: &str,
        settlement: &KeySpendSettlementV1,
        estimate: Option<&KeySpendEstimateV1>,
        scope: &ExecutionScope,
    ) -> PortResult<()> {
        let account = self.locator(id)?;
        let redis = self.redis.as_ref().ok_or_else(unavailable)?;
        let charge = if let KeySpendSettlementV1::Usage { usage } = settlement {
            if let Some(estimate) = estimate {
                // Reserve stores only quotes in the account's currency. A replay
                // succeeds only when the serialized estimate matches exactly.
                estimate
                    .pricing
                    .quote
                    .as_ref()
                    .filter(|quote| quote.currency == account.budget.definition.policy.currency)
                    .and_then(|_| estimate.usage_micros(usage))
            } else {
                let reservation_key = Self::reservation_key(account, id);
                let estimate = redis
                    .eval(&ESTIMATE_SCRIPT, &[reservation_key], &[], "read", scope)
                    .await
                    .map_err(|_| unavailable())?;
                match estimate {
                    RedisValue::Bytes(bytes) => {
                        serde_json::from_slice::<Option<KeySpendEstimateV1>>(&bytes)
                            .map_err(|_| unavailable())?
                            .and_then(|e| e.usage_micros(usage))
                    }
                    RedisValue::Nil => None,
                    _ => return Err(unavailable()),
                }
            }
        } else {
            None
        };
        let kind = match settlement {
            KeySpendSettlementV1::Unsent => "unsent",
            KeySpendSettlementV1::Usage { .. }
                if charge.is_some_and(|value| value > hiroute_domain::MAX_KEY_BUDGET_MICROS) =>
            {
                "overrun"
            }
            KeySpendSettlementV1::Usage { .. } if charge.is_some() => "usage",
            _ => "unknown",
        };
        let encoded = serde_json::to_string(settlement).map_err(|_| unavailable())?;
        let amount = charge.unwrap_or(0);
        match self
            .apply(id, kind, 0, false, "", "", &encoded, amount, scope)
            .await?
        {
            1 | 2 => Ok(()),
            _ => Err(unavailable()),
        }
    }
    fn start_cleanup(&self) {
        self.cleanup.start()
    }
    fn abandoned(self: Arc<Self>, id: String, value: KeySpendSettlementV1) {
        self.cleanup.submit(self.clone(), id, value)
    }
}
