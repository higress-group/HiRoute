//! Import-specific identity and frozen state. The normal provision path refuses
//! import grants; only the authenticated stopped-source importer produces them.
use super::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaImportBinding {
    pub source_id: String,
    pub manifest_digest: CanonicalDigest,
    pub source_budget_epoch: u64,
    pub source_renewal_index: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportedQuotaHold {
    pub token: String,
    pub reservation_id: String,
    pub source_budget_epoch: u64,
    pub source_state: String,
    pub amount_micros: u64,
    pub current_period: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportedQuotaOpening {
    pub source_id: String,
    pub manifest_digest: CanonicalDigest,
    pub available_micros: i64,
    pub occupied_micros: u64,
    pub spent_micros: u64,
    pub lifetime_spent_micros: u64,
    pub renewal_index: u64,
    pub holds: Vec<ImportedQuotaHold>,
}
impl ImportedQuotaOpening {
    pub fn digest(&self) -> Result<CanonicalDigest, QuotaProvisionError> {
        CanonicalDigest::of(&("hiroute.offline-quota-opening/v1", self))
            .map_err(|_| QuotaProvisionError::InvalidGrant)
    }
}
