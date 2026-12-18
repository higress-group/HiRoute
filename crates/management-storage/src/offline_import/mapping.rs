//! Explicit schema-aware projection; never replay source operations as commands.
use super::rows::{Row, boolean, json, text};
use super::*;
use serde_json::Value;

impl OfflineImportTarget {
    /// Import the current control/publication projections in one transaction.
    /// The retained source rows continue to own fields without a PG consumer.
    pub fn map_control(&self, source: &OfflineImportSource) -> Result<ImportStatus, ImportError> {
        self.begin(source.manifest())?;
        let status = self.status()?.ok_or(ImportError::Identity)?;
        if status.state == "staging" {
            return Err(ImportError::Reconciliation);
        }
        if status.state == "mapped" {
            self.refresh_budget_owners(source.manifest())?;
            return Ok(status);
        }
        if status.state == "ready" {
            return Ok(status);
        }
        let manifest = source.manifest();
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        self.copy_control(
            &tx,
            manifest,
            "workspace_revision_heads",
            "workspace_revision_heads",
            &["workspace_id", "revision"],
            |_| Ok(()),
        )?;
        self.project_operation_scopes(&tx, manifest)?;
        self.copy_control(
            &tx,
            manifest,
            "dependency_revisions",
            "dependency_revisions",
            &["workspace_id", "dependency_key", "revision"],
            |_| Ok(()),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "operations",
            "operations",
            &[
                "operation_id",
                "workspace_id",
                "principal",
                "operation_kind",
                "idempotency_key",
                "request_digest",
                "accepted_change_digest",
                "expected_revisions_json",
                "schema_version",
                "plan_json",
                "state",
                "generation",
                "steps_json",
                "safe_error_code",
                "finalization_pending",
            ],
            |row| self.project_source_operation(&tx, manifest, row),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "workspace_state",
            "workspace_state",
            &[
                "workspace_id",
                "desired_json",
                "target_revision",
                "desired_digest",
                "owner_operation_id",
            ],
            |row| {
                let normalized = normalized_control_value(
                    &json(row, "desired_json")?,
                    text(row, "desired_digest")?,
                )?;
                row.insert(
                    "desired_json".into(),
                    Value::String(canonical_json(&normalized)?),
                );
                Ok(())
            },
        )?;
        self.copy_control(
            &tx,
            manifest,
            "control_effects",
            "control_effects",
            &[
                "operation_id",
                "workspace_id",
                "before_json",
                "before_digest",
                "before_owner_operation_id",
                "before_revision",
                "after_revision",
                "after_digest",
                "staged_json",
                "activated",
                "compensated",
            ],
            |row| {
                boolean(row, "activated")?;
                boolean(row, "compensated")?;
                let staged = normalized_control_value(
                    &json(row, "staged_json")?,
                    text(row, "after_digest")?,
                )?;
                row.insert(
                    "staged_json".into(),
                    Value::String(canonical_json(&staged)?),
                );
                if row.get("before_json").is_some_and(|value| !value.is_null()) {
                    let before = normalized_control_value(
                        &json(row, "before_json")?,
                        text(row, "before_digest")?,
                    )?;
                    row.insert(
                        "before_json".into(),
                        Value::String(canonical_json(&before)?),
                    );
                }
                Ok(())
            },
        )?;
        self.copy_control(
            &tx,
            manifest,
            "compute_management_sources",
            "compute_management_sources",
            &[
                "workspace_id",
                "source_id",
                "revision",
                "lineage_digest",
                "source_json",
                "source_digest",
                "owner_operation_id",
                "preferences_json",
                "network_json",
                "api_links_json",
            ],
            |row| {
                let value = json(row, "source_json")?;
                row.insert(
                    "source_digest".into(),
                    Value::String(
                        CanonicalDigest::of(&value)
                            .map_err(|_| ImportError::Mapping)?
                            .to_string(),
                    ),
                );
                row.insert(
                    "preferences_json".into(),
                    Value::String(self.auxiliary_json(
                        &tx,
                        manifest,
                        "compute_source_defaults",
                        "source_id",
                        text(row, "source_id")?,
                        "preferences_json",
                        "{}",
                    )?),
                );
                row.insert(
                    "network_json".into(),
                    self.auxiliary_optional(
                        &tx,
                        manifest,
                        "native_source_network",
                        "source_id",
                        text(row, "source_id")?,
                        "record_json",
                    )?
                    .map(Value::String)
                    .unwrap_or(Value::Null),
                );
                row.insert(
                    "api_links_json".into(),
                    Value::String(self.api_links(&tx, manifest, text(row, "source_id")?)?),
                );
                Ok(())
            },
        )?;
        self.copy_control(
            &tx,
            manifest,
            "plan_versions",
            "plan_versions",
            &[
                "workspace_id",
                "plan_id",
                "content_revision",
                "content_digest",
                "version_json",
                "state",
                "owner_operation_id",
            ],
            |_| Ok(()),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "plan_heads",
            "plan_heads",
            &["workspace_id", "plan_id", "head_revision", "head_json"],
            |_| Ok(()),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "plan_drafts",
            "plan_drafts",
            &["workspace_id", "draft_id", "revision", "draft_json"],
            |_| Ok(()),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "plan_version_holds",
            "plan_version_holds",
            &[
                "workspace_id",
                "owner_key",
                "plan_id",
                "content_revision",
                "content_digest",
                "expires_at",
                "confirmed_owner",
            ],
            |row| boolean(row, "confirmed_owner"),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "plan_version_recovery",
            "plan_version_recovery",
            &["workspace_id", "ready"],
            |row| boolean(row, "ready"),
        )?;
        self.copy_control(
            &tx,
            manifest,
            "source_price_overrides",
            "source_price_overrides",
            &[
                "workspace_id",
                "target_digest",
                "source_id",
                "revision",
                "override_json",
                "override_digest",
                "owner_operation_id",
            ],
            |row| {
                let value = json(row, "override_json")?;
                row.insert(
                    "owner_operation_id".into(),
                    Value::String(import_owner(manifest)?),
                );
                row.insert(
                    "override_digest".into(),
                    Value::String(
                        CanonicalDigest::of(&value)
                            .map_err(|_| ImportError::Mapping)?
                            .to_string(),
                    ),
                );
                Ok(())
            },
        )?;
        self.copy_control(
            &tx,
            manifest,
            "gateway_publications",
            "gateway_publications",
            &[
                "workspace_id",
                "publication_revision",
                "digest",
                "publication_bytes",
                "expected_active_revision",
            ],
            |row| {
                row.insert("expected_active_revision".into(), Value::Null);
                Ok(())
            },
        )?;
        self.copy_control(
            &tx,
            manifest,
            "publication_heads",
            "publication_heads",
            &[
                "workspace_id",
                "active_revision",
                "lkg_revision",
                "prepared_revision",
            ],
            |row| {
                let mut prepared = Value::Null;
                self.table(
                    &tx,
                    manifest,
                    DatabaseRole::Control,
                    "gateway_publications",
                    |p| {
                        if text(&p, "workspace_id")? == text(row, "workspace_id")?
                            && text(&p, "state")? == "prepared"
                        {
                            if !prepared.is_null() {
                                return Err(ImportError::Mapping);
                            }
                            prepared = p
                                .get("publication_revision")
                                .cloned()
                                .ok_or(ImportError::Mapping)?
                        }
                        Ok(())
                    },
                )?;
                row.insert("prepared_revision".into(), prepared);
                Ok(())
            },
        )?;
        self.runtime.block_on(tx.execute(&format!("UPDATE {s}.gateway_publications p SET expected_active_revision=h.active_revision FROM {s}.publication_heads h WHERE p.workspace_id=h.workspace_id AND p.publication_revision=h.prepared_revision",s=self.quoted_schema()),&[]))?;
        let columns = [
            "workspace_id",
            "publication_revision",
            "digest",
            "publication_bytes",
            "expected_active_revision",
        ];
        let digest = self.projection_digest(&tx, "gateway_publications", &columns)?;
        self.runtime.block_on(tx.execute(&format!("UPDATE {}.offline_import_mapping SET projection_digest=$2 WHERE source_id=$1 AND unit='table:control:gateway_publications'",self.quoted_schema()),&[&manifest.source_id,&digest]))?;
        self.map_typed(&tx, manifest)?;
        self.map_materials(&tx, source)?;
        self.map_observations(&tx, manifest)?;
        self.map_managed_text(&tx, manifest)?;
        self.runtime.block_on(tx.execute(&format!("UPDATE {}.offline_import_job SET state='mapped' WHERE singleton AND state='staged'",self.quoted_schema()),&[]))?;
        self.runtime.block_on(tx.commit())?;
        self.status()?.ok_or(ImportError::Identity)
    }

