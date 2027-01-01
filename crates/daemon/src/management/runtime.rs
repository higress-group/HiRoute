use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::runtime::Handle;

pub(super) struct ManagementRuntime {
    handle: Handle,
    stop: Option<mpsc::Sender<()>>,
    drained: mpsc::Receiver<()>,
    owner: Option<JoinHandle<()>>,
}

impl ManagementRuntime {
    pub(super) fn start() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("hiroute-management")
            .build()
            .map_err(|_| "management runtime is unavailable")?;
        let handle = runtime.handle().clone();
        let (stop, stopping) = mpsc::channel();
        let (done, drained) = mpsc::channel();
        let owner = thread::Builder::new()
            .name("hiroute-management-runtime".into())
            .spawn(move || {
                let _ = stopping.recv();
                // Tokio waits for already-started blocking jobs on Runtime drop.
                drop(runtime);
                let _ = done.send(());
            })
            .map_err(|_| "management runtime owner is unavailable")?;
        Ok(Self {
            handle,
            stop: Some(stop),
            drained,
            owner: Some(owner),
        })
    }

    pub(super) fn handle(&self) -> &Handle {
        &self.handle
    }

    pub(super) fn join(&mut self, timeout: Duration) -> Result<(), String> {
        self.stop.take();
        if self.owner.is_none() {
            return Ok(());
        }
        self.drained
            .recv_timeout(timeout)
            .map_err(|_| "management runtime drain incomplete")?;
        self.owner
            .take()
            .expect("runtime owner exists until drained")
            .join()
            .map_err(|_| "management runtime owner panicked".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timed_out_drain_can_be_retried_after_blocking_work_finishes() {
        let mut runtime = ManagementRuntime::start().unwrap();
        let (started, running) = mpsc::channel();
        let (release, released) = mpsc::channel();
        runtime.handle().spawn_blocking(move || {
            started.send(()).unwrap();
            released.recv().unwrap();
        });
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(runtime.join(Duration::ZERO).is_err());
        release.send(()).unwrap();
        runtime.join(Duration::from_secs(5)).unwrap();
        runtime.join(Duration::ZERO).unwrap();
    }
}
