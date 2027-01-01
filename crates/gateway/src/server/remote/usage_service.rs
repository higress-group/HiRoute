//! Authenticated usage delivery follows the Gateway listener lifecycle.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use pingora_core::{server::ShutdownWatch, services::background::BackgroundService};
use tokio::sync::watch;

use super::channel::ManagementChannel;
use crate::server::core_runtime::observation::direct_usage::{
    DirectUsageBuffer, DirectUsageReportPort, ReportErrorKind, ReportGeneration, ReporterDrain,
    run_direct_reporter_with_drain,
};

impl ManagementChannel {
    async fn submit_usage_batch(
        &self,
        batch: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportErrorKind> {
        let (mut client, request) = self
            .prepare(batch)
            .await
            .map_err(|_| ReportErrorKind::Retryable)?;
        client
            .report_usage_batch(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| {
                self.observe_status(&status);
                report_error_kind(status.code())
            })
    }
}

fn report_error_kind(code: tonic::Code) -> ReportErrorKind {
    match code {
        tonic::Code::InvalidArgument | tonic::Code::AlreadyExists | tonic::Code::DataLoss => {
            ReportErrorKind::Rejected
        }
        _ => ReportErrorKind::Retryable,
    }
}

#[async_trait]
impl DirectUsageReportPort for ManagementChannel {
    async fn report_direct_usage_batch(
        &self,
        batch: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportErrorKind> {
        self.submit_usage_batch(batch).await
    }
}

pub(in crate::server) struct UsageService {
    pub(super) buffer: Arc<DirectUsageBuffer>,
    pub(super) channel: ManagementChannel,
    pub(super) identity: InstanceIdentity,
    pub(super) generations: watch::Receiver<Option<ReportGeneration>>,
    pub(super) drain: Arc<ReporterDrain>,
}

pub(in crate::server) struct UsageDrain {
    pub(in crate::server) reporter: Arc<ReporterDrain>,
    pub(in crate::server) direct: Arc<DirectUsageBuffer>,
}

impl UsageService {
    pub(in crate::server) fn drain_handle(&self) -> UsageDrain {
        UsageDrain {
            reporter: self.drain.clone(),
            direct: self.buffer.clone(),
        }
    }

    pub(in crate::server) fn service_name(&self) -> &'static str {
        "management direct usage reporting"
    }

    async fn run(&self) {
        if let Err(error) = run_direct_reporter_with_drain(
            self.buffer.clone(),
            self.identity.clone(),
            self.generations.clone(),
            Arc::new(self.channel.clone()),
            self.drain.clone(),
        )
        .await
        {
            eprintln!("gateway direct usage reporting stopped: {error}");
        }
    }
}

impl UsageDrain {
    pub(in crate::server) async fn finish(&self, window: Duration) -> String {
        let _ = self.reporter.drain(window).await;
        match self.direct.discard_pending() {
            0 => "direct_usage=flushed".into(),
            count => format!("direct_usage=dropped:{count}"),
        }
    }
}

#[async_trait]
impl BackgroundService for UsageService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => {}
            _ = self.run() => {}
        }
    }
}
