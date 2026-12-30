//! Versioned business components within a complete enterprise BundleManifest.

use hiroute_domain::{
    NativeNetworkErrorV1, NativeNetworkRegistryEntryV1, NativeNetworkRegistryV1,
    NativeNetworkSnapshotV1, NativeProxyEnvironmentV1, NativeSourceNetworkRecordV1,
    PriceGenerationRefV1, WorkspaceId,
};
use hiroute_domain::{PriceIndexEntryV1, PriceSnapshot};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::v1::{CredentialLease, DecisionSourceCredentials, HmacKey, SnapshotComponent};

pub const PRICING_SNAPSHOT_SCHEMA_V1: &str = "hiroute.gateway.pricing-snapshot/v1";
pub const NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1: &str = "hiroute.gateway.native-network-snapshot/v1";
pub const HMAC_KEY_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum SnapshotMaterialError {
    #[error("invalid decision source credential membership")]
    DecisionCredentials,
    #[error("invalid workspace HMAC key material")]
    Hmac,
}

/// Validate the material shape shared by current and previous HMAC generations.
/// Expiry and epoch-transition checks belong to the atomic bundle installer.
pub fn validate_hmac_key_material(key: &HmacKey) -> Result<(), SnapshotMaterialError> {
    if key.key_epoch == 0
        || key.key.len() != HMAC_KEY_BYTES
        || key.key.iter().all(|byte| *byte == 0)
    {
        return Err(SnapshotMaterialError::Hmac);
    }
    Ok(())
}

/// Resolve an explicitly declared source pool in its configured execution order.
/// References must be unique; sorted historical pools keep their original order.
/// Native-network lineage closure and deadline validation remain with bundle installation.
pub fn decision_source_credentials<'a>(
    binding: &hiroute_domain::DecisionCredentialBindingV1,
    sources: &[DecisionSourceCredentials],
    credentials: &'a [CredentialLease],
) -> Result<Vec<&'a CredentialLease>, SnapshotMaterialError> {
    let invalid = SnapshotMaterialError::DecisionCredentials;
    binding.validate().map_err(|_| invalid)?;
    let mut source_ids = std::collections::BTreeSet::new();
    let mut by_reference = std::collections::BTreeMap::<&str, Vec<&CredentialLease>>::new();
    for credential in credentials {
        by_reference
            .entry(&credential.credential_ref)
            .or_default()
            .push(credential);
    }
    let mut selected = None;
    for source in sources {
        if source.source_id.is_empty()
            || !source_ids.insert(source.source_id.as_str())
            || !matches!(
                hiroute_domain::CanonicalDigest::parse(&source.source_lineage_digest),
                Ok(digest) if digest.as_str() == source.source_lineage_digest
            )
            || source.credential_refs.is_empty()
            || source.credential_refs.iter().any(String::is_empty)
        {
            return Err(invalid);
        }
        let mut values = Vec::new();
        let mut references = std::collections::BTreeSet::new();
        let mut key_ids = std::collections::BTreeSet::new();
        for reference in &source.credential_refs {
            if !references.insert(reference) {
                return Err(invalid);
            }
            let material = by_reference.get(reference.as_str()).ok_or(invalid)?;
            for &credential in material {
                let authorization = &credential.authorization_value;
                if credential.generation == 0
                    || credential.key_id.is_empty()
                    || !key_ids.insert(credential.key_id.as_str())
                    || !credential
                        .authorization_header
                        .eq_ignore_ascii_case("authorization")
                    || authorization.len() <= 7
                    || !authorization[..7].eq_ignore_ascii_case(b"Bearer ")
                    || authorization[7..]
                        .iter()
                        .any(|byte| !(0x21..=0x7e).contains(byte))
                {
                    return Err(invalid);
                }
                values.push(credential);
            }
        }
        if source.source_id == binding.source_id {
            if source.source_lineage_digest != binding.source_lineage_digest.as_str() {
                return Err(invalid);
            }
            selected = Some(values);
        }
    }
    selected.ok_or(invalid)
}

