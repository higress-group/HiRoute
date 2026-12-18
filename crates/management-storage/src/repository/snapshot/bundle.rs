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
use prost::Message;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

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
        let live = |value: Option<&Validity>| {
            value.is_some_and(|v| v.issued_at_unix_ms <= now && now < v.expires_at_unix_ms)
        };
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
        || version.bundle_sha256.as_slice() != manifest_sha256(manifest)
        || manifest.worker_delegation_enabled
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
) -> PortResult<()> {
    let references = references(manifest);
    if references.is_empty() {
        return Ok(());
    }
    let mut kinds = Vec::with_capacity(references.len());
    let mut ids = Vec::with_capacity(references.len());
    let mut generations = Vec::with_capacity(references.len());
    for (kind, id, generation) in &references {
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
    for ((kind, id, generation), row) in references.into_iter().zip(&rows) {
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
                &id,
                generation,
                &kind,
                &reference,
                &fingerprint,
                cap,
            )?,
            &field::<Vec<u8>>(row, 2)?,
            &field::<Vec<u8>>(row, 3)?,
        )?;
        if kind == "hmac" {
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
                .filter(|value| value.key_id == id && value.generation == generation)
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
        Self::check_delivery_size(manifest)?;
        let stamp = stamp.clone();
        let manifest = manifest.clone();
        self.repository.run(move|pool|async move{
            let mut client = pool.get().await.map_err(|_| unavailable("snapshot.pg.acquire"))?;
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
            verify_references(&tx,&schema,workspace.as_str(),&key,&manifest).await?;
            let configuration_digest=CanonicalDigest::of(&stamp.configuration).map_err(|_|invalid("snapshot.bundle.configuration_digest"))?;
            let (nonce,ciphertext)=key.seal(&bundle_aad(workspace.as_str(),&stamp.control_epoch,version.bundle_revision,&version.bundle_sha256,stamp.publication_digest.as_str(),configuration_digest.as_str(),stamp.material_revision)?,&zeroize::Zeroizing::new(manifest.encode_to_vec()))?;
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_bundle_versions(workspace_id,control_epoch,bundle_revision,publication_revision,publication_digest,configuration_revision,configuration_digest,material_revision,bundle_sha256,nonce,ciphertext) VALUES($1,$2,$3::text::numeric,$4::text::numeric,$5,$6,$7,$8,$9,$10,$11)"),&[&workspace.as_str(),&stamp.control_epoch,&version.bundle_revision.to_string(),&stamp.publication_revision.get().to_string(),&stamp.publication_digest.as_str(),&revision(stamp.configuration.target)?,&configuration_digest.as_str(),&revision(stamp.material_revision)?,&version.bundle_sha256,&nonce,&ciphertext]).await.map_err(database)?;
            for (kind,id,generation) in references(&manifest){tx.execute(&format!("INSERT INTO \"{schema}\".gateway_bundle_materials(workspace_id,control_epoch,bundle_revision,kind,material_id,generation) VALUES($1,$2,$3::text::numeric,$4,$5,$6::text::numeric)"),&[&workspace.as_str(),&stamp.control_epoch,&version.bundle_revision.to_string(),&kind,&id,&generation.to_string()]).await.map_err(database)?;}
            tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET active_bundle_revision=$2::text::numeric WHERE workspace_id=$1"),&[&workspace.as_str(),&version.bundle_revision.to_string()]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;Ok(version.clone())
        })
    }

    /// The complete current snapshot is re-read from PG; a memory cache alone
    /// can never establish this proof or authorize a manifest TTL renewal.
    pub fn active_bundle(&self) -> PortResult<Option<FrozenGatewayBundle>> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("snapshot.pg.acquire"))?;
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
        })
    }
}

pub(super) async fn read_active_in<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &hiroute_domain::WorkspaceId,
    key: &SnapshotProtectionKey,
    context: SnapshotReadContext,
) -> PortResult<Option<FrozenGatewayBundle>> {
    let Some(active) = context.stamp.active_bundle_revision else {
        return Ok(None);
    };
    let row=db.query_opt(&format!("SELECT publication_revision::text,publication_digest,configuration_digest,material_revision,bundle_sha256,nonce,ciphertext FROM \"{schema}\".gateway_bundle_versions WHERE workspace_id=$1 AND control_epoch=$2 AND bundle_revision=$3::text::numeric"),&[&workspace.as_str(),&context.stamp.control_epoch,&active.to_string()]).await.map_err(database)?.ok_or_else(||corrupt("snapshot.bundle.active_missing"))?;
    if number(field(&row, 0)?)? != context.stamp.publication_revision.get()
        || field::<String>(&row, 1)? != context.stamp.publication_digest.as_str()
    {
        return Ok(None);
    }
    let configuration_digest = digest(&field::<String>(&row, 2)?)?;
    let material_revision = unsigned(field(&row, 3)?)?;
    let sha: Vec<u8> = field(&row, 4)?;
    let raw = key.open(
        &bundle_aad(
            workspace.as_str(),
            &context.stamp.control_epoch,
            active,
            &sha,
            context.stamp.publication_digest.as_str(),
            configuration_digest.as_str(),
            material_revision,
        )?,
        &field::<Vec<u8>>(&row, 5)?,
        &field::<Vec<u8>>(&row, 6)?,
    )?;
    let manifest =
        BundleManifest::decode(raw.expose()).map_err(|_| corrupt("snapshot.bundle.decode"))?;
    validate_components(&manifest, &context, false)?;
    if manifest
        .version
        .as_ref()
        .is_none_or(|version| version.bundle_revision != active || version.bundle_sha256 != sha)
    {
        return Err(corrupt("snapshot.bundle.active_identity"));
    }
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
    if linked != references(&manifest) {
        return Err(corrupt("snapshot.bundle.reference_closure"));
    }
    verify_references(db, schema, workspace.as_str(), key, &manifest).await?;
    Ok(Some(FrozenGatewayBundle {
        manifest,
        publication_revision: context.stamp.publication_revision,
        configuration_digest,
        material_revision,
        current_stamp: context.stamp,
    }))
}
