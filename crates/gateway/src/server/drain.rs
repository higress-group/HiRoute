//! Termination precedes Pingora's shutdown broadcast, which cancels active sessions.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::Notify;

use super::core_runtime::observation::GatewayObservation;
use super::remote::{Tier2Drain, UsageDrain};
use super::{GatewayLauncher, GatewayLauncherError, GatewayMode};

// Leave time for both flush windows and listener shutdown in the 120s pod budget.
const REQUEST_DRAIN_WINDOW: Duration = Duration::from_secs(90);
pub(super) const LOCAL_FLUSH_WINDOW: Duration = Duration::from_secs(5);
pub(super) const REPORT_WINDOW: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Admission {
    state: Mutex<Requests>,
    empty: Notify,
}

#[derive(Default)]
struct Requests {
    phase: Phase,
    active: usize,
}

#[derive(Default)]
enum Phase {
    #[default]
    Starting,
    Serving,
    Draining,
}

pub(super) struct Request<'a>(&'a Admission);

impl Admission {
    pub(super) fn open(&self) {
        let mut state = self.state.lock();
        if matches!(state.phase, Phase::Starting) {
            state.phase = Phase::Serving;
        }
    }

    pub(super) fn enter(&self) -> Result<Request<'_>, &'static str> {
        let mut state = self.state.lock();
        match state.phase {
            Phase::Starting => return Err("GATEWAY_STARTING"),
            Phase::Draining => return Err("GATEWAY_DRAINING"),
            Phase::Serving => {}
        }
        state.active += 1;
        Ok(Request(self))
    }

    pub(super) fn close(&self) {
        let active = {
            let mut state = self.state.lock();
            if matches!(state.phase, Phase::Draining) {
                return;
            }
            state.phase = Phase::Draining;
            state.active
        };
        eprintln!("gateway drain: admission closed active={active}");
    }

    async fn wait(&self) {
        self.close();
        // close prevents another admission. notify_one retains a permit when
        // the last request finishes between this check and the await.
        if self.state.lock().active != 0 {
            self.empty.notified().await;
        }
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.active -= 1;
        if matches!(state.phase, Phase::Draining) && state.active == 0 {
            self.0.empty.notify_one();
        }
    }
}

pub(super) struct GatewayDrain {
    pub(super) admission: Arc<Admission>,
    observation: Arc<GatewayObservation>,
    usage: Option<UsageDrain>,
    tier2: Option<Tier2Drain>,
    flush_failed: AtomicBool,
}

impl GatewayDrain {
    pub(super) fn new(launcher: &GatewayLauncher) -> Arc<Self> {
        let GatewayMode::Production { runtime, .. } = &launcher.mode else {
            unreachable!("only production listeners install request draining");
        };
        Arc::new(Self {
            admission: Arc::default(),
            observation: runtime.observation().clone(),
            usage: launcher
                .control_sync
                .as_ref()
                .map(|(_, usage)| usage.drain_handle()),
            tier2: launcher
                .tier2
                .as_ref()
                .map(|service| service.drain_handle()),
            flush_failed: AtomicBool::new(false),
        })
    }

    pub(super) async fn finish(&self) {
        self.finish_with_request_window(REQUEST_DRAIN_WINDOW).await;
    }

    async fn finish_with_request_window(&self, request_window: Duration) {
        match tokio::time::timeout(request_window, self.admission.wait()).await {
            Ok(()) => eprintln!("gateway drain: requests=drained"),
            Err(_) => eprintln!("gateway drain: requests=timed_out"),
        }
        // The sink workers run outside this executor. Their own fence shares a
        // single deadline across all three queues and returns the local disposition.
        let observation = self.observation.clone();
        let flush = tokio::task::spawn_blocking(move || {
            observation.drain_execution_facts(LOCAL_FLUSH_WINDOW)
        })
        .await;
        match flush {
            Ok(Ok(())) => eprintln!("gateway drain: drain_execution_facts=flushed"),
            failure => {
                self.flush_failed.store(true, Ordering::Release);
                eprintln!("gateway drain: drain_execution_facts=incomplete ({failure:?})");
            }
        }
        let (usage, tier2) = tokio::join!(
            async {
                match &self.usage {
                    Some(sender) => sender.finish(REPORT_WINDOW).await,
                    None => "usage=reporter_disabled".into(),
                }
            },
            async {
                match &self.tier2 {
                    Some(sender) if sender.drain(REPORT_WINDOW).await => "drained",
                    Some(_) => "incomplete",
                    None => "disabled",
                }
            },
        );
        eprintln!("gateway drain: {usage} tier2={tier2}");
    }

    pub(super) fn result(&self) -> Result<(), GatewayLauncherError> {
        if self.flush_failed.load(Ordering::Acquire) {
            return Err(GatewayLauncherError::Listener(
                "Tier 1 local drain incomplete".into(),
            ));
        }
        Ok(())
    }
}

// Pingora starts its service runtimes before it polls the process signal.
// Publish readiness only after installing the handlers, so SIGTERM following
// the first successful probe (or first model request) cannot bypass the drain.
#[cfg(unix)]
struct ProcessSignal(Arc<GatewayDrain>);

