use super::{PgControlRepository, records, sql::*};
use deadpool_postgres::GenericClient;
use hiroute_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod budgets;
pub(super) mod compensation;
pub(super) use budgets::{budget_activate, budget_matches, budget_restore, budget_stage};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct SourceState {
    pub source: ComputeManagementSourceV2,
    pub preferences: SourceDefaultPreferencesV1,
    pub network: Option<NativeSourceNetworkRecordV1>,
    pub api_links: Vec<ComputeSubscriptionApiLinkV1>,
    pub bindings: BTreeMap<String, String>,
}

impl SourceState {
    fn validate(&self) -> PortResult<()> {
        self.source
            .validate()
            .map_err(|_| corrupt("compute.pg.source"))?;
        validate_source_default_preferences(Some(&self.source), &self.preferences)
            .map_err(|_| corrupt("compute.pg.defaults"))?;
        match (self.source.provenance.is_native(), &self.network) {
            (true, Some(network)) => network
                .validate_for(&self.source)
                .map_err(|_| corrupt("compute.pg.network"))?,
            (false, None) => {}
            _ => return Err(corrupt("compute.pg.network_missing")),
        }
        if self.api_links.len() > 1 {
            return Err(corrupt("compute.pg.api_link_count"));
        }
        for link in &self.api_links {
            link.validate()
                .map_err(|_| corrupt("compute.pg.api_link"))?;
            if link.source_id != self.source.source_id
                || !ComputeSubscriptionApiLinkV1::supports_source(&self.source)
            {
                return Err(corrupt("compute.pg.api_link_source"));
            }
        }
        if self.bindings.keys().any(|key| {
            !self
                .source
                .credentials
                .iter()
                .any(|value| &value.key_id == key)
        }) {
            return Err(corrupt("compute.pg.budget_binding"));
        }
        Ok(())
    }
}

pub(super) async fn load<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    source: &str,
) -> PortResult<Option<(SourceState, String)>> {
    let row=db.query_opt(&format!("SELECT source_json,source_digest,revision,lineage_digest,preferences_json,network_json,api_links_json,owner_operation_id FROM \"{schema}\".compute_management_sources WHERE workspace_id=$1 AND source_id=$2"),&[&workspace,&source]).await.map_err(database)?;
    let mut result = row
        .as_ref()
        .map(|row| source_state_row(row, source))
        .transpose()?;
    if let Some((value, _)) = &mut result {
        value.bindings = budgets::bindings(db, schema, workspace, source).await?;
        value.validate()?;
    }
    Ok(result)
}

fn source_state_row(row: &tokio_postgres::Row, source: &str) -> PortResult<(SourceState, String)> {
    let value = SourceState {
        source: decode(&field::<String>(row, 0)?)?,
        preferences: decode(&field::<String>(row, 4)?)?,
        network: field::<Option<String>>(row, 5)?
            .as_deref()
            .map(decode)
            .transpose()?,
        api_links: decode(&field::<String>(row, 6)?)?,
        bindings: BTreeMap::new(),
    };
    value.validate()?;
    if value.source.source_id != source
        || value.source.revision != unsigned(field(row, 2)?)?
        || value.source.lineage_digest.as_str() != field::<String>(row, 3)?
        || value
            .source
            .digest()
            .map_err(|_| corrupt("compute.pg.source_digest"))?
            .as_str()
            != field::<String>(row, 1)?
    {
        return Err(corrupt("compute.pg.source_identity"));
    }
    Ok((value, field(row, 7)?))
}