/// Bounded error codes keep payloads and proxy/credential values out of diagnostics.
#[derive(Debug, Eq, Error, PartialEq)]
pub enum SnapshotCodecError {
    #[error("unsupported snapshot component schema")]
    UnsupportedSchema,
    #[error("snapshot component digest mismatch")]
    Integrity,
    #[error("invalid snapshot component JSON")]
    InvalidJson,
    #[error("snapshot component workspace mismatch")]
    Workspace,
    #[error("invalid pricing snapshot")]
    Pricing,
    #[error("invalid native network snapshot")]
    NativeNetwork,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PricingSnapshotV1 {
    pub schema_version: String,
    pub workspace_id: WorkspaceId,
    pub generation: PriceGenerationRefV1,
    pub entries: Vec<PriceIndexEntryV1>,
}

impl PricingSnapshotV1 {
    pub fn from_snapshot(
        workspace_id: WorkspaceId,
        snapshot: &PriceSnapshot,
    ) -> Result<Self, SnapshotCodecError> {
        let value = Self {
            schema_version: PRICING_SNAPSHOT_SCHEMA_V1.into(),
            workspace_id,
            generation: snapshot.generation_ref().clone(),
            entries: snapshot.entries().cloned().collect(),
        };
        value.clone().into_snapshot(&value.workspace_id)?;
        Ok(value)
    }

    /// Rebuild using the production price selector and verify the full generation identity.
    pub fn into_snapshot(
        self,
        workspace_id: &WorkspaceId,
    ) -> Result<PriceSnapshot, SnapshotCodecError> {
        if self.schema_version != PRICING_SNAPSHOT_SCHEMA_V1 {
            return Err(SnapshotCodecError::UnsupportedSchema);
        }
        if &self.workspace_id != workspace_id
            || WorkspaceId::parse(self.workspace_id.as_str()).is_err()
            || self
                .entries
                .iter()
                .any(|e| &e.target.workspace_id != workspace_id)
        {
            return Err(SnapshotCodecError::Workspace);
        }
        if self.generation.configuration_revision == 0 {
            return Err(SnapshotCodecError::Pricing);
        }
        let snapshot = PriceSnapshot::build(
            self.generation.configuration_revision,
            self.generation.catalog_refs.clone(),
            self.entries,
        )
        .map_err(|_| SnapshotCodecError::Pricing)?;
        if snapshot.generation_ref() != &self.generation {
            return Err(SnapshotCodecError::Pricing);
        }
        Ok(snapshot)
    }

    pub fn encode(&self) -> Result<SnapshotComponent, SnapshotCodecError> {
        let snapshot = self.clone().into_snapshot(&self.workspace_id)?;
        let canonical = Self {
            schema_version: self.schema_version.clone(),
            workspace_id: self.workspace_id.clone(),
            generation: self.generation.clone(),
            entries: snapshot.entries().cloned().collect(),
        };
        encode_json(PRICING_SNAPSHOT_SCHEMA_V1, &canonical)
    }

    /// Encode an already-built `PriceSnapshot` directly without rebuilding or cloning entries.
    pub fn encode_snapshot(
        workspace_id: &WorkspaceId,
        snapshot: &PriceSnapshot,
    ) -> Result<SnapshotComponent, SnapshotCodecError> {
        if WorkspaceId::parse(workspace_id.as_str()).is_err()
            || snapshot
                .entries()
                .any(|entry| &entry.target.workspace_id != workspace_id)
        {
            return Err(SnapshotCodecError::Workspace);
        }
        let generation = snapshot.generation_ref();
        if generation.configuration_revision == 0 {
            return Err(SnapshotCodecError::Pricing);
        }
        #[derive(Serialize)]
        struct BorrowedPricingSnapshot<'a> {
            schema_version: &'static str,
            workspace_id: &'a WorkspaceId,
            generation: &'a PriceGenerationRefV1,
            entries: Vec<&'a PriceIndexEntryV1>,
        }
        let canonical = BorrowedPricingSnapshot {
            schema_version: PRICING_SNAPSHOT_SCHEMA_V1,
            workspace_id,
            generation,
            entries: snapshot.entries().collect(),
        };
        encode_json(PRICING_SNAPSHOT_SCHEMA_V1, &canonical)
    }

