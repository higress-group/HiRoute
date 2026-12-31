use super::*;
use deadpool_postgres::GenericClient;
use hiroute_control_protocol::{
    bundles::manifest_sha256,
    snapshots::{NativeNetworkComponentV1, PricingSnapshotV1, validate_hmac_key_material},
    upstream_capture::UpstreamCaptureLimits,
    v1::{BundleManifest, BundleVersion, Validity},
};
use hiroute_domain::{
    CanonicalDigest, GATEWAY_SNAPSHOT_SCHEMA_V3, GatewayPublicationSnapshotProjectionV3,
    NativeNetworkErrorV1,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use tokio_postgres::Row;

pub struct FrozenGatewayBundle {
    pub manifest: BundleManifest,
    pub publication_revision: hiroute_domain::GatewayPublicationRevision,
    pub configuration_digest: CanonicalDigest,
    pub material_revision: u64,
    pub current_stamp: SnapshotStamp,
}

impl FrozenGatewayBundle {
    pub fn matches_current_dependencies(&self) -> bool {
        self.material_revision == self.current_stamp.material_revision
            && self
                .manifest
                .managed_content_capture_enabled
                .unwrap_or(false)
                == self.current_stamp.content_capture_enabled
            && self
                .manifest
                .managed_upstream_capture_enabled
                .unwrap_or(false)
                == self.current_stamp.upstream_capture_enabled
            && UpstreamCaptureLimits::from_wire(self.manifest.upstream_capture_limits.as_ref())
                == Some(self.current_stamp.upstream_capture_limits)
            && CanonicalDigest::of(&self.current_stamp.configuration)
                .is_ok_and(|digest| digest == self.configuration_digest)
            && self.publication_revision == self.current_stamp.publication_revision
    }

    pub fn has_live_material(&self, now: u64) -> bool {
        let live = |value| validity_covers(value, now);
        self.manifest
            .write_hmac_key
            .as_ref()
            .is_some_and(|k| live(k.validity.as_ref()))
            && self
                .manifest
                .previous_read_hmac_key
                .as_ref()
                .is_none_or(|k| live(k.validity.as_ref()))
            && self
                .manifest
                .credentials
                .iter()
                .all(|k| live(k.validity.as_ref()))
    }
}

pub(super) fn validity_covers(validity: Option<&Validity>, now_ms: u64) -> bool {
    validity.is_some_and(|v| v.issued_at_unix_ms <= now_ms && now_ms < v.expires_at_unix_ms)
}

#[derive(PartialEq)]
pub(super) struct ActiveBundleMeta {
    pub version: BundleVersion,
    pub publication_revision: hiroute_domain::GatewayPublicationRevision,
    pub publication_digest: CanonicalDigest,
    pub configuration_digest: CanonicalDigest,
    pub material_revision: u64,
}

impl ActiveBundleMeta {
    fn from_row(
        row: &Row,
        workspace: &hiroute_domain::WorkspaceId,
        stamp: &SnapshotStamp,
        active: u64,
    ) -> PortResult<Option<Self>> {
        if number(field(row, 0)?)? != stamp.publication_revision.get()
            || field::<String>(row, 1)? != stamp.publication_digest.as_str()
        {
            return Ok(None);
        }
        let configuration_digest = digest(&field::<String>(row, 2)?)?;
        let material_revision = unsigned(field(row, 3)?)?;
        Ok(Some(Self {
            version: BundleVersion {
                workspace_id: workspace.to_string(),
                control_epoch: stamp.control_epoch.clone(),
                bundle_revision: active,
                bundle_sha256: field(row, 4)?,
            },
            publication_revision: stamp.publication_revision,
            publication_digest: stamp.publication_digest.clone(),
            configuration_digest,
            material_revision,
        }))
    }

    pub fn matches_stamp(&self, stamp: &SnapshotStamp) -> bool {
        self.version.control_epoch == stamp.control_epoch
            && Some(self.version.bundle_revision) == stamp.active_bundle_revision
            && self.publication_revision == stamp.publication_revision
            && self.publication_digest == stamp.publication_digest
            && self.material_revision == stamp.material_revision
            && CanonicalDigest::of(&stamp.configuration)
                .is_ok_and(|digest| digest == self.configuration_digest)
    }
}

async fn active_row<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &hiroute_domain::WorkspaceId,
    stamp: &SnapshotStamp,
) -> PortResult<Option<(u64, Row)>> {
    let Some(active) = stamp.active_bundle_revision else {
        return Ok(None);
    };
    let row = db
        .query_opt(
            &format!(
                "SELECT publication_revision::text,publication_digest,configuration_digest,material_revision,bundle_sha256,nonce,ciphertext FROM \"{schema}\".gateway_bundle_versions WHERE workspace_id=$1 AND control_epoch=$2 AND bundle_revision=$3::text::numeric"
            ),
            &[&workspace.as_str(), &stamp.control_epoch, &active.to_string()],
        )
        .await
        .map_err(database)?
        .ok_or_else(|| corrupt("snapshot.bundle.active_missing"))?;
    Ok(Some((active, row)))
}

