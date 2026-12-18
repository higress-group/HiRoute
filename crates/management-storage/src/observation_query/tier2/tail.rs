//! An operator/producer can disclose unavailable volatile evidence without
//! manufacturing a measurable range or borrowing a later bundle identity.
use super::*;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2TailNotice {
    pub channel: Tier2Channel,
    pub producer_id: String,
    pub producer_epoch: String,
    pub stream_id: String,
    pub cause: Tier2TailCause,
}
impl PgTier2Store {
    /// The authenticated adapter must authorize the original producer tuple.
    /// This notice has no received/lost count, no sequence ACK and no body.
    pub async fn note_uncertain_tail(
        &self,
        notice: &Tier2TailNotice,
        deadline: Instant,
    ) -> Result<(), Error> {
        if self.managed_capture {
            return Err(Error::Unauthorized);
        }
        let _:ObservationStreamV1=serde_json::from_value(serde_json::json!({"producer_id":notice.producer_id,"producer_epoch":notice.producer_epoch,"stream_id":notice.stream_id})).map_err(|_|Error::InvalidQuery)?;
        tokio::time::timeout_at(deadline.into(),async {
            let mut db=self.pool.get().await.map_err(storage)?;let tx=db.transaction().await.map_err(storage)?;
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(storage)?;
            let row=tx.query_one(&format!("SELECT w.control_epoch,e.recovery_ready FROM \"{}\".gateway_sync_workspaces w JOIN \"{}\".gateway_control_epochs e ON e.workspace_id=w.workspace_id AND e.control_epoch=w.control_epoch WHERE w.workspace_id=$1 FOR SHARE OF w,e",self.pool.config.schema,self.pool.config.schema),&[&self.workspace.as_str()]).await.map_err(storage)?;
            if row.get::<_,String>(0)!=self.epoch||!row.get::<_,bool>(1){return Err(Error::Unauthorized)}
            super::super::ingest::lock(&tx,self.workspace.as_str(),&self.epoch).await.map_err(storage)?;
            let cause=encode(&notice.cause)?;
            tx.execute("INSERT INTO observation_tier2_stream(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",&[&self.workspace.as_str(),&self.epoch,&notice.channel.as_str(),&notice.producer_id,&notice.producer_epoch,&notice.stream_id]).await.map_err(storage)?;
            let changed=tx.execute("INSERT INTO observation_tier2_tail(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,cause) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",&[&self.workspace.as_str(),&self.epoch,&notice.channel.as_str(),&notice.producer_id,&notice.producer_epoch,&notice.stream_id,&cause]).await.map_err(storage)?;
            if changed>0{tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&self.workspace.as_str(),&self.epoch]).await.map_err(storage)?;}
            tx.commit().await.map_err(storage)
        }).await.map_err(|_|Error::ReadTimeout)?
    }
}
