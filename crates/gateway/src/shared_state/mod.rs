//! Common session namespace and management invalidation; Stores retain their state machines.
mod governance;
use crate::server::remote::bundle::{IdentityKeyVersion, SessionIdentity, SharedStateIdentityKey};
pub use governance::{
    SessionGovernance, SessionGovernanceError, SessionInvalidation, SessionTarget,
};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionFamily {
    AgentHistory,
    ContextHold,
    Reasoning,
}
impl SessionFamily {
    fn label(self) -> &'static str {
        match self {
            Self::AgentHistory => "ah",
            Self::ContextHold => "hold",
            Self::Reasoning => "reasoning",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InvalidSessionKey;

#[derive(Clone)]
pub(crate) struct SessionKeys {
    base: String,
    version: IdentityKeyVersion,
}

impl SessionKeys {
    pub(crate) fn new(prefix: &str, identity: &SessionIdentity) -> Result<Self, InvalidSessionKey> {
        let version = identity.version();
        Self::for_parts(
            prefix,
            version.workspace_id(),
            version.control_epoch(),
            identity.observation_session_id(),
            version.clone(),
        )
    }

    fn for_parts(
        prefix: &str,
        workspace: &str,
        control_epoch: &str,
        session: &str,
        version: IdentityKeyVersion,
    ) -> Result<Self, InvalidSessionKey> {
        if prefix.is_empty()
            || !prefix.ends_with(':')
            || prefix.contains('\0')
            || session.is_empty()
            || session.len() > 256
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(InvalidSessionKey);
        }
        let mut realm = Sha256::new();
        realm.update(b"hiroute-session-realm/v1");
        for part in [workspace, control_epoch] {
            realm.update((part.len() as u64).to_be_bytes());
            realm.update(part.as_bytes());
        }
        // key_epoch belongs in derived state addresses. Index/barrier covers the whole session.
        let base = format!("{prefix}session:{:x}:{session}:", realm.finalize());
        Ok(Self { base, version })
    }
    pub(crate) fn state(
        &self,
        family: SessionFamily,
        key: &SharedStateIdentityKey,
    ) -> Result<String, InvalidSessionKey> {
        let digest = key.digest();
        if key.version() != &self.version
            || !key.readable()
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(InvalidSessionKey);
        }
        Ok(format!("{}{}:{digest}", self.base, family.label()))
    }
    pub(crate) fn index(&self) -> String {
        format!("{}index", self.base)
    }
    pub(crate) fn barrier(&self) -> String {
        format!("{}barrier", self.base)
    }

    fn aliases(&self) -> String {
        format!("{}aliases", self.base)
    }
}