    pub(super) fn copy_control(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        source_table: &str,
        target: &str,
        columns: &[&str],
        mut prepare: impl FnMut(&mut Row) -> Result<(), ImportError>,
    ) -> Result<(), ImportError> {
        let mut count = 0_i64;
        self.table(
            tx,
            manifest,
            DatabaseRole::Control,
            source_table,
            |mut row| {
                if matches!(source_table, "source_bindings" | "credential_pools")
                    && row.get("active").and_then(Value::as_i64) == Some(0)
                {
                    return Ok(());
                }
                prepare(&mut row)?;
                self.insert(tx, target, columns, &row)?;
                count += 1;
                Ok(())
            },
        )?;
        let digest = self.projection_digest(tx, target, columns)?;
        let column_json = serde_json::to_string(columns).map_err(|_| ImportError::Mapping)?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_mapping(source_id,unit,target_table,mapped_count,projection_columns,projection_digest) VALUES($1,$2,$3,$4,$5,$6)",self.quoted_schema()),&[&manifest.source_id,&table_unit(DatabaseRole::Control,source_table),&target,&count,&column_json,&digest]))?;

        Ok(())
    }

    fn expand_payloads(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        operation: &str,
        mut value: Value,
    ) -> Result<Value, ImportError> {
        let mut payloads = std::collections::BTreeMap::new();
        self.table(
            tx,
            manifest,
            DatabaseRole::Control,
            "operation_payloads",
            |row| {
                if text(&row, "operation_id")? == operation {
                    payloads.insert(
                        text(&row, "digest")?.to_owned(),
                        json(&row, "payload_json")?,
                    );
                }
                Ok(())
            },
        )?;
        fn expand(
            value: &mut Value,
            payloads: &std::collections::BTreeMap<String, Value>,
        ) -> Result<(), ImportError> {
            if value.get("schema").and_then(Value::as_str) == Some("hiroute.operation-payload/v1") {
                let digest = value
                    .get("digest")
                    .and_then(Value::as_str)
                    .ok_or(ImportError::Mapping)?;
                *value = payloads.get(digest).cloned().ok_or(ImportError::Mapping)?;
                return Ok(());
            }
            match value {
                Value::Object(fields) => {
                    for child in fields.values_mut() {
                        expand(child, payloads)?
                    }
                }
                Value::Array(values) => {
                    for child in values {
                        expand(child, payloads)?
                    }
                }
                _ => {}
            }
            Ok(())
        }
        expand(&mut value, &payloads)?;
        Ok(value)
    }