pub(super) async fn write(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    id: &str,
    value: Option<&SourceState>,
    owner: Option<&str>,
) -> PortResult<()> {
    let Some(value) = value else {
        db.execute(&format!("DELETE FROM \"{schema}\".compute_management_sources WHERE workspace_id=$1 AND source_id=$2"),&[&workspace,&id]).await.map_err(database)?;
        return Ok(());
    };
    value.validate()?;
    if value.source.source_id != id {
        return Err(corrupt("compute.pg.source_id"));
    }
    let owner = owner.ok_or_else(|| corrupt("compute.pg.source_owner"))?;
    let source = encode(&value.source)?;
    let preferences = encode(&value.preferences)?;
    let network = value.network.as_ref().map(encode).transpose()?;
    let links = encode(&value.api_links)?;
    let source_revision = revision(value.source.revision)?;
    let source_digest = value
        .source
        .digest()
        .map_err(|_| invalid("compute.pg.source"))?;
    db.execute(&format!("INSERT INTO \"{schema}\".compute_management_sources(workspace_id,source_id,revision,lineage_digest,source_json,source_digest,owner_operation_id,preferences_json,network_json,api_links_json) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(workspace_id,source_id) DO UPDATE SET revision=excluded.revision,lineage_digest=excluded.lineage_digest,source_json=excluded.source_json,source_digest=excluded.source_digest,owner_operation_id=excluded.owner_operation_id,preferences_json=excluded.preferences_json,network_json=excluded.network_json,api_links_json=excluded.api_links_json"),&[&workspace,&id,&source_revision,&value.source.lineage_digest.as_str(),&source,&source_digest.as_str(),&owner,&preferences,&network,&links]).await.map_err(database)?;
    db.execute(
        &format!(
            "DELETE FROM \"{schema}\".key_budget_bindings WHERE workspace_id=$1 AND source_id=$2"
        ),
        &[&workspace, &id],
    )
    .await
    .map_err(database)?;
    for (key, budget) in &value.bindings {
        db.execute(&format!("INSERT INTO \"{schema}\".key_budget_bindings(workspace_id,source_id,key_id,budget_id) VALUES($1,$2,$3,$4)"),&[&workspace,&id,&key,&budget]).await.map_err(database)?;
    }
    Ok(())
}

pub(super) async fn stage(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    operation: &OperationId,
    control: &serde_json::Value,
) -> PortResult<()> {
    let Some(raw) = control.get("compute_management_mutation") else {
        return Ok(());
    };
    let mutation: ComputeManagementMutation =
        serde_json::from_value(raw.clone()).map_err(|_| invalid("compute.pg.mutation"))?;
    let before = load(db, schema, workspace.as_str(), mutation.source_id()).await?;
    mutation
        .validate_against(before.as_ref().map(|(state, _)| &state.source))
        .map_err(|_| conflict("compute.pg.source_cas"))?;
    let removed = mutation
        .expected()
        .into_iter()
        .flat_map(|value| &value.models)
        .filter(|value| {
            !mutation.desired().is_some_and(|after| {
                after
                    .models
                    .iter()
                    .any(|kept| kept.binding_id == value.binding_id)
            })
        })
        .map(|value| value.binding_id.clone())
        .collect::<Vec<_>>();
    if !super::queries::binding_references_in(db, schema, workspace, &removed)
        .await?
        .is_empty()
    {
        return Err(conflict("compute.pg.source_in_use"));
    }
    let old_preferences = before
        .as_ref()
        .map(|(value, _)| value.preferences.clone())
        .unwrap_or_default();
    if mutation
        .preferences()
        .is_some_and(|(expected, _)| expected != &old_preferences)
    {
        return Err(conflict("compute.pg.defaults_cas"));
    }
    let preferences = management_defaults_after(&mutation, &old_preferences);
    let old_network = before.as_ref().and_then(|(value, _)| value.network.clone());
    let network = if let Some(change) = mutation.network() {
        change
            .validate(mutation.expected(), mutation.desired())
            .map_err(|_| invalid("compute.pg.network"))?;
        if change.before != old_network {
            return Err(conflict("compute.pg.network_cas"));
        }
        change.after.clone()
    } else if let Some(source) = mutation
        .desired()
        .filter(|source| source.provenance.is_native())
    {
        Some(match old_network {
            Some(value) => value,
            None => NativeSourceNetworkRecordV1::initial(source)
                .map_err(|_| invalid("compute.pg.network"))?,
        })
    } else {
        None
    };
    let old_link = before
        .as_ref()
        .and_then(|(value, _)| value.api_links.first().cloned());
    let link = if mutation.desired().is_none() {
        None
    } else if let Some((expected, after)) = mutation.api_link_change() {
        if expected != &old_link {
            return Err(conflict("compute.pg.api_link_cas"));
        }
        if let Some(after) = after {
            let target = load(db, schema, workspace.as_str(), &after.api_source_id)
                .await?
                .ok_or_else(|| conflict("compute.pg.api_target_missing"))?;
            if !target.0.source.provenance.is_native() {
                return Err(conflict("compute.pg.api_target"));
            }
        }
        after.clone()
    } else {
        old_link
    };
    let old_bindings = before
        .as_ref()
        .map(|(value, _)| value.bindings.clone())
        .unwrap_or_default();
    let budget = budget_stage(db, schema, workspace, &mutation, &old_bindings).await?;
    let after = mutation.desired().map(|source| SourceState {
        source: source.clone(),
        preferences,
        network,
        api_links: link.into_iter().collect(),
        bindings: budget.mutation.bindings_after.clone(),
    });
    if let Some(after) = &after {
        after.validate()?;
    }
    let before_json = before
        .as_ref()
        .map(|(state, _)| encode(state))
        .transpose()?;
    let after_json = after.as_ref().map(encode).transpose()?;
    let mutation_json = encode(&mutation)?;
    let budget_json = encode(&budget)?;
    let owner = before.as_ref().map(|(_, owner)| owner);
    db.execute(&format!("INSERT INTO \"{schema}\".compute_management_effects(operation_id,workspace_id,source_id,before_json,after_json,mutation_json,budget_witness_json,before_owner_operation_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8)"),&[&operation.as_str(),&workspace.as_str(),&mutation.source_id(),&before_json,&after_json,&mutation_json,&budget_json,&owner]).await.map_err(database)?;
    Ok(())
}

