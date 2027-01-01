//! TLS and platform-independent node authorization for management RPCs.
mod auth;
mod billing;
mod enrollment;
mod identity;
pub mod tier2;
mod tls;
pub mod upstream_wire;
pub mod usage;

pub use auth::AuthBoundary;
pub use identity::NodeIdentity;
pub use tls::{ProjectedTls, TlsEvent};
pub use usage::BillingAppender;

use std::{future::Future, io, sync::Arc, time::Duration};

use hiroute_control_protocol::v1::{
    AppendBillingEventRequest, AppendBillingEventResponse, ReportUsageBatchRequest,
    ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
    gateway_control_server::{GatewayControl, GatewayControlServer},
};
use tokio::net::TcpListener;
use tonic::{Request, Response, Status};
use tower::util::MapRequestLayer;

/// The management process supplies its configuration and accounting handlers here.
/// Both receive the certificate-bound node identity and its current workspace grant.
#[tonic::async_trait]
pub trait ManagementHandlers: Send + Sync + 'static {
    fn billing_shadow_enabled(&self, _workspace: &str) -> bool {
        false
    }

    async fn append_billing_event(
        &self,
        _caller: NodeIdentity,
        _request: AppendBillingEventRequest,
    ) -> Result<AppendBillingEventResponse, Status> {
        Err(Status::unimplemented("shadow billing ingress is disabled"))
    }

    async fn sync_config(
        &self,
        caller: NodeIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status>;

    async fn report_usage_batch(
        &self,
        caller: NodeIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status>;
}

struct ManagementRpc<H> {
    auth: AuthBoundary,
    handlers: Arc<H>,
}

#[tonic::async_trait]
impl<H: ManagementHandlers> GatewayControl for ManagementRpc<H> {
    async fn sync_config(
        &self,
        request: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        let caller = self
            .auth
            .check(&request, request.get_ref().instance.as_ref())
            .await?;
        let billing = self.handlers.billing_shadow_enabled(&caller.workspace_id);
        let body = self
            .handlers
            .sync_config(Arc::unwrap_or_clone(caller), request.into_inner())
            .await?;
        let mut response = Response::new(body);
        if billing {
            response.metadata_mut().insert(
                hiroute_control_protocol::billing::SHADOW_HEADER,
                hiroute_control_protocol::billing::SHADOW_VERSION
                    .parse()
                    .unwrap(),
            );
        }
        Ok(response)
    }

    async fn report_usage_batch(
        &self,
        request: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        let caller = self
            .auth
            .check(&request, request.get_ref().instance.as_ref())
            .await?;
        self.handlers
            .report_usage_batch(Arc::unwrap_or_clone(caller), request.into_inner())
            .await
            .map(Response::new)
    }
}

/// Additional internal services are absent unless the process supplies their real owners.
/// All services share the same current node authorization boundary.
#[derive(Default)]
pub struct InternalServices {
    pub tier2: Option<tier2::Tier2Receiver>,
    pub upstream_wire: Option<upstream_wire::UpstreamWireReceiver>,
}

/// Internal evidence services share node authentication, request deadlines and shutdown.
pub async fn serve_with_internal<H, F>(
    listener: TcpListener,
    tls: Arc<ProjectedTls>,
    reload_interval: Duration,
    auth: AuthBoundary,
    handlers: H,
    internal: InternalServices,
    shutdown: F,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    H: ManagementHandlers,
    F: Future<Output = ()>,
{
    if reload_interval.is_zero() {
        return Err(io::Error::other("TLS reload interval must be positive").into());
    }
    let incoming = tls.incoming_with_client_verifier(
        listener,
        Duration::from_secs(10),
        128,
        auth.0.issuer.verifier()?,
    )?;
    let enrollment = enrollment::service(auth.clone());
    let tier2 = internal
        .tier2
        .map(|receiver| tier2::wire::service(auth.clone(), receiver));
    let upstream_wire = internal
        .upstream_wire
        .map(|receiver| upstream_wire::service(auth.clone(), receiver));
    let handlers = Arc::new(handlers);
    let billing = billing::service(auth.clone(), handlers.clone());
    let server = tonic::transport::Server::builder()
        .layer(MapRequestLayer::new(auth::stamp_arrival))
        .add_service(GatewayControlServer::new(ManagementRpc { auth, handlers }))
        .add_service(enrollment)
        .add_service(billing)
        .add_optional_service(tier2)
        .add_optional_service(upstream_wire)
        .serve_with_incoming_shutdown(incoming, shutdown);
    tokio::select! {
        result = server => Ok(result?),
        result = tls.watch(reload_interval, std::future::pending()) => Ok(result?),
    }
}
