//! Frozen management budget references. Only management may provision balances;
//! these components never instruct a Gateway to initialize a missing ledger.
use super::*;
use hiroute_domain::KeyBudgetDefinitionV1;
pub const KEY_SPENDING_SNAPSHOT_SCHEMA_V1: &str = "hiroute.gateway-key-spending/v1";
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySpendingSnapshotV1 {
    pub schema_version: String,
    pub budgets: Vec<KeySpendingBudgetV1>,
    pub bindings: Vec<KeySpendingBindingV1>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySpendingBudgetV1 {
    pub definition: KeyBudgetDefinitionV1,
    pub budget_epoch: u64,
    /// Authoritative period identity; renewal is performed by management.
    pub period_id: String,
    /// Original spending deadline, which may already be past in a valid bundle.
    /// It fences this account's reserve/send authority, not bundle readiness.
    pub expires_at_unix_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySpendingBindingV1 {
    pub key_id: String,
    pub generation: u64,
    pub source_id: String,
    pub budget_id: String,
}

impl KeySpendingSnapshotV1 {
    pub fn encode(&self) -> Result<SnapshotComponent, SnapshotCodecError> {
        encode_json(KEY_SPENDING_SNAPSHOT_SCHEMA_V1, self)
    }
    pub fn decode(component: &SnapshotComponent) -> Result<Self, SnapshotCodecError> {
        decode_json(KEY_SPENDING_SNAPSHOT_SCHEMA_V1, component)
    }
}

impl KeySpendingBudgetV1 {
    pub fn ledger_address(&self, workspace: &str, control_epoch: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(b"hiroute-key-spend/v1");
        for part in [
            workspace,
            control_epoch,
            &self.definition.budget_id,
            &self.period_id,
        ] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }
    pub fn ledger_policy_digest(
        &self,
    ) -> Result<hiroute_domain::CanonicalDigest, hiroute_domain::CanonicalDigestError> {
        hiroute_domain::CanonicalDigest::of(self)
    }
}
