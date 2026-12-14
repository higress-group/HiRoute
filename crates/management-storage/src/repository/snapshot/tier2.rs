//! Historical content verification is not a snapshot or execution lease.
use super::*;
use hiroute_control_protocol::{
    bundles::{manifest_sha256, same_version},
    snapshots::validate_hmac_key_material,
    upstream_capture::UpstreamCaptureLimits,
    v1::{BundleManifest, BundleVersion},
};
use hiroute_domain::CanonicalDigest;
use hiroute_observation::DigestAuthority;
use prost::Message;
use zeroize::{Zeroize, Zeroizing};

/// Only the retained bundle's original content-HMAC authority. It cannot expose
/// the decrypted bundle, provider credentials or raw key bytes.
pub struct Tier2ContentAuthority {
    version: BundleVersion,
    key_epoch: u64,
    material_fingerprint: CanonicalDigest,
    digester: DigestAuthority,
    upstream_limits: UpstreamCaptureLimits,
}

impl Tier2ContentAuthority {
    pub fn version(&self) -> &BundleVersion {
        &self.version
    }

    pub fn key_epoch(&self) -> u64 {
        self.key_epoch
    }

    pub fn material_fingerprint(&self) -> &CanonicalDigest {
        &self.material_fingerprint
    }

    pub(crate) fn upstream_limits(&self) -> UpstreamCaptureLimits {
        self.upstream_limits
    }

    pub fn digester(&self) -> &DigestAuthority {
        &self.digester
    }
}

// The encrypted manifest contains other secret material even though this reader
// never returns it. Erase our decoded buffers on every success and error path.
struct SensitiveManifest(BundleManifest);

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

impl PgGatewaySnapshots {
    /// Resolve an exact retained bundle in the currently admitted accounting
    /// epoch. Expired lease times do not change historical bytes; they are not
    /// renewed here and the result supplies no new execution authority.
    pub fn tier2_content_authority(
        &self,
        version: &BundleVersion,
    ) -> PortResult<Tier2ContentAuthority> {
        self.resolve_tier2_content_authority(version, false, false)?
            .ok_or_else(|| corrupt("snapshot.tier2.legacy_authority"))
    }

    /// Decode the same exact retained manifest used for its HMAC, with an
    /// explicit managed permission required before any Content can be stored.
    pub(crate) fn managed_tier2_content_authority(
        &self,
        version: &BundleVersion,
    ) -> PortResult<Option<Tier2ContentAuthority>> {
        self.resolve_tier2_content_authority(version, true, false)
    }

    /// Resolve the pinned bundle's separate upstream diagnostic permission.
    pub(crate) fn managed_upstream_capture_authority(
        &self,
        version: &BundleVersion,
    ) -> PortResult<Option<Tier2ContentAuthority>> {
        self.resolve_tier2_content_authority(version, false, true)
    }

