//! The optional evidence service must coexist with an unchanged GatewayControl server trait.
use hiroute_control_protocol::{loss::v1::*, v1::InstanceIdentity};
use prost::Message;
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

struct LossPeer;
#[tonic::async_trait]
impl gateway_loss_report_server::GatewayLossReport for LossPeer {
    async fn report_loss_evidence(
        &self,
        request: Request<ReportLossEvidenceRequest>,
    ) -> Result<Response<ReportLossEvidenceResponse>, Status> {
        let request = request.into_inner();
        assert_eq!(request.instance.unwrap().pod_uid, "original-pod");
        assert_eq!(request.registration, b"original-registration");
        assert_eq!(request.declarations, [b"original-gap".to_vec()]);
        Ok(Response::new(ReportLossEvidenceResponse {
            control_epoch: request.control_epoch,
            batch_id: request.batch_id,
        }))
    }
}
#[tokio::test]
async fn internal_loss_service_preserves_evidence_only_receipt_and_shared_identity_type() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(gateway_loss_report_server::GatewayLossReportServer::new(
                LossPeer,
            ))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let mut client =
        gateway_loss_report_client::GatewayLossReportClient::connect(format!("http://{address}"))
            .await
            .unwrap();
    let reply = client
        .report_loss_evidence(ReportLossEvidenceRequest {
            instance: Some(InstanceIdentity {
                pod_uid: "original-pod".into(),
                ..Default::default()
            }),
            workspace_id: "workspace".into(),
            control_epoch: "epoch".into(),
            batch_id: "batch".into(),
            registration: b"original-registration".to_vec(),
            declarations: vec![b"original-gap".to_vec()],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.control_epoch, "epoch");
    assert_eq!(reply.batch_id, "batch");
    // Exactly the two receipt fields, with no ordinary durable watermark carrier.
    assert_eq!(
        reply.encode_to_vec(),
        [
            b'\n', 5, b'e', b'p', b'o', b'c', b'h', 18, 5, b'b', b'a', b't', b'c', b'h'
        ]
    );
    stop.send(()).unwrap();
    task.await.unwrap();
}
