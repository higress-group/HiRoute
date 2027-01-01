//! Optional authenticated append service, sharing the control-plane TLS boundary.
use crate::{AuthBoundary, ManagementHandlers, auth};
use hiroute_control_protocol::v1::{
    AppendBillingEventRequest, AppendBillingEventResponse,
    gateway_billing_server::{GatewayBilling, GatewayBillingServer},
};
use std::{sync::Arc, time::Duration};
use tonic::{Request, Response, Status};

struct BillingRpc<H> {
    auth: AuthBoundary,
    handlers: Arc<H>,
}

pub(crate) fn service<H: ManagementHandlers>(
    auth: AuthBoundary,
    handlers: Arc<H>,
) -> GatewayBillingServer<impl GatewayBilling> {
    GatewayBillingServer::new(BillingRpc { auth, handlers })
        .max_decoding_message_size(hiroute_control_protocol::billing::MAX_ENVELOPE_BYTES)
}

#[tonic::async_trait]
impl<H: ManagementHandlers> GatewayBilling for BillingRpc<H> {
    async fn append(
        &self,
        request: Request<AppendBillingEventRequest>,
    ) -> Result<Response<AppendBillingEventResponse>, Status> {
        let deadline = auth::rpc_deadline(&request, Duration::from_secs(5))?;
        tokio::time::timeout_at(deadline, async {
            let caller = self
                .auth
                .check(&request, request.get_ref().instance.as_ref())
                .await?;
            self.handlers
                .append_billing_event(Arc::unwrap_or_clone(caller), request.into_inner())
                .await
                .map(Response::new)
        })
        .await
        .map_err(|_| Status::deadline_exceeded("billing append confirmation deadline elapsed"))?
    }
}
