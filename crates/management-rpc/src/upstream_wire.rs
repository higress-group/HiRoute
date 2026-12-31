//! TokenReview-authorized workload authentication for optional upstream diagnostic bodies.
use crate::{AuthBoundary, review::ProcessEpochValidation};
use hiroute_control_protocol::tier2::v1::{
    UploadWireCaptureReceipt, UploadWireCaptureRequest,
    gateway_wire_capture_server::{GatewayWireCapture, GatewayWireCaptureServer},
};
use hiroute_control_protocol::upstream_capture::{MAX_RECEIPT_BYTES, MAX_UPLOAD_RPC_BYTES};
use hiroute_management_storage::observation_query::{Error, upstream_wire::PgUpstreamWireStore};
use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::Semaphore;
use tonic::{Request, Response, Status, body::Body, server::NamedService};
use tower::Service;

const UPLOAD_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct UpstreamWireReceiver {
    store: Arc<PgUpstreamWireStore>,
    multi_workspace: bool,
    permits: Arc<Semaphore>,
    usage: crate::usage::UsageReceiver,
}
impl UpstreamWireReceiver {
    pub fn new(store: PgUpstreamWireStore, usage: crate::usage::UsageReceiver) -> Self {
        Self {
            store: Arc::new(store),
            multi_workspace: false,
            permits: Arc::new(Semaphore::new(4)),
            usage,
        }
    }

    pub fn new_multi_workspace(
        store: PgUpstreamWireStore,
        usage: crate::usage::UsageReceiver,
    ) -> Self {
        Self {
            store: Arc::new(store),
            multi_workspace: true,
            permits: Arc::new(Semaphore::new(4)),
            usage,
        }
    }
}
pub struct UpstreamWireRpc {
    auth: AuthBoundary,
    receiver: UpstreamWireReceiver,
}
pub(crate) fn service(
    auth: AuthBoundary,
    receiver: UpstreamWireReceiver,
) -> WireUploadService<GatewayWireCaptureServer<UpstreamWireRpc>> {
    let permits = receiver.permits.clone();
    let inner = GatewayWireCaptureServer::new(UpstreamWireRpc { auth, receiver })
        .max_decoding_message_size(MAX_UPLOAD_RPC_BYTES)
        .max_encoding_message_size(MAX_RECEIPT_BYTES);
    WireUploadService { inner, permits }
}

/// Admission wraps only the diagnostic service and starts before unary decoding.
/// Its deadline also frees slots when a peer stalls while sending the body.
#[derive(Clone)]
pub(crate) struct WireUploadService<S> {
    inner: S,
    permits: Arc<Semaphore>,
}

impl<S: NamedService> NamedService for WireUploadService<S> {
    const NAME: &'static str = S::NAME;
}

impl<S> Service<http::Request<Body>> for WireUploadService<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>, Error = Infallible>,
    S::Future: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return Box::pin(async {
                Ok(Status::resource_exhausted("upstream capture receiver busy").into_http())
            });
        };
        let pending = self.inner.call(request);
        Box::pin(async move {
            let _permit = permit;
            match tokio::time::timeout(UPLOAD_DEADLINE, pending).await {
                Ok(result) => result,
                Err(_) => {
                    Ok(Status::deadline_exceeded("upstream capture deadline elapsed").into_http())
                }
            }
        })
    }
}
fn status(error: Error) -> Status {
    match error {
        Error::Unauthorized => Status::permission_denied("upstream capture not authorized"),
        Error::InvalidQuery => Status::invalid_argument("invalid upstream capture"),
        Error::RevisionConflict => Status::already_exists("upstream capture identity conflict"),
        Error::StalePreview => Status::failed_precondition("upstream capture retired"),
        Error::NotFound => Status::unavailable("upstream capture request not committed"),
        Error::ScopeTooLarge => {
            Status::resource_exhausted("upstream capture retention budget exceeded")
        }
        Error::ReadTimeout => Status::deadline_exceeded("upstream capture deadline elapsed"),
        _ => Status::unavailable("upstream capture commit unconfirmed"),
    }
}
#[tonic::async_trait]
impl GatewayWireCapture for UpstreamWireRpc {
    async fn upload_capture(
        &self,
        request: Request<UploadWireCaptureRequest>,
    ) -> Result<Response<UploadWireCaptureReceipt>, Status> {
        let deadline = crate::auth::review_deadline(&request, UPLOAD_DEADLINE)?;
        let caller = self
            .auth
            .check(&request, request.get_ref().instance.as_ref())
            .await?;
        if !request.get_ref().instance.as_ref().is_some_and(|instance| {
            caller.matches_instance(instance, ProcessEpochValidation::Bounded)
        }) {
            return Err(Status::permission_denied(
                "upstream capture workload mismatch",
            ));
        }
        let value = request.into_inner();
        let instance = value
            .instance
            .ok_or_else(|| Status::invalid_argument("missing upstream capture instance"))?;
        let source = value
            .source
            .ok_or_else(|| Status::invalid_argument("missing upstream capture source"))?;
        let active_epoch = self
            .receiver
            .usage
            .authorize_wire_source(&caller, &source)
            .await?;
        let store = if self.receiver.multi_workspace {
            let workspace = hiroute_domain::WorkspaceId::parse(&source.workspace_id)
                .map_err(|_| Status::permission_denied("invalid upstream capture workspace"))?;
            Arc::new(
                self.receiver
                    .store
                    .for_workspace(workspace, active_epoch)
                    .map_err(status)?,
            )
        } else {
            Arc::clone(&self.receiver.store)
        };
        let authorize_origin = |record: &hiroute_control_protocol::v1::UsageRecord| {
            record.bundle_version.as_ref().is_some_and(|version| {
                version.workspace_id == source.workspace_id
                    && version.control_epoch == source.control_epoch
            })
        };
        let duplicate = tokio::time::timeout_at(
            deadline,
            store.receive(
                &instance,
                &source,
                &value.capture_id,
                &value.payload,
                deadline.into_std(),
                &authorize_origin,
            ),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("upstream capture deadline elapsed"))?
        .map_err(status)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(Status::deadline_exceeded(
                "upstream capture deadline elapsed",
            ));
        }
        Ok(Response::new(UploadWireCaptureReceipt { duplicate }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn wire_upload_credit_bounds_requests_before_the_generated_service() {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = tower::service_fn({
            let calls = calls.clone();
            move |_: http::Request<Body>| {
                calls.fetch_add(1, Ordering::Relaxed);
                std::future::pending::<Result<http::Response<Body>, Infallible>>()
            }
        });
        let mut service = WireUploadService {
            inner,
            permits: Arc::new(Semaphore::new(4)),
        };
        let request = || http::Request::new(Body::empty());
        let mut pending: Vec<_> = (0..4).map(|_| service.call(request())).collect();
        let rejected = service.call(request()).await.unwrap();
        assert_eq!(rejected.headers()["grpc-status"], "8");
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        pending.pop();
        let admitted = service.call(request());
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        drop(admitted);
    }
}
