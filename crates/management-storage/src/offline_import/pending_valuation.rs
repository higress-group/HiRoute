//! Source tasks map to frozen PG work, not replayed supplier charges. An
//! interrupted stage/drain is resumed from the same immutable input and result.
use super::rows::{Row, integer, text};
use super::*;
use crate::observation_query::valuation_pending::{self, Work};
use hiroute_observation::valuation::{FrozenValuationInputV1, ValuationRecordV2};
use std::collections::BTreeSet;
const UNIT: &str = "projection:valuation-pending";
struct Task {
    session: String,
    started: i64,
    plan: Option<String>,
    input: FrozenValuationInputV1,
    previous: Option<String>,
}
fn optional_text(row: &Row, name: &str) -> Result<Option<String>, ImportError> {
    match row.get(name) {
        Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        _ => Err(ImportError::Mapping),
    }
}
fn flag(row: &Row, name: &str) -> Result<bool, ImportError> {
    match integer(row, name)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ImportError::Mapping),
    }
}
fn count(m: &ImportManifest) -> u64 {
    m.databases
        .iter()
        .find(|db| db.role == DatabaseRole::Observation)
        .and_then(|db| {
            db.tables
                .iter()
                .find(|table| table.name == "valuation_pending_v2")
        })
        .map_or(0, |table| table.row_count)
}
impl OfflineImportTarget {
    fn pending_task(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        ws: &str,
        request: &str,
    ) -> Result<Task, ImportError> {
        let mut metadata = None;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "valuation_requests_v2",
            |row| {
                if text(&row, "workspace_id")? == ws
                    && text(&row, "request_id")? == request
                    && metadata.replace(row).is_some()
                {
                    return Err(ImportError::Mapping);
                }
                Ok(())
            },
        )?;
        let metadata = metadata.ok_or(ImportError::Mapping)?;
        let mut attempts = Vec::new();
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "valuation_attempt_inputs_v2",
            |row| {
                if text(&row, "workspace_id")? == ws && text(&row, "request_id")? == request {
                    attempts.push((
                        optional_text(&row, "pricing_json")?,
                        optional_text(&row, "usage_json")?,
                        u64::try_from(integer(&row, "ordinal")?)
                            .map_err(|_| ImportError::Mapping)?,
                    ));
                }
                Ok(())
            },
        )?;
        attempts.sort_by_key(|input| input.2);
        let mut previous: Option<(u64, String)> = None;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "valuation_records_v2",
            |row| {
                if text(&row, "workspace_id")? == ws && text(&row, "request_id")? == request {
                    let version = u64::try_from(integer(&row, "revision")?)
                        .map_err(|_| ImportError::Mapping)?;
                    let body = text(&row, "body_json")?;
                    let record: ValuationRecordV2 =
                        serde_json::from_str(body).map_err(|_| ImportError::Mapping)?;
                    if record.input_revision != version
                        || record.input_digest != text(&row, "input_digest")?
                    {
                        return Err(ImportError::Reconciliation);
                    }
                    if previous.as_ref().is_none_or(|(old, _)| version > *old) {
                        previous = Some((version, body.into()));
                    }
                }
                Ok(())
            },
        )?;
        let accepted = match metadata.get("accepted_ordinal") {
            Some(serde_json::Value::Null) => None,
            Some(value) => Some(value.as_u64().ok_or(ImportError::Mapping)?),
            None => return Err(ImportError::Mapping),
        };
        Ok(Task {
            session: text(&metadata, "session_id")?.into(),
            started: integer(&metadata, "started_ms")?,
            plan: optional_text(&metadata, "plan_id")?,
            input: FrozenValuationInputV1 {
                input_revision: u64::try_from(integer(&metadata, "input_revision")?)
                    .map_err(|_| ImportError::Mapping)?,
                input_digest: text(&metadata, "input_digest")?.into(),
                terminal: flag(&metadata, "terminal")?,
                partial: flag(&metadata, "partial")?,
                accepted_ordinal: accepted,
                attempts,
            },
            previous: previous.map(|(_, body)| body),
        })
    }
    fn pending_work(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        ws: &str,
        request: &str,
    ) -> Result<(Work, bool), ImportError> {
        let task = self.pending_task(tx, m, ws, request)?;
        let epoch = self.epoch(tx, ws)?;
        let live=self.runtime.block_on(tx.query_opt("SELECT session_id,started_at_ms,plan_id,accepted_ordinal,valuation,billing FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]))?.ok_or(ImportError::Mapping)?;
        if live.get::<_, String>(0) != task.session
            || live.get::<_, Option<String>>(2) != task.plan
            || live
                .get::<_, Option<i32>>(3)
                .map(u64::try_from)
                .transpose()
                .map_err(|_| ImportError::Mapping)?
                != task.input.accepted_ordinal
        {
            return Err(ImportError::Reconciliation);
        }
        let previous = task
            .previous
            .as_deref()
            .map(serde_json::from_str::<ValuationRecordV2>)
            .transpose()
            .map_err(|_| ImportError::Mapping)?;
        let expected = Work::source_before(request, &task.input, previous.as_ref())
            .map_err(|_| ImportError::Mapping)?;
        if let Some(row)=self.runtime.block_on(tx.query_opt("SELECT source_id,input_revision::text,input_digest,source_started_ms,body,digest FROM observation_query_valuation_work WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]))?{
   let body:String=row.get(4);if CanonicalDigest::of_bytes(body.as_bytes()).as_str()!=row.get::<_,String>(5){return Err(ImportError::Reconciliation)}let work:Work=serde_json::from_str(&body).map_err(|_|ImportError::Reconciliation)?;
   if row.get::<_,String>(0)!=m.source_id||row.get::<_,String>(1)!=task.input.input_revision.to_string()||row.get::<_,String>(2)!=task.input.input_digest||row.get::<_,i64>(3)!=task.started||work.source_id!=m.source_id||work.workspace!=ws||work.epoch!=epoch||work.request!=request||work.session!=task.session||work.started!=live.get::<_,i64>(1)||work.source_started!=task.started||work.plan!=task.plan||work.input!=task.input||work.previous!=task.previous||serde_json::from_str::<serde_json::Value>(&work.before_valuation).map_err(|_|ImportError::Reconciliation)?!=serde_json::from_str::<serde_json::Value>(&expected).map_err(|_|ImportError::Reconciliation)?{return Err(ImportError::Reconciliation)}
   work.validate().map_err(|_|ImportError::Mapping)?;return Ok((work,true))
  }
        let valuation: String = live.get(4);
        if serde_json::from_str::<serde_json::Value>(&valuation)
            .map_err(|_| ImportError::Reconciliation)?
            != serde_json::from_str::<serde_json::Value>(&expected)
                .map_err(|_| ImportError::Reconciliation)?
        {
            return Err(ImportError::Reconciliation);
        }
        let work = Work {
            schema: "hiroute.imported-valuation-work/v1".into(),
            source_id: m.source_id.clone(),
            workspace: ws.into(),
            epoch,
            request: request.into(),
            session: task.session,
            started: live.get(1),
            source_started: task.started,
            plan: task.plan,
            input: task.input,
            previous: task.previous,
            before_valuation: valuation,
            before_billing: live.get(5),
        };
        work.validate().map_err(|_| ImportError::Mapping)?;
        work.outcome().map_err(|_| ImportError::Mapping)?;
        Ok((work, false))
    }
    pub fn map_pending_valuations(
        &self,
        source: &OfflineImportSource,
    ) -> Result<ImportStatus, ImportError> {
        self.begin(source.manifest())?;
        let m = source.manifest();
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped" {
            return Err(ImportError::Reconciliation);
        }
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        self.pending_witnesses(&tx, m, false)?;
        let expected = count(m);
        let mut observed = 0_u64;
        let mut namespaces = BTreeSet::new();
        self.table(&tx,m,DatabaseRole::Observation,"valuation_pending_v2",|row|{let ws=text(&row,"workspace_id")?;let request=text(&row,"request_id")?;let(work,exists)=self.pending_work(&tx,m,ws,request)?;namespaces.insert((work.workspace.clone(),work.epoch.clone()));
   if !exists{let body=serde_json::to_string(&work).map_err(|_|ImportError::Mapping)?;let digest=CanonicalDigest::of_bytes(body.as_bytes()).to_string();self.runtime.block_on(tx.execute("INSERT INTO observation_query_valuation_work(workspace,control_epoch,request_id,source_id,input_revision,input_digest,source_started_ms,body,digest) VALUES($1,$2,$3,$4,$5::text::numeric,$6,$7,$8,$9)",&[&ws,&work.epoch,&request,&m.source_id,&work.input.input_revision.to_string(),&work.input.input_digest,&work.source_started,&body,&digest]))?;self.runtime.block_on(tx.execute("INSERT INTO observation_query_valuation_pending(workspace,control_epoch,request_id) VALUES($1,$2,$3)",&[&ws,&work.epoch,&request]))?;}
   observed=observed.checked_add(1).ok_or(ImportError::Mapping)?;Ok(())})?;
        let actual: i64 = self
            .runtime
            .block_on(tx.query_one("SELECT count(*) FROM observation_query_valuation_work", &[]))?
            .get(0);
        if observed != expected || u64::try_from(actual).ok() != Some(expected) {
            return Err(ImportError::Reconciliation);
        }
        let prior = self.runtime.block_on(tx.query_opt(
            &format!(
                "SELECT mapped_count FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",
                self.quoted_schema()
            ),
            &[&m.source_id, &UNIT],
        ))?;
        if let Some(prior) = prior {
            if u64::try_from(prior.get::<_, i64>(0)).ok() != Some(expected) {
                return Err(ImportError::Reconciliation);
            }
        } else {
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_mapping(source_id,unit,target_table,mapped_count) VALUES($1,$2,'observation_query_valuation_work',$3)",self.quoted_schema()),&[&m.source_id,&UNIT,&i64::try_from(expected).map_err(|_|ImportError::Mapping)?]))?;
        }
        self.pending_witnesses(&tx, m, true)?;
        self.runtime.block_on(tx.commit())?;
        for (ws, epoch) in namespaces {
            loop {
                let tx = self.runtime.block_on(db.transaction())?;
                self.runtime
                    .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
                self.pending_witnesses(&tx, m, false)?;
                let n = self
                    .runtime
                    .block_on(valuation_pending::reconcile(&tx, &ws, &epoch, 200))
                    .map_err(|_| ImportError::Mapping)?;
                if n > 0 {
                    self.runtime.block_on(tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&ws,&epoch]))?;
                }
                self.pending_witnesses(&tx, m, true)?;
                self.runtime.block_on(tx.commit())?;
                if n == 0 {
                    break;
                }
            }
        }
        let tx = self.runtime.block_on(db.transaction())?;
        if !self.reconcile_pending_valuations(&tx, m)? {
            return Err(ImportError::Reconciliation);
        }
        self.pending_witnesses(&tx, m, false)?;
        self.runtime.block_on(tx.commit())?;
        self.status()?.ok_or(ImportError::Identity)
    }
    fn pending_witnesses(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        refresh: bool,
    ) -> Result<(), ImportError> {
        for table in [
            "observation_query_request",
            "observation_query_meta",
            "observation_query_numeric_dirty",
            "observation_query_valuation_work",
            "observation_query_valuation_pending",
            "observation_query_valuation_result",
        ] {
            let unit = format!("projection:table:{table}");
            let Some(saved)=self.runtime.block_on(tx.query_opt(&format!("SELECT projection_columns,projection_digest,mapped_count FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&unit]))?else{continue};
            let columns: Vec<String> = serde_json::from_str(&saved.get::<_, String>(0))
                .map_err(|_| ImportError::Reconciliation)?;
            let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
            let digest = self.projection_digest(tx, table, &refs)?;
            let rows: i64 = self
                .runtime
                .block_on(tx.query_one(
                    &format!("SELECT count(*) FROM {}.\"{table}\"", self.quoted_schema()),
                    &[],
                ))?
                .get(0);
            if refresh {
                self.runtime.block_on(tx.execute(&format!("UPDATE {}.offline_import_mapping SET projection_digest=$3,mapped_count=$4 WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&unit,&digest,&rows]))?;
            } else if saved.get::<_, Option<String>>(1).as_deref() != Some(digest.as_str())
                || saved.get::<_, i64>(2) != rows
            {
                return Err(ImportError::Reconciliation);
            }
        }
        Ok(())
    }
    pub(super) fn reconcile_pending_valuations(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<bool, ImportError> {
        let expected = count(m);
        let mut valid = true;
        let mut observed = 0_u64;
        self.table(tx,m,DatabaseRole::Observation,"valuation_pending_v2",|row|{let ws=text(&row,"workspace_id")?;let request=text(&row,"request_id")?;let(work,exists)=self.pending_work(tx,m,ws,request)?;if !exists{valid=false;return Ok(())}let(record,valuation,billing)=work.outcome().map_err(|_|ImportError::Mapping)?;
   let result=self.runtime.block_on(tx.query_opt("SELECT input_digest,digest,body FROM observation_query_valuation_result WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND input_revision=$4::text::numeric",&[&ws,&work.epoch,&request,&work.input.input_revision.to_string()]))?;
   valid&=result.is_some_and(|result|result.get::<_,String>(0)==work.input.input_digest&&result.get::<_,String>(1)==CanonicalDigest::of_bytes(record.as_bytes()).as_str()&&result.get::<_,String>(2)==record);
   let live=self.runtime.block_on(tx.query_one("SELECT valuation,billing FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&work.epoch,&request]))?;valid&=live.get::<_,String>(0)==valuation&&live.get::<_,String>(1)==billing;
   observed=observed.checked_add(1).ok_or(ImportError::Reconciliation)?;Ok(())})?;
        let rows=self.runtime.block_on(tx.query_one("SELECT (SELECT count(*) FROM observation_query_valuation_work),(SELECT count(*) FROM observation_query_valuation_result),(SELECT count(*) FROM observation_query_valuation_pending)",&[]))?;
        valid &= observed == expected
            && u64::try_from(rows.get::<_, i64>(0)).ok() == Some(expected)
            && u64::try_from(rows.get::<_, i64>(1)).ok() == Some(expected)
            && rows.get::<_, i64>(2) == 0;
        let unexplained:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request r WHERE (r.valuation::json->>'pending')::boolean AND NOT EXISTS(SELECT 1 FROM observation_query_valuation_work w WHERE w.workspace=r.workspace AND w.control_epoch=r.control_epoch AND w.request_id=r.request_id))",&[]))?.get(0);
        valid &= !unexplained;
        let marker=self.runtime.block_on(tx.query_opt(&format!("SELECT target_table,mapped_count FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&UNIT]))?;
        if let Some(marker) = marker {
            valid &= marker.get::<_, String>(0) == "observation_query_valuation_work"
                && u64::try_from(marker.get::<_, i64>(1)).ok() == Some(expected);
        } else {
            valid &= expected == 0;
        }
        Ok(valid)
    }
}
