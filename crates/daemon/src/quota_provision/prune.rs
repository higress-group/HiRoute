use super::Error;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    ports::ExecutionScope,
    shared_redis::{RedisScript, RedisValue, SharedRedis},
};
use hiroute_management_storage::quota_provision::QuotaProvisionClaim;
use std::sync::{Arc, OnceLock};

/// Closed receipts stay available for duplicate settlement for at least a week.
/// Spending is already fenced by the immutable, expired PG-authorized period.
const TERMINAL_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PRUNE_PAGE: u64 = 32;
const MAX_PRUNE_PENDING: usize = 4096;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PruneCursor {
    ledger: String,
    scan: String,
    pending: Vec<String>,
}

impl PruneCursor {
    fn decode(value: Option<&str>, address: &str) -> Result<Self, Error> {
        let cursor = match value {
            None => Self {
                ledger: address.into(),
                scan: "0".into(),
                pending: vec![],
            },
            Some(raw) if raw.len() <= 1024 * 1024 => {
                serde_json::from_str(raw).map_err(|_| Error::InvalidInput)?
            }
            Some(_) => return Err(Error::InvalidInput),
        };
        if cursor.ledger != address
            || !scan_cursor(&cursor.scan)
            || cursor.pending.len() > MAX_PRUNE_PENDING
            || cursor
                .pending
                .iter()
                .any(|value| !reservation_suffix(value))
        {
            return Err(Error::InvalidInput);
        }
        Ok(cursor)
    }
}

fn scan_cursor(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|number| number.to_string() == value)
}

