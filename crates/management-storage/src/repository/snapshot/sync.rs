use super::*;
use bundle::{ActiveBundleMeta, validity_covers};
use hiroute_control_protocol::{
    bundles::{MAX_CONTROL_RESPONSE_BYTES, same_version},
    v1::{
        self, RecoveryTransition, SyncConfigRequest, SyncConfigResponse, UnchangedBundle, Validity,
        sync_config_response::Configuration,
    },
};
use prost::Message;

// Leave room for renewable validity, both deletion cursors, recovery IDs and
// a first barrier. Actual variable-sized pages are checked again before commit.
const SYNC_METADATA_RESERVE: usize = 4096;
const VERIFIED_ACTIVE_META_CAPACITY: usize = 256;

/// Bounded per-workspace cache of verified active bundle metadata.
#[derive(Default)]
pub(super) struct VerifiedActiveMetaCache {
    entries: std::collections::HashMap<String, VerifiedActiveMeta>,
    order: std::collections::VecDeque<String>,
}

impl VerifiedActiveMetaCache {
    pub(super) fn get(&self, workspace: &str) -> Option<&VerifiedActiveMeta> {
        self.entries.get(workspace)
    }

    pub(super) fn set(&mut self, workspace: &str, value: Option<VerifiedActiveMeta>) {
        match value {
            Some(meta) => {
                if let Some(existing) = self.entries.get_mut(workspace) {
                    *existing = meta;
                    return;
                }
                while self.entries.len() >= VERIFIED_ACTIVE_META_CAPACITY {
                    let Some(oldest) = self.order.pop_front() else {
                        break;
                    };
                    self.entries.remove(&oldest);
                }
                let key = workspace.to_owned();
                self.order.push_back(key.clone());
                self.entries.insert(key, meta);
            }
            None => {
                if self.entries.remove(workspace).is_some() {
                    self.order.retain(|existing| existing != workspace);
                }
            }
        }
    }
}

/// Non-secret refresh window policy supplied by management sync.
#[derive(Clone, Copy, Debug)]
pub struct BundleRefreshPolicy {
    pub credential_ttl_ms: u64,
    pub refresh_ahead_ms: u64,
    pub issuance_skew_ms: u64,
}

/// Proof for one immutable bundle and its versioned dependencies. This holds
/// identifiers, digests and timestamps only, and is checked under the PG fence.
pub(super) struct VerifiedActiveMeta {
    active: ActiveBundleMeta,
    content_capture_enabled: bool,
    upstream_capture_enabled: bool,
    upstream_capture_limits: hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits,
    material_min_expires_at_ms: u64,
    write_hmac_validity: Option<Validity>,
    previous_read_hmac_expires_at_ms: Option<u64>,
    credential_validities: Vec<Option<(u64, u64)>>,
}

impl VerifiedActiveMeta {
    pub(super) fn from_manifest(
        manifest: &v1::BundleManifest,
        version: v1::BundleVersion,
        stamp: &SnapshotStamp,
        configuration_digest: hiroute_domain::CanonicalDigest,
    ) -> Option<Self> {
        let write_hmac_validity = manifest.write_hmac_key.as_ref()?.validity;
        let write = write_hmac_validity?;
        let material_min_expires_at_ms = manifest
            .credentials
            .iter()
            .map(|lease| lease.validity)
            .chain(
                manifest
                    .previous_read_hmac_key
                    .iter()
                    .map(|key| key.validity),
            )
            .try_fold(write.expires_at_unix_ms, |earliest_expiry, validity| {
                let validity = validity?;
                // The cached HMAC issuance must bound every lease's issuance,
                // including if a later heartbeat samples an earlier time.
                (validity.issued_at_unix_ms <= write.issued_at_unix_ms)
                    .then_some(earliest_expiry.min(validity.expires_at_unix_ms))
            })?;
        let previous_read_hmac_expires_at_ms = manifest
            .previous_read_hmac_key
            .as_ref()
            .map(|key| key.validity.map_or(0, |v| v.expires_at_unix_ms));
        let credential_validities = manifest
            .credentials
            .iter()
            .map(|lease| {
                lease
                    .validity
                    .map(|v| (v.issued_at_unix_ms, v.expires_at_unix_ms))
            })
            .collect();
        let upstream_capture_limits =
            hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits::from_wire(
                manifest.upstream_capture_limits.as_ref(),
            )?;
        Some(Self {
            active: ActiveBundleMeta {
                version,
                publication_revision: stamp.publication_revision,
                publication_digest: stamp.publication_digest.clone(),
                configuration_digest,
                material_revision: stamp.material_revision,
            },
            content_capture_enabled: manifest.managed_content_capture_enabled.unwrap_or(false),
            upstream_capture_enabled: manifest.managed_upstream_capture_enabled.unwrap_or(false),
            upstream_capture_limits,
            material_min_expires_at_ms,
            write_hmac_validity,
            previous_read_hmac_expires_at_ms,
            credential_validities,
        })
    }