    fn resolve_tier2_content_authority(
        &self,
        version: &BundleVersion,
        require_permission: bool,
        require_upstream: bool,
    ) -> PortResult<Option<Tier2ContentAuthority>> {
        if version.workspace_id != self.workspace().as_str()
            || version.control_epoch.is_empty()
            || version.control_epoch.len() > 256
            || version.bundle_revision == 0
            || version.bundle_sha256.len() != 32
        {
            return Err(invalid("snapshot.tier2.version"));
        }
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let protection = self.protection.clone();
        let version = version.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable("snapshot.pg.acquire"))?;
            let tx = client.build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true).start().await.map_err(database)?;
            let state = state::read(&tx, &schema, &workspace, &protection).await?
                .ok_or_else(|| unavailable("snapshot.workspace.uninitialized"))?;
            if state.epoch != version.control_epoch {
                return Err(conflict("snapshot.tier2.control_epoch"));
            }
            let ready = tx.query_one(
                &format!("SELECT recovery_ready FROM \"{schema}\".gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2"),
                &[&workspace, &version.control_epoch],
            ).await.map_err(database)?;
            if !field::<bool>(&ready, 0)? {
                return Err(unavailable("snapshot.recovery.not_fenced"));
            }
            let row = tx.query_opt(
                &format!("SELECT publication_digest,configuration_digest,material_revision,bundle_sha256,nonce,ciphertext FROM \"{schema}\".gateway_bundle_versions WHERE workspace_id=$1 AND control_epoch=$2 AND bundle_revision=$3::text::numeric"),
                &[&workspace, &version.control_epoch, &version.bundle_revision.to_string()],
            ).await.map_err(database)?.ok_or_else(|| unavailable("snapshot.tier2.bundle_missing"))?;
            let sha: Vec<u8> = field(&row, 3)?;
            if sha.as_slice() != version.bundle_sha256.as_slice() {
                return Err(conflict("snapshot.tier2.bundle_digest"));
            }
            let publication = digest(&field::<String>(&row, 0)?)?;
            let configuration = digest(&field::<String>(&row, 1)?)?;
            let material_revision = unsigned(field(&row, 2)?)?;
            let raw = protection.open(
                &bundle::bundle_aad(&workspace, &version.control_epoch, version.bundle_revision,
                    &sha, publication.as_str(), configuration.as_str(), material_revision)?,
                &field::<Vec<u8>>(&row, 4)?, &field::<Vec<u8>>(&row, 5)?,
            )?;
            let manifest = SensitiveManifest(BundleManifest::decode(raw.expose())
                .map_err(|_| corrupt("snapshot.tier2.bundle_decode"))?);
            if manifest.0.version.as_ref().is_none_or(|retained| !same_version(retained, &version))
                || manifest_sha256(&manifest.0).as_slice() != version.bundle_sha256.as_slice()
            {
                return Err(corrupt("snapshot.tier2.bundle_identity"));
            }
            if (require_permission && manifest.0.managed_content_capture_enabled != Some(true))
                || (require_upstream && manifest.0.managed_upstream_capture_enabled != Some(true))
            {
                tx.commit().await.map_err(database)?;
                return Ok(None);
            }
            let supplied = manifest.0.write_hmac_key.as_ref()
                .ok_or_else(|| corrupt("snapshot.tier2.write_hmac_missing"))?;
            validate_hmac_key_material(supplied).map_err(|_| corrupt("snapshot.tier2.write_hmac"))?;
            // The reference is selected by the actual frozen write-HMAC epoch,
            // never by current state, an aggregate or the previous-read lease.
            let material = tx.query_opt(
                &format!("SELECT m.reference_json,m.fingerprint,m.nonce,m.ciphertext,m.valid_until_ms,m.revoked FROM \"{schema}\".gateway_bundle_materials r JOIN \"{schema}\".gateway_protected_materials m USING(workspace_id,kind,material_id,generation) WHERE r.workspace_id=$1 AND r.control_epoch=$2 AND r.bundle_revision=$3::text::numeric AND r.kind='hmac' AND r.material_id='workspace-hmac' AND r.generation=$4::text::numeric"),
                &[&workspace, &version.control_epoch, &version.bundle_revision.to_string(), &supplied.key_epoch.to_string()],
            ).await.map_err(database)?.ok_or_else(|| unavailable("snapshot.tier2.hmac_reference_missing"))?;
            let reference: String = field(&material, 0)?;
            let fingerprint: String = field(&material, 1)?;
            if reference != encode(&("workspace-hmac", supplied.key_epoch))? || field::<bool>(&material, 5)? {
                return Err(unavailable("snapshot.tier2.hmac_unavailable"));
            }
            let expiry = field::<Option<i64>>(&material, 4)?.map(unsigned).transpose()?;
            let key = protection.open(
                &state::material_aad(&workspace, "workspace-hmac", supplied.key_epoch, "hmac",
                    &reference, &fingerprint, expiry)?,
                &field::<Vec<u8>>(&material, 2)?, &field::<Vec<u8>>(&material, 3)?,
            )?;
            let material_fingerprint = CanonicalDigest::of_bytes(key.expose());
            if key.expose() != supplied.key.as_slice()
                || material_fingerprint.as_str() != fingerprint
            {
                return Err(corrupt("snapshot.tier2.hmac_integrity"));
            }
            let bytes = Zeroizing::new(<[u8; 32]>::try_from(key.expose())
                .map_err(|_| corrupt("snapshot.tier2.hmac_length"))?);
            let upstream_limits = UpstreamCaptureLimits::from_wire(manifest.0.upstream_capture_limits.as_ref())
                .ok_or_else(|| corrupt("snapshot.upstream_capture.limits"))?;
            let authority = Tier2ContentAuthority {
                version, key_epoch: supplied.key_epoch, material_fingerprint,
                digester: DigestAuthority::new(*bytes), upstream_limits,
            };
            tx.commit().await.map_err(database)?;
            Ok(Some(authority))
        })
    }
}
