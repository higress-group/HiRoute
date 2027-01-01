//! Trusted optional-stream grants and immutable first-process bindings.
use super::*;
use hiroute_control_protocol::v1::InstanceIdentity;

#[derive(Clone)]
pub struct Tier2HolderGrant {
    pub authorization_id: String,
    pub node_id: String,
    pub channels: Vec<Tier2Channel>,
}

impl PgTier2Store {
    /// Materialize a holder grant from the certificate-authenticated node.
    /// The verified node ID is the durable authorization boundary.
    pub async fn ensure_direct_holder_grant(
        &self,
        instance: &InstanceIdentity,
        channel: Tier2Channel,
    ) -> Result<Tier2HolderGrant, Error> {
        crate::node_identity::StoredNodeIdentity::new(instance).ok_or(Error::Unauthorized)?;
        let digest = CanonicalDigest::of(&(
            &self.workspace,
            &self.epoch,
            &instance.node_id,
            channel.as_str(),
        ))
        .map_err(storage)?;
        let grant = Tier2HolderGrant {
            authorization_id: format!("direct:{digest}"),
            node_id: instance.node_id.clone(),
            channels: vec![channel],
        };
        self.install_holder_grants(std::slice::from_ref(&grant))
            .await?;
        Ok(grant)
    }

    /// Persist active holder grants idempotently without disturbing other replicas.
    pub async fn install_holder_grants(&self, grants: &[Tier2HolderGrant]) -> Result<(), Error> {
        let mut db = self.pool.get().await.map_err(storage)?;
        let tx = db.transaction().await.map_err(storage)?;
        let schema = &self.pool.config.schema;
        let current=tx.query_opt(&format!("SELECT 1 FROM \"{schema}\".gateway_sync_workspaces w JOIN \"{schema}\".gateway_control_epochs e USING(workspace_id,control_epoch) WHERE w.workspace_id=$1 AND w.control_epoch=$2 AND e.recovery_ready FOR SHARE OF w,e"),&[&self.workspace.as_str(),&self.epoch]).await.map_err(storage)?;
        current.ok_or(Error::Unauthorized)?;
        super::super::ingest::lock(&tx, self.workspace.as_str(), &self.epoch)
            .await
            .map_err(storage)?;
        for grant in grants {
            if !crate::node_identity::valid_node_id(&grant.node_id) {
                return Err(Error::Unauthorized);
            }
            let mut channels = grant
                .channels
                .iter()
                .map(|channel| channel.as_str())
                .collect::<Vec<_>>();
            channels.sort_unstable();
            let digest = CanonicalDigest::of(&(&grant.authorization_id, &grant.node_id, &channels))
                .map_err(storage)?
                .to_string();
            let conflicts: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_grant WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND grant_digest<>$4)", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id,&digest]).await.map_err(storage)?.get(0);
            if conflicts {
                return Err(Error::Unauthorized);
            }
            for channel in &grant.channels {
                let channel = channel.as_str();
                tx.execute("INSERT INTO observation_tier2_grant(workspace,control_epoch,authorization_id,channel,namespace,service_account,pod_name,pod_uid,grant_digest) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT(workspace,control_epoch,authorization_id,channel) DO NOTHING", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id,&channel,&crate::node_identity::NODE_NAMESPACE,&crate::node_identity::NODE_ACCOUNT,&grant.node_id,&grant.node_id,&digest]).await.map_err(storage)?;
                let exact: bool = tx.query_one("SELECT NOT revoked AND namespace=$5 AND service_account=$6 AND pod_name=$7 AND pod_uid=$8 FROM observation_tier2_grant WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4", &[&self.workspace.as_str(),&self.epoch,&grant.authorization_id,&channel,&crate::node_identity::NODE_NAMESPACE,&crate::node_identity::NODE_ACCOUNT,&grant.node_id,&grant.node_id]).await.map_err(storage)?.get(0);
                if !exact {
                    return Err(Error::Unauthorized);
                }
            }
        }
        tx.commit().await.map_err(storage)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn bind(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    instance: &InstanceIdentity,
    grant: &Tier2HolderGrant,
    stream: &Tier2TailNotice,
    managed_capture: bool,
) -> Result<(), Error> {
    let stored_instance =
        crate::node_identity::StoredNodeIdentity::new(instance).ok_or(Error::Unauthorized)?;
    let channel = stream.channel.as_str();
    let active = tx.query_opt("SELECT 1 FROM observation_tier2_grant WHERE workspace=$1 AND control_epoch=$2 AND authorization_id=$3 AND channel=$4 AND namespace=$5 AND service_account=$6 AND pod_name=$7 AND pod_uid=$8 AND NOT revoked FOR SHARE", &[&workspace,&epoch,&grant.authorization_id,&channel,&stored_instance.namespace,&stored_instance.service_account,&stored_instance.pod_name,&stored_instance.pod_uid]).await.map_err(storage)?;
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
                // Only the new process can claim the workload's active slot.
                let retired =
                    CanonicalDigest::of(&(&grant.authorization_id, process)).map_err(storage)?;
                let retired = format!("retired-direct:{retired}");
                let args: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
                    &workspace,
                    &epoch,
                    &grant.authorization_id,
                    &channel,
                    &retired,
                ];
                tx.execute(
                    "INSERT INTO observation_tier2_grant(workspace,control_epoch,authorization_id,
                        channel,namespace,service_account,pod_name,pod_uid,grant_digest,revoked)
                     SELECT workspace,control_epoch,$5,channel,namespace,service_account,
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
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    instance: &InstanceIdentity,
    grant: &Tier2HolderGrant,
    channel: Tier2Channel,
    producer_id: &str,
    producer_epoch: &str,
    stream_id: &str,
) -> Result<(), Error> {
    let stored_instance =
        crate::node_identity::StoredNodeIdentity::new(instance).ok_or(Error::Unauthorized)?;
    let channel = channel.as_str();
    let stmt = tx
        .prepare_cached(
            "SELECT 1 FROM observation_tier2_binding b JOIN observation_tier2_grant g USING(workspace,control_epoch,authorization_id,channel) WHERE b.workspace=$1 AND b.control_epoch=$2 AND b.authorization_id=$3 AND b.channel=$4 AND b.process_epoch=$5 AND b.producer_id=$6 AND b.producer_epoch=$7 AND b.stream_id=$8 AND g.namespace=$9 AND g.service_account=$10 AND g.pod_name=$11 AND g.pod_uid=$12 AND NOT g.revoked FOR SHARE OF b,g",
        )
        .await
        .map_err(storage)?;
    let row = tx
        .query_opt(
            &stmt,
            &[
                &workspace,
                &epoch,
                &grant.authorization_id,
                &channel,
                &instance.process_epoch,
                &producer_id,
                &producer_epoch,
                &stream_id,
                &stored_instance.namespace,
                &stored_instance.service_account,
                &stored_instance.pod_name,
                &stored_instance.pod_uid,
            ],
        )
        .await
        .map_err(storage)?;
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