    pub(super) fn from_verified(
        bundle: &FrozenGatewayBundle,
        version: v1::BundleVersion,
    ) -> Option<Self> {
        Self::from_manifest(
            &bundle.manifest,
            version,
            &bundle.current_stamp,
            bundle.configuration_digest.clone(),
        )
    }

    fn matches_policy(&self, stamp: &SnapshotStamp) -> bool {
        self.content_capture_enabled == stamp.content_capture_enabled
            && self.upstream_capture_enabled == stamp.upstream_capture_enabled
            && self.upstream_capture_limits == stamp.upstream_capture_limits
    }

    fn allows_unchanged(&self, active: &ActiveBundleMeta, now_ms: u64) -> bool {
        self.active == *active
            && now_ms < self.material_min_expires_at_ms
            && validity_covers(self.write_hmac_validity.as_ref(), now_ms)
    }

    fn within_refresh_window(&self, now_ms: u64, policy: BundleRefreshPolicy) -> bool {
        let ahead = now_ms.saturating_add(policy.refresh_ahead_ms);
        if self
            .write_hmac_validity
            .is_none_or(|v| v.expires_at_unix_ms <= ahead)
        {
            return false;
        }
        if self
            .previous_read_hmac_expires_at_ms
            .is_some_and(|expires| expires <= now_ms)
        {
            return false;
        }
        let full_window = policy
            .credential_ttl_ms
            .saturating_add(policy.issuance_skew_ms);
        !self.credential_validities.iter().any(|validity| {
            let capped = validity
                .is_some_and(|(issued, expires)| expires.saturating_sub(issued) < full_window);
            !capped && validity.is_none_or(|(_, expires)| expires <= ahead)
        })
    }

    fn is_fresh_for_sync(
        &self,
        active: &ActiveBundleMeta,
        stamp: &SnapshotStamp,
        now_ms: u64,
        policy: BundleRefreshPolicy,
    ) -> bool {
        self.active == *active
            && self.matches_policy(stamp)
            && active.matches_stamp(stamp)
            && self.within_refresh_window(now_ms, policy)
    }
}

struct Session {
    fresh: bool,
    epoch_changed: bool,
    offered: Option<u64>,
    offered_digest: Option<Vec<u8>>,
    confirmed: Option<u64>,
    confirmed_digest: Option<Vec<u8>>,
    delivered: u64,
    cleared: u64,
    reset: Option<u64>,
}

impl Session {
    fn from_fenced(fenced: Option<super::super::queries::FencedSyncSession>, epoch: &str) -> Self {
        let Some(fenced) = fenced else {
            return Self {
                fresh: true,
                epoch_changed: false,
                offered: None,
                offered_digest: None,
                confirmed: None,
                confirmed_digest: None,
                delivered: 0,
                cleared: 0,
                reset: None,
            };
        };
        if fenced.control_epoch != epoch {
            return Self {
                fresh: true,
                epoch_changed: true,
                offered: None,
                offered_digest: None,
                confirmed: None,
                confirmed_digest: None,
                delivered: 0,
                cleared: 0,
                reset: None,
            };
        }
        Self {
            fresh: false,
            epoch_changed: false,
            offered: fenced.offered,
            offered_digest: fenced.offered_digest,
            confirmed: fenced.confirmed,
            confirmed_digest: fenced.confirmed_digest,
            delivered: fenced.delivered,
            cleared: fenced.cleared,
            reset: fenced.reset,
        }
    }

