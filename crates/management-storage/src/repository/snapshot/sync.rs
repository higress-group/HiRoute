use super::*;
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

async fn session(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    epoch: &str,
    instance: &v1::InstanceIdentity,
) -> PortResult<Session> {
    let row=db.query_opt(&format!("SELECT control_epoch,offered_revision::text,offered_sha256,confirmed_revision::text,confirmed_sha256,delivered_through::text,cleared_through::text,reset_through::text,superseded FROM \"{schema}\".gateway_sync_sessions WHERE workspace_id=$1 AND namespace=$2 AND service_account=$3 AND pod_name=$4 AND pod_uid=$5 AND process_epoch=$6"),&[&workspace,&instance.namespace,&instance.service_account,&instance.pod_name,&instance.pod_uid,&instance.process_epoch]).await.map_err(database)?;
    let Some(row) = row else {
        return Ok(Session {
            fresh: true,
            epoch_changed: false,
            offered: None,
            offered_digest: None,
            confirmed: None,
            confirmed_digest: None,
            delivered: 0,
            cleared: 0,
            reset: None,
        });
    };
    if field::<bool>(&row, 8)? {
        return Err(error(
            hiroute_domain::PortErrorCode::PermissionDenied,
            "snapshot.instance.superseded",
        ));
    }
    if field::<String>(&row, 0)? != epoch {
        return Ok(Session {
            fresh: true,
            epoch_changed: true,
            offered: None,
            offered_digest: None,
            confirmed: None,
            confirmed_digest: None,
            delivered: 0,
            cleared: 0,
            reset: None,
        });
    }
    Ok(Session {
        fresh: false,
        epoch_changed: false,
        offered: field::<Option<String>>(&row, 1)?.map(number).transpose()?,
        offered_digest: field(&row, 2)?,
        confirmed: field::<Option<String>>(&row, 3)?.map(number).transpose()?,
        confirmed_digest: field(&row, 4)?,
        delivered: number(field(&row, 5)?)?,
        cleared: number(field(&row, 6)?)?,
        reset: field::<Option<String>>(&row, 7)?.map(number).transpose()?,
    })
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
    /// and the exact active complete bundle. ACKs are scoped to this reviewed UID
    /// and process epoch, never inherited from a previous process's WAL volume.
    pub fn sync_reply(
        &self,
        request: &SyncConfigRequest,
        verified_pod_uid: &str,
        now_ms: u64,
        manifest_ttl_ms: u64,
        page_size: u32,
    ) -> PortResult<SyncConfigResponse> {
        let instance = request
            .instance
            .as_ref()
            .ok_or_else(|| invalid("snapshot.instance.missing"))?;
        if request.workspace_id != self.workspace().as_str() || verified_pod_uid != instance.pod_uid
        {
            return Err(error(
                hiroute_domain::PortErrorCode::PermissionDenied,
                "snapshot.instance.scope",
            ));
        }
        if [
            &instance.namespace,
            &instance.service_account,
            &instance.pod_name,
            &instance.pod_uid,
            &instance.process_epoch,
        ]
        .into_iter()
        .any(|v| v.is_empty() || v.chars().any(char::is_control))
            || manifest_ttl_ms == 0
            || page_size == 0
        {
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
        let request = request.clone();
        let instance = instance.clone();
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        let repository = self.repository.clone();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;let tx=client.build_transaction().isolation_level(tokio_postgres::IsolationLevel::ReadCommitted).start().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,workspace.as_str()).await?;
            // Retire replaced processes and reject delayed confirmations under the same
            // workspace transaction as the offer, confirmation and deletion progress.
            let last_contact_at_ms=repository.fence_sync_instance(&tx,&instance,request.confirmed_version.as_ref()).await?;
            let context=context::read(&tx,&schema,&workspace,&key).await?;
            let state=state::read(&tx,&schema,workspace.as_str(),&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            let mut bundle=bundle::read_active_in(&tx,&schema,&workspace,&key,context).await?.ok_or_else(||unavailable("snapshot.bundle.needs_publish"))?;
            if !bundle.matches_current_dependencies(){return Err(unavailable("snapshot.bundle.dependencies_changed"));}
            let target=bundle.manifest.version.clone().ok_or_else(||corrupt("snapshot.bundle.version"))?;
            let mut session=session(&tx,&schema,workspace.as_str(),&state.epoch,&instance).await?;
            let known_confirmation=request.confirmed_version.as_ref().is_some_and(|version|version.control_epoch==state.epoch && ((Some(version.bundle_revision)==session.offered && Some(&version.bundle_sha256)==session.offered_digest.as_ref()) || (Some(version.bundle_revision)==session.confirmed && Some(&version.bundle_sha256)==session.confirmed_digest.as_ref())));
            let unchanged=!session.fresh && known_confirmation && request.confirmed_version.as_ref().is_some_and(|version|same_version(version,&target)) && request.rejected_version.as_ref().is_none_or(|version|!same_version(version,&target));
            let recovery=if let Some(previous)=request.confirmed_version.as_ref().filter(|version|version.control_epoch!=state.epoch){
                let row=tx.query_one(&format!("SELECT previous_control_epoch,recovery_id,recovery_ready FROM \"{schema}\".gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2"),&[&workspace.as_str(),&state.epoch]).await.map_err(database)?;
                if field::<Option<String>>(&row,0)?.as_deref()!=Some(previous.control_epoch.as_str()) || !field::<bool>(&row,2)?{return Err(conflict("snapshot.recovery.unproven"));}
                let recovery_id=field::<Option<String>>(&row,1)?.filter(|id|!id.is_empty()).ok_or_else(||conflict("snapshot.recovery.unproven"))?;
                Some(RecoveryTransition{previous_control_epoch:previous.control_epoch.clone(),next_control_epoch:state.epoch.clone(),recovery_id})
            }else{None};
            if !bundle.has_live_material(now_ms){return Err(unavailable("snapshot.bundle.material_expired"));}
            let cleared_before=session.cleared;
            if !session.fresh && let Some(ack)=request.cleared_through.as_ref().filter(|ack|ack.control_epoch==state.epoch){
                if ack.sequence>session.delivered{return Err(conflict("snapshot.deletion.unoffered_ack"));}
                if session.reset.is_none_or(|reset|ack.sequence>=reset){
                    session.cleared=session.cleared.max(ack.sequence);
                    session.reset=None;
                }
            }
            if session.cleared>cleared_before {
                crate::compensation::production::acknowledge_sync(&tx,&schema,crate::compensation::Scope{workspace:workspace.as_str(),control_epoch:&state.epoch},&crate::compensation::Replica{pod_uid:instance.pod_uid.clone(),process_epoch:instance.process_epoch.clone()},session.cleared,session.delivered).await.map_err(|_|corrupt("snapshot.deletion.compensation_ack"))?;
            }
            if unchanged && bundle.manifest.write_hmac_key.as_ref().and_then(|key|key.validity.as_ref()).is_none_or(|validity|now_ms<validity.issued_at_unix_ms || now_ms>=validity.expires_at_unix_ms){return Err(unavailable("snapshot.bundle.hmac_expired"));}
            let page=deletion::page(&tx,&schema,workspace.as_str(),&state,deletion::PageRequest{cursor:request.deletion_cursor.as_ref(),delivered:session.delivered,fresh:session.fresh,force_reset:recovery.is_some() || session.epoch_changed || session.reset.is_some(),page_size}).await?;
            let validity = Validity { issued_at_unix_ms: now_ms, expires_at_unix_ms: expires };
            let configuration = if unchanged {
                Configuration::Unchanged(UnchangedBundle {
                    version: Some(target.clone()),
                    validity: Some(validity),
                })
            } else {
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
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_sync_sessions(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch,control_epoch,offered_revision,offered_sha256,confirmed_revision,confirmed_sha256,delivered_through,cleared_through,reset_through,last_contact_at_ms,rejection,rejected_revision,rejected_sha256,rejected_control_epoch) VALUES($1,$2,$3,$4,$5,$6,$7,$8::text::numeric,$9,$10::text::numeric,$11,$12::text::numeric,$13::text::numeric,$14::text::numeric,$15,$16,$17::text::numeric,$18,$19) ON CONFLICT(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch) DO UPDATE SET control_epoch=excluded.control_epoch,offered_revision=excluded.offered_revision,offered_sha256=excluded.offered_sha256,confirmed_revision=excluded.confirmed_revision,confirmed_sha256=excluded.confirmed_sha256,delivered_through=excluded.delivered_through,cleared_through=excluded.cleared_through,reset_through=excluded.reset_through,last_contact_at_ms=greatest(gateway_sync_sessions.last_contact_at_ms,excluded.last_contact_at_ms),rejection=excluded.rejection,rejected_revision=excluded.rejected_revision,rejected_sha256=excluded.rejected_sha256,rejected_control_epoch=excluded.rejected_control_epoch"),&[&workspace.as_str(),&instance.namespace,&instance.service_account,&instance.pod_name,&instance.pod_uid,&instance.process_epoch,&state.epoch,&target.bundle_revision.to_string(),&target.bundle_sha256,&session.confirmed.map(|v|v.to_string()),&session.confirmed_digest,&session.delivered.to_string(),&session.cleared.to_string(),&session.reset.map(|v|v.to_string()),&revision(last_contact_at_ms)?,&request.rejection_reason,&request.rejected_version.as_ref().map(|v|v.bundle_revision.to_string()),&request.rejected_version.as_ref().map(|v|v.bundle_sha256.clone()),&request.rejected_version.as_ref().map(|v|v.control_epoch.clone())]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;
            Ok(response)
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
