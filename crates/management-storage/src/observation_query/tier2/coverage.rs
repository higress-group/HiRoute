//! Coverage counts only received records and explicit producer loss. Missing
//! sequence ranges and an uncertain tail never become measured lost records.
use super::*;
use tokio_postgres::types::ToSql;

pub(super) struct StreamKey {
    pub workspace: String,
    pub epoch: String,
    pub channel: String,
    pub producer_id: String,
    pub producer_epoch: String,
    pub stream_id: String,
}
impl StreamKey {
    pub fn new(store: &PgTier2Store, r: &Tier2Record) -> Self {
        let s = r.stream();
        Self {
            workspace: store.workspace.to_string(),
            epoch: store.epoch.clone(),
            channel: r.channel().as_str().into(),
            producer_id: s.producer_id.to_string(),
            producer_epoch: s.producer_epoch.to_string(),
            stream_id: s.stream_id.to_string(),
        }
    }
    pub fn params(&self) -> [&(dyn ToSql + Sync); 6] {
        [
            &self.workspace,
            &self.epoch,
            &self.channel,
            &self.producer_id,
            &self.producer_epoch,
            &self.stream_id,
        ]
    }
}

const MATCH: &str = "workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4 AND producer_epoch=$5 AND stream_id=$6";

#[allow(clippy::too_many_arguments)] // Exact range, attribution and reason share one write fence.
pub(super) async fn add_gap(
    tx: &Transaction<'_>,
    key: &StreamKey,
    first: u64,
    last: u64,
    known: bool,
    session: Option<&str>,
    reason: &str,
) -> Result<(), Error> {
    if first == 0 || first > last {
        return Err(Error::InvalidQuery);
    }
    // Remove the overlapping unknown pieces before publishing an exact known
    // loss. This never upgrades the unreported rest of an unknown interval.
    if known {
        let lo = first.to_string();
        let hi = last.to_string();
        let mut p = key.params().to_vec();
        p.extend([&lo as &(dyn ToSql + Sync), &hi]);
        let rows=tx.query(&format!("DELETE FROM observation_tier2_gap WHERE {MATCH} AND NOT known_loss AND first_sequence<=$8::text::numeric AND last_sequence>=$7::text::numeric RETURNING first_sequence::text,last_sequence::text,session_id,reason"),&p).await.map_err(storage)?;
        for row in rows {
            let a = numeric(&row.get::<_, String>(0))?;
            let b = numeric(&row.get::<_, String>(1))?;
            let s: Option<String> = row.get(2);
            let why: String = row.get(3);
            if a < first {
                insert_gap(tx, key, a, first - 1, false, s.as_deref(), &why).await?;
            }
            if b > last {
                insert_gap(tx, key, last + 1, b, false, s.as_deref(), &why).await?;
            }
        }
    }
    // Existing declarations retain their own reason/session. Subtract them
    // before adding new coverage; never relabel another session's interval.
    let lo = first.to_string();
    let hi = last.to_string();
    let mut p = key.params().to_vec();
    p.extend([&lo as &(dyn ToSql + Sync), &hi]);
    let existing=tx.query(&format!("SELECT first_sequence::text,last_sequence::text FROM observation_tier2_gap WHERE {MATCH} AND first_sequence<=$8::text::numeric AND last_sequence>=$7::text::numeric ORDER BY first_sequence"),&p).await.map_err(storage)?;
    let mut uncovered = vec![(first, last)];
    for row in existing {
        uncovered = subtract(
            uncovered,
            numeric(&row.get::<_, String>(0))?,
            numeric(&row.get::<_, String>(1))?,
        );
    }
    for (a, b) in uncovered {
        merge_gap(tx, key, a, b, known, session, reason).await?;
    }
    if known && key.channel == "conversation_content" {
        let rows=tx.query("UPDATE observation_tier2_capture SET partial=true WHERE workspace=$1 AND control_epoch=$2 AND producer_id=$3 AND producer_epoch=$4 AND stream_id=$5 AND begin_sequence<=$7::text::numeric AND (terminal_sequence IS NULL OR terminal_sequence>=$6::text::numeric) RETURNING request_id",&[&key.workspace,&key.epoch,&key.producer_id,&key.producer_epoch,&key.stream_id,&first.to_string(),&last.to_string()]).await.map_err(storage)?;
        let requests = rows
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<std::collections::BTreeSet<_>>();
        for request in requests {
            super::super::content_state::request(tx, &key.workspace, &key.epoch, &request).await?;
        }
    }
    Ok(())
}
fn subtract(ranges: Vec<(u64, u64)>, first: u64, last: u64) -> Vec<(u64, u64)> {
    ranges
        .into_iter()
        .flat_map(|(a, b)| {
            let mut out = Vec::new();
            if last < a || first > b {
                out.push((a, b));
            } else {
                if a < first {
                    out.push((a, first - 1));
                }
                if last < b {
                    out.push((last + 1, b));
                }
            }
            out
        })
        .collect()
}

