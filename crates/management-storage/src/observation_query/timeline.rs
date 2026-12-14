//! Routing turns preserve original facts across the operator-authorized read epochs.
use super::*;
use hiroute_domain::*;
use hiroute_observation::query_v2::{ProjectedTimelineRequest, project_committed_timeline};
use hiroute_observation::valuation::ReportedAttemptUsage;
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    visibility: i64,
    generation: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_generation: Option<String>,
    last_at: i64,
    last_id: String,
}

impl PgObservationStore {
    pub(super) fn routing_timeline(
        &self,
        reader: &ObservationReaderContext,
        query: &RoutingTimelineQueryV1,
        now: i64,
    ) -> Result<RoutingTimelinePageV1, Error> {
        reader.check(now, false, false)?;
        if query.session_id.is_empty()
            || query.session_id.len() > 256
            || query.limit == 0
            || query.limit > 200
        {
            return Err(Error::InvalidQuery);
        }
        let reader = reader
            .clone()
            .with_query_deadline(read_deadline(reader).ok_or(Error::ReadTimeout)?);
        let q = query.clone();
        let epoch = self.epoch.clone();
        let authority = self.authority.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(read_deadline(&reader),move|pool|async move{
   let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
   let scope=recovery::ListScope::capture(&*tx,bound.as_ref(),&reader,&epoch).await?;
   let visibility=scope.visibility()?;
   let revisions=tx.query("SELECT coalesce(m.revision,0) FROM unnest($2::text[]) WITH ORDINALITY e(epoch,ord) LEFT JOIN observation_query_meta m ON m.workspace=$1 AND m.control_epoch=e.epoch ORDER BY e.ord",&[&reader.workspace().as_str(),&scope.epochs]).await.map_err(storage)?.iter().map(|row|row.try_get::<_,i64>(0).map_err(storage)).collect::<Result<Vec<_>,_>>()?;
   let generation=*revisions.last().ok_or(Error::Corrupt)?;
   let recovery_generation=scope.recovered().then(||CanonicalDigest::of(&revisions).map(|value|value.to_string()).map_err(storage)).transpose()?;
   let binding=if scope.recovered(){CanonicalDigest::of(&("pg-routing-timeline/recovery-v1",reader.binding()?,&scope.epochs,&scope.visible,&q.session_id,q.limit,q.include_presentation,q.include_decision_failure))}else{CanonicalDigest::of(&("pg-routing-timeline/v1",reader.binding()?,&epoch,&q.session_id,q.limit,q.include_presentation,q.include_decision_failure))}.map_err(storage)?.to_string();
   let cursor=if let Some(token)=&q.after_watermark{let c:Cursor=decode_cursor(&authority,token)?;if c.binding!=binding||c.visibility!=visibility{return Err(Error::StalePreview)}c}else{Cursor{binding,visibility,generation,recovery_generation:recovery_generation.clone(),last_at:i64::MIN,last_id:String::new()}};
   let (last_at,last_id)=if cursor.generation!=generation||cursor.recovery_generation!=recovery_generation{(i64::MIN,String::new())}else{(cursor.last_at,cursor.last_id.clone())};
   let runs=reader.allowed_runs().map(|r|r.iter().cloned().collect::<Vec<_>>());
   let rows=tx.query(include_str!("timeline.sql"),&[&reader.workspace().as_str(),&scope.epochs,&q.session_id,&now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS),&runs]).await.map_err(storage)?;
   let mut projected=Vec::new();let mut bytes=0usize;
   for row in rows {
    if row.try_get::<_,bool>("ambiguous").map_err(storage)?{return Err(Error::Corrupt)}
    let deleted:Option<bool>=row.try_get("deleted").map_err(storage)?;
    if deleted==Some(false){continue}
    reader.check(now,false,false)?;let mut summary:ObservedRequestSummary=decode(&row.try_get::<_,String>(1).map_err(storage)?)?;
    if let Some(body)=row.try_get::<_,Option<String>>(5).map_err(storage)?{let link:RunObservationLink=decode(&body)?;summary.relation_conflicted=row.try_get(6).map_err(storage)?;if !summary.relation_conflicted{summary.run_id=Some(link.run_id);summary.native_turn_id=link.native_turn_id;}}
    let billing:Vec<crate::tier1::BilledAttempt>=decode(&row.try_get::<_,String>(3).map_err(storage)?)?;let value:ObservationValuationSummaryV2=decode(&row.try_get::<_,String>(4).map_err(storage)?)?;
    let mut usage=if billing.is_empty(){ReportedAttemptUsage::default()}else{ReportedAttemptUsage{input:Some(0),output:Some(0),cache_read:Some(0),..Default::default()}};for attempt in &billing {let add=|a:Option<u64>,b:Option<u64>|a.zip(b).and_then(|(a,b)|a.checked_add(b));usage.input=add(usage.input,attempt.usage.input);usage.output=add(usage.output,attempt.usage.output);usage.cache_read=add(usage.cache_read,attempt.usage.cache_read);}
    let raw=row.try_get::<_,Option<String>>(7).map_err(storage)?;
    let mut facts=if let Some(raw)=raw{bytes=bytes.checked_add(raw.len()).ok_or(Error::ScopeTooLarge)?;if bytes>32*1024*1024{return Err(Error::ScopeTooLarge)}decode::<Vec<ExecutionFactEnvelopeV1>>(&raw)?}else{vec![]};
    if deleted==Some(true){for fact in &mut facts{match &mut fact.fact{ExecutionFactV1::BranchAssessmentRecorded{reason,..}=>*reason=None,ExecutionFactV1::StageAssessmentRecorded(assessment)=>assessment.reason=None,_=>{}}}}
    projected.push(ProjectedTimelineRequest{finished_at_ms:row.try_get(2).map_err(storage)?,summary,usage,attempts:billing.into_iter().filter_map(|v|v.valuation).collect(),unknown_attempts:value.unknown_attempt_count.unwrap_or(0),facts,evidence_partial:value.facts_partial});
   }
   let mut turns=project_committed_timeline(&q.session_id,projected,q.include_presentation,q.include_decision_failure)?;reader.check(now,false,false)?;turns.sort_by_key(|t|(t.started_at_ms,t.turn_id.clone()));turns.retain(|t|t.started_at_ms>last_at||(t.started_at_ms==last_at&&t.turn_id>last_id));let complete=turns.len()<=usize::from(q.limit);turns.truncate(usize::from(q.limit));
   let (last_at,last_id)=turns.last().map(|t|(t.started_at_ms,t.turn_id.clone())).unwrap_or((last_at,last_id));
   let page=RoutingTimelinePageV1{turns,watermark:encode_cursor(&authority,&Cursor{binding:cursor.binding,visibility,generation,recovery_generation,last_at,last_id})?,complete};
   tx.commit().await.map_err(storage)?;scope.check(&**db).await?;reader.check(now,false,false)?;Ok(page)
  })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_single_epoch_cursor_bytes_keep_their_private_shape() {
        let original = serde_json::json!({
            "binding":"scope","visibility":2,"generation":3,"last_at":4,"last_id":"turn"
        });
        let cursor: Cursor = serde_json::from_value(original.clone()).unwrap();
        assert!(cursor.recovery_generation.is_none());
        assert_eq!(serde_json::to_value(cursor).unwrap(), original);
    }
}
