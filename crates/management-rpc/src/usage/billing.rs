//! Live authorization precedes every append. Persisted events retain the authenticated
//! source so later consumers do not require the original Gateway process to survive.
use super::UsageReceiver;
use crate::{NodeIdentity, identity::ProcessEpochValidation};
use hiroute_control_protocol::{
    billing::{AuthenticatedBillingEvent, BillingEvent},
    v1::{AppendBillingEventRequest, AppendBillingEventResponse},
};
use hiroute_management_storage::PgError;
use tonic::Status;

/// The composition root supplies a real durable writer before enabling shadow ingress.
/// Success means the configured Redis persistence confirmation has completed.
#[tonic::async_trait]
pub trait BillingAppender: Send + Sync + 'static {
    fn enabled(&self, workspace: &str) -> bool;

    async fn append(&self, workspace: &str, payload: &[u8]) -> Result<String, Status>;
}

impl UsageReceiver {
    pub async fn append_billing_event(
        &self,
        caller: NodeIdentity,
        request: AppendBillingEventRequest,
    ) -> Result<AppendBillingEventResponse, Status> {
        let appender = self
            .billing
            .as_ref()
            .ok_or_else(|| Status::unimplemented("shadow billing ingress is disabled"))?;
        if !appender.enabled(&caller.workspace_id) {
            return Err(Status::unimplemented(
                "shadow billing ingress is disabled for workspace",
            ));
        }
        let (instance, source, event) = validate(&caller, &request)?;
        self.authorize_wire_source(&caller, source).await?;
        self.pool
            .authorize_billing_source(
                &caller.workspace_id,
                &source.control_epoch,
                instance,
                source.bundle_revision,
            )
            .await
            .map_err(|error| match error {
                PgError::Permission => Status::permission_denied("billing source is not current"),
                _ => Status::unavailable("billing source validation unavailable"),
            })?;
        let envelope = AuthenticatedBillingEvent {
            version: 1,
            workspace_id: caller.workspace_id.clone(),
            control_epoch: source.control_epoch.clone(),
            node_id: caller.node_id,
            process_epoch: instance.process_epoch.clone(),
            node_generation: caller.node_generation,
            bundle_revision: source.bundle_revision,
            event,
        };
        let payload = envelope
            .encode()
            .ok_or_else(|| Status::invalid_argument("invalid billing event envelope"))?;
        let stream_id = appender.append(&caller.workspace_id, &payload).await?;
        if stream_id.is_empty() {
            return Err(Status::unavailable("billing append confirmation absent"));
        }
        Ok(AppendBillingEventResponse { stream_id })
    }
}

fn validate<'a>(
    caller: &NodeIdentity,
    request: &'a AppendBillingEventRequest,
) -> Result<
    (
        &'a hiroute_control_protocol::v1::InstanceIdentity,
        &'a hiroute_control_protocol::v1::BundleVersion,
        BillingEvent,
    ),
    Status,
> {
    let instance = request
        .instance
        .as_ref()
        .ok_or_else(|| Status::permission_denied("billing process identity absent"))?;
    if !caller.matches_instance(instance, ProcessEpochValidation::Portable) {
        return Err(Status::permission_denied("billing node identity mismatch"));
    }
    let source = request
        .bundle_version
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("billing bundle version absent"))?;
    if source.workspace_id != caller.workspace_id {
        return Err(Status::permission_denied("billing workspace mismatch"));
    }
    if source.control_epoch.is_empty() || source.bundle_revision == 0 {
        return Err(Status::invalid_argument("invalid billing bundle version"));
    }
    let event = BillingEvent::decode(&request.event)
        .ok_or_else(|| Status::invalid_argument("invalid billing event"))?;
    Ok((instance, source, event))
}

#[cfg(test)]
mod tests;
