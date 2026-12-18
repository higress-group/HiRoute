//! Authenticated WAL delivery follows the Gateway listener lifecycle.
use std::sync::Arc;

use async_trait::async_trait;
use hiroute_control_protocol::loss::v1::{ReportLossEvidenceRequest, ReportLossEvidenceResponse};
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use pingora_core::{server::ShutdownWatch, services::background::BackgroundService};
use tokio::sync::watch;

use super::channel::ManagementChannel;
use crate::server::core_runtime::observation::wal::{
    Tier1Wal,
    loss::{LossReportPort, run_loss_reporter},
    reporter::{
        ReportGeneration, ReportUnavailable, ReporterDrain, UsageReportPort,
        run_reporter_with_drain,
    },
};

#[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
#[path = "loss_metadata.rs"]
mod loss_metadata;
#[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
#[path = "usage_metadata.rs"]
pub(super) mod metadata;

#[async_trait]
impl UsageReportPort for ManagementChannel {
    async fn report_usage_batch(
        &self,
        batch: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportUnavailable> {
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        let observation = metadata::Observation::start(&batch);
        let (mut client, request) = match self.prepare(batch).await {
            Ok(value) => value,
            Err(_) => {
                #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                if let Some(observation) = observation {
                    observation.finish("prepare_error", None, None);
                }
                return Err(ReportUnavailable);
            }
        };
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation.as_ref() {
            observation.dispatched();
        }
        let result = client.report_usage_batch(request).await;
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation {
            match &result {
                Ok(response) => {
                    observation.finish("response_received", Some(response.get_ref()), None)
                }
                Err(error) => {
                    observation.finish("rpc_error", None, Some(&format!("{:?}", error.code())))
                }
            }
        }
        result
            .map(tonic::Response::into_inner)
            .map_err(|_| ReportUnavailable)
    }
}

#[async_trait]
impl LossReportPort for ManagementChannel {
    async fn report_loss_evidence(
        &self,
        evidence: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, ReportUnavailable> {
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        let observation = loss_metadata::Observation::start(&evidence);
        let (channel, request) = match self.prepare_rpc(evidence).await {
            Ok(value) => value,
            Err(_) => {
                #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                if let Some(observation) = observation {
                    observation.finish("prepare_error", None, None);
                }
                return Err(ReportUnavailable);
            }
        };
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation.as_ref() {
            observation.dispatched();
        }
        let result = hiroute_control_protocol::loss::v1::gateway_loss_report_client::GatewayLossReportClient::new(channel)
            .report_loss_evidence(request)
            .await;
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation {
            match &result {
                Ok(response) => {
                    observation.finish("response_received", Some(response.get_ref()), None)
                }
                Err(error) => {
                    observation.finish("rpc_error", None, Some(&format!("{:?}", error.code())))
                }
            }
        }
        result
            .map(tonic::Response::into_inner)
            .map_err(|_| ReportUnavailable)
    }
}

pub(in crate::server) struct UsageService {
    pub(super) wal: Arc<Tier1Wal>,
    pub(super) channel: ManagementChannel,
    pub(super) identity: InstanceIdentity,
    pub(super) generations: watch::Receiver<Option<ReportGeneration>>,
    pub(in crate::server) drain: Arc<ReporterDrain>,
}

#[async_trait]
impl BackgroundService for UsageService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let delivery = async {
            if let Err(error) = run_reporter_with_drain(
                self.wal.clone(),
                self.identity.clone(),
                self.generations.clone(),
                Arc::new(self.channel.clone()),
                self.drain.clone(),
            )
            .await
            {
                eprintln!("gateway WAL reporting stopped: {error}");
            }
        };
        let losses = async {
            if let Err(error) = run_loss_reporter(
                self.wal.clone(),
                self.identity.clone(),
                self.generations.clone(),
                Arc::new(self.channel.clone()),
            )
            .await
            {
                eprintln!("gateway loss reporting stopped: {error}");
            }
        };
        // Keep the independent loss service alive during the ordered drain,
        // including after an ordinary WAL storage failure. Neither reporter
        // borrows acknowledgement or reclamation rights from the other.
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => {}
            _ = async { tokio::join!(delivery, losses) } => {}
        }
    }
}
