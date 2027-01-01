use std::fmt;
use std::sync::{Arc, LazyLock};

use serde::Serialize;
use thiserror::Error;

use super::SessionKeys;
use crate::ports::ExecutionScope;
use crate::server::remote::bundle::{IdentityKeyVersion, SessionIdentityKeys};
use crate::shared_redis::{RedisError, RedisScript, RedisValue, SharedRedis};

// AgentTurnHistory has the largest supported Redis TTL (including overrides).
const MAX_SESSION_STATE_TTL_MS: u128 = 2_147_483_647;
// Redis Lua represents TTLs as doubles when comparing them with PTTL.
const MAX_EXACT_LUA_INTEGER: u128 = (1 << 53) - 1;

/// A retained scoped observation identity, never a raw native session ID.
/// Management must bind these fields to its authorized deletion record.
#[derive(Clone)]
pub struct SessionTarget {
    workspace_id: String,
    control_epoch: String,
    session_id: String,
}

impl fmt::Debug for SessionTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionTarget")
            .finish_non_exhaustive()
    }
}

impl SessionTarget {
    pub fn new(
        workspace_id: &str,
        control_epoch: &str,
        session_id: &str,
    ) -> Result<Self, SessionGovernanceError> {
        if [workspace_id, control_epoch]
            .iter()
            .any(|part| part.is_empty() || part.len() > 4096 || part.contains('\0'))
        {
            return Err(SessionGovernanceError::InvalidTarget);
        }
        let target = Self {
            workspace_id: workspace_id.into(),
            control_epoch: control_epoch.into(),
            session_id: session_id.into(),
        };
        target.keys("validate:")?;
        Ok(target)
    }

    fn keys(&self, prefix: &str) -> Result<SessionKeys, SessionGovernanceError> {
        SessionKeys::for_parts(
            prefix,
            &self.workspace_id,
            &self.control_epoch,
            &self.session_id,
            IdentityKeyVersion::new(&self.workspace_id, &self.control_epoch, 0),
        )
        .map_err(|_| SessionGovernanceError::InvalidTarget)
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum SessionGovernanceError {
    #[error("invalid scoped session target")]
    InvalidTarget,
    #[error("invalid session invalidation operation ID")]
    InvalidOperation,
    #[error("session namespace integrity check failed")]
    NamespaceIntegrity,
    #[error("session invalidation response is invalid")]
    InvalidResponse,
    #[error(transparent)]
    Redis(#[from] RedisError),
}

/// Shared Redis completion only. Local durable deletion and replica mirror ACKs
/// are owned by management's deletion transaction and synchronization protocol.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SessionInvalidation {
    pub schema_version: &'static str,
    pub deletion_generation: String,
    pub session_generations: u64,
    pub removed_keys: u64,
}

pub struct SessionGovernance {
    redis: Arc<SharedRedis>,
}

static LINK: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(&format!(
        "{}\n{}",
        include_str!("namespace.lua"),
        include_str!("link.lua")
    ))
});
static INVALIDATE: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(&format!(
        "{}\n{}",
        include_str!("namespace.lua"),
        include_str!("invalidate.lua")
    ))
});

impl SessionGovernance {
    pub fn new(redis: Arc<SharedRedis>) -> Self {
        Self { redis }
    }

