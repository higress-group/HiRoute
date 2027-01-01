//! Validate the existing committed process session before optional stream use.
use super::*;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};

impl PgTier2Store {
    pub async fn announce(
        &self,
        instance: &InstanceIdentity,
        anchor: &BundleVersion,
        streams: &[Tier2TailNotice],
        grants: &[Option<Tier2HolderGrant>],
        uncertain_tail: bool,
        deadline: Instant,
    ) -> Result<(), Error> {
        tokio::time::timeout_at(deadline.into(), async {
            if anchor.workspace_id != self.workspace.as_str() || anchor.control_epoch != self.epoch || anchor.bundle_revision == 0 || anchor.bundle_sha256.len() != 32 { return Err(Error::Unauthorized); }
            let mut db = self.pool.get().await.map_err(storage)?;
            let tx = db.transaction().await.map_err(storage)?;
            super::receive::admit_source(&tx, &self.pool.config.schema, self.workspace.as_str(), &self.epoch, anchor).await?;
            require_session(&tx, &self.pool.config.schema, self.workspace.as_str(), &self.epoch, instance).await?;
            super::super::ingest::lock(&tx, self.workspace.as_str(), &self.epoch).await.map_err(storage)?;
            if grants.len() != streams.len() || (self.managed_capture && grants.iter().any(Option::is_none)) {
                return Err(Error::Unauthorized);
            }
            for (stream, grant) in streams.iter().zip(grants) {
                if let Some(grant) = grant {
                    super::registration::bind(&tx,self.workspace.as_str(),&self.epoch,instance,grant,stream,self.managed_capture).await?;
                }
            }
            if uncertain_tail {
                for stream in streams {
                    tx.execute("INSERT INTO observation_tier2_stream(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING", &[&self.workspace.as_str(),&self.epoch,&stream.channel.as_str(),&stream.producer_id,&stream.producer_epoch,&stream.stream_id]).await.map_err(storage)?;
                    tx.execute("INSERT INTO observation_tier2_tail(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,cause) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING", &[&self.workspace.as_str(),&self.epoch,&stream.channel.as_str(),&stream.producer_id,&stream.producer_epoch,&stream.stream_id,&encode(&stream.cause)?]).await.map_err(storage)?;
                }
            }
            tx.commit().await.map_err(storage)
        }).await.map_err(|_| Error::ReadTimeout)?
    }
}

pub(in crate::observation_query) async fn require_session(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    epoch: &str,
    instance: &InstanceIdentity,
) -> Result<(), Error> {
    let instance =
        crate::node_identity::StoredNodeIdentity::new(instance).ok_or(Error::Unauthorized)?;
    let stmt = tx
        .prepare_cached(&format!(
            "SELECT 1 FROM \"{schema}\".gateway_sync_sessions s WHERE s.workspace_id=$1 AND s.control_epoch=$2 AND s.namespace=$3 AND s.service_account=$4 AND s.pod_name=$5 AND s.pod_uid=$6 AND s.process_epoch=$7 AND NOT s.superseded AND s.reset_through IS NULL AND s.offered_revision IS NOT NULL FOR SHARE OF s"
        ))
        .await
        .map_err(storage)?;
    let row = tx
        .query_opt(
            &stmt,
            &[
                &workspace,
                &epoch,
                &instance.namespace,
                &instance.service_account,
                &instance.pod_name,
                &instance.pod_uid,
                &instance.process_epoch,
            ],
        )
        .await
        .map_err(storage)?;
    row.ok_or(Error::Unauthorized)?;
    Ok(())
}
