//! A renewal can reuse one immutable full row. The discriminator lives inside
//! the authenticated ciphertext. Tag zero cannot begin a legacy protobuf.
use super::*;
use deadpool_postgres::GenericClient;
use hiroute_control_protocol::{
    bundles::manifest_sha256,
    v1::{BundleManifest, BundleVersion, Validity},
};
use prost::Message;
use zeroize::{Zeroize, Zeroizing};

const LEASE_V1: &[u8] = b"\0hiroute.lease/v1\0";

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
struct Renewal {
    #[prost(uint64, tag = "1")]
    base: u64,
    #[prost(bytes = "vec", tag = "2")]
    base_sha: Vec<u8>,
    #[prost(message, optional, tag = "3")]
    validity: Option<Validity>,
    #[prost(message, repeated, tag = "4")]
    credentials: Vec<Validity>,
    #[prost(message, optional, tag = "5")]
    write: Option<Validity>,
    #[prost(message, optional, tag = "6")]
    previous: Option<Validity>,
}

impl Renewal {
    fn for_candidate(base: &BundleVersion, next: &BundleManifest) -> Option<Self> {
        Some(Self {
            base: base.bundle_revision,
            base_sha: base.bundle_sha256.clone(),
            validity: next.validity,
            credentials: next
                .credentials
                .iter()
                .map(|v| v.validity)
                .collect::<Option<_>>()?,
            write: next.write_hmac_key.as_ref()?.validity,
            previous: next
                .previous_read_hmac_key
                .as_ref()
                .and_then(|k| k.validity),
        })
    }

    // Overwrite only leases. Never copy a credential, permission or component
    // from a different revision. Positional bindings are verified by full equality on write.
    fn apply(&self, target: &BundleVersion, manifest: &mut BundleManifest) -> PortResult<()> {
        if self.credentials.len() != manifest.credentials.len()
            || manifest.previous_read_hmac_key.is_some() != self.previous.is_some()
            || self.write.is_none()
        {
            return Err(corrupt("snapshot.renewal.shape"));
        }
        manifest.version = Some(target.clone());
        manifest.validity = self.validity;
        for (key, validity) in manifest.credentials.iter_mut().zip(&self.credentials) {
            key.validity = Some(*validity);
        }
        manifest
            .write_hmac_key
            .as_mut()
            .ok_or_else(|| corrupt("snapshot.renewal.hmac"))?
            .validity = self.write;
        if let Some(key) = manifest.previous_read_hmac_key.as_mut() {
            key.validity = self.previous;
        }
        Ok(())
    }
}

pub(super) struct SensitiveManifest(pub(super) BundleManifest);
impl Drop for SensitiveManifest {
    fn drop(&mut self) {
        for credential in &mut self.0.credentials {
            credential.authorization_value.zeroize();
        }
        for key in [
            &mut self.0.write_hmac_key,
            &mut self.0.previous_read_hmac_key,
        ]
        .into_iter()
        .flatten()
        {
            key.key.zeroize();
        }
    }
}

pub(super) struct Scope<'a> {
    pub schema: &'a str,
    pub key: &'a SnapshotProtectionKey,
    pub publication: &'a str,
    pub configuration: &'a str,
    pub material: u64,
}

