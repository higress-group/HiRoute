//! A credential's secret owner scope is independent of its consuming workspace.
//! Only verified current configuration, publication or original pending input can
//! authorize a destination material row; an existing workspace alone cannot.
use super::rows::{json, text};
use super::*;
use hiroute_domain::*;
use std::collections::BTreeSet;

struct ProviderWorkspaceClosure<'a> {
    reference: &'a CredentialRefV1,
    workspaces: BTreeSet<String>,
}
impl<'a> ProviderWorkspaceClosure<'a> {
    fn new(reference: &'a CredentialRefV1) -> Self {
        Self {
            reference,
            workspaces: BTreeSet::new(),
        }
    }
    fn workspace(&mut self, workspace: &str) -> Result<(), ImportError> {
        WorkspaceId::parse(workspace).map_err(|_| ImportError::Mapping)?;
        self.workspaces.insert(workspace.to_owned());
        Ok(())
    }
    fn configured(
        &mut self,
        workspace: &str,
        reference: &CredentialRefV1,
        pending: bool,
    ) -> Result<(), ImportError> {
        if reference.credential_id() != self.reference.credential_id() {
            return Ok(());
        }
        // A pending plan retains both the before and desired generation. Neither
        // grants material authority for another generation or changed scope.
        if pending && reference.generation() != self.reference.generation() {
            return Ok(());
        }
        if reference != self.reference {
            return Err(ImportError::Reconciliation);
        }
        self.workspace(workspace)
    }
    fn source(
        &mut self,
        workspace: &str,
        source: &ComputeManagementSourceV2,
    ) -> Result<(), ImportError> {
        source.validate().map_err(|_| ImportError::Mapping)?;
        for key in &source.credentials {
            self.configured(workspace, &key.credential, false)?;
        }
        Ok(())
    }
    fn header(
        &mut self,
        workspace: &str,
        header: &ClassifierAuthHeaderV1,
    ) -> Result<(), ImportError> {
        if header.value_secret_ref != self.reference.credential_id() {
            return Ok(());
        }
        if self.reference.owner_scope() != workspace
            || self.reference.subject() != "hirouted"
            || self.reference.purpose() != "http-header"
            || !self.reference.allowed_destinations().is_empty()
        {
            return Err(ImportError::Reconciliation);
        }
        self.workspace(workspace)
    }
    fn service(
        &mut self,
        workspace: &str,
        service: &DecisionServiceRecord,
    ) -> Result<(), ImportError> {
        if !service.validate() {
            return Err(ImportError::Mapping);
        }
        if let Some(header) = service.auth_header() {
            self.header(workspace, header)?;
        }
        Ok(())
    }
    fn pending(&mut self, operation: &OperationV1) -> Result<(), ImportError> {
        let workspace = operation.workspace_id.as_str();
        for mutation in operation.plan.secrets() {
            self.configured(workspace, mutation.credential(), true)?;
            if matches!(
                mutation.kind(),
                SecretMutationKind::Upsert | SecretMutationKind::Rebind
            ) {
                let before = mutation.credential();
                let after = CredentialRefV1::new(
                    before.credential_id(),
                    before.owner_scope(),
                    before.subject(),
                    before.purpose(),
                    mutation
                        .new_allowed_destinations()
                        .unwrap_or(before.allowed_destinations())
                        .iter()
                        .cloned(),
                    mutation
                        .expected_generation()
                        .checked_add(1)
                        .ok_or(ImportError::Mapping)?,
                )
                .map_err(|_| ImportError::Mapping)?;
                self.configured(workspace, &after, true)?;
            }
        }
        if let Some(pool) = operation.plan.credential_pool() {
            for key in &pool.desired().credentials {
                self.configured(workspace, &key.credential, true)?;
            }
        }
        Ok(())
    }
    fn candidate(
        &mut self,
        workspace: &str,
        candidate: &GatewayExecutableCandidateV2,
        sources: &[(String, ComputeManagementSourceV2)],
    ) -> Result<(), ImportError> {
        if candidate.connector_runtime != ConnectorRuntimeKind::BuiltinNative {
            return Ok(());
        }
        let binding = candidate
            .source_binding_id
            .as_deref()
            .unwrap_or(&candidate.stable_target_key);
        let owners = sources
            .iter()
            .filter(|(owner, source)| {
                owner == workspace
                    && source
                        .models
                        .iter()
                        .any(|model| model.binding_id == binding)
            })
            .collect::<Vec<_>>();
        if let Some((_, source)) = owners.first() {
            if owners.len() != 1 || !source.provenance.is_native() {
                return Err(ImportError::Reconciliation);
            }
            // The production resolver refreshes managed membership by binding;
            // a retained publication may still contain pre-rotation selectors.
            for key in source.enabled_credentials() {
                self.configured(workspace, &key.credential, false)?;
            }
            return Ok(());
        }
        if !candidate
            .credential_refs
            .iter()
            .any(|id| id == self.reference.credential_id())
        {
            return Ok(());
        }
        for profile in &candidate.protocol_profiles {
            let authentication = profile
                .connector
                .authentication
                .exact()
                .ok_or(ImportError::Mapping)?;
            if *authentication == GatewayAuthenticationSemanticsV1::None {
                continue;
            }
            let destination = profile
                .native_target
                .as_ref()
                .map(|target| target.credential_destination_ref.as_str())
                .unwrap_or(&candidate.credential_destination_ref);
            if self.reference.subject() != "hirouted"
                || self.reference.purpose() != "provider-auth"
                || !self.reference.allowed_destinations().contains(destination)
            {
                return Err(ImportError::Reconciliation);
            }
            self.workspace(workspace)?;
        }
        Ok(())
    }
    fn route(&mut self, workspace: &str, route: &RequestOwnedRouteV1) -> Result<(), ImportError> {
        let classifier = match route {
            RequestOwnedRouteV1::Branches { classifier, .. }
            | RequestOwnedRouteV1::Classified { classifier, .. } => classifier,
            RequestOwnedRouteV1::Ordered { .. } => return Ok(()),
        };
        let service = match &classifier.mode {
            ComplexityClassifierModeV1::LocalRules => return Ok(()),
            ComplexityClassifierModeV1::DecisionService { service } => {
                DecisionServiceRecord::V1((**service).clone())
            }
            ComplexityClassifierModeV1::DecisionServiceV2 { service } => {
                DecisionServiceRecord::V2((**service).clone())
            }
            ComplexityClassifierModeV1::DecisionServiceV3 { service } => {
                DecisionServiceRecord::V3((**service).clone())
            }
        };
        self.service(workspace, &service)
    }
    fn finish(self) -> Result<BTreeSet<String>, ImportError> {
        if self.workspaces.is_empty() {
            return Err(ImportError::Mapping);
        }
        Ok(self.workspaces)
    }
}

