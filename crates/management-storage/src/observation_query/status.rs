use super::*;
use hiroute_control_protocol::v1::UsageRecord;
use hiroute_domain::*;
use prost::Message;
impl PgObservationStore {
    pub(super) fn status(&self, workspace: &WorkspaceId) -> Result<ObservationStatusV1, Error> {
        let ws = workspace.clone();
        let epoch = self.epoch.clone();
        self.bridge.run(None,move|pool|async move{
   let mut db=pool.get_fast().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
   let revision=tx.query_opt("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&ws.as_str(),&epoch]).await.map_err(storage)?.map(|r|r.try_get::<_,i64>(0).map_err(storage)).transpose()?.unwrap_or(0);
   let rows=tx.query("SELECT s.through_sequence::text,p.sequence::text,p.record FROM tier1_stream s CROSS JOIN LATERAL(SELECT e.sequence,e.record FROM tier1_event e WHERE e.stream_id=s.id AND e.sequence>s.through_sequence ORDER BY e.sequence LIMIT 1)p WHERE s.workspace=$1 AND s.control_epoch=$2 ORDER BY s.id LIMIT 201",&[&ws.as_str(),&epoch]).await.map_err(storage)?;
   let mut gaps=Vec::new();let mut truncated=rows.len()>200;
   for row in rows.iter().take(200){
    let through:u64=row.try_get::<_,String>(0).map_err(storage)?.parse().map_err(storage)?;let pending:u64=row.try_get::<_,String>(1).map_err(storage)?.parse().map_err(storage)?;
    let bytes:Vec<u8>=row.try_get(2).map_err(storage)?;
    let fact=UsageRecord::decode(bytes.as_slice()).ok().and_then(|record|hiroute_integrations::gateway::project_execution_payload(&record.envelope).ok());
    if let Some(fact)=fact{gaps.push(ObservationGapV1{channel:ObservationChannel::Fact,stream:fact.producer.stream,first_sequence:through.saturating_add(1),last_sequence:pending.saturating_sub(1),known_loss:false,reason:Some("pending_report_prefix".into()),session_id:None});}else{truncated=true;}
   }
   let content_gaps=tx.query("SELECT producer_id,producer_epoch,stream_id,first_sequence::text,last_sequence::text,known_loss,reason,session_id FROM observation_tier2_gap WHERE workspace=$1 AND control_epoch=$2 AND channel='conversation_content' ORDER BY producer_id,producer_epoch,stream_id,first_sequence LIMIT 201",&[&ws.as_str(),&epoch]).await.map_err(storage)?;
   let content_partial=!content_gaps.is_empty();
   for row in content_gaps.iter().take(200) {
    if gaps.len()>=200{truncated=true;break}
    let stream:ObservationStreamV1=serde_json::from_value(serde_json::json!({"producer_id":row.get::<_,String>(0),"producer_epoch":row.get::<_,String>(1),"stream_id":row.get::<_,String>(2)})).map_err(storage)?;
    gaps.push(ObservationGapV1{channel:ObservationChannel::Content,stream,first_sequence:row.get::<_,String>(3).parse().map_err(storage)?,last_sequence:row.get::<_,String>(4).parse().map_err(storage)?,known_loss:row.get(5),reason:Some(row.get(6)),session_id:row.get::<_,Option<String>>(7).map(SessionId::parse).transpose().map_err(storage)?});
   }
   truncated|=content_gaps.len()>200;
   let bytes:i64=tx.query_one("SELECT COALESCE(sum(octet_length(e.record)),0)::bigint FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2",&[&ws.as_str(),&epoch]).await.map_err(storage)?.try_get(0).map_err(storage)?;
   let bodies:i64=tx.query_one("SELECT COALESCE(sum(octet_length(body)),0)::bigint FROM observation_query_content_chunk WHERE workspace=$1 AND control_epoch=$2",&[&ws.as_str(),&epoch]).await.map_err(storage)?.try_get(0).map_err(storage)?;
   let staged:i64=tx.query_opt("SELECT retained_bytes FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2",&[&ws.as_str(),&epoch]).await.map_err(storage)?.map_or(0,|row|row.get(0));
   Ok(ObservationStatusV1{retention:RetentionPolicyV1::default(),store_revision:u64::try_from(revision).map_err(storage)?,facts_completeness:if !rows.is_empty(){FactsCompleteness::Unknown}else{FactsCompleteness::Complete},content_completeness:if content_partial{ContentCompleteness::Partial}else{ContentCompleteness::Unknown},completeness_scope:ObservationCompletenessScope::GatewayVisible,gaps,gaps_truncated:truncated,activity_bytes:u64::try_from(bytes).map_err(storage)?,content_bytes:u64::try_from(bodies.checked_add(staged).ok_or(Error::Corrupt)?).map_err(storage)?,production_exporter:"not_installed".into()})
  })
    }
}