impl Scope<'_> {
    fn aad(&self, version: &BundleVersion) -> PortResult<Vec<u8>> {
        bundle::bundle_aad(
            &version.workspace_id,
            &version.control_epoch,
            version.bundle_revision,
            &version.bundle_sha256,
            self.publication,
            self.configuration,
            self.material,
        )
    }

    // Both reads are indexed by the exact same workspace and epoch. A changed
    // dependency always starts a full row even when the public digest is unchanged.
    async fn row<C: GenericClient + Sync>(
        &self,
        db: &C,
        target: &BundleVersion,
        revision: u64,
    ) -> PortResult<Option<(BundleVersion, hiroute_domain::ProtectedSecret)>> {
        let Some(row) = db
            .query_opt(
                &format!(
                    "SELECT bundle_sha256,nonce,ciphertext FROM \"{}\".gateway_bundle_versions
             WHERE workspace_id=$1 AND control_epoch=$2 AND bundle_revision=$3::text::numeric
             AND publication_digest=$4 AND configuration_digest=$5 AND material_revision=$6",
                    self.schema
                ),
                &[
                    &target.workspace_id,
                    &target.control_epoch,
                    &revision.to_string(),
                    &self.publication,
                    &self.configuration,
                    &super::revision(self.material)?,
                ],
            )
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        let version = BundleVersion {
            bundle_revision: revision,
            bundle_sha256: field(&row, 0)?,
            ..target.clone()
        };
        let raw = self.key.open(
            &self.aad(&version)?,
            &field::<Vec<u8>>(&row, 1)?,
            &field::<Vec<u8>>(&row, 2)?,
        )?;
        Ok(Some((version, raw)))
    }

    async fn decode<C: GenericClient + Sync>(
        &self,
        db: &C,
        version: &BundleVersion,
        raw: &[u8],
    ) -> PortResult<(BundleVersion, SensitiveManifest)> {
        let Some(patch) = raw.strip_prefix(LEASE_V1) else {
            return Ok((version.clone(), full(raw, version)?));
        };
        let renewal = Renewal::decode(patch).map_err(|_| corrupt("snapshot.renewal.decode"))?;
        if renewal.base == 0 || renewal.base >= version.bundle_revision {
            return Err(corrupt("snapshot.renewal.revision"));
        }
        let (base, bytes) = self
            .row(db, version, renewal.base)
            .await?
            .ok_or_else(|| corrupt("snapshot.renewal.missing"))?;
        if base.bundle_sha256 != renewal.base_sha {
            return Err(corrupt("snapshot.renewal.base"));
        }
        // Decode the base directly as a full manifest. No recursive dereference.
        let mut manifest = full(bytes.expose(), &base)?;
        renewal.apply(version, &mut manifest.0)?;
        if manifest_sha256(&manifest.0).as_slice() != version.bundle_sha256 {
            return Err(corrupt("snapshot.renewal.digest"));
        }
        Ok((base, manifest))
    }

    pub(super) async fn open<C: GenericClient + Sync>(
        &self,
        db: &C,
        version: &BundleVersion,
        nonce: &[u8],
        ciphertext: &[u8],
    ) -> PortResult<SensitiveManifest> {
        let bytes = self.key.open(&self.aad(version)?, nonce, ciphertext)?;
        Ok(self.decode(db, version, bytes.expose()).await?.1)
    }

    pub(super) async fn seal<C: GenericClient + Sync>(
        &self,
        db: &C,
        version: &BundleVersion,
        candidate: &BundleManifest,
    ) -> PortResult<(Vec<u8>, Vec<u8>)> {
        let aad = self.aad(version)?;
        if version.bundle_revision > 1
            && let Some((previous, bytes)) =
                self.row(db, version, version.bundle_revision - 1).await?
        {
            let (base, mut prior) = self.decode(db, &previous, bytes.expose()).await?;
            // Compare every field, including capture limits outside the wire hash.
            if let Some(renewal) = Renewal::for_candidate(&base, candidate)
                && renewal.apply(version, &mut prior.0).is_ok()
                && prior.0 == *candidate
                && LEASE_V1.len() + renewal.encoded_len() < candidate.encoded_len()
            {
                let mut compact = Zeroizing::new(LEASE_V1.to_vec());
                renewal
                    .encode(&mut *compact)
                    .map_err(|_| invalid("snapshot.renewal.encode"))?;
                return self.key.seal(&aad, &compact);
            }
        }
        self.key
            .seal(&aad, &Zeroizing::new(candidate.encode_to_vec()))
    }
}

fn full(raw: &[u8], expected: &BundleVersion) -> PortResult<SensitiveManifest> {
    let value = SensitiveManifest(
        BundleManifest::decode(raw).map_err(|_| corrupt("snapshot.bundle.decode"))?,
    );
    if value.0.version.as_ref() != Some(expected)
        || manifest_sha256(&value.0).as_slice() != expected.bundle_sha256
    {
        return Err(corrupt("snapshot.bundle.stored_identity"));
    }
    Ok(value)
}