    fn auxiliary_optional(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        table: &str,
        key: &str,
        id: &str,
        column: &str,
    ) -> Result<Option<String>, ImportError> {
        let mut found = None;
        self.table(tx, manifest, DatabaseRole::Control, table, |row| {
            if text(&row, key)? == id {
                if found.is_some() {
                    return Err(ImportError::Mapping);
                }
                found = Some(text(&row, column)?.to_owned())
            }
            Ok(())
        })?;
        Ok(found)
    }
    #[allow(clippy::too_many_arguments)] // Explicit SQL row coordinates and fallback share the import transaction.
    fn auxiliary_json(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        table: &str,
        key: &str,
        id: &str,
        column: &str,
        default: &str,
    ) -> Result<String, ImportError> {
        Ok(self
            .auxiliary_optional(tx, manifest, table, key, id, column)?
            .unwrap_or(default.to_owned()))
    }
    fn api_links(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        source: &str,
    ) -> Result<String, ImportError> {
        let mut links = Vec::new();
        self.table(tx,manifest,DatabaseRole::Control,"compute_subscription_api_links",|row|{if text(&row,"source_id")?==source {links.push(serde_json::json!({"source_id":text(&row,"source_id")?,"api_source_id":text(&row,"api_source_id")?}))}Ok(())})?;
        serde_json::to_string(&links).map_err(|_| ImportError::Mapping)
    }
}