pub(super) async fn read_active_meta_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &hiroute_domain::WorkspaceId,
    stamp: &SnapshotStamp,
) -> PortResult<Option<ActiveBundleMeta>> {
    let Some(active) = stamp.active_bundle_revision else {
        return Ok(None);
    };
    let stmt = tx
        .prepare_cached(&format!(
            "SELECT publication_revision::text,publication_digest,configuration_digest,material_revision,bundle_sha256 FROM \"{schema}\".gateway_bundle_versions WHERE workspace_id=$1 AND control_epoch=$2 AND bundle_revision=$3::text::numeric"
        ))
        .await
        .map_err(database)?;
    let row = tx
        .query_opt(
            &stmt,
            &[
                &workspace.as_str(),
                &stamp.control_epoch,
                &active.to_string(),
            ],
        )
        .await
        .map_err(database)?
        .ok_or_else(|| corrupt("snapshot.bundle.active_missing"))?;
    ActiveBundleMeta::from_row(&row, workspace, stamp, active)
}

fn references(manifest: &BundleManifest) -> BTreeSet<(String, String, u64)> {
    let mut refs = manifest
        .credentials
        .iter()
        .map(|value| {
            (
                "provider".to_owned(),
                value.key_id.clone(),
                value.generation,
            )
        })
        .collect::<BTreeSet<_>>();
    for key in [
        manifest.write_hmac_key.as_ref(),
        manifest.previous_read_hmac_key.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        refs.insert(("hmac".into(), "workspace-hmac".into(), key.key_epoch));
    }
    refs
}

pub(super) fn bundle_aad(
    workspace: &str,
    epoch: &str,
    revision: u64,
    digest: &[u8],
    publication_digest: &str,
    configuration_digest: &str,
    material_revision: u64,
) -> PortResult<Vec<u8>> {
    aad(&(
        "hiroute.management-frozen-bundle/v1",
        workspace,
        epoch,
        revision,
        digest,
        publication_digest,
        configuration_digest,
        material_revision,
    ))
}

pub(super) fn validate_components(
    manifest: &BundleManifest,
    context: &SnapshotReadContext,
    publishing: bool,
) -> PortResult<()> {
    let workspace = &context.publication.workspace_id;
    let version = manifest
        .version
        .as_ref()
        .ok_or_else(|| invalid("snapshot.bundle.version"))?;
    if version.workspace_id != workspace.as_str()
        || version.control_epoch != context.stamp.control_epoch
        || version.bundle_revision == 0
        // Reads already checked the authenticated full or reconstructed version in stored::Scope.
        || (publishing && version.bundle_sha256.as_slice() != manifest_sha256(manifest))
    {
        return Err(invalid("snapshot.bundle.identity"));
    }
    if publishing
        && manifest.managed_content_capture_enabled.unwrap_or(false)
            != context.stamp.content_capture_enabled
    {
        return Err(conflict("snapshot.bundle.content_capture_policy"));
    }
    let upstream_limits =
        UpstreamCaptureLimits::from_wire(manifest.upstream_capture_limits.as_ref())
            .ok_or_else(|| invalid("snapshot.bundle.upstream_capture_limits"))?;
    if publishing
        && (manifest.managed_upstream_capture_enabled.unwrap_or(false)
            != context.stamp.upstream_capture_enabled
            || upstream_limits != context.stamp.upstream_capture_limits)
    {
        return Err(conflict("snapshot.bundle.upstream_capture_policy"));
    }
    let publication = manifest
        .publication
        .as_ref()
        .ok_or_else(|| invalid("snapshot.bundle.publication"))?;
    if publication.schema_version != GATEWAY_SNAPSHOT_SCHEMA_V3
        || publication.sha256.as_slice() != Sha256::digest(&publication.payload).as_slice()
    {
        return Err(invalid("snapshot.bundle.publication_digest"));
    }
    let projected: GatewayPublicationSnapshotProjectionV3 =
        serde_json::from_slice(&publication.payload)
            .map_err(|_| invalid("snapshot.bundle.publication_json"))?;
    if projected
        != *context
            .publication
            .gateway_snapshot()
            .map_err(|_| corrupt("snapshot.publication.projection"))?
    {
        return Err(conflict("snapshot.bundle.publication_scope"));
    }
    PricingSnapshotV1::decode(
        manifest
            .pricing
            .as_ref()
            .ok_or_else(|| invalid("snapshot.bundle.pricing"))?,
        workspace,
    )
    .map_err(|_| invalid("snapshot.bundle.pricing"))?;
    NativeNetworkComponentV1::decode(
        manifest
            .native_network
            .as_ref()
            .ok_or_else(|| invalid("snapshot.bundle.network"))?,
        workspace,
        Err(NativeNetworkErrorV1::InvalidEnvironment),
    )
    .map_err(|_| invalid("snapshot.bundle.network"))?;
    let hmac = manifest
        .write_hmac_key
        .as_ref()
        .ok_or_else(|| invalid("snapshot.bundle.hmac"))?;
    validate_hmac_key_material(hmac).map_err(|_| invalid("snapshot.bundle.hmac"))?;
    if publishing && hmac.key_epoch != context.stamp.key_epoch {
        return Err(conflict("snapshot.bundle.hmac_epoch"));
    }
    if let Some(previous) = &manifest.previous_read_hmac_key {
        validate_hmac_key_material(previous)
            .map_err(|_| invalid("snapshot.bundle.previous_hmac"))?;
        if publishing && Some(previous.key_epoch) != context.stamp.previous_key_epoch {
            return Err(conflict("snapshot.bundle.previous_hmac_epoch"));
        }
        if publishing
            && previous.validity.as_ref().is_none_or(|validity| {
                context
                    .stamp
                    .previous_read_until_ms
                    .is_none_or(|until| validity.expires_at_unix_ms > until)
            })
        {
            return Err(invalid("snapshot.bundle.previous_hmac_window"));
        }
    }
    Ok(())
}