    fn is_unchanged(
        &self,
        request: &SyncConfigRequest,
        target: &v1::BundleVersion,
        known_confirmation: bool,
    ) -> bool {
        !self.fresh
            && known_confirmation
            && request
                .confirmed_version
                .as_ref()
                .is_some_and(|version| same_version(version, target))
            && request
                .rejected_version
                .as_ref()
                .is_none_or(|version| !same_version(version, target))
    }
}

fn valid_version(value: &v1::BundleVersion, workspace: &str) -> bool {
    value.workspace_id == workspace
        && !value.control_epoch.is_empty()
        && value.bundle_revision > 0
        && value.bundle_sha256.len() == 32
}

impl PgGatewaySnapshots {
    pub const RESPONSE_TOO_LARGE: &'static str = "snapshot.sync.response_too_large";

    /// Count the two length-delimited fields of a Full SyncConfigResponse
    /// without serializing or cloning the secret-bearing manifest.
    pub fn check_delivery_size(manifest: &v1::BundleManifest) -> PortResult<()> {
        let version = manifest
            .version
            .as_ref()
            .ok_or_else(|| invalid("snapshot.bundle.version"))?;
        let bytes = prost::encoding::message::encoded_len(1, version)
            + prost::encoding::message::encoded_len(2, manifest);
        if bytes > MAX_CONTROL_RESPONSE_BYTES - SYNC_METADATA_RESERVE {
            return Err(invalid(Self::RESPONSE_TOO_LARGE));
        }
        Ok(())
    }

    /// Every successful reply, including Unchanged, uses a fresh PG transaction
    /// and the exact active complete bundle. ACKs are scoped to this verified node
    /// and process epoch, never inherited from a previous process's retained state.
    pub fn sync_reply(
        &self,
        request: &SyncConfigRequest,
        verified_node_id: &str,
        now_ms: u64,
        manifest_ttl_ms: u64,
        page_size: u32,
    ) -> PortResult<SyncConfigResponse> {
        self.sync_reply_inner(
            request,
            verified_node_id,
            now_ms,
            manifest_ttl_ms,
            page_size,
            None,
        )?
        .ok_or_else(|| corrupt("snapshot.sync.empty"))
    }

    /// Single-transaction steady-state path for ManagementSync: verifies the
    /// active bundle against the live PG fence and refresh policy before replying,
    /// returning `Ok(None)` without writing when a publish or lease refresh is due.
    pub fn try_sync_reply_if_fresh(
        &self,
        request: &SyncConfigRequest,
        verified_node_id: &str,
        now_ms: u64,
        manifest_ttl_ms: u64,
        page_size: u32,
        refresh: BundleRefreshPolicy,
    ) -> PortResult<Option<SyncConfigResponse>> {
        self.sync_reply_inner(
            request,
            verified_node_id,
            now_ms,
            manifest_ttl_ms,
            page_size,
            Some(refresh),
        )
    }

