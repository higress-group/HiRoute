//! Trusted optional-stream grants and immutable first-process bindings.
use super::*;
use hiroute_control_protocol::v1::InstanceIdentity;

#[derive(Clone)]
pub struct Tier2HolderGrant {
    pub authorization_id: String,
    pub claim_uid: String,
    pub namespace: String,
    pub service_account: String,
    pub pod_name: String,
    pub pod_uid: String,
    pub channels: Vec<Tier2Channel>,
}

impl PgTier2Store {
    /// Startup policy installation uses the admitted repository's existing
    /// driver; no nested runtime or new database configuration is created.
    pub fn install_holder_grants_blocking(
        &self,
        grants: Vec<Tier2HolderGrant>,
        revoked: Vec<String>,
        replace_managed: bool,
    ) -> Result<(), Error> {
        let store = self.clone();
        self.snapshots
            .control_repository()
            .run(move |_| async move {
                Ok(store
                    .install_grant_policy(&grants, &revoked, replace_managed)
                    .await)
            })
            .map_err(storage)?
    }
    /// Operator-owned policy only. Omitting a grant does not revoke another
    /// replica's authority; revocation IDs are explicit and irreversible.
    pub async fn install_holder_grants(
        &self,
        grants: &[Tier2HolderGrant],
        revoked: &[String],
    ) -> Result<(), Error> {
        self.install_grant_policy(grants, revoked, false).await
    }

    /// The single live WAL authority owner supplies the complete active set.
    /// Static policy uses explicit IDs and does not replace the managed set.
    pub async fn replace_managed_holder_grants(
        &self,
        grants: &[Tier2HolderGrant],
    ) -> Result<(), Error> {
        self.install_grant_policy(grants, &[], true).await
    }

