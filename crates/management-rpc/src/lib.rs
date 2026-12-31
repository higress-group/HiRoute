//! TLS and Kubernetes authentication boundary shared by the enterprise management RPCs.
mod auth;
mod review;
pub mod tier2;
mod tls;
pub mod upstream_wire;
pub mod usage;

pub use auth::{AuthBoundary, AuthorizedWorkload, WorkloadAuthorizer};
pub use review::{
    AUDIENCE, AllowedServiceAccount, KubeReviewCacheConfig, KubeReviewConfig, KubeTokenReviewer,
    ReviewError, WorkloadIdentity,
};
pub use tls::{ProjectedTls, TlsEvent};

use std::{future::Future, io, sync::Arc, time::Duration};

use hiroute_control_protocol::v1::{
    ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
    gateway_control_server::{GatewayControl, GatewayControlServer},
};
use tokio::net::TcpListener;
use tonic::{Request, Response, Status};
use tower::util::MapRequestLayer;

/// The management process supplies its configuration and accounting handlers here.
/// Both receive the reviewed Pod identity. Bearer metadata stays inside this crate.
#[tonic::async_trait]
pub trait ManagementHandlers: Send + Sync + 'static {
    async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status>;

    async fn report_usage_batch(
        &self,
        caller: WorkloadIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status>;
}

struct ManagementRpc<H> {
    auth: AuthBoundary,
    handlers: H,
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
        self.handlers
            .sync_config(Arc::unwrap_or_clone(caller), request.into_inner())
            .await
            .map(Response::new)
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
/// The frozen T05 trait and its two generated RPCs remain source/wire compatible.
#[derive(Default)]
pub struct InternalServices {
    pub tier2: Option<tier2::Tier2Receiver>,
    pub upstream_wire: Option<upstream_wire::UpstreamWireReceiver>,
}

/// Optional internal evidence services share the exact TLS stream, token-review
/// permits, request arrival/deadline stamping and process shutdown.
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
    let incoming = tls.incoming(listener, Duration::from_secs(10), 128)?;
    let tier2 = internal
        .tier2
        .map(|receiver| tier2::wire::service(auth.clone(), receiver));
    let upstream_wire = internal
        .upstream_wire
        .map(|receiver| upstream_wire::service(auth.clone(), receiver));
    let server = tonic::transport::Server::builder()
        .layer(MapRequestLayer::new(auth::stamp_arrival))
        .add_service(GatewayControlServer::new(ManagementRpc { auth, handlers }))
        .add_optional_service(tier2)
        .add_optional_service(upstream_wire)
        .serve_with_incoming_shutdown(incoming, shutdown);
    tokio::select! {
        result = server => Ok(result?),
        result = tls.watch(reload_interval, std::future::pending()) => Ok(result?),
    }
}
