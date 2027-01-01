//! Wire capture reuses the node mTLS connection.
use async_trait::async_trait;
use hiroute_control_protocol::{
    tier2::v1::{UploadWireCaptureRequest, gateway_wire_capture_client::GatewayWireCaptureClient},
    upstream_capture::{MAX_RECEIPT_BYTES, MAX_UPLOAD_RPC_BYTES},
    v1::{BundleVersion, InstanceIdentity},
};

use super::channel::ManagementChannel;
use crate::server::core_runtime::observation::upstream_capture::{
    UploadError, UpstreamCapturePort,
};

#[async_trait]
impl UpstreamCapturePort for ManagementChannel {
    async fn upload(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        capture_id: &str,
        payload: &[u8],
    ) -> Result<bool, UploadError> {
        let message = UploadWireCaptureRequest {
            instance: Some(instance.clone()),
            source: Some(source.clone()),
            capture_id: capture_id.to_owned(),
            payload: payload.to_vec(),
        };
        let (channel, request) = self
            .prepare_rpc(message)
            .await
            .map_err(|_| UploadError::Transient)?;
        GatewayWireCaptureClient::new(channel)
            .max_encoding_message_size(MAX_UPLOAD_RPC_BYTES)
            .max_decoding_message_size(MAX_RECEIPT_BYTES)
            .upload_capture(request)
            .await
            .map(|receipt| receipt.into_inner().duplicate)
            .map_err(|status| {
                self.observe_status(&status);
                match status.code() {
                    tonic::Code::InvalidArgument
                    | tonic::Code::PermissionDenied
                    | tonic::Code::FailedPrecondition
                    | tonic::Code::NotFound
                    | tonic::Code::Unimplemented
                    | tonic::Code::AlreadyExists => UploadError::Rejected,
                    _ => UploadError::Transient,
                }
            })
    }
}
