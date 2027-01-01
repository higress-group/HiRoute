//! Opt-in shadow transport. The active bundle pins both the destination and
//! the attempt's original version. A missing negotiation never opens a writer.
use super::channel::ManagementChannel;
use crate::ports::BillingSink;
use hiroute_control_protocol::{
    billing::{BillingEvent, SHADOW_HEADER, SHADOW_VERSION},
    v1::{
        AppendBillingEventRequest, BundleVersion, InstanceIdentity,
        gateway_billing_client::GatewayBillingClient,
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

pub(super) struct ShadowSink {
    channel: ManagementChannel,
    identity: InstanceIdentity,
    failures: AtomicU64,
}

impl ShadowSink {
    pub(super) fn negotiated(
        metadata: &tonic::metadata::MetadataMap,
        channel: &ManagementChannel,
        identity: &InstanceIdentity,
    ) -> Option<Arc<dyn BillingSink>> {
        if metadata.get(SHADOW_HEADER)?.to_str().ok()? != SHADOW_VERSION {
            return None;
        }
        Some(Arc::new(Self {
            channel: channel.clone(),
            identity: identity.clone(),
            failures: AtomicU64::new(0),
        }))
    }
}

impl ManagementChannel {
    /// Send only through the authenticated connection for this process.
    pub async fn append_billing_event(
        &self,
        message: AppendBillingEventRequest,
    ) -> Result<String, tonic::Status> {
        let (channel, mut request) = self
            .prepare_rpc(message)
            .await
            .map_err(|_| tonic::Status::unavailable("billing channel unavailable"))?;
        request.set_timeout(Duration::from_millis(400));
        let id = GatewayBillingClient::new(channel)
            .append(request)
            .await
            .inspect_err(|status| self.observe_status(status))?
            .into_inner()
            .stream_id;
        if id.is_empty() {
            return Err(tonic::Status::data_loss("billing confirmation missing"));
        }
        Ok(id)
    }
}

#[async_trait::async_trait]
impl BillingSink for ShadowSink {
    async fn record(
        &self,
        workspace: &str,
        control_epoch: &str,
        bundle_revision: u64,
        event: &BillingEvent,
    ) -> Result<(), ()> {
        let attempt = async {
            let message = AppendBillingEventRequest {
                instance: Some(self.identity.clone()),
                bundle_version: Some(BundleVersion {
                    workspace_id: workspace.to_owned(),
                    control_epoch: control_epoch.to_owned(),
                    bundle_revision,
                    bundle_sha256: Vec::new(),
                }),
                event: event.encode().ok_or(())?,
            };
            self.channel
                .append_billing_event(message)
                .await
                .map(|_| ())
                .map_err(|_| ())
        };
        if matches!(
            tokio::time::timeout(Duration::from_millis(450), attempt).await,
            Ok(Ok(()))
        ) {
            return Ok(());
        }
        let failures = self
            .failures
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if failures.is_power_of_two() {
            eprintln!("gateway billing shadow confirmation unavailable count={failures}");
        }
        Err(())
    }
}