async fn merge_gap(
    tx: &Transaction<'_>,
    key: &StreamKey,
    first: u64,
    last: u64,
    known: bool,
    session: Option<&str>,
    reason: &str,
) -> Result<(), Error> {
    let lo = first.saturating_sub(1).to_string();
    let hi = last.saturating_add(1).to_string();
    let mut p = key.params().to_vec();
    p.extend([&lo as &(dyn ToSql + Sync), &hi, &known, &session, &reason]);
    let rows=tx.query(&format!("DELETE FROM observation_tier2_gap WHERE {MATCH} AND known_loss=$9 AND session_id IS NOT DISTINCT FROM $10::text AND reason=$11 AND first_sequence<=$8::text::numeric AND last_sequence>=$7::text::numeric RETURNING first_sequence::text,last_sequence::text"),&p).await.map_err(storage)?;
    let (mut a, mut b) = (first, last);
    for row in rows {
        a = a.min(numeric(&row.get::<_, String>(0))?);
        b = b.max(numeric(&row.get::<_, String>(1))?);
    }
    insert_gap(tx, key, a, b, known, session, reason).await
}
async fn insert_gap(
    tx: &Transaction<'_>,
    key: &StreamKey,
    first: u64,
    last: u64,
    known: bool,
    session: Option<&str>,
    reason: &str,
) -> Result<(), Error> {
    let a = first.to_string();
    let b = last.to_string();
    let mut p = key.params().to_vec();
    p.extend([&a as &(dyn ToSql + Sync), &b, &known, &session, &reason]);
    tx.execute("INSERT INTO observation_tier2_gap(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,first_sequence,last_sequence,known_loss,session_id,reason) VALUES($1,$2,$3,$4,$5,$6,$7::text::numeric,$8::text::numeric,$9,$10,$11)",&p).await.map_err(storage)?;
    Ok(())
}
pub(super) async fn fill_unknown(
    tx: &Transaction<'_>,
    key: &StreamKey,
    sequence: u64,
) -> Result<(), Error> {
    let n = sequence.to_string();
    let mut p = key.params().to_vec();
    p.push(&n);
    let rows=tx.query(&format!("DELETE FROM observation_tier2_gap WHERE {MATCH} AND NOT known_loss AND first_sequence<=$7::text::numeric AND last_sequence>=$7::text::numeric RETURNING first_sequence::text,last_sequence::text,session_id,reason"),&p).await.map_err(storage)?;
    for row in rows {
        let a = numeric(&row.get::<_, String>(0))?;
        let b = numeric(&row.get::<_, String>(1))?;
        let s: Option<String> = row.get(2);
        let why: String = row.get(3);
        if a < sequence {
            insert_gap(tx, key, a, sequence - 1, false, s.as_deref(), &why).await?;
        }
        if sequence < b {
            insert_gap(tx, key, sequence + 1, b, false, s.as_deref(), &why).await?;
        }
    }
    Ok(())
}

