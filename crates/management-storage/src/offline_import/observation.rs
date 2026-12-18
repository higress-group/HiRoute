//! Historical requests project directly; imported facts are never sent through
//! the enterprise usage receiver or assigned fabricated Gateway bundle leases.
use super::rows::{integer, text};
use super::*;
use hiroute_domain::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

impl OfflineImportTarget {
    pub(super) fn map_observations(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        self.table(tx, m, DatabaseRole::Observation, "sessions", |mut row| {
            let workspace = text(&row, "workspace_id")?.to_owned();
            let epoch = self.epoch(tx, &workspace)?;
            self.runtime
                .block_on(crate::observation_query::ingest::lock(
                    tx, &workspace, &epoch,
                ))?;
            row.insert("workspace".into(), Value::String(workspace));
            row.insert("control_epoch".into(), Value::String(epoch));
            self.insert(
                tx,
                "observation_query_legacy_session",
                &[
                    "workspace",
                    "control_epoch",
                    "session_id",
                    "agent_id",
                    "correlation",
                    "started_at_ms",
                    "updated_at_ms",
                    "facts_completeness",
                    "content_completeness",
                    "tombstone_reason",
                ],
                &row,
            )
        })?;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "logical_requests",
            |row| {
                let workspace = text(&row, "workspace_id")?;
                let request = text(&row, "request_id")?;
                let epoch = self.epoch(tx, workspace)?;
                let mut facts = Vec::new();
                let mut safe_facts = Vec::new();
                self.table(
                    tx,
                    m,
                    DatabaseRole::Observation,
                    "execution_fact_events",
                    |event| {
                        if text(&event, "workspace_id")? == workspace
                            && text(&event, "request_id")? == request
                        {
                            let Some(bytes)=self.hydrate_observation(tx,m,"fact",text(&event,"envelope_digest")?,text(&event,"envelope_json")?)? else {return Ok(())};
                            let fact:ExecutionFactEnvelopeV1=serde_json::from_str(&bytes).map_err(|_|ImportError::Mapping)?;
                            fact.validate_persisted_contract().map_err(|_|ImportError::Mapping)?;
                            if CanonicalDigest::of(&fact).map_err(|_|ImportError::Mapping)?.as_str()!=text(&event,"envelope_digest")? {return Err(ImportError::Reconciliation)}
                            if fact.correlation.workspace_id.as_str() != workspace
                                || fact.correlation.request_id.as_str() != request
                            {
                                return Err(ImportError::Reconciliation);
                            }
                            let digest = CanonicalDigest::parse(text(&event, "envelope_digest")?)
                                .map_err(|_| ImportError::Reconciliation)?;
                            let safe =
                                hiroute_observation::store::project_safe_fact(&fact, &digest)
                                    .map_err(|_| ImportError::Mapping)?;
                            let identity = CanonicalDigest::of(&fact.producer)
                                .map_err(|_| ImportError::Mapping)?
                                .to_string();
                            safe_facts.push((
                                identity,
                                fact.sequence,
                                serde_json::to_string(&safe).map_err(|_| ImportError::Mapping)?,
                            ));
                            facts.push(fact);
                        }
                        Ok(())
                    },
                )?;
                facts.sort_by_key(|fact| fact.sequence);
                if facts.is_empty() {
                    // Preserve metadata-only/expired requests without inventing facts.
                    let mut r = row.clone();
                    r.insert("workspace".into(), Value::String(workspace.into()));
                    r.insert("control_epoch".into(), Value::String(epoch.clone()));
                    r.insert(
                        "updated_at_ms".into(),
                        row.get("finished_at_ms")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or(Value::from(integer(&row, "started_at_ms")?)),
                    );
                    r.insert("facts_completeness".into(), Value::String("unknown".into()));
                    let summary = metadata_summary(&row)?;
                    r.insert(
                        "summary".into(),
                        Value::String(
                            serde_json::to_string(&summary).map_err(|_| ImportError::Mapping)?,
                        ),
                    );
                    let valuation=ObservationValuationSummaryV2{schema:"hiroute.observation.valuation-summary/v2".into(),request_id:LogicalRequestId::parse(request).map_err(|_|ImportError::Mapping)?,input_revision:0,settled_revision:None,pending:false,terminal_observed:row.get("finished_at_ms").is_some_and(|v|!v.is_null()),facts_partial:true,unknown_attempt_count:None,amounts:Vec::new()};
                    r.insert("valuation".into(),Value::String(serde_json::to_string(&valuation).map_err(|_|ImportError::Mapping)?));
                    r.insert("billing".into(), Value::String("[]".into()));
                    r.insert("quality".into(), Value::String("[]".into()));
                    r.insert("timeline_facts".into(), Value::String("[]".into()));
                    r.insert(
                        "session_scope".into(),
                        row.get("session_scope")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or(Value::String("request_scoped".into())),
                    );
                    r.insert(
                        "correlation".into(),
                        row.get("correlation_provenance")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or(Value::String("unproven".into())),
                    );
                    self.insert(
                        tx,
                        "observation_query_request",
                        &[
                            "workspace",
                            "control_epoch",
                            "request_id",
                            "session_id",
                            "turn_id",
                            "started_at_ms",
                            "finished_at_ms",
                            "updated_at_ms",
                            "facts_completeness",
                            "summary",
                            "billing",
                            "valuation",
                            "quality",
                            "timeline_facts",
                            "traffic_kind",
                            "session_scope",
                            "correlation",
                        ],
                        &r,
                    )?;
                } else {
                    self.runtime
                        .block_on(crate::observation_query::import_history::request(
                            tx, workspace, &epoch, &facts, &row,
                        ))
                        .map_err(|_| ImportError::Mapping)?;
                }
                for (identity,sequence,safe) in safe_facts {
                    let stream:i64=self.runtime.block_on(tx.query_one(&format!("INSERT INTO {s}.offline_import_fact_stream(source_id,identity) VALUES($1,$2) ON CONFLICT(source_id,identity) DO UPDATE SET identity=excluded.identity RETURNING id"),&[&m.source_id,&identity]))?.get(0);
                    self.runtime.block_on(tx.execute("INSERT INTO observation_query_fact(workspace,control_epoch,request_id,stream_id,sequence,safe_fact) VALUES($1,$2,$3,$4,$5::text::numeric,$6)",&[&workspace,&epoch,&request,&(-stream),&sequence.to_string(),&safe]))?;
                }
                Ok(())
            },
        )?;
        // Preserve retired session barriers even when their request rows were pruned.
        self.table(tx,m,DatabaseRole::Observation,"observation_tombstones",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;
            let scope=text(&row,"delete_scope")?;
            let content_only=scope=="content"||scope=="content_only";
            let deleted=integer(&row,"deleted_at_ms")?;
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms) VALUES($1,$2,$3,$4,$5,$6,$6) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET content_only=observation_query_session_tombstone.content_only AND excluded.content_only,delete_rollups=observation_query_session_tombstone.delete_rollups OR excluded.delete_rollups,deleted_at_ms=GREATEST(observation_query_session_tombstone.deleted_at_ms,excluded.deleted_at_ms),through_ms=GREATEST(observation_query_session_tombstone.through_ms,excluded.through_ms)"),&[&workspace,&epoch,&text(&row,"session_id")?,&content_only,&false,&deleted]))?;
            Ok(())
        })?;
        self.map_observation_state(tx, m)?;
        self.map_delete_receipts(tx, m)?;
        self.map_recorded_valuations(tx, m)?;
        self.map_archives(tx, m)?;
        self.map_legacy_values(tx, m)?;
        self.map_capacity_pending(tx, m)?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) SELECT r.workspace,r.control_epoch,r.request_id,r.session_id,t.content_only,t.delete_rollups,t.deleted_at_ms FROM {s}.observation_query_request r JOIN {s}.observation_query_session_tombstone t USING(workspace,control_epoch,session_id) WHERE r.started_at_ms<=t.through_ms ON CONFLICT DO NOTHING"),&[]))?;
        // Nothing removed by the source is reconstructed from archived payloads.
        self.runtime.block_on(tx.execute(&format!("DELETE FROM {s}.observation_query_content c USING {s}.observation_query_tombstone t WHERE c.workspace=t.workspace AND c.control_epoch=t.control_epoch AND c.request_id=t.request_id"),&[]))?;
        Ok(())
    }
    pub(super) fn epoch(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        workspace: &str,
    ) -> Result<String, ImportError> {
        Ok(self
            .runtime
            .block_on(tx.query_one(
                &format!(
                    "SELECT control_epoch FROM {}.gateway_sync_workspaces WHERE workspace_id=$1",
                    self.quoted_schema()
                ),
                &[&workspace],
            ))?
            .get(0))
    }

    pub(super) fn asset_bytes(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        path: &str,
    ) -> Result<Zeroizing<Vec<u8>>, ImportError> {
        let asset = m
            .observation_assets
            .iter()
            .chain(&m.control_assets.assets)
            .find(|a| a.relative_path == path)
            .ok_or(ImportError::Mapping)?;
        if asset.availability != AssetAvailability::Present {
            return Err(ImportError::Mapping);
        }
        let unit = format!("asset:{path}");
        let checkpoint=self.runtime.block_on(tx.query_one(&format!("SELECT item_count,digest FROM {}.offline_import_unit WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&unit]))?;
        let count: i64 = checkpoint.get(0);
        let expected: String = checkpoint.get(1);
        if Some(expected.as_str()) != asset.sha256.as_deref() {
            return Err(ImportError::Reconciliation);
        }
        let mut bytes = Zeroizing::new(Vec::new());
        let mut hash = Sha256::new();
        for ordinal in 0..count {
            let part = self.read_item(tx, &m.source_id, &unit, ordinal)?;
            hash.update(part.expose());
            bytes.extend_from_slice(part.expose());
        }
        if bytes.len() as u64 != asset.byte_count || format!("{:x}", hash.finalize()) != expected {
            return Err(ImportError::Reconciliation);
        }
        Ok(bytes)
    }
}

fn metadata_summary(row: &super::rows::Row) -> Result<ObservedRequestSummary, ImportError> {
    Ok(ObservedRequestSummary {
        session_id: text(row, "session_id")?.into(),
        request_id: text(row, "request_id")?.into(),
        started_at_ms: integer(row, "started_at_ms")?,
        outcome: row
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_owned),
        receipt_id: None,
        run_id: None,
        parent_context_ref: None,
        native_turn_id: None,
        relation_conflicted: false,
        routing_context: ObservationRoutingContextV1::unavailable(),
        native_auxiliary: None,
        attempted_model_count: 0,
        within_request_fallback: None,
        final_native_model: None,
        between_turn_model_change: None,
        previous_native_turn_id: None,
        previous_turn_model: None,
        turn_final_native_model: None,
    })
}