    async fn install_grant_policy(
        &self,
        grants: &[Tier2HolderGrant],
        revoked: &[String],
        replace_managed: bool,
    ) -> Result<(), Error> {
        if replace_managed && !self.managed_capture {
            return Err(Error::Unauthorized);
        }
        let mut db = self.pool.get().await.map_err(storage)?;
        let tx = db.transaction().await.map_err(storage)?;
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(storage)?;
        let schema = &self.pool.config.schema;
        let current=tx.query_opt(&format!("SELECT 1 FROM \"{schema}\".gateway_sync_workspaces w JOIN \"{schema}\".gateway_control_epochs e USING(workspace_id,control_epoch) WHERE w.workspace_id=$1 AND w.control_epoch=$2 AND e.recovery_ready FOR SHARE OF w,e"),&[&self.workspace.as_str(),&self.epoch]).await.map_err(storage)?;
        current.ok_or(Error::Unauthorized)?;
        super::super::ingest::lock(&tx, self.workspace.as_str(), &self.epoch)
            .await
            .map_err(storage)?;
        for id in revoked {
            tx.execute("INSERT INTO observation_tier2_revoked(workspace,control_epoch,authorization_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING", &[&self.workspace.as_str(),&self.epoch,id]).await.map_err(storage)?;
            tx.execute("UPDATE observation_tier2_grant SET revoked=true WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3", &[&self.workspace.as_str(),&self.epoch,id]).await.map_err(storage)?;
        }
        if replace_managed {
            let active_ids: Vec<_> = grants
                .iter()
                .map(|grant| grant.authorization_id.as_str())
                .collect();
            let retired = tx
                .query(
                    "SELECT DISTINCT authorization_id FROM observation_tier2_grant
                     WHERE workspace=$1 AND control_epoch=$2 AND NOT revoked
                       AND authorization_id LIKE 'managed-wal:%'
                       AND NOT (authorization_id = ANY($3::text[]))",
                    &[&self.workspace.as_str(), &self.epoch, &active_ids],
                )
                .await
                .map_err(storage)?;
            for row in retired {
                self.retire_managed_grant(&tx, row.get(0)).await?;
            }
        }
        for grant in grants {
            if self.managed_capture && !replace_managed {
                // Keep old immutable bindings on holder replacement, but
                // withdraw their write authority across management replicas.
                let replaced = tx
                    .query(
                        "SELECT DISTINCT authorization_id FROM observation_tier2_grant
                     WHERE workspace=$1 AND control_epoch=$2 AND NOT revoked
                       AND authorization_id LIKE 'managed-wal:%'
                       AND authorization_id<>$3 AND (claim_uid=$4 OR
                           (namespace=$5 AND pod_name=$6 AND pod_uid=$7))",
                        &[
                            &self.workspace.as_str(),
                            &self.epoch,
                            &grant.authorization_id,
                            &grant.claim_uid,
                            &grant.namespace,
                            &grant.pod_name,
                            &grant.pod_uid,
                        ],
                    )
                    .await
                    .map_err(storage)?;
                for old in replaced {
                    self.retire_managed_grant(&tx, old.get(0)).await?;
                }
            }
            let mut channels = grant
                .channels
                .iter()
                .map(|channel| channel.as_str())
                .collect::<Vec<_>>();
            channels.sort_unstable();
            let digest = CanonicalDigest::of(&(
                &grant.authorization_id,
                &grant.claim_uid,
                &grant.namespace,
                &grant.service_account,
                &grant.pod_name,
                &grant.pod_uid,
                &channels,
            ))
            .map_err(storage)?
            .to_string();
            let conflicts: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_grant WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND grant_digest<>$4)", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id,&digest]).await.map_err(storage)?.get(0);
            if conflicts {
                return Err(Error::Unauthorized);
            }
            for channel in &grant.channels {
                let channel = channel.as_str();
                let revoked: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_revoked WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3)", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id]).await.map_err(storage)?.get(0);
                if revoked {
                    return Err(Error::Unauthorized);
                }
                tx.execute("INSERT INTO observation_tier2_grant(workspace,control_epoch,authorization_id,channel,claim_uid,namespace,service_account,pod_name,pod_uid,grant_digest) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(workspace,control_epoch,authorization_id,channel) DO NOTHING", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id,&channel,&grant.claim_uid,&grant.namespace,&grant.service_account,&grant.pod_name,&grant.pod_uid,&digest]).await.map_err(storage)?;
                let exact: bool = tx.query_one("SELECT NOT revoked AND claim_uid=$5 AND namespace=$6 AND service_account=$7 AND pod_name=$8 AND pod_uid=$9 FROM observation_tier2_grant WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id,&channel,&grant.claim_uid,&grant.namespace,&grant.service_account,&grant.pod_name,&grant.pod_uid]).await.map_err(storage)?.get(0);
                if !exact {
                    return Err(Error::Unauthorized);
                }
            }
        }
        tx.commit().await.map_err(storage)
    }

    async fn retire_managed_grant(&self, tx: &Transaction<'_>, id: &str) -> Result<(), Error> {
        mark_replaced(tx, self.workspace.as_str(), &self.epoch, id, None).await?;
        tx.execute("UPDATE observation_tier2_grant SET revoked=true WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3",
            &[&self.workspace.as_str(), &self.epoch, &id]).await.map_err(storage)?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn bind(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    instance: &InstanceIdentity,
    grant: &Tier2HolderGrant,
    stream: &Tier2TailNotice,
    managed_capture: bool,
) -> Result<(), Error> {
    let channel = stream.channel.as_str();
    let active = tx.query_opt("SELECT 1 FROM observation_tier2_grant WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4 AND claim_uid=$5 AND namespace=$6 AND service_account=$7 AND pod_name=$8 AND pod_uid=$9 AND NOT revoked FOR SHARE", &[&workspace,&epoch,&grant.authorization_id,&channel,&grant.claim_uid,&instance.namespace,&instance.service_account,&instance.pod_name,&instance.pod_uid]).await.map_err(storage)?;
    active.ok_or(Error::Unauthorized)?;
    if managed_capture {
        let previous = tx
            .query_opt(
                "SELECT process_epoch FROM observation_tier2_binding
             WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4",
                &[&workspace, &epoch, &grant.authorization_id, &channel],
            )
            .await
            .map_err(storage)?;
        if let Some(previous) = previous {
            let process: &str = previous.get(0);
            if process != instance.process_epoch {
                mark_replaced(tx, workspace, epoch, &grant.authorization_id, Some(channel)).await?;
                // Keep the old tuple reserved and readable as a retired stream.
                // Only the new process can claim the mount's active slot.
                let retired =
                    CanonicalDigest::of(&(&grant.authorization_id, process)).map_err(storage)?;
                let retired = format!("retired-wal:{retired}");
                let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
                    &workspace,
                    &epoch,
                    &grant.authorization_id,
                    &channel,
                    &retired,
                ];
                tx.execute(
                    "INSERT INTO observation_tier2_grant(workspace,control_epoch,authorization_id,
                        channel,claim_uid,namespace,service_account,pod_name,pod_uid,grant_digest,revoked)
                     SELECT workspace,control_epoch,$5,channel,claim_uid,namespace,service_account,
                        pod_name,pod_uid,grant_digest,true FROM observation_tier2_grant
                     WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4",
                    args,
                ).await.map_err(storage)?;
                tx.execute(
                    "UPDATE observation_tier2_binding SET authorization_id=$5
                     WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4",
                    args,
                ).await.map_err(storage)?;
            }
        }
    }
    tx.execute("INSERT INTO observation_tier2_binding(workspace,control_epoch,authorization_id,channel,process_epoch,producer_id,producer_epoch,stream_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(workspace,control_epoch,authorization_id,channel) DO NOTHING", &[&workspace,&epoch,&grant.authorization_id,&channel,&instance.process_epoch,&stream.producer_id,&stream.producer_epoch,&stream.stream_id]).await.map_err(storage)?;
    require(
        tx,
        workspace,
        epoch,
        instance,
        grant,
        stream.channel,
        &stream.producer_id,
        &stream.producer_epoch,
        &stream.stream_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn require(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    instance: &InstanceIdentity,
    grant: &Tier2HolderGrant,
    channel: Tier2Channel,
    producer_id: &str,
    producer_epoch: &str,
    stream_id: &str,
) -> Result<(), Error> {
    let channel = channel.as_str();
    let row=tx.query_opt("SELECT 1 FROM observation_tier2_binding b JOIN observation_tier2_grant g USING(workspace,control_epoch,authorization_id,channel) WHERE b.workspace=$1 AND b.control_epoch=$2 AND b.authorization_id=$3 AND b.channel=$4 AND b.process_epoch=$5 AND b.producer_id=$6 AND b.producer_epoch=$7 AND b.stream_id=$8 AND g.claim_uid=$9 AND g.namespace=$10 AND g.service_account=$11 AND g.pod_name=$12 AND g.pod_uid=$13 AND NOT g.revoked FOR SHARE OF b,g", &[&workspace,&epoch,&grant.authorization_id,&channel,&instance.process_epoch,&producer_id,&producer_epoch,&stream_id,&grant.claim_uid,&instance.namespace,&instance.service_account,&instance.pod_name,&instance.pod_uid]).await.map_err(storage)?;
    row.ok_or(Error::Unauthorized)?;
    Ok(())
}

async fn mark_replaced(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    authorization_id: &str,
    channel: Option<&str>,
) -> Result<(), Error> {
    let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] =
        &[&workspace, &epoch, &authorization_id, &channel];
    tx.execute(
        "INSERT INTO observation_tier2_stream(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
         SELECT workspace,control_epoch,channel,producer_id,producer_epoch,stream_id
         FROM observation_tier2_binding WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3
           AND ($4::text IS NULL OR channel=$4) ON CONFLICT DO NOTHING", args,
    ).await.map_err(storage)?;
    tx.execute(
        "INSERT INTO observation_tier2_tail(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,cause)
         SELECT workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,$5
         FROM observation_tier2_binding WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3
           AND ($4::text IS NULL OR channel=$4) ON CONFLICT DO NOTHING",
        &[&workspace, &epoch, &authorization_id, &channel, &encode(&Tier2TailCause::ProducerReplaced)?],
    ).await.map_err(storage)?;
    tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace, &epoch]).await.map_err(storage)?;
    Ok(())
}