    pub fn decode(
        component: &SnapshotComponent,
        workspace_id: &WorkspaceId,
    ) -> Result<PriceSnapshot, SnapshotCodecError> {
        let value: Self = decode_json(PRICING_SNAPSHOT_SCHEMA_V1, component)?;
        value.into_snapshot(workspace_id)
    }
}

/// The source record owns lineage, policy and revision. Binding IDs retain exact membership.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeNetworkSourceV1 {
    pub network: NativeSourceNetworkRecordV1,
    pub binding_ids: Vec<String>,
}

/// Proxy environment is captured by the Gateway host and never serialized here.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeNetworkComponentV1 {
    pub schema_version: String,
    pub workspace_id: WorkspaceId,
    pub sources: Vec<NativeNetworkSourceV1>,
}

impl NativeNetworkComponentV1 {
    pub fn from_snapshot(
        workspace_id: WorkspaceId,
        snapshot: &NativeNetworkSnapshotV1,
    ) -> Result<Self, SnapshotCodecError> {
        let value = Self {
            schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
            workspace_id,
            sources: snapshot
                .entries()
                .map_err(|_| SnapshotCodecError::NativeNetwork)?
                .map(|entry| NativeNetworkSourceV1 {
                    network: entry.record().clone(),
                    binding_ids: entry.bindings().to_vec(),
                })
                .collect(),
        };
        value.build_registry(
            &value.workspace_id,
            Err(NativeNetworkErrorV1::InvalidEnvironment),
        )?;
        Ok(value)
    }

    pub fn build_registry(
        &self,
        workspace_id: &WorkspaceId,
        environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
    ) -> Result<NativeNetworkRegistryV1, SnapshotCodecError> {
        if self.schema_version != NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1 {
            return Err(SnapshotCodecError::UnsupportedSchema);
        }
        if &self.workspace_id != workspace_id
            || WorkspaceId::parse(self.workspace_id.as_str()).is_err()
        {
            return Err(SnapshotCodecError::Workspace);
        }
        let entries = self
            .sources
            .iter()
            .map(|source| {
                NativeNetworkRegistryEntryV1::from_projection(
                    source.network.clone(),
                    source.binding_ids.clone(),
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| SnapshotCodecError::NativeNetwork)?;
        let registry = NativeNetworkRegistryV1::new(environment);
        registry
            .initialize(entries)
            .map_err(|_| SnapshotCodecError::NativeNetwork)?;
        Ok(registry)
    }

    pub fn encode(&self) -> Result<SnapshotComponent, SnapshotCodecError> {
        self.build_registry(
            &self.workspace_id,
            Err(NativeNetworkErrorV1::InvalidEnvironment),
        )?;
        let mut canonical = self.clone();
        canonical
            .sources
            .sort_by(|a, b| a.network.source_id.cmp(&b.network.source_id));
        for source in &mut canonical.sources {
            source.binding_ids.sort();
        }
        encode_json(NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, &canonical)
    }

    pub fn decode(
        component: &SnapshotComponent,
        workspace_id: &WorkspaceId,
        environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
    ) -> Result<NativeNetworkRegistryV1, SnapshotCodecError> {
        let value: Self = decode_json(NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, component)?;
        value.build_registry(workspace_id, environment)
    }
}

fn encode_json(
    schema_version: &str,
    value: &impl Serialize,
) -> Result<SnapshotComponent, SnapshotCodecError> {
    let payload = serde_json::to_vec(value).map_err(|_| SnapshotCodecError::InvalidJson)?;
    Ok(SnapshotComponent {
        schema_version: schema_version.into(),
        sha256: Sha256::digest(&payload).to_vec(),
        payload,
    })
}

fn decode_json<T: DeserializeOwned>(
    schema_version: &str,
    component: &SnapshotComponent,
) -> Result<T, SnapshotCodecError> {
    if component.schema_version != schema_version {
        return Err(SnapshotCodecError::UnsupportedSchema);
    }
    if component.sha256.as_slice() != Sha256::digest(&component.payload).as_slice() {
        return Err(SnapshotCodecError::Integrity);
    }
    serde_json::from_slice(&component.payload).map_err(|_| SnapshotCodecError::InvalidJson)
}

mod key_spending;
pub use key_spending::*;