impl PgObservationStore {
    /// Workspace-level management report. A run-limited reader cannot turn
    /// unattributable stream loss into another run's coverage statement.
    pub fn tier2_coverage(
        &self,
        reader: &ObservationReaderContext,
        limit: u16,
        now: i64,
    ) -> Result<Tier2CoverageReportV1, Error> {
        reader.check(now, false, false)?;
        if self
            .read_workspace
            .as_ref()
            .is_some_and(|bound| bound != reader.workspace())
        {
            return Err(Error::Unauthorized);
        }
        if reader.allowed_runs().is_some() {
            return Err(Error::Unauthorized);
        }
        if !(1..=200).contains(&limit) {
            return Err(Error::InvalidQuery);
        }
        let workspace = reader.workspace().clone();
        let epoch = self.epoch.clone();
        let reader = reader.clone();
        self.bridge.run(read_deadline(&reader),move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let current=tx.query_opt("SELECT w.control_epoch,e.recovery_ready FROM gateway_sync_workspaces w JOIN gateway_control_epochs e USING(workspace_id,control_epoch) WHERE w.workspace_id=$1",&[&workspace.as_str()]).await.map_err(storage)?.ok_or(Error::Unauthorized)?;
            if current.get::<_,String>(0)!=epoch || !current.get::<_,bool>(1) {return Err(Error::Unauthorized);}
            let rows=tx.query("SELECT channel,producer_id,producer_epoch,stream_id,received::text,contiguous::text,accounted::text FROM observation_tier2_stream WHERE workspace=$1 AND control_epoch=$2 ORDER BY channel,producer_id,producer_epoch,stream_id LIMIT $3",&[&workspace.as_str(),&epoch,&(i64::from(limit)+1)]).await.map_err(storage)?;
            let truncated=rows.len()>usize::from(limit);let mut streams=Vec::new();
            for row in rows.into_iter().take(usize::from(limit)) {
                reader.check(now,false,false)?;
                let key=StreamKey{workspace:workspace.to_string(),epoch:epoch.clone(),channel:row.get(0),producer_id:row.get(1),producer_epoch:row.get(2),stream_id:row.get(3)};
                let gaps=tx.query(&format!("SELECT first_sequence::text,last_sequence::text,known_loss,reason FROM observation_tier2_gap WHERE {MATCH} ORDER BY first_sequence LIMIT 201"),&key.params()).await.map_err(storage)?;
                let totals=tx.query_one(&format!("SELECT COALESCE(sum(CASE WHEN known_loss THEN last_sequence-first_sequence+1 ELSE 0 END),0)::text,COALESCE(bool_or(NOT known_loss),false) FROM observation_tier2_gap WHERE {MATCH}"),&key.params()).await.map_err(storage)?;
                let loss=numeric(&totals.get::<_,String>(0))?;let tail=tx.query_opt(&format!("SELECT cause FROM observation_tier2_tail WHERE {MATCH}"),&key.params()).await.map_err(storage)?;let uncertain_tail_cause=tail.map(|row|decode::<Tier2TailCause>(&row.get::<_,String>(0))).transpose()?;let uncertain_tail=uncertain_tail_cause.is_some();let unknown=totals.get::<_,bool>(1)||uncertain_tail;
                let gaps_truncated=gaps.len()>200;let mut ranges=Vec::new();
                for gap in gaps.into_iter().take(200){ranges.push(Tier2GapRangeV1{first_sequence:numeric(&gap.get::<_,String>(0))?,last_sequence:numeric(&gap.get::<_,String>(1))?,known_loss:gap.get(2),reason:gap.get(3)});}
                let received=numeric(&row.get::<_,String>(4))?;let denominator=received.checked_add(loss).ok_or(Error::Corrupt)?;
                let channel=match key.channel.as_str(){"conversation_content"=>Tier2Channel::ConversationContent,"lifecycle"=>Tier2Channel::Lifecycle,_=>return Err(Error::Corrupt)};
                streams.push(Tier2StreamCoverageV1{channel,producer_id:key.producer_id,producer_epoch:key.producer_epoch,stream_id:key.stream_id,received_records:received,declared_lost_records:loss,highest_contiguous_sequence:numeric(&row.get::<_,String>(5))?,highest_accounted_sequence:numeric(&row.get::<_,String>(6))?,uncertain_tail,uncertain_tail_cause,coverage_ratio:(!unknown&&denominator>0).then_some(received as f64/denominator.max(1) as f64),state:if unknown||denominator==0{"unknown"}else if loss>0{"partial"}else{"complete"}.into(),gaps:ranges,gaps_truncated});
            }
            Ok(Tier2CoverageReportV1{schema:"hiroute.observation.tier2-coverage/v1".into(),coverage_scope:"accounted_prefix".into(),workspace_id:workspace,control_epoch:epoch,streams,truncated})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::subtract;
    #[test]
    fn declared_ranges_do_not_duplicate_or_relabel_existing_coverage() {
        assert_eq!(subtract(vec![(1, 9)], 3, 5), vec![(1, 2), (6, 9)]);
        assert_eq!(subtract(vec![(1, 9)], 1, 9), Vec::<(u64, u64)>::new());
        assert_eq!(
            subtract(vec![(1, u64::MAX)], u64::MAX, u64::MAX),
            vec![(1, u64::MAX - 1)]
        );
        assert_eq!(subtract(vec![(8, 10)], 1, 7), vec![(8, 10)]);
    }
}