    fn sync_reply_inner(
        &self,
        request: &SyncConfigRequest,
        verified_node_id: &str,
        now_ms: u64,
        manifest_ttl_ms: u64,
        page_size: u32,
        require_fresh: Option<BundleRefreshPolicy>,
    ) -> PortResult<Option<SyncConfigResponse>> {
        let instance = request
            .instance
            .as_ref()
            .ok_or_else(|| invalid("snapshot.instance.missing"))?;
        if request.workspace_id != self.workspace().as_str() || verified_node_id != instance.node_id
        {
            return Err(error(
                hiroute_domain::PortErrorCode::PermissionDenied,
                "snapshot.instance.scope",
            ));
        }
        crate::node_identity::StoredNodeIdentity::new(instance)
            .ok_or_else(|| invalid("snapshot.sync.input"))?;
        if manifest_ttl_ms == 0 || page_size == 0 {
            return Err(invalid("snapshot.sync.input"));
        }
        for version in [
            request.confirmed_version.as_ref(),
            request.rejected_version.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !valid_version(version, self.workspace().as_str()) {
                return Err(invalid("snapshot.sync.version"));
            }
        }
        if v1::RejectionReason::try_from(request.rejection_reason).is_err()
            || (request.rejected_version.is_some() && request.rejection_reason == 0)
            || (request.rejected_version.is_none() && request.rejection_reason != 0)
        {
            return Err(invalid("snapshot.sync.rejection"));
        }
        let expires = now_ms
            .checked_add(manifest_ttl_ms)
            .ok_or_else(|| invalid("snapshot.sync.validity"))?;
        if let Some(refresh) = require_fresh {
            let maybe_fresh = self.verified_active_meta.lock().is_ok_and(|cached| {
                cached
                    .get(self.workspace().as_str())
                    .is_some_and(|meta| meta.within_refresh_window(now_ms, refresh))
            });
            if !maybe_fresh {
                return Ok(None);
            }
        }
        let request = request.clone();
        let instance = instance.clone();
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        let repository = self.repository.clone();
        let verified_active_meta = self.verified_active_meta.clone();
        self.repository.run(move|pool|async move{
            let stored_instance = crate::node_identity::StoredNodeIdentity::new(&instance)
                .ok_or_else(|| invalid("snapshot.sync.input"))?;
            let mut client=pool.get_fast().await.map_err(acquire_error)?;let tx=client.build_transaction().isolation_level(tokio_postgres::IsolationLevel::ReadCommitted).start().await.map_err(database)?;
            let configuration_target =
                super::super::records::share_workspace(&tx, &schema, workspace.as_str()).await?;
            // Distinct Pods share the configuration read fence. The following
            // Pod-name advisory lock serializes its session, including first insert.
            // Retire replaced processes and reject delayed confirmations under the same
            // workspace transaction as the offer, confirmation and deletion progress.
            let (last_contact_at_ms, fenced_session) = repository
                .fence_sync_instance_with_session(&tx, &instance, request.confirmed_version.as_ref())
                .await?;
            let (stamp, state) =
                context::read_stamp_and_state(&tx, &schema, &workspace, &key, configuration_target)
                    .await?;
            let active = bundle::read_active_meta_in(&tx, &schema, &workspace, &stamp).await?;
            if let Some(refresh) = require_fresh {
                let fresh = active.as_ref().is_some_and(|active| {
                    verified_active_meta.lock().is_ok_and(|cached| {
                        cached
                            .get(workspace.as_str())
                            .is_some_and(|meta| meta.is_fresh_for_sync(active, &stamp, now_ms, refresh))
                    })
                });
                if !fresh {
                    return Ok(None);
                }
            }
            let mut session = Session::from_fenced(fenced_session, &state.epoch);
            let known_confirmation=request.confirmed_version.as_ref().is_some_and(|version|version.control_epoch==state.epoch && ((Some(version.bundle_revision)==session.offered && Some(&version.bundle_sha256)==session.offered_digest.as_ref()) || (Some(version.bundle_revision)==session.confirmed && Some(&version.bundle_sha256)==session.confirmed_digest.as_ref())));
            let previous = request.confirmed_version.as_ref().filter(|version| version.control_epoch != state.epoch);
            let cached_target = active.filter(|active| {
                previous.is_none()
                    && session.is_unchanged(&request, &active.version, known_confirmation)
                    && verified_active_meta.lock().is_ok_and(|cached| {
                        cached.get(workspace.as_str()).is_some_and(|meta| {
                            meta.allows_unchanged(active, now_ms) && meta.matches_policy(&stamp)
                        })
                    })
                    && active.matches_stamp(&stamp)
            });
            let (target, bundle) = if let Some(active) = cached_target {
                (active.version, None)
            } else {
                let full = async {
                    let publication = context::read_publication(&tx, &schema, &workspace).await?;
                    let context = SnapshotReadContext { stamp, publication };
                    let bundle = bundle::read_active_in(&tx, &schema, &workspace, &key, context)
                        .await?.ok_or_else(|| unavailable("snapshot.bundle.needs_publish"))?;
                    if !bundle.matches_current_dependencies() {
                        return Err(unavailable("snapshot.bundle.dependencies_changed"));
                    }
                    let version = bundle.manifest.version.clone().ok_or_else(|| corrupt("snapshot.bundle.version"))?;
                    Ok((version, bundle))
                }.await;
                let verified = full.as_ref().ok().and_then(|(version, bundle)| {
                    VerifiedActiveMeta::from_verified(bundle, version.clone())
                });
                if let Ok(mut cached) = verified_active_meta.lock() {
                    cached.set(workspace.as_str(), verified);
                }
                let (version, bundle) = full?;
                (version, Some(bundle))
            };
            let unchanged = session.is_unchanged(&request, &target, known_confirmation);
            let recovery=if let Some(previous)=previous {
                let row=tx.query_one(&format!("SELECT previous_control_epoch,recovery_id,recovery_ready FROM \"{schema}\".gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2"),&[&workspace.as_str(),&state.epoch]).await.map_err(database)?;
                if field::<Option<String>>(&row,0)?.as_deref()!=Some(previous.control_epoch.as_str()) || !field::<bool>(&row,2)?{return Err(conflict("snapshot.recovery.unproven"));}
                let recovery_id=field::<Option<String>>(&row,1)?.filter(|id|!id.is_empty()).ok_or_else(||conflict("snapshot.recovery.unproven"))?;
                Some(RecoveryTransition{previous_control_epoch:previous.control_epoch.clone(),next_control_epoch:state.epoch.clone(),recovery_id})
            }else{None};
            if bundle.as_ref().is_some_and(|bundle| !bundle.has_live_material(now_ms)) {
                return Err(unavailable("snapshot.bundle.material_expired"));
            }
            let cleared_before=session.cleared;
            if !session.fresh && let Some(ack)=request.cleared_through.as_ref().filter(|ack|ack.control_epoch==state.epoch){
                if ack.sequence>session.delivered{return Err(conflict("snapshot.deletion.unoffered_ack"));}
                if session.reset.is_none_or(|reset|ack.sequence>=reset){
                    session.cleared=session.cleared.max(ack.sequence);
                    session.reset=None;
                }
            }
            if session.cleared>cleared_before {
                crate::compensation::production::acknowledge_sync(&tx,&pool,crate::compensation::Scope{workspace:workspace.as_str(),control_epoch:&state.epoch},&crate::compensation::Replica{node_id:instance.node_id.clone(),process_epoch:instance.process_epoch.clone()},session.cleared,session.delivered).await.map_err(|_|corrupt("snapshot.deletion.compensation_ack"))?;
            }
            if unchanged && bundle.as_ref().is_some_and(|bundle| !validity_covers(bundle.manifest.write_hmac_key.as_ref().and_then(|key| key.validity.as_ref()), now_ms)) {
                return Err(unavailable("snapshot.bundle.hmac_expired"));
            }
            let page=deletion::page(&tx,&schema,workspace.as_str(),&state,deletion::PageRequest{cursor:request.deletion_cursor.as_ref(),delivered:session.delivered,fresh:session.fresh,force_reset:recovery.is_some() || session.epoch_changed || session.reset.is_some(),page_size}).await?;
            let validity = Validity { issued_at_unix_ms: now_ms, expires_at_unix_ms: expires };
            let configuration = if unchanged {
                Configuration::Unchanged(UnchangedBundle {
                    version: Some(target.clone()),
                    validity: Some(validity),
                })
            } else {
                let mut bundle = bundle.ok_or_else(|| corrupt("snapshot.bundle.version"))?;
                bundle.manifest.validity = Some(validity);
                Configuration::FullBundle(bundle.manifest)
            };
            let mut response = SyncConfigResponse {
                target_version: Some(target.clone()),
                configuration: Some(configuration),
                deletions: Some(page),
                recovery,
            };
            // Only record a delivered watermark for the prefix that will go on the wire.
            let page = fit_deletion_page(&mut response, MAX_CONTROL_RESPONSE_BYTES)?;
            let next=page.next.as_ref().ok_or_else(||corrupt("snapshot.deletion.next"))?.sequence;
            session.delivered=session.delivered.max(next);
            if page.reset_required{session.reset=Some(next);}
            if known_confirmation{let version=request.confirmed_version.as_ref().ok_or_else(||invalid("snapshot.sync.confirmation"))?;session.confirmed=Some(version.bundle_revision);session.confirmed_digest=Some(version.bundle_sha256.clone());}
            let upsert_session = tx
                .prepare_cached(&format!(
                    "INSERT INTO \"{schema}\".gateway_sync_sessions(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch,control_epoch,offered_revision,offered_sha256,confirmed_revision,confirmed_sha256,delivered_through,cleared_through,reset_through,last_contact_at_ms,rejection,rejected_revision,rejected_sha256,rejected_control_epoch) VALUES($1,$2,$3,$4,$5,$6,$7,$8::text::numeric,$9,$10::text::numeric,$11,$12::text::numeric,$13::text::numeric,$14::text::numeric,$15,$16,$17::text::numeric,$18,$19) ON CONFLICT(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch) DO UPDATE SET control_epoch=excluded.control_epoch,offered_revision=excluded.offered_revision,offered_sha256=excluded.offered_sha256,confirmed_revision=excluded.confirmed_revision,confirmed_sha256=excluded.confirmed_sha256,delivered_through=excluded.delivered_through,cleared_through=excluded.cleared_through,reset_through=excluded.reset_through,last_contact_at_ms=greatest(gateway_sync_sessions.last_contact_at_ms,excluded.last_contact_at_ms),rejection=excluded.rejection,rejected_revision=excluded.rejected_revision,rejected_sha256=excluded.rejected_sha256,rejected_control_epoch=excluded.rejected_control_epoch"
                ))
                .await
                .map_err(database)?;
            tx.execute(
                &upsert_session,
                &[
                    &workspace.as_str(),
                    &stored_instance.namespace,
                    &stored_instance.service_account,
                    &stored_instance.pod_name,
                    &stored_instance.pod_uid,
                    &instance.process_epoch,
                    &state.epoch,
                    &target.bundle_revision.to_string(),
                    &target.bundle_sha256,
                    &session.confirmed.map(|v| v.to_string()),
                    &session.confirmed_digest,
                    &session.delivered.to_string(),
                    &session.cleared.to_string(),
                    &session.reset.map(|v| v.to_string()),
                    &revision(last_contact_at_ms)?,
                    &request.rejection_reason,
                    &request
                        .rejected_version
                        .as_ref()
                        .map(|v| v.bundle_revision.to_string()),
                    &request
                        .rejected_version
                        .as_ref()
                        .map(|v| v.bundle_sha256.clone()),
                    &request
                        .rejected_version
                        .as_ref()
                        .map(|v| v.control_epoch.clone()),
                ],
            )
            .await
            .map_err(database)?;
            tx.commit().await.map_err(database)?;
            Ok(Some(response))
        })
    }
}

