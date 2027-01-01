//! Workload-authenticated loss-tolerant usage ingestion.
mod billing;
use crate::{ManagementHandlers, NodeIdentity, identity::ProcessEpochValidation};
pub use billing::BillingAppender;
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest,
    SyncConfigResponse,
};
use hiroute_management_storage::{
    PgPool, tier1::ReportError, workspace_directory::WorkspaceStatus,
};
use std::{future::Future, sync::Arc};
use tonic::Status;

/// Dynamic active control-epoch lookup for multi-workspace usage & wire capture RPCs.
#[tonic::async_trait]
pub trait WorkspaceEpochResolver: Send + Sync + 'static {
    async fn resolve_active_epoch(&self, workspace_id: &str) -> Result<String, Status>;
}

/// PostgreSQL-backed epoch resolver that rejects missing or archived workspaces.
#[derive(Clone)]
pub struct PgWorkspaceEpochResolver {
    pool: PgPool,
}

impl PgWorkspaceEpochResolver {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[tonic::async_trait]
impl WorkspaceEpochResolver for PgWorkspaceEpochResolver {
    async fn resolve_active_epoch(&self, workspace_id: &str) -> Result<String, Status> {
        let state = self
            .pool
            .active_workspace_epoch(workspace_id)
            .await
            .map_err(|_| Status::unavailable("workspace epoch lookup unavailable"))?;
        match state {
            Some((WorkspaceStatus::Active, Some(epoch))) if !epoch.is_empty() => Ok(epoch),
            Some((WorkspaceStatus::Active, _)) => {
                Err(Status::unavailable("workspace epoch uninitialized"))
            }
            Some((WorkspaceStatus::Archived, _)) | None => {
                Err(Status::permission_denied("workspace is not active"))
            }
        }
    }
}

#[derive(Clone)]
enum UsageScope {
    Static(Arc<(String, String)>),
    Dynamic(Arc<dyn WorkspaceEpochResolver>),
}

#[derive(Clone)]
pub struct UsageReceiver {
    pool: PgPool,
    scope: UsageScope,
    billing: Option<Arc<dyn BillingAppender>>,
}
impl UsageReceiver {
    pub fn new_direct(pool: PgPool, workspace: String, control_epoch: String) -> Self {
        Self {
            pool,
            scope: UsageScope::Static(Arc::new((workspace, control_epoch))),
            billing: None,
        }
    }

    pub fn new_multi_workspace(pool: PgPool, resolver: Arc<dyn WorkspaceEpochResolver>) -> Self {
        Self {
            pool,
            scope: UsageScope::Dynamic(resolver),
            billing: None,
        }
    }

    pub fn with_billing(mut self, billing: Arc<dyn BillingAppender>) -> Self {
        self.billing = Some(billing);
        self
    }

    pub fn with_sync_config<S, F>(self, sync: S) -> impl ManagementHandlers
    where
        S: Fn(NodeIdentity, SyncConfigRequest) -> F + Send + Sync + 'static,
        F: Future<Output = Result<SyncConfigResponse, Status>> + Send,
    {
        UsageHandlers { usage: self, sync }
    }

    pub(crate) async fn authorize_wire_source(
        &self,
        caller: &NodeIdentity,
        source: &BundleVersion,
    ) -> Result<String, Status> {
        match &self.scope {
            UsageScope::Static(scope) => {
                if caller.workspace_id != scope.0 {
                    return Err(Status::permission_denied("node/workspace mismatch"));
                }
                if source.workspace_id != scope.0 || source.control_epoch != scope.1 {
                    return Err(quarantined());
                }
                Ok(scope.1.clone())
            }
            UsageScope::Dynamic(resolver) => {
                let bound = caller.workspace_id.as_str();
                if source.workspace_id != bound {
                    return Err(Status::permission_denied(
                        "upstream capture workspace mismatch",
                    ));
                }
                let active_epoch = resolver.resolve_active_epoch(bound).await?;
                if source.control_epoch != active_epoch {
                    return Err(quarantined());
                }
                Ok(active_epoch)
            }
        }
    }

    pub async fn report_usage_batch(
        &self,
        caller: NodeIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        let (workspace, control_epoch) = match &self.scope {
            UsageScope::Static(scope) => {
                if caller.workspace_id != scope.0 {
                    return Err(Status::permission_denied("node/workspace mismatch"));
                }
                (scope.0.clone(), scope.1.clone())
            }
            UsageScope::Dynamic(resolver) => {
                let bound = caller.workspace_id.as_str();
                let epoch = resolver.resolve_active_epoch(bound).await?;
                (bound.to_owned(), epoch)
            }
        };
        authorize_direct(&caller, &request, &workspace, &control_epoch)?;
        self.pool
            .commit_direct_tier1_batch(&workspace, &control_epoch, &request)
            .await
            .map_err(direct_report_status)
    }
}
fn quarantined() -> Status {
    Status::failed_precondition("usage generation quarantined")
}

struct UsageHandlers<S> {
    usage: UsageReceiver,
    sync: S,
}

#[tonic::async_trait]
impl<S, F> ManagementHandlers for UsageHandlers<S>
where
    S: Fn(NodeIdentity, SyncConfigRequest) -> F + Send + Sync + 'static,
    F: Future<Output = Result<SyncConfigResponse, Status>> + Send,
{
    fn billing_shadow_enabled(&self, workspace: &str) -> bool {
        self.usage
            .billing
            .as_ref()
            .is_some_and(|billing| billing.enabled(workspace))
    }

    async fn append_billing_event(
        &self,
        caller: NodeIdentity,
        request: hiroute_control_protocol::v1::AppendBillingEventRequest,
    ) -> Result<hiroute_control_protocol::v1::AppendBillingEventResponse, Status> {
        self.usage.append_billing_event(caller, request).await
    }

    async fn sync_config(
        &self,
        caller: NodeIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        (self.sync)(caller, request).await
    }

    async fn report_usage_batch(
        &self,
        caller: NodeIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        self.usage.report_usage_batch(caller, request).await
    }
}

fn direct_report_status(error: ReportError) -> Status {
    match error {
        ReportError::InvalidRecord => Status::invalid_argument("invalid direct Tier 1 report"),
        ReportError::WrongScope => quarantined(),
        ReportError::DataLoss => {
            eprintln!("management direct Tier 1 report rejected: conflicting durable event");
            Status::already_exists("conflicting durable Tier 1 event")
        }
        ReportError::Storage(_) => Status::unavailable("Tier 1 commit unconfirmed"),
    }
}

fn authorize_direct(
    caller: &NodeIdentity,
    request: &ReportUsageBatchRequest,
    workspace: &str,
    control_epoch: &str,
) -> Result<(), Status> {
    let instance = request
        .instance
        .as_ref()
        .ok_or_else(|| Status::unauthenticated("missing workload identity"))?;
    if !caller.matches_instance(instance, ProcessEpochValidation::Bounded) {
        return Err(Status::permission_denied("node identity mismatch"));
    }
    if request.batch_id.is_empty() || request.records.is_empty() {
        return Err(Status::invalid_argument("invalid direct Tier 1 report"));
    }
    // ReportUsageBatchRequest has no top-level workspace_id; verify every record
    // individually so a mixed-workspace batch can never cross tenant boundaries.
    for record in &request.records {
        if let Some(version) = record.bundle_version.as_ref()
            && version.workspace_id != workspace
        {
            return Err(Status::permission_denied("usage record workspace mismatch"));
        }
    }
    if request.control_epoch != control_epoch {
        return Err(quarantined());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
