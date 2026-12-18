//! Optional internal evidence service. It shares TLS/review admission, never usage ACKs.
use std::sync::Arc;

use hiroute_control_protocol::loss::v1::{
    ReportLossEvidenceRequest, ReportLossEvidenceResponse,
    gateway_loss_report_server::{GatewayLossReport, GatewayLossReportServer},
};
use tonic::{Request, Response, Status};

use crate::{AuthBoundary, WorkloadIdentity};

// Client authentication runs inside the RPC handler. Bound the frame before
// decoding and TokenReview. Gateway loss batches carry one startup registration
// and up to 32 gap records.
const MAX_LOSS_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[tonic::async_trait]
pub trait LossHandlers: Send + Sync + 'static {
    async fn report_loss_evidence(
        &self,
        caller: WorkloadIdentity,
        request: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, Status>;
}

pub struct LossRpc {
    auth: AuthBoundary,
    handlers: Arc<dyn LossHandlers>,
}

pub fn service(
    auth: AuthBoundary,
    handlers: Arc<dyn LossHandlers>,
) -> GatewayLossReportServer<LossRpc> {
    GatewayLossReportServer::new(LossRpc { auth, handlers })
        .max_decoding_message_size(MAX_LOSS_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_LOSS_MESSAGE_BYTES)
}

#[tonic::async_trait]
impl GatewayLossReport for LossRpc {
    async fn report_loss_evidence(
        &self,
        request: Request<ReportLossEvidenceRequest>,
    ) -> Result<Response<ReportLossEvidenceResponse>, Status> {
        let caller = self
            .auth
            .check(&request, request.get_ref().instance.as_ref())
            .await?;
        self.handlers
            .report_loss_evidence(caller, request.into_inner())
            .await
            .map(Response::new)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hiroute_control_protocol::loss::v1::gateway_loss_report_client::GatewayLossReportClient;
    use tonic::Code;

    use super::*;
    use crate::{AllowedServiceAccount, KubeReviewConfig, KubeTokenReviewer};

    struct UnexpectedDispatch;

    #[tonic::async_trait]
    impl LossHandlers for UnexpectedDispatch {
        async fn report_loss_evidence(
            &self,
            _caller: WorkloadIdentity,
            _request: ReportLossEvidenceRequest,
        ) -> Result<ReportLossEvidenceResponse, Status> {
            panic!("unreviewed request reached the loss handler");
        }
    }

    #[tokio::test]
    async fn loss_rpc_rejects_oversized_frames_before_authentication() {
        let ca = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let reviewer = KubeTokenReviewer::new(KubeReviewConfig {
            api_server: "https://localhost".into(),
            ca_pem: ca.cert.pem().into_bytes(),
            bearer_token_file: "unused-in-this-test".into(),
        })
        .unwrap();
        let auth = AuthBoundary::new(
            reviewer,
            AllowedServiceAccount {
                namespace: "gateway-system".into(),
                service_account: "gateway".into(),
            },
            Duration::from_secs(1),
            1,
        )
        .unwrap();
        let mut client = GatewayLossReportClient::new(service(auth, Arc::new(UnexpectedDispatch)));

        let error = client
            .report_loss_evidence(ReportLossEvidenceRequest {
                registration: vec![0; MAX_LOSS_MESSAGE_BYTES],
                ..Default::default()
            })
            .await
            .err()
            .expect("tonic must reject an oversized loss request");
        assert_eq!(error.code(), Code::OutOfRange);

        let error = client
            .report_loss_evidence(ReportLossEvidenceRequest::default())
            .await
            .err()
            .expect("the in-budget request must require authentication");
        assert_eq!(error.code(), Code::Unauthenticated);
    }
}