impl OfflineImportTarget {
    pub(super) fn provider_workspaces(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
        reference: &CredentialRefV1,
    ) -> Result<BTreeSet<String>, ImportError> {
        let m = source.manifest();
        let mut closure = ProviderWorkspaceClosure::new(reference);
        let mut sources = Vec::new();
        self.table(
            tx,
            m,
            DatabaseRole::Control,
            "compute_management_sources",
            |row| {
                let source: ComputeManagementSourceV2 =
                    serde_json::from_value(json(&row, "source_json")?)
                        .map_err(|_| ImportError::Mapping)?;
                let workspace = text(&row, "workspace_id")?;
                closure.source(workspace, &source)?;
                sources.push((workspace.to_owned(), source));
                Ok(())
            },
        )?;
        // Typed pools have no source workspace column. Their production mapping
        // has already resolved the original scope or refused an ambiguous source.
        // Reuse that exact sealed mapping, never fan out across workspace heads.
        for row in self.runtime.block_on(tx.query(
            &format!(
                "SELECT workspace_id,pool_json,pool_digest FROM {}.credential_pools",
                self.quoted_schema()
            ),
            &[],
        ))? {
            let pool: CredentialPoolV1 =
                serde_json::from_str(&row.get::<_, String>(1)).map_err(|_| ImportError::Mapping)?;
            pool.validate().map_err(|_| ImportError::Mapping)?;
            if CanonicalDigest::of(&pool)
                .map_err(|_| ImportError::Mapping)?
                .as_str()
                != row.get::<_, String>(2)
            {
                return Err(ImportError::Reconciliation);
            }
            for key in &pool.credentials {
                closure.configured(&row.get::<_, String>(0), &key.credential, false)?;
            }
        }
        self.table(tx, m, DatabaseRole::Control, "decision_services", |row| {
            let service: DecisionServiceRecord =
                serde_json::from_value(json(&row, "service_json")?)
                    .map_err(|_| ImportError::Mapping)?;
            closure.service(text(&row, "workspace_id")?, &service)
        })?;
        for row in self.runtime.block_on(tx.query(&format!("SELECT workspace_id,publication_revision::text,digest,publication_bytes FROM {}.gateway_publications WHERE state<>'historical'", self.quoted_schema()), &[]))? {
            let workspace = WorkspaceId::parse(row.get::<_, String>(0)).map_err(|_| ImportError::Mapping)?;
            let revision = GatewayPublicationRevision::new(row.get::<_, String>(1).parse().map_err(|_| ImportError::Mapping)?).map_err(|_| ImportError::Mapping)?;
            let digest = CanonicalDigest::parse(row.get::<_, String>(2)).map_err(|_| ImportError::Mapping)?;
            let publication = PublicationRecordV1::decode_verified(&workspace, revision, &digest, &row.get::<_, Vec<u8>>(3)).map_err(|_| ImportError::Reconciliation)?;
            for alias in &publication.aliases { for candidate in &alias.candidates { closure.candidate(workspace.as_str(), candidate, &sources)?; } }
            for plan in &publication.plans { closure.route(workspace.as_str(), &plan.body.materialized.request_owned)?; }
        }
        for id in &m.evidence.pending_operation_ids {
            let id = OperationId::parse(id).map_err(|_| ImportError::Mapping)?;
            closure.pending(&source.pending_operation(&id)?)?;
        }
        let workspaces = closure.finish()?;
        for workspace in &workspaces {
            self.epoch(tx, workspace)?;
        }
        Ok(workspaces)
    }
}

#[cfg(test)]
#[path = "provider_workspace_tests.rs"]
mod tests;