impl OfflineImportTarget {
    fn map_typed(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        // Local typed rows are global, with workspace inherited from their JSON
        // binding or unambiguous control workspace, never from operator input.
        let workspace = self.runtime.block_on(tx.query(
            &format!(
                "SELECT workspace_id FROM {}.workspace_revision_heads ORDER BY workspace_id",
                self.quoted_schema()
            ),
            &[],
        ))?;
        let sole = if workspace.len() == 1 {
            Some(workspace[0].get::<_, String>(0))
        } else {
            None
        };
        for (table, columns, json_column, digest_column) in [
            (
                "compute_sources",
                vec![
                    "workspace_id",
                    "source_id",
                    "source_json",
                    "source_digest",
                    "owner_operation_id",
                ],
                "source_json",
                "source_digest",
            ),
            (
                "source_bindings",
                vec![
                    "workspace_id",
                    "binding_id",
                    "source_id",
                    "binding_json",
                    "binding_digest",
                    "owner_operation_id",
                ],
                "binding_json",
                "binding_digest",
            ),
            (
                "credential_pools",
                vec![
                    "workspace_id",
                    "pool_id",
                    "source_id",
                    "pool_json",
                    "pool_digest",
                    "owner_operation_id",
                ],
                "pool_json",
                "pool_digest",
            ),
        ] {
            self.copy_control(tx, m, table, table, &columns, |row| {
                let v = json(row, json_column)?;
                let ws = v
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| sole.clone())
                    .ok_or(ImportError::Mapping)?;
                row.insert("workspace_id".into(), Value::String(ws));
                row.insert(
                    digest_column.into(),
                    Value::String(
                        CanonicalDigest::of(&v)
                            .map_err(|_| ImportError::Mapping)?
                            .to_string(),
                    ),
                );
                row.insert("owner_operation_id".into(), Value::String(import_owner(m)?));
                Ok(())
            })?;
        }
        self.copy_control(tx,m,"source_inventory_snapshots","source_inventory_snapshots",&["workspace_id","source_id","inventory_json","inventory_digest","owner_operation_id"],|row|{
            let value=serde_json::json!({"source_id":text(row,"source_id")?,"endpoint_profile_id":text(row,"endpoint_profile_id")?,"inventory_revision":super::rows::integer(row,"inventory_revision")?,"inventory_digest":text(row,"inventory_digest")?,"observed_models":json(row,"observed_models_json")?,"captured_at":super::rows::integer(row,"captured_at")?});
            let inventory:hiroute_domain::ComputeInventorySnapshotV1=serde_json::from_value(value.clone()).map_err(|_|ImportError::Mapping)?;
            inventory.validate().map_err(|_|ImportError::Mapping)?;
            row.insert("workspace_id".into(),Value::String(sole.clone().ok_or(ImportError::Mapping)?));
            row.insert("inventory_json".into(),Value::String(serde_json::to_string(&value).map_err(|_|ImportError::Mapping)?));
            row.insert("inventory_digest".into(),Value::String(CanonicalDigest::of(&value).map_err(|_|ImportError::Mapping)?.to_string()));
            row.insert("owner_operation_id".into(),Value::String(import_owner(m)?));Ok(())
        })?;
        let owners = self.source_budget_owners(tx, m)?;
        self.copy_control(
            tx,
            m,
            "compute_key_budgets",
            "key_budget_definitions",
            &[
                "workspace_id",
                "budget_id",
                "definition_json",
                "definition_digest",
                "owner_operation_id",
            ],
            |row| {
                let definition = json(row, "definition_json")?;
                let digest = CanonicalDigest::of(&definition).map_err(|_| ImportError::Mapping)?;
                let owner =
                    owners.owner(text(row, "workspace_id")?, text(row, "budget_id")?, &digest);
                row.insert(
                    "definition_digest".into(),
                    Value::String(digest.to_string()),
                );
                // Preserve an unproven row for reconciliation; only a proven
                // journal operation can subsequently authorize an opening.
                let owner = match owner {
                    Some(id) => id.to_owned(),
                    None => import_owner(m)?,
                };
                row.insert("owner_operation_id".into(), Value::String(owner));
                Ok(())
            },
        )?;
        self.copy_control(
            tx,
            m,
            "compute_key_budget_bindings",
            "key_budget_bindings",
            &["workspace_id", "source_id", "key_id", "budget_id"],
            |_| Ok(()),
        )?;
        for opening in &m.evidence.budget_balances {
            let body = serde_json::to_string(opening).map_err(|_| ImportError::Mapping)?;
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_budget_opening(source_id,workspace_id,budget_id,body) VALUES($1,$2,$3,$4)",self.quoted_schema()),&[&m.source_id,&opening.workspace_id,&opening.budget_id,&body]))?;
        }
        Ok(())
    }
}