fn reservation_suffix(value: &str) -> bool {
    value
        .strip_prefix("reservation:")
        .or_else(|| value.strip_prefix("import-hold:"))
        .is_some_and(|token| {
            token.len() == 64
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

#[derive(serde::Serialize)]
pub struct Receipt {
    outcome: &'static str,
    ledger_address: String,
    ledger_policy_digest: String,
    grant_digest: String,
    retention_days: u64,
    pub inspected: u64,
    pub removed: u64,
    pub retained: u64,
    pending: usize,
    pub next_cursor: Option<String>,
    scan_complete: bool,
}

/// Requires the independent retired-quota PG authorization. This never consumes
/// a grant, creates credit, publishes a period or mutates any unsettled state.
pub async fn prune_retired(
    redis: &Arc<SharedRedis>,
    scope: &ExecutionScope,
    workspace: &WorkspaceId,
    claim: QuotaProvisionClaim,
    cursor: Option<&str>,
) -> Result<Receipt, Error> {
    if claim.first_use {
        return Err(Error::InvalidInput);
    }
    let address = claim
        .budget
        .ledger_address(workspace.as_str(), &claim.control_epoch);
    let policy = claim
        .budget
        .ledger_policy_digest()
        .map_err(|_| Error::InvalidInput)?;
    let cursor = PruneCursor::decode(cursor, &address)?;
    let account = format!("{}quota:{address}", redis.prefix());
    let keys = [
        account.clone(),
        format!("{account}:pending"),
        format!("{account}:reservations"),
    ];
    let args = [
        policy.to_string(),
        claim.opening_micros.to_string(),
        claim.budget.expires_at_unix_ms.to_string(),
        claim.grant_digest.clone(),
        TERMINAL_RETENTION_MS.to_string(),
        cursor.scan,
        serde_json::to_string(&cursor.pending).map_err(|_| Error::InvalidInput)?,
    ]
    .map(String::into_bytes);
    static PRUNE: OnceLock<RedisScript> = OnceLock::new();
    let result = redis
        .eval(
            PRUNE.get_or_init(|| RedisScript::new(include_str!("prune.lua"))),
            &keys,
            &args,
            &address,
            scope,
        )
        .await;
    let fields = match result {
        Ok(RedisValue::Array(fields)) => fields,
        Ok(RedisValue::Integer(-1)) => return Err(Error::Rejected),
        Ok(RedisValue::Integer(-2)) => return Err(Error::LedgerMissing),
        Ok(RedisValue::Integer(-3)) => return Err(Error::PolicyConflict),
        Ok(RedisValue::Integer(-4)) => return Err(Error::AuthorityConflict),
        _ => return Err(Error::Unavailable),
    };
    prune_receipt(fields, &address, policy.as_str(), &claim.grant_digest)
}

fn prune_receipt(
    fields: Vec<RedisValue>,
    address: &str,
    policy: &str,
    grant: &str,
) -> Result<Receipt, Error> {
    let [
        RedisValue::Bytes(scan),
        RedisValue::Array(tail),
        RedisValue::Integer(inspected),
        RedisValue::Integer(removed),
        RedisValue::Integer(retained),
    ]: [RedisValue; 5] = fields.try_into().map_err(|_| Error::Unavailable)?
    else {
        return Err(Error::Unavailable);
    };
    let scan = String::from_utf8(scan).map_err(|_| Error::Unavailable)?;
    if !scan_cursor(&scan)
        || tail.len() > MAX_PRUNE_PENDING
        || !(0..=PRUNE_PAGE as i64).contains(&inspected)
        || !(0..=PRUNE_PAGE as i64).contains(&removed)
        || !(0..=PRUNE_PAGE as i64).contains(&retained)
        || removed + retained != inspected
    {
        return Err(Error::Unavailable);
    }
    let pending = tail
        .into_iter()
        .map(|value| {
            let RedisValue::Bytes(value) = value else {
                return Err(Error::Unavailable);
            };
            let value = String::from_utf8(value).map_err(|_| Error::Unavailable)?;
            if !reservation_suffix(&value) {
                return Err(Error::Unavailable);
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let done = scan == "0" && pending.is_empty();
    let cursor = PruneCursor {
        ledger: address.into(),
        scan,
        pending,
    };
    let next = if done {
        None
    } else {
        Some(serde_json::to_string(&cursor).map_err(|_| Error::Unavailable)?)
    };
    Ok(Receipt {
        outcome: "pruned_retired",
        ledger_address: address.to_owned(),
        ledger_policy_digest: policy.to_owned(),
        grant_digest: grant.to_owned(),
        retention_days: TERMINAL_RETENTION_MS / (24 * 60 * 60 * 1000),
        inspected: inspected as u64,
        removed: removed as u64,
        retained: retained as u64,
        pending: cursor.pending.len(),
        next_cursor: next,
        scan_complete: done,
    })
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    #[test]
    fn prune_cursor_binds_its_ledger_and_preserves_unprocessed_tokens() {
        let suffix = format!("reservation:{}", "a".repeat(64));
        let cursor = serde_json::to_string(&PruneCursor {
            ledger: "ledger".into(),
            scan: u64::MAX.to_string(),
            pending: vec![suffix.clone()],
        })
        .unwrap();
        let decoded = PruneCursor::decode(Some(&cursor), "ledger").unwrap();
        assert_eq!(decoded.pending, [suffix]);
        assert!(PruneCursor::decode(Some(&cursor), "other").is_err());
        assert!(
            PruneCursor::decode(
                Some(r#"{"ledger":"ledger","scan":"00","pending":[]}"#),
                "ledger"
            )
            .is_err()
        );
        assert!(!reservation_suffix("other:reservation:request-body"));
    }

    #[test]
    fn prune_receipt_keeps_the_tail_even_after_the_redis_cursor_reaches_zero() {
        let suffix = format!("reservation:{}", "b".repeat(64));
        let receipt = prune_receipt(
            vec![
                RedisValue::Bytes(b"0".to_vec()),
                RedisValue::Array(vec![RedisValue::Bytes(suffix.clone().into_bytes())]),
                RedisValue::Integer(32),
                RedisValue::Integer(5),
                RedisValue::Integer(27),
            ],
            "ledger",
            "policy",
            "grant",
        )
        .unwrap();
        let receipt = serde_json::json!(receipt);
        assert_eq!(receipt["scan_complete"], false);
        assert_eq!(
            PruneCursor::decode(receipt["next_cursor"].as_str(), "ledger")
                .unwrap()
                .pending,
            [suffix]
        );
    }
}
