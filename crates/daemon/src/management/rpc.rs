//! The real management owner closes and joins its authenticated RPC runtime.
use std::{
    future::Future,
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
    /// Attach the T09 transport to this live management process. The composition
    /// owner supplies trusted TLS/auth inputs and the actual T07/T12 handlers;
    /// neither a plaintext listener nor a successful placeholder is installed.
    pub fn start_rpc<H: ManagementHandlers>(
        &mut self,
        listener: TcpListener,
        tls: Arc<ProjectedTls>,
        reload_interval: Duration,
        auth: AuthBoundary,
        handlers: H,
    ) -> Result<SocketAddr, String> {
        self.start_rpc_with_internal(
            listener,
            tls,
            reload_interval,
            auth,
            handlers,
            InternalServices::default(),
        )
    }

    /// Internal services retain this same authenticated listener and runtime lifetime.
    pub fn start_rpc_with_internal<H: ManagementHandlers>(
        &mut self,
        listener: TcpListener,
        tls: Arc<ProjectedTls>,
        reload_interval: Duration,
        auth: AuthBoundary,
        handlers: H,
        internal: InternalServices,
    ) -> Result<SocketAddr, String> {
        self.start_rpc_with_background(
            listener,
            tls,
            reload_interval,
            auth,
            handlers,
            (internal, std::future::pending()),
        )
    }

    pub(super) fn start_rpc_with_background<H: ManagementHandlers>(
        &mut self,
        listener: TcpListener,
        tls: Arc<ProjectedTls>,
        reload_interval: Duration,
        auth: AuthBoundary,
        handlers: H,
        services: (InternalServices, impl Future<Output = ()> + Send + 'static),
    ) -> Result<SocketAddr, String> {
        if self.stopped || self.rpc.is_some() {
            return Err("management RPC is already attached or management is stopped".into());
        }
        let (rpc, address) =
            Handle::start(listener, tls, reload_interval, auth, handlers, services)?;
        self.rpc = Some(rpc);
        Ok(address)
    }
}

pub(super) struct Handle {
    stop: CancellationToken,
    graceful_drain: Arc<AtomicBool>,
    completion: mpsc::Receiver<Result<(), String>>,
    worker: Option<std::thread::JoinHandle<()>>,
    outcome: Option<Result<(), String>>,
}

impl Handle {
    fn start<H: ManagementHandlers>(
        listener: TcpListener,
        tls: Arc<ProjectedTls>,
        reload_interval: Duration,
        auth: AuthBoundary,
        handlers: H,
        (internal, background): (InternalServices, impl Future<Output = ()> + Send + 'static),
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|_| "management RPC runtime is unavailable")?;
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let graceful_drain = Arc::new(AtomicBool::new(false));
        let worker_graceful = graceful_drain.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let (finished, completion) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("hiroute-management-rpc".into())
            .spawn(move || {
                let _lifetime = worker_stop.clone().drop_guard();
                let outcome = runtime.block_on(async {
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
                    // Ordinary shutdown retains its existing cancellation behavior.
                    // An explicit backup drain keeps tonic alive until admitted
                    // responses finish; a timeout cannot certify that lifetime.
                    let shutdown=async {
                        worker_stop.cancelled().await;
                        if !worker_graceful.load(Ordering::Acquire) {
                            std::future::pending::<()>().await;
                        }
                    };
                    let service=hiroute_management_rpc::serve_with_internal(
                        listener,tls,reload_interval,auth,handlers,internal,shutdown,
                    );
                    tokio::pin!(service);
                    tokio::select! {
                        result=&mut service=>result.map_err(|_|"management RPC service failed".to_owned()),
                        _=background=>Err("management RPC background worker stopped".into()),
                        _=worker_stop.cancelled()=> {
                            if worker_graceful.load(Ordering::Acquire) {
                                service.await.map_err(|_|"management RPC service failed".to_owned())
                            } else { Ok(()) }
                        }
                    }
                });
                runtime.shutdown_timeout(Duration::from_secs(2));
                let _ = finished.send(outcome);
            })
            .map_err(|_| "management RPC worker is unavailable")?;
        let mut handle = Self {
            stop,
            graceful_drain,
            completion,
            worker: Some(worker),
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
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            return Err("management RPC worker panicked".into());
        }
        self.outcome = Some(outcome.clone());
        outcome
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