    /// Register only the relationship proved by a pinned current/previous HMAC
    /// request identity. A caller must complete this before using shared Stores.
    /// Aliases retain captured generations through the remaining read grace and
    /// the maximum session Store lifetime that may follow it.
    pub(crate) async fn link(
        &self,
        identities: &SessionIdentityKeys,
        scope: &ExecutionScope,
    ) -> Result<(), SessionGovernanceError> {
        let candidates = identities.governance_candidates();
        if candidates.len() <= 1 {
            return Ok(());
        }
        let mut keys = Vec::with_capacity(candidates.len());
        let mut prefix = None;
        for identity in candidates {
            let namespace = SessionKeys::new(self.redis.prefix(), identity)
                .map_err(|_| SessionGovernanceError::InvalidTarget)?;
            let realm_prefix = realm_prefix(&namespace);
            if prefix
                .as_ref()
                .is_some_and(|prefix| prefix != &realm_prefix)
            {
                return Err(SessionGovernanceError::InvalidTarget);
            }
            prefix = Some(realm_prefix);
            keys.push(namespace.aliases());
        }
        if keys[0] == keys[1] {
            return Ok(());
        }
        let grace_ms = identities
            .previous_read_grace_remaining()
            .as_nanos()
            .div_ceil(1_000_000);
        let ttl_ms = (MAX_SESSION_STATE_TTL_MS + grace_ms).min(MAX_EXACT_LUA_INTEGER);
        let result = self
            .redis
            .eval(
                &LINK,
                &keys,
                &[
                    prefix.unwrap().into_bytes(),
                    ttl_ms.to_string().into_bytes(),
                ],
                "verified-hmac-transition",
                scope,
            )
            .await?;
        match result {
            RedisValue::Array(fields) if fields == [RedisValue::Integer(1)] => Ok(()),
            RedisValue::Array(fields) if fields == [RedisValue::Integer(-1)] => {
                Err(SessionGovernanceError::NamespaceIntegrity)
            }
            _ => Err(SessionGovernanceError::InvalidResponse),
        }
    }

    /// Atomically fence and remove all indexed Store branches, including linked
    /// HMAC generations, from one retained scoped observation session identity.
    pub async fn invalidate(
        &self,
        target: &SessionTarget,
        operation_id: &str,
        scope: &ExecutionScope,
    ) -> Result<SessionInvalidation, SessionGovernanceError> {
        if operation_id.len() != 64
            || !operation_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(SessionGovernanceError::InvalidOperation);
        }
        let namespace = target.keys(self.redis.prefix())?;
        let result = self
            .redis
            .eval(
                &INVALIDATE,
                &[namespace.index()],
                &[realm_prefix(&namespace).into_bytes()],
                operation_id,
                scope,
            )
            .await?;
        let RedisValue::Array(fields) = result else {
            return Err(SessionGovernanceError::InvalidResponse);
        };
        if fields == [RedisValue::Integer(-1)] {
            return Err(SessionGovernanceError::NamespaceIntegrity);
        }
        let [
            RedisValue::Integer(1),
            RedisValue::Bytes(generation),
            RedisValue::Integer(sessions),
            RedisValue::Integer(removed),
        ] = fields.as_slice()
        else {
            return Err(SessionGovernanceError::InvalidResponse);
        };
        let generation = String::from_utf8(generation.clone())
            .map_err(|_| SessionGovernanceError::InvalidResponse)?;
        if generation.is_empty() || generation.len() > 128 || *sessions < 1 || *removed < 0 {
            return Err(SessionGovernanceError::InvalidResponse);
        }
        Ok(SessionInvalidation {
            schema_version: "hiroute.gateway.session-invalidation/v1",
            deletion_generation: generation,
            session_generations: *sessions as u64,
            removed_keys: *removed as u64,
        })
    }
}

fn realm_prefix(namespace: &SessionKeys) -> String {
    // SessionKeys validates the session ID before constructing this namespace.
    let (prefix, _) = namespace
        .base
        .trim_end_matches(':')
        .rsplit_once(':')
        .unwrap();
    format!("{prefix}:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_reuses_the_store_namespace_and_isolates_recovery_epochs() {
        let target = SessionTarget::new("workspace", "recovery", "session_A-1").unwrap();
        let keys = target.keys("tenant:").unwrap();
        assert_eq!(
            keys.index(),
            "tenant:session:f7692e8c91596ec2402279493485ced62c93f3abc997f3241ed306dadaf89f7a:session_A-1:index"
        );
        assert_eq!(keys.base, format!("{}session_A-1:", realm_prefix(&keys)));
        assert_ne!(
            keys.index(),
            SessionTarget::new("workspace", "restored", "session_A-1")
                .unwrap()
                .keys("tenant:")
                .unwrap()
                .index()
        );
        for session in ["", "raw/native", "raw:session", "whitespace id", "\0"] {
            assert!(SessionTarget::new("workspace", "recovery", session).is_err());
        }
    }
}