pub(super) async fn verify_references<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    key: &SnapshotProtectionKey,
    manifest: &BundleManifest,
    references: &BTreeSet<(String, String, u64)>,
) -> PortResult<()> {
    if references.is_empty() {
        return Ok(());
    }
    let mut kinds = Vec::with_capacity(references.len());
    let mut ids = Vec::with_capacity(references.len());
    let mut generations = Vec::with_capacity(references.len());
    for (kind, id, generation) in references {
        kinds.push(kind.as_str());
        ids.push(id.as_str());
        generations.push(generation.to_string());
    }
    // Preserve BTreeSet order and keep a row for each missing reference so
    // the first failure is reported at the same point in verification.
    let rows = db
        .query(
            &format!(
                "SELECT m.reference_json,m.fingerprint,m.nonce,m.ciphertext,m.valid_until_ms,m.revoked
                 FROM unnest($2::text[], $3::text[], $4::text[]) WITH ORDINALITY
                      AS r(kind, material_id, generation, ordinal)
                 LEFT JOIN \"{schema}\".gateway_protected_materials m
                   ON m.workspace_id=$1 AND m.kind=r.kind AND m.material_id=r.material_id
                  AND m.generation=r.generation::numeric
                 ORDER BY r.ordinal"
            ),
            &[&workspace, &kinds, &ids, &generations],
        )
        .await
        .map_err(database)?;
    for ((kind, id, generation), row) in references.iter().zip(&rows) {
        let generation = *generation;
        let revoked = field::<Option<bool>>(row, 5)?
            .ok_or_else(|| unavailable("snapshot.bundle.material_missing"))?;
        if revoked {
            return Err(unavailable("snapshot.bundle.material_revoked"));
        }
        let reference: String = field(row, 0)?;
        let fingerprint: String = field(row, 1)?;
        let cap = field::<Option<i64>>(row, 4)?.map(unsigned).transpose()?;
        let raw = key.open(
            &state::material_aad(
                workspace,
                id.as_str(),
                generation,
                kind.as_str(),
                &reference,
                &fingerprint,
                cap,
            )?,
            &field::<Vec<u8>>(row, 2)?,
            &field::<Vec<u8>>(row, 3)?,
        )?;
        if kind.as_str() == "hmac" {
            let supplied = [
                manifest.write_hmac_key.as_ref(),
                manifest.previous_read_hmac_key.as_ref(),
            ]
            .into_iter()
            .flatten()
            .find(|value| value.key_epoch == generation)
            .ok_or_else(|| invalid("snapshot.bundle.hmac_reference"))?;
            if supplied.key.as_slice() != raw.expose() {
                return Err(invalid("snapshot.bundle.hmac_material"));
            }
        } else {
            let mut bearer = b"Bearer ".to_vec();
            bearer.extend_from_slice(raw.expose());
            let bearer = zeroize::Zeroizing::new(bearer);
            for supplied in manifest
                .credentials
                .iter()
                .filter(|value| value.key_id == *id && value.generation == generation)
            {
                if supplied.authorization_value.as_slice() != raw.expose()
                    && supplied.authorization_value.as_slice() != bearer.as_slice()
                {
                    return Err(invalid("snapshot.bundle.credential_material"));
                }
                if cap.is_some_and(|cap| {
                    supplied
                        .validity
                        .as_ref()
                        .is_none_or(|value| value.expires_at_unix_ms > cap)
                }) {
                    return Err(invalid("snapshot.bundle.credential_validity"));
                }
            }
        }
    }
    Ok(())
}

