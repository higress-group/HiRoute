//! A complete stage population from one PostgreSQL snapshot, without sample paging.
use super::*;
use hiroute_domain::*;
use std::collections::BTreeMap;

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}
impl PgObservationStore {
    pub(super) fn trust_population(
        &self,
        reader: &ObservationReaderContext,
        q: &TrustPopulationQueryV1,
        now: i64,
        lean: bool,
    ) -> Result<TrustPopulationV1, Error> {
        reader.check(now, false, false)?;
        if q.active_revision == 0
            || i64::try_from(q.active_revision).is_err()
            || !identifier(&q.plan_id)
            || q.branch_id.as_ref().is_some_and(|v| !identifier(v))
            || q.revision
                .is_some_and(|v| v == 0 || i64::try_from(v).is_err())
            || q.from_ms.is_some_and(|v| v < 0)
            || q.to_ms.is_some_and(|v| v < 0)
        {
            return Err(Error::InvalidQuery);
        }
        let retained = now
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1)
            .max(0);
        let from = q.from_ms.unwrap_or(retained).max(retained);
        let to = q.to_ms.unwrap_or_else(|| now.saturating_add(1));
        if from >= to {
            return Err(Error::InvalidQuery);
        }
        let reader = reader
            .clone()
            .with_query_deadline(read_deadline(reader).ok_or(Error::ReadTimeout)?);
        let q = q.clone();
        let epoch = self.epoch.clone();
        self.bridge.run(read_deadline(&reader),move|pool|async move{
            let mut db=pool.get_fast().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let revisions=tx.query_opt("SELECT quality_revision,visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&reader.workspace().as_str(),&epoch]).await.map_err(storage)?.map_or((0,0),|r|(r.get::<_,i64>(0),r.get::<_,i64>(1)));
            let query:PlanQualitySamplesQuery=serde_json::from_value(serde_json::json!({"plan_id":q.plan_id,"limit":200,"include_routing_observations":true})).map_err(storage)?;
            let (population,executors)=quality::load(&tx,&reader,&epoch,&query,now).await?;
            // Later-turn evidence uses every retained segment of the session, as the local reader does.
            let sessions=population.values().map(|s|s.sample.session_id.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
            let later=tx.query("SELECT o.session_id,MAX((f->'fact'->>'ordinal')::numeric)::text FROM observation_query_quality_owner o JOIN observation_query_quality_member m USING(workspace,control_epoch,segment_id) JOIN observation_query_request r ON r.workspace=m.workspace AND r.control_epoch=m.control_epoch AND r.request_id=m.request_id CROSS JOIN LATERAL jsonb_array_elements(r.quality::jsonb) f WHERE o.workspace=$1 AND o.control_epoch=$2 AND o.session_id=ANY($3::text[]) AND f->'fact'->>'kind'='agent_turn_finished' AND f->'fact'->>'segment_id'=o.segment_id GROUP BY o.session_id",&[&reader.workspace().as_str(),&epoch,&sessions]).await.map_err(storage)?;
            let mut latest=BTreeMap::new();for row in later{latest.insert(row.get::<_,String>(0),row.try_get::<_,String>(1).map_err(storage)?.parse::<u64>().map_err(storage)?);}
            let rows=if lean {Vec::new()}else{tx.query("SELECT request_id,session_id,plan_revision,started_at_ms,finished_at_ms,accepted_ordinal,billing FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND plan_id=$3 AND session_id=ANY($4::text[]) AND finished_at_ms>=started_at_ms",&[&reader.workspace().as_str(),&epoch,&q.plan_id,&sessions]).await.map_err(storage)?};
            struct Performance{request:String,session:String,revision:u64,start:i64,duration:u64,output:Option<u64>}
            let mut performance=Vec::new();let mut starts=BTreeMap::new();
            for row in rows{reader.check(now,false,false)?;let request:String=row.try_get(0).map_err(storage)?;let start:i64=row.try_get(3).map_err(storage)?;starts.insert(request.clone(),start);let Some(revision)=row.try_get::<_,Option<i64>>(2).map_err(storage)?else{continue};let finished:i64=row.try_get(4).map_err(storage)?;let accepted:Option<i32>=row.try_get(5).map_err(storage)?;let billing:Vec<crate::tier1::BilledAttempt>=decode(&row.try_get::<_,String>(6).map_err(storage)?)?;let output=billing.iter().find(|a|Some(i64::from(a.ordinal))==accepted.map(i64::from)).and_then(|a|a.usage.output);performance.push(Performance{request,session:row.try_get(1).map_err(storage)?,revision:u64::try_from(revision).map_err(storage)?,start,duration:u64::try_from(finished.checked_sub(start).ok_or(Error::Corrupt)?).map_err(storage)?,output});}
            if !lean {
                let anchors=population.values().flat_map(|s|[s.sample.first_request_id.clone(),s.sample.last_request_id.clone()]).flatten().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
                for row in tx.query("SELECT request_id,started_at_ms FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",&[&reader.workspace().as_str(),&epoch,&anchors]).await.map_err(storage)?{starts.insert(row.get(0),row.get(1));}
            }
            let mut stages=Vec::new();
            for stage in population.values(){reader.check(now,false,false)?;let s=&stage.sample;if s.last_at_ms<retained||s.last_at_ms>=now.saturating_add(1)||!((s.plan_revision==q.active_revision)||(s.last_at_ms>=from&&s.last_at_ms<to&&q.revision.is_none_or(|r|r==s.plan_revision)))||q.branch_id.as_ref().is_some_and(|branch|s.executed_branch_id.as_ref().unwrap_or(&s.selected_branch_id)!=branch){continue}
                if stages.len()==50_000{return Err(Error::ScopeTooLarge)}
                let mut sample=s.clone();let mut durations=Vec::new();let mut rates=Vec::new();
                if lean{sample.native_model=None;sample.reasoning_profile_id=None;if let Some(assessment)=&mut sample.assessment{assessment.partial=stage.original_assessment_partial||stage.history.as_ref().is_some_and(|history|stage.assessed_history.as_ref().is_some_and(|assessed|history.request_ids.iter().any(|id|!assessed.request_ids.contains(id))));}}else{
                    let bounds=s.first_request_id.as_ref().and_then(|id|starts.get(id)).zip(s.last_request_id.as_ref().and_then(|id|starts.get(id)));
                    for p in &performance{if p.session!=s.session_id||p.revision!=s.plan_revision||!stage.history.as_ref().map_or_else(||bounds.is_some_and(|(first,last)|p.start>=*first&&p.start<=*last),|h|h.request_ids.contains(&p.request)){continue}durations.push(p.duration);if p.duration>0 && let Some(output)=p.output{rates.push(output as f64*1000.0/p.duration as f64);}}
                }
                stages.push(TrustObservedStageV1{sample,executor:if lean{None}else{executors.get(&s.segment_id).cloned()},has_later_turn:latest.get(&s.session_id).is_some_and(|ordinal|*ordinal>s.last_observed_turn_ordinal),request_durations_ms:durations,output_tokens_per_second:rates});
            }
            stages.sort_by(|a,b|a.sample.last_at_ms.cmp(&b.sample.last_at_ms).then_with(||a.sample.segment_id.cmp(&b.sample.segment_id)));
            let active_stages=stages.iter().filter(|s|s.sample.plan_revision==q.active_revision).cloned().collect();let stages=stages.into_iter().filter(|s|s.sample.last_at_ms>=from&&s.sample.last_at_ms<to&&q.revision.is_none_or(|revision|s.sample.plan_revision==revision)).collect();
            tx.commit().await.map_err(storage)?;
            let visibility=db.query_opt("SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&reader.workspace().as_str(),&epoch]).await.map_err(storage)?.map_or(0,|r|r.get::<_,i64>(0));if visibility!=revisions.1{return Err(Error::StalePreview)}reader.check(now,false,false)?;
            Ok(TrustPopulationV1{active_stages,retained_from_ms:retained,stages,generation:u64::try_from(revisions.0).map_err(storage)?,from_ms:from,to_ms:to})
        })
    }
}