pub(super) async fn activate(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    operation: &str,
) -> PortResult<()> {
    let Some(row)=db.query_opt(&format!("SELECT source_id,before_json,after_json,budget_witness_json,before_owner_operation_id FROM \"{schema}\".compute_management_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&operation]).await.map_err(database)?else{return Ok(());};
    let id: String = field(&row, 0)?;
    let before: Option<SourceState> = field::<Option<String>>(&row, 1)?
        .as_deref()
        .map(decode)
        .transpose()?;
    let after: Option<SourceState> = field::<Option<String>>(&row, 2)?
        .as_deref()
        .map(decode)
        .transpose()?;
    let owner: Option<String> = field(&row, 4)?;
    let expected = match (before, owner) {
        (Some(before), Some(owner)) => Some((before, owner)),
        (None, None) => None,
        _ => return Err(corrupt("compute.pg.activation_owner")),
    };
    if load(db, schema, workspace, &id).await? != expected {
        return Err(conflict("compute.pg.activation_cas"));
    }
    let budget = decode(&field::<String>(&row, 3)?)?;
    budget_activate(db, schema, workspace, operation, &budget).await?;
    write(db, schema, workspace, &id, after.as_ref(), Some(operation)).await
}

pub(super) async fn matches(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    operation: &str,
) -> PortResult<bool> {
    let Some(row)=db.query_opt(&format!("SELECT source_id,after_json,budget_witness_json FROM \"{schema}\".compute_management_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&operation]).await.map_err(database)?else{return Ok(true);};
    let after: Option<SourceState> = field::<Option<String>>(&row, 1)?
        .as_deref()
        .map(decode)
        .transpose()?;
    let current = load(db, schema, workspace, &field::<String>(&row, 0)?).await?;
    if current.as_ref().map(|(state, _)| state) != after.as_ref()
        || current
            .as_ref()
            .is_some_and(|(_, owner)| owner != operation)
    {
        return Ok(false);
    }
    budget_matches(
        db,
        schema,
        workspace,
        operation,
        &decode(&field::<String>(&row, 2)?)?,
    )
    .await
}

pub(super) async fn restore(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    operation: &str,
) -> PortResult<bool> {
    if !matches(db, schema, workspace, operation).await? {
        return Ok(false);
    }
    let Some(row)=db.query_opt(&format!("SELECT source_id,before_json,budget_witness_json,before_owner_operation_id FROM \"{schema}\".compute_management_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&operation]).await.map_err(database)?else{return Ok(true);};
    let before: Option<SourceState> = field::<Option<String>>(&row, 1)?
        .as_deref()
        .map(decode)
        .transpose()?;
    let owner: Option<String> = field(&row, 3)?;
    budget_restore(
        db,
        schema,
        workspace,
        operation,
        &decode(&field::<String>(&row, 2)?)?,
    )
    .await?;
    write(
        db,
        schema,
        workspace,
        &field::<String>(&row, 0)?,
        before.as_ref(),
        owner.as_deref(),
    )
    .await?;
    Ok(true)
}

impl PgControlRepository {
    /// Read the source and its validated network record in one workspace snapshot.
    pub fn compute_management_source_with_network(
        &self,
        id: &str,
    ) -> PortResult<
        Option<(
            ComputeManagementSourceV2,
            Option<NativeSourceNetworkRecordV1>,
        )>,
    > {
        Ok(self
            .read_compute_source(id)?
            .map(|state| (state.source, state.network)))
    }

    fn read_compute_source(&self, id: &str) -> PortResult<Option<SourceState>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace().to_string();
        let id = id.to_owned();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("compute.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let saved = load(&tx, &schema, &workspace, &id).await?;
            tx.commit().await.map_err(database)?;
            Ok(saved.map(|(state, _)| state))
        })
    }

    pub fn compute_management_snapshot_with_network_modes(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<(
        ComputeManagementStoredSnapshotV2,
        BTreeMap<String, NativeNetworkModeV1>,
    )> {
        let (revisions, states) = self.compute_management_snapshot_states(workspace)?;
        let mut network_modes = BTreeMap::new();
        let sources = states
            .into_iter()
            .map(|state| {
                if let Some(network) = state.network {
                    network_modes.insert(network.source_id, network.policy.mode());
                }
                state.source
            })
            .collect();
        Ok((
            ComputeManagementStoredSnapshotV2 { revisions, sources },
            network_modes,
        ))
    }

    /// Read routing sources and their defaults from the same validated snapshot.
    pub fn compute_management_snapshot_with_preferences(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<(
        ComputeManagementStoredSnapshotV2,
        BTreeMap<String, SourceDefaultPreferencesV1>,
    )> {
        let (revisions, states) = self.compute_management_snapshot_states(workspace)?;
        let mut preferences = BTreeMap::new();
        let sources = states
            .into_iter()
            .map(|state| {
                preferences.insert(state.source.source_id.clone(), state.preferences);
                state.source
            })
            .collect();
        Ok((
            ComputeManagementStoredSnapshotV2 { revisions, sources },
            preferences,
        ))
    }

    fn compute_management_snapshot_states(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<(RevisionSetV1, Vec<SourceState>)> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        self.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable("compute.pg.acquire"))?;
            let tx = client.build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start().await.map_err(database)?;
            let revisions = records::revisions(&tx, &schema, workspace.as_str()).await?;
            let rows = tx.query(
                &format!("SELECT source_json,source_digest,revision,lineage_digest,preferences_json,network_json,api_links_json,owner_operation_id,source_id FROM \"{schema}\".compute_management_sources WHERE workspace_id=$1 ORDER BY source_id"),
                &[&workspace.as_str()],
            ).await.map_err(database)?;
            let mut bindings = budgets::snapshot_bindings(&tx, &schema, workspace.as_str()).await?;
            let mut states = Vec::with_capacity(rows.len());
            for row in rows {
                let source: String = field(&row, 8)?;
                let (mut saved, _) = source_state_row(&row, &source)?;
                saved.bindings = bindings.remove(&source).unwrap_or_default();
                saved.validate()?;
                states.push(saved);
            }
            tx.commit().await.map_err(database)?;
            Ok((revisions, states))
        })
    }
}

impl ComputeManagementRepositoryPort for PgControlRepository {
    fn compute_management_source(&self, id: &str) -> PortResult<Option<ComputeManagementSourceV2>> {
        Ok(self.read_compute_source(id)?.map(|state| state.source))
    }
    fn compute_management_source_by_lineage(
        &self,
        digest: &CanonicalDigest,
    ) -> PortResult<Option<ComputeManagementSourceV2>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        let digest = digest.to_string();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("compute.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let row = tx
                .query_opt(
                    &format!(
                        "SELECT source_id FROM \"{schema}\".compute_management_sources \
                         WHERE workspace_id=$1 AND lineage_digest=$2"
                    ),
                    &[&workspace, &digest],
                )
                .await
                .map_err(database)?;
            let saved = match row {
                Some(row) => load(&tx, &schema, &workspace, &field::<String>(&row, 0)?).await?,
                None => None,
            };
            tx.commit().await.map_err(database)?;
            Ok(saved.map(|(state, _)| state.source))
        })
    }
    fn compute_management_snapshot(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<ComputeManagementStoredSnapshotV2> {
        self.compute_management_snapshot_with_network_modes(workspace)
            .map(|(snapshot, _)| snapshot)
    }
    fn source_default_preferences(&self, id: &str) -> PortResult<SourceDefaultPreferencesV1> {
        Ok(self
            .read_compute_source(id)?
            .map(|state| state.preferences)
            .unwrap_or_default())
    }
    fn native_source_network(&self, id: &str) -> PortResult<Option<NativeSourceNetworkRecordV1>> {
        Ok(self
            .read_compute_source(id)?
            .and_then(|state| state.network))
    }
    fn key_budget_bindings(&self, id: &str) -> PortResult<BTreeMap<String, String>> {
        Ok(self
            .read_compute_source(id)?
            .map(|state| state.bindings)
            .unwrap_or_default())
    }
    fn key_budget_definition(&self, id: &str) -> PortResult<Option<KeyBudgetDefinitionV1>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace.to_string();
        let id = id.to_owned();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("compute.pg.acquire"))?;
            Ok(budgets::definition(&client, &schema, &workspace, &id)
                .await?
                .map(|(value, _)| value))
        })
    }
    fn compute_management_references(
        &self,
        workspace: &WorkspaceId,
        ids: &[String],
    ) -> PortResult<Vec<String>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let ids = ids.to_vec();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("compute.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let refs =
                super::queries::binding_references_in(&tx, &schema, &workspace, &ids).await?;
            tx.commit().await.map_err(database)?;
            Ok(refs)
        })
    }
    fn compute_subscription_api_links(
        &self,
        workspace: &WorkspaceId,
        source: Option<&str>,
    ) -> PortResult<Vec<ComputeSubscriptionApiLinkV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.to_string();
        let source = source.map(str::to_owned);
        self.run(move|pool|async move{
            let mut client=pool.get().await.map_err(|_|unavailable("compute.pg.acquire"))?;let tx=client.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(database)?;
            let rows=tx.query(&format!("SELECT source_id FROM \"{schema}\".compute_management_sources WHERE workspace_id=$1 AND api_links_json<>'[]' AND ($2::text IS NULL OR source_id=$2) ORDER BY source_id"),&[&workspace,&source]).await.map_err(database)?;
            let mut result=Vec::new();for row in rows {let state=load(&tx,&schema,&workspace,&field::<String>(&row,0)?).await?.ok_or_else(||corrupt("compute.pg.api_source"))?.0;for link in state.api_links {
                if load(&tx,&schema,&workspace,&link.api_source_id).await?.is_some_and(|(target,_)|!target.source.provenance.is_native()){return Err(corrupt("compute.pg.api_target"));}result.push(link);
            }}tx.commit().await.map_err(database)?;Ok(result)
        })
    }
}