impl PgGatewaySnapshots {
    pub const REFRESH_HEAD_ADVANCED: &'static str = "snapshot.bundle.head_advanced";

    /// The management assembler first validates closure using the production
    /// Gateway installer. This final transaction verifies its exact PG witness,
    /// active publication, codecs and protected generations before swapping head.
    pub fn publish_bundle(
        &self,
        stamp: &SnapshotStamp,
        manifest: &BundleManifest,
    ) -> PortResult<BundleVersion> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        let verified_active_meta = self.verified_active_meta.clone();
        Self::check_delivery_size(manifest)?;
        let stamp = stamp.clone();
        let manifest = manifest.clone();
        self.repository.run(move|pool|async move{
            let mut client = pool.get().await.map_err(acquire_error)?;
            // A publisher waiting for the lock must see the preceding commit.
            let tx = client.build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,workspace.as_str()).await?;
            let context=context::read(&tx,&schema,&workspace,&key).await?;
            if !stamp.has_same_dependencies(&context.stamp) {
                return Err(conflict("snapshot.bundle.input_changed"));
            }
            if stamp.active_bundle_revision != context.stamp.active_bundle_revision {
                let successor = stamp.active_bundle_revision.unwrap_or(0).checked_add(1);
                if manifest.version.as_ref().is_some_and(|version| {
                    version.workspace_id == workspace.as_str()
                        && version.control_epoch == stamp.control_epoch
                        && Some(version.bundle_revision) == successor
                        && successor == context.stamp.active_bundle_revision
                }) {
                    return Err(conflict(Self::REFRESH_HEAD_ADVANCED));
                }
                return Err(conflict("snapshot.bundle.revision"));
            }
            validate_components(&manifest,&context,true)?;
            let version=manifest.version.as_ref().ok_or_else(||invalid("snapshot.bundle.version"))?;
            if stamp.active_bundle_revision.unwrap_or(0).checked_add(1)!=Some(version.bundle_revision){return Err(conflict("snapshot.bundle.revision"));}
            let refs = references(&manifest);
            verify_references(&tx,&schema,workspace.as_str(),&key,&manifest,&refs).await?;
            let configuration_digest=CanonicalDigest::of(&stamp.configuration).map_err(|_|invalid("snapshot.bundle.configuration_digest"))?;
            let (nonce,ciphertext)=stored::Scope {
                schema: &schema, key: &key, publication: stamp.publication_digest.as_str(),
                configuration: configuration_digest.as_str(), material: stamp.material_revision,
            }.seal(&tx,version,&manifest).await?;
            let version_stmt = tx
                .prepare_cached(&format!(
                    "INSERT INTO \"{schema}\".gateway_bundle_versions(workspace_id,control_epoch,bundle_revision,publication_revision,publication_digest,configuration_revision,configuration_digest,material_revision,bundle_sha256,nonce,ciphertext) VALUES($1,$2,$3::text::numeric,$4::text::numeric,$5,$6,$7,$8,$9,$10,$11)"
                ))
                .await
                .map_err(database)?;
            tx.execute(&version_stmt,&[&workspace.as_str(),&stamp.control_epoch,&version.bundle_revision.to_string(),&stamp.publication_revision.get().to_string(),&stamp.publication_digest.as_str(),&revision(stamp.configuration.target)?,&configuration_digest.as_str(),&revision(stamp.material_revision)?,&version.bundle_sha256,&nonce,&ciphertext]).await.map_err(database)?;
            if !refs.is_empty() {
                let mut kinds = Vec::with_capacity(refs.len());
                let mut ids = Vec::with_capacity(refs.len());
                let mut generations = Vec::with_capacity(refs.len());
                for (kind, id, generation) in &refs {
                    kinds.push(kind.as_str());
                    ids.push(id.as_str());
                    generations.push(generation.to_string());
                }
                let materials_stmt = tx
                    .prepare_cached(&format!(
                        "INSERT INTO \"{schema}\".gateway_bundle_materials(workspace_id,control_epoch,bundle_revision,kind,material_id,generation) \
                         SELECT $1,$2,$3::text::numeric,r.kind,r.material_id,r.generation::numeric \
                         FROM unnest($4::text[],$5::text[],$6::text[]) AS r(kind,material_id,generation)"
                    ))
                    .await
                    .map_err(database)?;
                tx.execute(
                    &materials_stmt,
                    &[
                        &workspace.as_str(),
                        &stamp.control_epoch,
                        &version.bundle_revision.to_string(),
                        &kinds,
                        &ids,
                        &generations,
                    ],
                )
                .await
                .map_err(database)?;
            }
            let head_stmt = tx
                .prepare_cached(&format!(
                    "UPDATE \"{schema}\".gateway_sync_workspaces SET active_bundle_revision=$2::text::numeric WHERE workspace_id=$1"
                ))
                .await
                .map_err(database)?;
            tx.execute(&head_stmt,&[&workspace.as_str(),&version.bundle_revision.to_string()]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;
            let mut published_stamp = stamp;
            published_stamp.active_bundle_revision = Some(version.bundle_revision);
            let verified = sync::VerifiedActiveMeta::from_manifest(
                &manifest,
                version.clone(),
                &published_stamp,
                configuration_digest,
            );
            if let Ok(mut cached) = verified_active_meta.lock() {
                cached.set(workspace.as_str(), verified);
            }
            Ok(version.clone())
        })
    }

    /// The complete current snapshot is re-read from PG; a memory cache alone
    /// can never establish this proof or authorize a manifest TTL renewal.
    pub fn active_bundle(&self) -> PortResult<Option<FrozenGatewayBundle>> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        let result = self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(acquire_error)?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let context = context::read(&tx, &schema, &workspace, &key).await?;
            let result = read_active_in(&tx, &schema, &workspace, &key, context).await?;
            tx.commit().await.map_err(database)?;
            Ok(result)
        });
        // Update or invalidate process-local verification proof from this full PG read.
        if let Ok(mut cached) = self.verified_active_meta.lock() {
            let meta =
                match &result {
                    Ok(Some(bundle)) => bundle.manifest.version.clone().and_then(|version| {
                        sync::VerifiedActiveMeta::from_verified(bundle, version)
                    }),
                    _ => None,
                };
            cached.set(self.workspace().as_str(), meta);
        }
        result
    }
}