pub(super) fn import_owner(m: &ImportManifest) -> Result<String, ImportError> {
    Ok(
        CanonicalDigest::of(&("hiroute.offline-import-owner/v1", &m.source_id))
            .map_err(|_| ImportError::Mapping)?
            .as_str()
            .trim_start_matches("sha256:")
            .to_owned(),
    )
}

impl OfflineImportTarget {
    pub(super) fn projection_digest(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        table: &str,
        columns: &[&str],
    ) -> Result<String, ImportError> {
        use sha2::{Digest, Sha256};
        let columns = columns
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(",");
        let table = format!("\"{}\"", table.replace('"', "\"\""));
        let statement = format!(
            "SELECT row_to_json(p)::text FROM (SELECT {columns} FROM {}.{table}) p ORDER BY row_to_json(p)::text COLLATE \"C\"",
            self.quoted_schema()
        );
        let rows = self.runtime.block_on(tx.query(&statement, &[]))?;
        let mut digest = Sha256::new();
        for row in rows {
            let bytes: String = row.get(0);
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes.as_bytes());
        }
        Ok(format!("sha256:{:x}", digest.finalize()))
    }
}

impl OfflineImportTarget {
    pub(super) fn seal_observations(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let tables=self.runtime.block_on(tx.query("SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relkind='r' AND (left(c.relname,12)='observation_' OR c.relname IN ('offline_import_binary','offline_import_legacy_value','offline_import_budget_opening')) ORDER BY c.relname",&[&self.schema]))?;
        for table in tables {
            let name: String = table.get(0);
            let columns=self.runtime.block_on(tx.query("SELECT column_name FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2 ORDER BY ordinal_position",&[&self.schema,&name]))?.iter().map(|row|row.get::<_,String>(0)).collect::<Vec<_>>();
            let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
            let digest = self.projection_digest(tx, &name, &refs)?;
            let table = format!("\"{}\"", name.replace('"', "\"\""));
            let count: i64 = self
                .runtime
                .block_on(tx.query_one(
                    &format!("SELECT count(*) FROM {}.{table}", self.quoted_schema()),
                    &[],
                ))?
                .get(0);
            let unit = format!("projection:table:{name}");
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_mapping(source_id,unit,target_table,mapped_count,projection_columns,projection_digest) VALUES($1,$2,$3,$4,$5,$6)",self.quoted_schema()),&[&m.source_id,&unit,&name,&count,&serde_json::to_string(&columns).map_err(|_|ImportError::Mapping)?,&digest]))?;
        }
        Ok(())
    }
}

