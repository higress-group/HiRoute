//! The management owner closes and joins the authenticated listener.
use std::{
    net::{SocketAddr, TcpListener},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use hiroute_management_rpc::{AuthBoundary, InternalServices, ManagementHandlers, ProjectedTls};
use tokio_util::sync::CancellationToken;

impl super::ManagementHandle {
    /// Attach the T09 transport to this live management process. Internal
    /// services retain this same authenticated listener and runtime lifetime.
    pub fn start_rpc_with_internal<H: ManagementHandlers>(
        &mut self,
        listener: TcpListener,
        tls: Arc<ProjectedTls>,
        reload_interval: Duration,
        auth: AuthBoundary,
        handlers: H,
        internal: InternalServices,
    ) -> Result<SocketAddr, String> {
        if self.stopped || self.rpc.is_some() {
            return Err("management RPC is already attached or management is stopped".into());
        }
        let (rpc, address) = Handle::start(
            self.executor.handle(),
            listener,
            tls,
            reload_interval,
            auth,
            handlers,
            internal,
        )?;
        self.rpc = Some(rpc);
        Ok(address)
    }
}

pub(super) struct Handle {
    stop: CancellationToken,
    graceful_drain: Arc<AtomicBool>,
    completion: mpsc::Receiver<Result<(), String>>,
    outcome: Option<Result<(), String>>,
}

impl Handle {
    fn start<H: ManagementHandlers>(
        runtime: &tokio::runtime::Handle,
        listener: TcpListener,
        tls: Arc<ProjectedTls>,
        reload_interval: Duration,
        auth: AuthBoundary,
        handlers: H,
        internal: InternalServices,
    ) -> Result<(Self, SocketAddr), String> {
        if reload_interval.is_zero() {
            return Err("management RPC reload interval must be positive".into());
        }
        listener
            .set_nonblocking(true)
            .map_err(|_| "management RPC listener is unavailable")?;
        let address = listener
            .local_addr()
            .map_err(|_| "management RPC listener is unavailable")?;
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let graceful_drain = Arc::new(AtomicBool::new(false));
        let worker_graceful = graceful_drain.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let (finished, completion) = mpsc::sync_channel(1);
        runtime.spawn(async move {
            let _lifetime = worker_stop.clone().drop_guard();
            let outcome = async {
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(_) => {
                        let _ = ready.send(Err("management RPC listener is unavailable"));
                        return Err("management RPC listener is unavailable".to_owned());
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return Ok(());
                }
                // A backup drain keeps tonic alive until admitted responses finish.
                let shutdown = async {
                    worker_stop.cancelled().await;
                    if !worker_graceful.load(Ordering::Acquire) {
                        std::future::pending::<()>().await;
                    }
                };
                let service = hiroute_management_rpc::serve_with_internal(
                    listener,
                    tls,
                    reload_interval,
                    auth,
                    handlers,
                    internal,
                    shutdown,
                );
                tokio::pin!(service);
                let result = tokio::select! {
                    result = &mut service => result,
                    _ = worker_stop.cancelled() => {
                        if !worker_graceful.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        service.await
                    }
                };
                result.map_err(|_| "management RPC service failed".to_owned())
            }
            .await;
            let _ = finished.send(outcome);
        });
        let mut handle = Self {
            stop,
            graceful_drain,
            completion,
            outcome: None,
        };
        match started.recv() {
            Ok(Ok(())) => Ok((handle, address)),
            _ => {
                handle.shutdown();
                let _ = handle.join(Duration::from_secs(3));
                Err("management RPC listener failed to start".into())
            }
        }
    }

    pub(super) fn lifetime(&self) -> CancellationToken {
        self.stop.clone()
    }

    pub(super) fn drain(&mut self) {
        self.graceful_drain.store(true, Ordering::Release);
        self.stop.cancel();
    }

    pub(super) fn shutdown(&mut self) {
        self.stop.cancel();
    }

    pub(super) fn join(&mut self, timeout: Duration) -> Result<(), String> {
        if let Some(outcome) = &self.outcome {
            return outcome.clone();
        }
        let outcome = self
            .completion
            .recv_timeout(timeout)
            .map_err(|_| "management RPC worker did not finish".to_owned())?;
        self.outcome = Some(outcome.clone());
        outcome
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