pub(super) async fn read_active_in<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &hiroute_domain::WorkspaceId,
    key: &SnapshotProtectionKey,
    context: SnapshotReadContext,
) -> PortResult<Option<FrozenGatewayBundle>> {
    let Some((active, row)) = active_row(db, schema, workspace, &context.stamp).await? else {
        return Ok(None);
    };
    let Some(meta) = ActiveBundleMeta::from_row(&row, workspace, &context.stamp, active)? else {
        return Ok(None);
    };
    let mut decoded = stored::Scope {
        schema,
        key,
        publication: meta.publication_digest.as_str(),
        configuration: meta.configuration_digest.as_str(),
        material: meta.material_revision,
    }
    .open(
        db,
        &meta.version,
        &field::<Vec<u8>>(&row, 5)?,
        &field::<Vec<u8>>(&row, 6)?,
    )
    .await?;
    let manifest = std::mem::take(&mut decoded.0);
    validate_components(&manifest, &context, false)?;
    let rows=db.query(&format!("SELECT kind,material_id,generation::text FROM \"{schema}\".gateway_bundle_materials WHERE workspace_id=$1 AND control_epoch=$2 AND bundle_revision=$3::text::numeric"),&[&workspace.as_str(),&context.stamp.control_epoch,&active.to_string()]).await.map_err(database)?;
    let linked = rows
        .iter()
        .map(|row| {
            Ok((
                field::<String>(row, 0)?,
                field::<String>(row, 1)?,
                number(field(row, 2)?)?,
            ))
        })
        .collect::<PortResult<BTreeSet<_>>>()?;
    let expected_refs = references(&manifest);
    if linked != expected_refs {
        return Err(corrupt("snapshot.bundle.reference_closure"));
    }
    verify_references(
        db,
        schema,
        workspace.as_str(),
        key,
        &manifest,
        &expected_refs,
    )
    .await?;
    Ok(Some(FrozenGatewayBundle {
        manifest,
        publication_revision: meta.publication_revision,
        configuration_digest: meta.configuration_digest,
        material_revision: meta.material_revision,
        current_stamp: context.stamp,
    }))
}