/// A smaller page must advance the cursor. Never skip a barrier or acknowledge
/// a reset on behalf of the Gateway to make an oversized response fit.
fn fit_deletion_page(
    response: &mut SyncConfigResponse,
    limit: usize,
) -> PortResult<&v1::DeletionPage> {
    while response.encoded_len() > limit {
        let page = response
            .deletions
            .as_mut()
            .ok_or_else(|| corrupt("snapshot.deletion.page"))?;
        if page.reset_required || page.barriers.len() <= 1 {
            return Err(invalid(PgGatewaySnapshots::RESPONSE_TOO_LARGE));
        }
        page.barriers.truncate(page.barriers.len() / 2);
        let next = page
            .next
            .as_mut()
            .ok_or_else(|| corrupt("snapshot.deletion.next"))?;
        next.sequence = page
            .barriers
            .last()
            .ok_or_else(|| corrupt("snapshot.deletion.page"))?
            .sequence;
        page.has_more = true;
    }
    response
        .deletions
        .as_ref()
        .ok_or_else(|| corrupt("snapshot.deletion.page"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_domain::{CanonicalDigest, GatewayPublicationRevision, RevisionSetV1};

    fn lease(issued_at_unix_ms: u64, expires_at_unix_ms: u64) -> Option<Validity> {
        Some(Validity {
            issued_at_unix_ms,
            expires_at_unix_ms,
        })
    }

    fn verified_bundle() -> FrozenGatewayBundle {
        let stamp = SnapshotStamp {
            control_epoch: "epoch".into(),
            configuration: RevisionSetV1 {
                target: 1,
                dependencies: Default::default(),
            },
            material_revision: 3,
            content_capture_enabled: false,
            upstream_capture_enabled: false,
            upstream_capture_limits: Default::default(),
            publication_revision: GatewayPublicationRevision::new(1).unwrap(),
            publication_digest: CanonicalDigest::of_bytes(b"publication"),
            active_bundle_revision: Some(4),
            key_epoch: 2,
            previous_key_epoch: Some(1),
            previous_read_until_ms: Some(70),
        };
        FrozenGatewayBundle {
            manifest: v1::BundleManifest {
                version: Some(v1::BundleVersion {
                    workspace_id: "workspace".into(),
                    control_epoch: stamp.control_epoch.clone(),
                    bundle_revision: stamp.active_bundle_revision.unwrap(),
                    bundle_sha256: vec![1; 32],
                }),
                credentials: vec![v1::CredentialLease {
                    validity: lease(15, 60),
                    ..Default::default()
                }],
                write_hmac_key: Some(v1::HmacKey {
                    validity: lease(20, 80),
                    ..Default::default()
                }),
                previous_read_hmac_key: Some(v1::HmacKey {
                    validity: lease(10, 70),
                    ..Default::default()
                }),
                ..Default::default()
            },
            publication_revision: stamp.publication_revision,
            configuration_digest: CanonicalDigest::of(&stamp.configuration).unwrap(),
            material_revision: stamp.material_revision,
            current_stamp: stamp,
        }
    }

    #[test]
    fn verified_active_cache_requires_the_exact_row_and_stamp() {
        let bundle = verified_bundle();
        let version = bundle.manifest.version.clone().unwrap();
        let meta = || VerifiedActiveMeta::from_verified(&bundle, version.clone()).unwrap();
        let cached = meta();
        let mut fresh = meta().active;
        assert!(cached.allows_unchanged(&fresh, 20));
        assert!(fresh.matches_stamp(&bundle.current_stamp));

        let changes: [fn(&mut ActiveBundleMeta); 8] = [
            |row| row.version.workspace_id = "another".into(),
            |row| row.version.control_epoch = "next-epoch".into(),
            |row| row.version.bundle_revision += 1,
            |row| row.version.bundle_sha256[0] ^= 1,
            |row| row.publication_revision = GatewayPublicationRevision::new(2).unwrap(),
            |row| row.publication_digest = CanonicalDigest::of_bytes(b"new publication"),
            |row| row.configuration_digest = CanonicalDigest::of_bytes(b"new configuration"),
            |row| row.material_revision += 1,
        ];
        for change in changes {
            change(&mut fresh);
            assert!(!cached.allows_unchanged(&fresh, 20));
            fresh = meta().active;
        }

        let mut stamp = bundle.current_stamp.clone();
        stamp.material_revision += 1;
        assert!(!fresh.matches_stamp(&stamp));
        stamp.material_revision -= 1;
        stamp.configuration.target += 1;
        assert!(!fresh.matches_stamp(&stamp));
    }

    #[test]
    fn verified_active_cache_respects_all_material_validity_windows() {
        let mut bundle = verified_bundle();
        let version = bundle.manifest.version.clone().unwrap();
        let cached = VerifiedActiveMeta::from_verified(&bundle, version.clone()).unwrap();
        assert!(!cached.allows_unchanged(&cached.active, 19));
        assert!(cached.allows_unchanged(&cached.active, 20));
        assert!(cached.allows_unchanged(&cached.active, 59));
        assert!(!cached.allows_unchanged(&cached.active, 60));

        bundle.manifest.credentials.clear();
        let cached = VerifiedActiveMeta::from_verified(&bundle, version.clone()).unwrap();
        assert!(cached.allows_unchanged(&cached.active, 69));
        assert!(!cached.allows_unchanged(&cached.active, 70));

        bundle.manifest.previous_read_hmac_key = None;
        let mut cached = VerifiedActiveMeta::from_verified(&bundle, version.clone()).unwrap();
        assert_eq!(cached.material_min_expires_at_ms, 80);
        // Test the HMAC check independently of the shared expiry bound.
        cached.material_min_expires_at_ms = 100;
        assert!(cached.allows_unchanged(&cached.active, 79));
        assert!(!cached.allows_unchanged(&cached.active, 80));
        cached.write_hmac_validity = None;
        assert!(!cached.allows_unchanged(&cached.active, 20));

        bundle.manifest.credentials.push(v1::CredentialLease {
            validity: lease(21, 60),
            ..Default::default()
        });
        assert!(VerifiedActiveMeta::from_verified(&bundle, version).is_none());
    }

    #[test]
    fn sync_budget_counts_full_envelope_and_reserves_metadata() {
        let version = v1::BundleVersion {
            workspace_id: "workspace".into(),
            control_epoch: "a".repeat(32),
            bundle_revision: 128,
            bundle_sha256: vec![1; 32],
        };
        let budget = MAX_CONTROL_RESPONSE_BYTES - SYNC_METADATA_RESERVE;
        let mut full = SyncConfigResponse {
            target_version: Some(version.clone()),
            configuration: Some(Configuration::FullBundle(v1::BundleManifest {
                version: Some(version),
                publication: Some(v1::SnapshotComponent {
                    payload: vec![0; budget],
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        // Use the generated encoder, independently of the publisher's field sizing.
        let excess = full.encoded_len() - budget;
        let Some(Configuration::FullBundle(manifest)) = &mut full.configuration else {
            unreachable!()
        };
        manifest
            .publication
            .as_mut()
            .unwrap()
            .payload
            .truncate(budget - excess);
        PgGatewaySnapshots::check_delivery_size(manifest).unwrap();
        assert_eq!(full.encoded_len(), budget);
        let Some(Configuration::FullBundle(manifest)) = &mut full.configuration else {
            unreachable!()
        };
        manifest.publication.as_mut().unwrap().payload.push(0);
        assert!(manifest.encoded_len() < budget);
        assert_eq!(
            PgGatewaySnapshots::check_delivery_size(manifest)
                .unwrap_err()
                .context,
            PgGatewaySnapshots::RESPONSE_TOO_LARGE
        );
    }

    #[test]
    fn sync_budget_keeps_an_ordered_prefix_and_never_skips_a_barrier() {
        let cursor = |sequence| v1::DeletionCursor {
            control_epoch: "epoch".into(),
            sequence,
        };
        let mut reply = SyncConfigResponse {
            configuration: Some(Configuration::Unchanged(Default::default())),
            deletions: Some(v1::DeletionPage {
                after: Some(cursor(126)),
                next: Some(cursor(130)),
                barriers: (127..=130)
                    .map(|sequence| v1::DeletionBarrier {
                        sequence,
                        session_id: format!("session-{sequence}"),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let limit = reply.encoded_len();
        assert!(!fit_deletion_page(&mut reply, limit).unwrap().has_more);
        let page = fit_deletion_page(&mut reply, limit - 1).unwrap();
        assert_eq!(page.after.as_ref().unwrap().sequence, 126);
        assert_eq!(page.next.as_ref().unwrap().sequence, 128);
        assert_eq!(
            page.barriers.iter().map(|b| b.sequence).collect::<Vec<_>>(),
            [127, 128]
        );
        assert!(page.has_more && !page.reset_required);
        assert!(reply.encoded_len() < limit);
        assert!(fit_deletion_page(&mut reply, 1).is_err());
        assert_eq!(reply.deletions.as_ref().unwrap().barriers[0].sequence, 127);
    }

    #[test]
    fn sync_budget_checks_recovery_and_reset_without_dropping_them() {
        let mut reply = SyncConfigResponse {
            configuration: Some(Configuration::FullBundle(Default::default())),
            deletions: Some(v1::DeletionPage {
                reset_required: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let limit = reply.encoded_len();
        reply.recovery = Some(RecoveryTransition {
            recovery_id: "recovery".into(),
            ..Default::default()
        });
        assert!(fit_deletion_page(&mut reply, limit).is_err());
        assert!(reply.recovery.is_some() && reply.deletions.unwrap().reset_required);
    }
}