#[cfg(unix)]
#[async_trait::async_trait]
impl pingora_core::server::ShutdownSignalWatch for ProcessSignal {
    async fn recv(&self) -> pingora_core::server::ShutdownSignal {
        use pingora_core::server::ShutdownSignal;
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("cannot watch SIGTERM");
        let mut interrupt = signal(SignalKind::interrupt()).expect("cannot watch SIGINT");
        let mut quit = signal(SignalKind::quit()).expect("cannot watch SIGQUIT");
        self.0.admission.open();
        tokio::select! {
            _ = terminate.recv() => {
                self.0.finish().await;
                ShutdownSignal::GracefulTerminate
            }
            _ = interrupt.recv() => ShutdownSignal::FastShutdown,
            _ = quit.recv() => ShutdownSignal::GracefulUpgrade,
        }
    }
}

pub(super) fn serve(launcher: GatewayLauncher) -> Result<(), GatewayLauncherError> {
    let drain = GatewayDrain::new(&launcher);
    let admission = Some(drain.admission.clone());
    #[cfg(unix)]
    launcher
        .into_server(super::ListenerRunStyle::OwnedShutdown, admission)?
        .run(pingora_core::server::RunArgs {
            shutdown_signal: Box::new(ProcessSignal(drain.clone())),
        });
    #[cfg(windows)]
    super::managed::run_windows_services(
        launcher.listener_worker_threads,
        launcher.into_services(admission),
        async {
            let mut interrupt = tokio::signal::windows::ctrl_c().expect("cannot watch Ctrl-C");
            drain.admission.open();
            interrupt.recv().await;
            drain.finish().await;
        },
    );
    drain.result()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::core_runtime::observation::{
        GatewayObservationSinks, ObservationAck, ObservationNack, ObservationRecord,
        ObservationRecordSink, accounted_acknowledgement, direct_usage::ReporterDrain,
    };
    use crate::server::request_plan::IngressProtocol;
    use std::sync::{Mutex as StdMutex, mpsc};

    struct HeldObservation {
        release: StdMutex<mpsc::Receiver<()>>,
    }

    impl ObservationRecordSink for HeldObservation {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            self.release
                .lock()
                .unwrap()
                .recv_timeout(LOCAL_FLUSH_WINDOW)
                .unwrap();
            Ok(accounted_acknowledgement(record))
        }
    }

    #[tokio::test]
    async fn only_previously_admitted_requests_hold_the_drain_open() {
        let admission = Admission::default();
        assert!(matches!(admission.enter(), Err("GATEWAY_STARTING")));
        admission.open();
        let first = admission.enter().unwrap();
        let second = admission.enter().unwrap();
        let wait = admission.wait();
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("drain returned with two active requests"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(admission.enter(), Err("GATEWAY_DRAINING")));
        drop(first);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("drain returned with one active request"),
            _ = std::future::ready(()) => {}
        }
        drop(second);
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap();
        assert!(matches!(admission.enter(), Err("GATEWAY_DRAINING")));
    }

    #[tokio::test]
    async fn stuck_request_still_flushes_observation_then_drains_usage() {
        let (release, receipt) = mpsc::channel();
        let mut sinks = GatewayObservationSinks::discard();
        sinks.native_continuation = Arc::new(HeldObservation {
            release: StdMutex::new(receipt),
        });
        let observation = Arc::new(GatewayObservation::with_sinks(4096, sinks));
        let authorized = crate::server::publication::authorized_native_consumer_fixture(Some(
            hiroute_domain::AgentModelConsumerV1::Hermes,
        ));
        let headers = http::HeaderMap::new();
        let ingress = IngressProtocol::Responses;
        let body = serde_json::json!({"model":"route","input":"hello"});
        let ir =
            crate::server::core_runtime::adapters::decode_ingress_request(ingress, &body).unwrap();
        let identity = crate::context_hold::identity_facts(
            &authorized,
            ingress,
            &headers,
            &body,
            &ir,
            &[1; 32],
            &[2; 32],
        );
        observation.begin_request_with_content(
            &authorized,
            ingress,
            &identity,
            false,
            Some((
                &headers,
                hiroute_diagnostics::event::NativeInputProjection::Wire,
            )),
        );

        let usage = Arc::new(ReporterDrain::default());
        let drain = GatewayDrain {
            admission: Arc::default(),
            observation,
            usage: Some(UsageDrain {
                reporter: usage.clone(),
                direct: Arc::default(),
            }),
            tier2: None,
            flush_failed: AtomicBool::new(false),
        };
        drain.admission.open();
        let stuck = drain.admission.enter().unwrap();

        // A new usage drain drops the reply for the prior request. Observe that
        // handoff directly, without starting a network reporter.
        let usage_probe = usage.drain(Duration::from_secs(10));
        tokio::pin!(usage_probe);
        tokio::select! {
            biased;
            _ = &mut usage_probe => panic!("reporter probe returned before shutdown"),
            _ = std::future::ready(()) => {}
        }
        let verify_order = async {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), &mut usage_probe)
                    .await
                    .is_err()
            );
            release.send(()).unwrap();
            assert!(
                !tokio::time::timeout(Duration::from_secs(2), usage_probe)
                    .await
                    .expect("shutdown must request the usage drain")
            );
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(
                drain.finish_with_request_window(Duration::from_millis(1)),
                verify_order,
            );
        })
        .await
        .expect("an admitted request must not prevent shutdown");
        assert!(drain.result().is_ok());
        drop(stuck);
    }
}