/// The current Local store wraps business values for storage. PostgreSQL's
/// production readers own the plain value and the same business digest.
pub(super) fn normalized_control_value(
    stored: &Value,
    expected: &str,
) -> Result<Value, ImportError> {
    let value =
        if stored.get("schema").and_then(Value::as_str) == Some("hiroute.control-desired/v1") {
            let fields = stored.as_object().ok_or(ImportError::Mapping)?;
            if fields.len() != 2 {
                return Err(ImportError::Mapping);
            }
            fields.get("value").ok_or(ImportError::Mapping)?.clone()
        } else {
            stored.clone()
        };
    if CanonicalDigest::of(&value)
        .map_err(|_| ImportError::Mapping)?
        .as_str()
        != expected
    {
        return Err(ImportError::Reconciliation);
    }
    Ok(value)
}
impl OfflineImportTarget {
    pub(super) fn project_source_operation(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        row: &mut Row,
    ) -> Result<(), ImportError> {
        let journal = json(row, "operation_json")?;
        // Current journals store immutable inputs by digest in operation_payloads.
        let journal = self.expand_payloads(tx, manifest, text(row, "operation_id")?, journal)?;
        row.insert(
            "schema_version".into(),
            journal
                .get("schema_version")
                .cloned()
                .ok_or(ImportError::Mapping)?,
        );
        row.insert(
            "expected_revisions_json".into(),
            Value::String(
                serde_json::to_string(
                    journal
                        .get("expected_revisions")
                        .ok_or(ImportError::Mapping)?,
                )
                .map_err(|_| ImportError::Mapping)?,
            ),
        );
        row.insert(
            "plan_json".into(),
            Value::String(
                serde_json::to_string(journal.get("plan").ok_or(ImportError::Mapping)?)
                    .map_err(|_| ImportError::Mapping)?,
            ),
        );
        row.insert(
            "steps_json".into(),
            Value::String(
                serde_json::to_string(journal.get("steps").ok_or(ImportError::Mapping)?)
                    .map_err(|_| ImportError::Mapping)?,
            ),
        );
        row.insert(
            "safe_error_code".into(),
            journal
                .get("safe_error_code")
                .cloned()
                .unwrap_or(Value::Null),
        );
        boolean(row, "finalization_pending")?;
        Ok(())
    }
    pub(super) fn original_operation(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        id: &str,
    ) -> Result<hiroute_domain::OperationV1, ImportError> {
        let mut projected = None;
        self.table(
            tx,
            manifest,
            DatabaseRole::Control,
            "operations",
            |mut row| {
                if text(&row, "operation_id")? == id {
                    if projected.is_some() {
                        return Err(ImportError::Reconciliation);
                    }
                    self.project_source_operation(tx, manifest, &mut row)?;
                    let columns = [
                        "schema_version",
                        "operation_id",
                        "workspace_id",
                        "principal",
                        "operation_kind",
                        "idempotency_key",
                        "request_digest",
                        "accepted_change_digest",
                        "expected_revisions_json",
                        "plan_json",
                        "state",
                        "generation",
                        "steps_json",
                        "safe_error_code",
                    ];
                    row.retain(|key, _| columns.contains(&key.as_str()));
                    projected =
                        Some(serde_json::to_string(&row).map_err(|_| ImportError::Mapping)?);
                }
                Ok(())
            },
        )?;
        self.runtime
            .block_on(crate::repository::decode_projected_operation_in(
                tx,
                &self.schema,
                &projected.ok_or(ImportError::Identity)?,
            ))
            .map_err(|_| ImportError::Reconciliation)
    }
}

