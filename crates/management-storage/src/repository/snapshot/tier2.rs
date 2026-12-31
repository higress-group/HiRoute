//! Historical content verification is not a snapshot or execution lease.
use super::*;
use hiroute_control_protocol::{
    snapshots::validate_hmac_key_material, upstream_capture::UpstreamCaptureLimits,
    v1::BundleVersion,
};
use hiroute_domain::CanonicalDigest;
use hiroute_observation::DigestAuthority;
use std::collections::{BTreeMap, VecDeque};
use zeroize::Zeroizing;

const AUTHORITY_CACHE_CAPACITY: usize = 256;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct AuthorityCacheKey {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: [u8; 32],
}

fn cache_key(version: &BundleVersion) -> Option<AuthorityCacheKey> {
    let bundle_sha256 = <[u8; 32]>::try_from(version.bundle_sha256.as_slice()).ok()?;
    Some(AuthorityCacheKey {
        workspace_id: version.workspace_id.clone(),
        control_epoch: version.control_epoch.clone(),
        bundle_revision: version.bundle_revision,
        bundle_sha256,
    })
}

struct CachedAuthority {
    content_enabled: bool,
    upstream_enabled: bool,
    authority: Option<Arc<Tier2ContentAuthority>>,
}

#[derive(Default)]
pub(super) struct AuthorityCache {
    entries: BTreeMap<AuthorityCacheKey, CachedAuthority>,
    order: VecDeque<AuthorityCacheKey>,
}

impl AuthorityCache {
    fn lookup(
        &self,
        key: &AuthorityCacheKey,
        require_permission: bool,
        require_upstream: bool,
    ) -> Option<Option<Arc<Tier2ContentAuthority>>> {
        let entry = self.entries.get(key)?;
        if (require_permission && !entry.content_enabled)
            || (require_upstream && !entry.upstream_enabled)
        {
            return Some(None);
        }
        entry.authority.as_ref().map(|auth| Some(Arc::clone(auth)))
    }

    fn insert(&mut self, key: AuthorityCacheKey, entry: CachedAuthority) {
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.content_enabled = entry.content_enabled;
            existing.upstream_enabled = entry.upstream_enabled;
            if entry.authority.is_some() {
                existing.authority = entry.authority;
            }
            return;
        }
        while self.entries.len() >= AUTHORITY_CACHE_CAPACITY {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }

    fn remove(&mut self, key: &AuthorityCacheKey) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }
}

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

impl PgGatewaySnapshots {
    fn valid_tier2_version(&self, version: &BundleVersion) -> bool {
        version.workspace_id == self.workspace().as_str()
            && !version.control_epoch.is_empty()
            && version.control_epoch.len() <= 256
            && version.bundle_revision != 0
            && version.bundle_sha256.len() == 32
    }

    /// Resolve an exact retained bundle in the currently admitted accounting
    /// epoch. Expired lease times do not change historical bytes; they are not
    /// renewed here and the result supplies no new execution authority.
    pub fn tier2_content_authority(
        &self,
        version: &BundleVersion,
    ) -> PortResult<Tier2ContentAuthority> {
        let (_, _, authority) =
            self.resolve_tier2_content_authority_uncached(version, false, false)?;
        authority.ok_or_else(|| corrupt("snapshot.tier2.legacy_authority"))
    }

    /// Non-blocking cache lookup for internal callers that follow up with a live
    /// PG `admit_authority` (`FOR SHARE OF w, e, m`) check in their write transaction.
    pub(crate) fn cached_tier2_authority(
        &self,
        version: &BundleVersion,
        require_permission: bool,
        require_upstream: bool,
    ) -> Option<Option<Arc<Tier2ContentAuthority>>> {
        if !self.valid_tier2_version(version) {
            return None;
        }
        let key = cache_key(version)?;
        self.tier2_authorities
            .lock()
            .ok()?
            .lookup(&key, require_permission, require_upstream)
    }

    pub(crate) fn invalidate_tier2_authority(&self, version: &BundleVersion) {
        if let Some(key) = cache_key(version)
            && let Ok(mut cache) = self.tier2_authorities.lock()
        {
            cache.remove(&key);
        }
    }

    /// Decode (or reuse cached) retained bundle authority for internal Tier 2
    /// and upstream wire ingest paths that always enforce `admit_authority`.
    pub(crate) fn resolve_cached_tier2_authority(
        &self,
        version: &BundleVersion,
        require_permission: bool,
        require_upstream: bool,
    ) -> PortResult<Option<Arc<Tier2ContentAuthority>>> {
        if let Some(cached) =
            self.cached_tier2_authority(version, require_permission, require_upstream)
        {
            return Ok(cached);
        }
        let (content_enabled, upstream_enabled, authority) = self
            .resolve_tier2_content_authority_uncached(
                version,
                require_permission,
                require_upstream,
            )?;
        let authority = authority.map(Arc::new);
        if let Some(key) = cache_key(version)
            && let Ok(mut cache) = self.tier2_authorities.lock()
        {
            cache.insert(
                key,
                CachedAuthority {
                    content_enabled,
                    upstream_enabled,
                    authority: authority.clone(),
                },
            );
        }
        Ok(authority)
    }

    fn resolve_tier2_content_authority_uncached(
        &self,
        version: &BundleVersion,
        require_permission: bool,
        require_upstream: bool,
    ) -> PortResult<(bool, bool, Option<Tier2ContentAuthority>)> {
        if !self.valid_tier2_version(version) {
            return Err(invalid("snapshot.tier2.version"));
        }
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let protection = self.protection.clone();
        let version = version.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool.get_fast().await.map_err(acquire_error)?;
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
            let manifest=stored::Scope {
                schema: &schema, key: &protection, publication: publication.as_str(),
                configuration: configuration.as_str(), material: material_revision,
            }.open(&tx,&version,&field::<Vec<u8>>(&row,4)?,&field::<Vec<u8>>(&row,5)?).await?;
            let content_enabled = manifest.0.managed_content_capture_enabled == Some(true);
            let upstream_enabled = manifest.0.managed_upstream_capture_enabled == Some(true);
            if (require_permission && !content_enabled) || (require_upstream && !upstream_enabled) {
                tx.commit().await.map_err(database)?;
                return Ok((content_enabled, upstream_enabled, None));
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
            Ok((content_enabled, upstream_enabled, Some(authority)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_cache_key_isolates_workspaces_with_identical_epoch_and_digest() {
        let a = BundleVersion {
            workspace_id: "enterprise/dev".into(),
            control_epoch: "epoch-1".into(),
            bundle_revision: 1,
            bundle_sha256: vec![9; 32],
        };
        let mut b = a.clone();
        b.workspace_id = "enterprise/support".into();
        let key_a = cache_key(&a).unwrap();
        let key_b = cache_key(&b).unwrap();
        assert_ne!(key_a, key_b);
        let mut cache = AuthorityCache::default();
        cache.insert(
            key_a.clone(),
            CachedAuthority {
                content_enabled: false,
                upstream_enabled: false,
                authority: None,
            },
        );
        assert!(cache.lookup(&key_a, true, false).is_some());
        assert!(cache.lookup(&key_b, true, false).is_none());
    }
}
