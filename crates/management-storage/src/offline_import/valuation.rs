//! Import recorded settlement heads as recorded. Pending work remains pending;
//! mapping never reruns a historical charge against a changed price catalog.
use super::rows::{integer, json, text};
use super::*;
use hiroute_domain::*;
use hiroute_observation::valuation::ValuationRecordV2;

impl OfflineImportTarget {
    pub(super) fn map_recorded_valuations(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"valuation_requests_v2",|metadata|{
            let workspace=text(&metadata,"workspace_id")?;let request=text(&metadata,"request_id")?;let epoch=self.epoch(tx,workspace)?;
            let retained:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&workspace,&epoch,&request]))?.get(0);
            if !retained {return Ok(())}
            let revision=u64::try_from(integer(&metadata,"input_revision")?).map_err(|_|ImportError::Mapping)?;
            let mut latest:Option<(u64,ValuationRecordV2)>=None;
            self.table(tx,m,DatabaseRole::Observation,"valuation_records_v2",|row|{
                if text(&row,"workspace_id")?==workspace&&text(&row,"request_id")?==request {
                    let version=u64::try_from(integer(&row,"revision")?).map_err(|_|ImportError::Mapping)?;
                    let record:ValuationRecordV2=serde_json::from_value(json(&row,"body_json")?).map_err(|_|ImportError::Mapping)?;
                    if record.input_revision!=version||record.input_digest!=text(&row,"input_digest")? {return Err(ImportError::Reconciliation)}
                    if latest.as_ref().is_none_or(|(old,_)|version>*old){latest=Some((version,record));}
                }Ok(())
            })?;
            let mut queued=false;
            self.table(tx,m,DatabaseRole::Observation,"valuation_pending_v2",|row|{if text(&row,"workspace_id")?==workspace&&text(&row,"request_id")?==request {queued=true}Ok(())})?;
            let settled=latest.as_ref().map(|(revision,_)|*revision);
            let (unknown,amounts)=latest.as_ref().map(|(_,record)|{
                (Some(record.unknown_attempt_count),record.amounts.iter().map(|amount|ObservationValuationAmountV2{
                    currency:amount.currency.clone(),valuation_kind:amount.valuation_kind,known_sum_micros:amount.known_sum_micros,coverage:match amount.coverage {hiroute_observation::valuation::MetricCoverage::Complete=>ObservationMetricCoverageV2::Complete,hiroute_observation::valuation::MetricCoverage::Partial=>ObservationMetricCoverageV2::Partial,hiroute_observation::valuation::MetricCoverage::Unknown=>ObservationMetricCoverageV2::Unknown},missing_attempt_count:amount.missing_attempt_count
                }).collect::<Vec<_>>())
            }).unwrap_or((None,Vec::new()));
            let summary=ObservationValuationSummaryV2{
                schema:"hiroute.observation.valuation-summary/v2".into(),request_id:LogicalRequestId::parse(request).map_err(|_|ImportError::Mapping)?,input_revision:revision,settled_revision:settled,pending:queued||settled!=Some(revision),terminal_observed:integer(&metadata,"terminal")?!=0,facts_partial:integer(&metadata,"partial")?!=0,unknown_attempt_count:unknown,amounts
            };
            let encoded=serde_json::to_string(&summary).map_err(|_|ImportError::Mapping)?;
            let plan=metadata.get("plan_id").and_then(serde_json::Value::as_str);
            let accepted=metadata.get("accepted_ordinal").and_then(serde_json::Value::as_i64).map(i32::try_from).transpose().map_err(|_|ImportError::Mapping)?;
            self.runtime.block_on(tx.execute("UPDATE observation_query_request SET valuation=$4,plan_id=$5,accepted_ordinal=$6 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&request,&encoded,&plan,&accepted]))?;
            Ok(())
        })?;
        Ok(())
    }
}

impl OfflineImportTarget {
    pub(super) fn map_legacy_values(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"value_ledger_entries",|row|{
            let workspace=text(&row,"workspace_id")?;let request=text(&row,"request_id")?;let epoch=self.epoch(tx,workspace)?;
            let exists:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&workspace,&epoch,&request]))?.get(0);
            if !exists{return Ok(())}
            let mut priced=false;
            self.table(tx,m,DatabaseRole::Observation,"valuation_attempt_inputs_v2",|input|{if text(&input,"workspace_id")?==workspace&&text(&input,"request_id")?==request&&input.get("pricing_json").is_some_and(|value|!value.is_null()){priced=true}Ok(())})?;
            if !priced {
                let known=row.get("chosen_api_equivalent_cost_micros").and_then(serde_json::Value::as_i64);
                if known.is_some_and(|value|value<0){return Err(ImportError::Mapping)}
                self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_legacy_value(workspace,control_epoch,request_id,currency,known_micros) VALUES($1,$2,$3,$4,$5)",self.quoted_schema()),&[&workspace,&epoch,&request,&text(&row,"currency")?,&known]))?;
            }
            Ok(())
        })?;
        Ok(())
    }
}