impl OfflineImportTarget {
    /// Local read_revisions returns zero when a newly accepted workspace has no
    /// persisted head yet. PG needs its physical zero row for operation FKs.
    /// Prove that zero baseline; never reset a scope with committed history.
    fn project_operation_scopes(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let mut captured = std::collections::BTreeSet::new();
        self.table(
            tx,
            m,
            DatabaseRole::Control,
            "workspace_revision_heads",
            |row| {
                captured.insert(text(&row, "workspace_id")?.to_owned());
                Ok(())
            },
        )?;
        let mut zero = std::collections::BTreeSet::new();
        self.table(tx, m, DatabaseRole::Control, "operations", |row| {
            let workspace = text(&row, "workspace_id")?;
            if !captured.contains(workspace) {
                let operation = self.original_operation(tx, m, text(&row, "operation_id")?)?;
                if operation.workspace_id.as_str() != workspace
                    || operation.expected_revisions.target != 0
                {
                    return Err(ImportError::Reconciliation);
                }
                zero.insert(workspace.to_owned());
            }
            Ok(())
        })?;
        if zero.is_empty() {
            return Ok(());
        }
        self.table(tx, m, DatabaseRole::Control, "workspace_state", |row| {
            if zero.contains(text(&row, "workspace_id")?) {
                return Err(ImportError::Reconciliation);
            }
            Ok(())
        })?;
        self.table(tx, m, DatabaseRole::Control, "control_effects", |row| {
            if zero.contains(text(&row, "workspace_id")?)
                && (super::rows::integer(&row, "activated")? != 0
                    || super::rows::integer(&row, "before_revision")? != 0)
            {
                return Err(ImportError::Reconciliation);
            }
            Ok(())
        })?;
        for workspace in zero {
            self.runtime.block_on(tx.execute(
                &format!(
                    "INSERT INTO {}.workspace_revision_heads(workspace_id,revision) VALUES($1,0)",
                    self.quoted_schema()
                ),
                &[&workspace],
            ))?;
        }
        let columns = ["workspace_id", "revision"];
        let digest = self.projection_digest(tx, "workspace_revision_heads", &columns)?;
        let count: i64 = self
            .runtime
            .block_on(tx.query_one(
                &format!(
                    "SELECT count(*) FROM {}.workspace_revision_heads",
                    self.quoted_schema()
                ),
                &[],
            ))?
            .get(0);
        self.runtime.block_on(tx.execute(&format!("UPDATE {}.offline_import_mapping SET mapped_count=$2,projection_digest=$3 WHERE source_id=$1 AND unit='table:control:workspace_revision_heads'",self.quoted_schema()),&[&m.source_id,&count,&digest]))?;
        Ok(())
    }
}

#[cfg(test)]
mod control_value_tests {
    use super::*;
    #[test]
    fn storage_envelope_changes_no_business_identity_and_rejects_tampering() {
        let value =
            serde_json::json!({"compute_management_mutation":{"schema":"sealed-current-input"}});
        let digest = CanonicalDigest::of(&value).unwrap();
        let stored = serde_json::json!({"schema":"hiroute.control-desired/v1","value":value});
        assert_eq!(
            normalized_control_value(&stored, digest.as_str()).unwrap(),
            value
        );
        assert_eq!(
            normalized_control_value(&value, digest.as_str()).unwrap(),
            value
        );
        assert!(
            normalized_control_value(&stored, CanonicalDigest::of_bytes(b"wrong").as_str())
                .is_err()
        );
        let mut altered = stored;
        altered["unowned_extra"] = Value::Bool(true);
        assert!(normalized_control_value(&altered, digest.as_str()).is_err());
    }
}
