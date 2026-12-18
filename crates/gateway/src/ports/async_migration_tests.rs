//! T71 feasibility spike, not a Redis adapter or a replacement budget authority.
use super::*;
use async_trait::async_trait;
use hiroute_domain::{KeySpendSettlementV1 as Settlement, PortResult};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

struct NetworkDelay {
    address: std::net::SocketAddr,
}
impl NetworkDelay {
    async fn wait(&self) {
        let mut connection = TcpStream::connect(self.address).await.unwrap();
        let mut ack = [0];
        connection.read_exact(&mut ack).await.unwrap();
    }
}

async fn network_delay() -> (
    Arc<NetworkDelay>,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (entered, wait_entered) = oneshot::channel();
    let (release, wait_release) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        let _ = entered.send(());
        let _ = wait_release.await;
        let _ = connection.write_all(&[1]).await;
    });
    (
        Arc::new(NetworkDelay { address }),
        wait_entered,
        release,
        peer,
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Reserve,
    MarkSent,
    Settle,
}

#[async_trait]
trait AsyncQuota: Send + Sync {
    async fn reserve(&self, caller_allocated_id: &str) -> PortResult<()>;
    async fn mark_sent(&self, id: &str) -> PortResult<()>;
    async fn settle(&self, id: &str, settlement: &Settlement) -> PortResult<()>;
}

#[derive(Clone, Debug)]
struct Cleanup {
    id: String,
    settlement: Settlement,
}

/// Allocate identity before reserve I/O, so cancellation cannot lose its locator.
struct Reservation {
    id: String,
    authority: Arc<dyn AsyncQuota>,
    cleanup: mpsc::Sender<Cleanup>,
    dropped_cleanup: Arc<AtomicUsize>,
    pending: Option<Settlement>,
}

impl Reservation {
    async fn reserve(
        authority: Arc<dyn AsyncQuota>,
        id: String,
        cleanup: mpsc::Sender<Cleanup>,
        dropped_cleanup: Arc<AtomicUsize>,
    ) -> PortResult<Self> {
        let reservation = Self {
            id,
            authority,
            cleanup,
            dropped_cleanup,
            pending: Some(Settlement::Unsent),
        };
        let mut reservation = reservation;
        if let Err(error) = reservation.authority.reserve(&reservation.id).await {
            if error.code == hiroute_domain::PortErrorCode::Conflict {
                reservation.pending = None;
            }
            return Err(error);
        }
        Ok(reservation)
    }

    async fn mark_sent(&mut self) -> PortResult<()> {
        // A lost/aborted reply does not prove that the remote intent never committed.
        self.pending = Some(Settlement::Unknown);
        self.authority.mark_sent(&self.id).await
    }

    async fn finish(mut self, settlement: Settlement) -> PortResult<()> {
        // Retain the exact proven disposition if settlement itself is cancelled.
        self.pending = Some(settlement);
        self.authority
            .settle(&self.id, self.pending.as_ref().unwrap())
            .await?;
        self.pending = None;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(settlement) = self.pending.take()
            && self
                .cleanup
                .try_send(Cleanup {
                    id: self.id.clone(),
                    settlement,
                })
                .is_err()
        {
            self.dropped_cleanup.fetch_add(1, Ordering::Relaxed);
        }
        // No I/O, runtime spawn, or optimistic remote release occurs in Drop.
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemoteState {
    Reserved,
    Sent,
    Unsent,
    Unknown,
    Usage,
}

struct Authority {
    states: Mutex<BTreeMap<String, RemoteState>>,
    calls: AtomicUsize,
    delay: Option<(Phase, Arc<NetworkDelay>)>,
}
impl Authority {
    fn new(delay: Option<(Phase, Arc<NetworkDelay>)>) -> Arc<Self> {
        Arc::new(Self {
            states: Mutex::new(BTreeMap::new()),
            calls: AtomicUsize::new(0),
            delay,
        })
    }
    async fn reply(&self, phase: Phase) {
        if let Some((at, delay)) = &self.delay
            && *at == phase
        {
            delay.wait().await;
        }
    }
    fn state(&self, id: &str) -> RemoteState {
        self.states.lock().unwrap()[id]
    }
}

#[async_trait]
impl AsyncQuota for Authority {
    async fn reserve(&self, id: &str) -> PortResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        // A closed reservation/tombstone cannot be reopened by a late reserve.
        {
            let mut states = self.states.lock().unwrap();
            let state = states.entry(id.into()).or_insert(RemoteState::Reserved);
            if *state != RemoteState::Reserved {
                return Err(hiroute_domain::PortError::new(
                    hiroute_domain::PortErrorCode::Conflict,
                    "prototype.closed_reservation",
                ));
            }
        }
        self.reply(Phase::Reserve).await;
        Ok(())
    }
    async fn mark_sent(&self, id: &str) -> PortResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        {
            let mut states = self.states.lock().unwrap();
            match states.get_mut(id) {
                Some(state @ (RemoteState::Reserved | RemoteState::Sent)) => {
                    *state = RemoteState::Sent
                }
                _ => {
                    return Err(hiroute_domain::PortError::new(
                        hiroute_domain::PortErrorCode::Conflict,
                        "prototype.closed_reservation",
                    ));
                }
            }
        }
        self.reply(Phase::MarkSent).await;
        Ok(())
    }
    async fn settle(&self, id: &str, settlement: &Settlement) -> PortResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let state = match settlement {
            Settlement::Unsent => RemoteState::Unsent,
            Settlement::Unknown => RemoteState::Unknown,
            Settlement::Usage { .. } => RemoteState::Usage,
        };
        self.states
            .lock()
            .unwrap()
            .entry(id.into())
            .and_modify(|current| {
                if !matches!(current, RemoteState::Unsent | RemoteState::Usage) {
                    *current = state;
                }
            })
            .or_insert(state);
        self.reply(Phase::Settle).await;
        Ok(())
    }
}

struct DelayedStore {
    local: InMemoryRuntimeStateStore,
    delay: Arc<NetworkDelay>,
}
#[async_trait]
impl RuntimeStateStore for DelayedStore {
    async fn read(
        &self,
        key: &RuntimeStateKey,
        scope: &ExecutionScope,
    ) -> Result<RuntimeStateEntry, RuntimeStateError> {
        let entry = self.local.read(key, scope).await?;
        self.delay.wait().await;
        Ok(entry)
    }
    async fn compare_and_swap(
        &self,
        key: &RuntimeStateKey,
        generation: u64,
        next: RuntimeStateEntry,
        scope: &ExecutionScope,
    ) -> Result<CasOutcome, RuntimeStateError> {
        self.local
            .compare_and_swap(key, generation, next, scope)
            .await
    }
    async fn acquire_probe_lease(
        &self,
        key: &RuntimeStateKey,
        generation: u64,
        now: Instant,
        ttl: Duration,
        scope: &ExecutionScope,
    ) -> Result<ProbeLeaseOutcome, RuntimeStateError> {
        self.local
            .acquire_probe_lease(key, generation, now, ttl, scope)
            .await
    }
}

fn scope() -> ExecutionScope {
    ExecutionScope::new(
        Instant::now() + Duration::from_secs(5),
        tokio_util::sync::CancellationToken::new(),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn delayed_store_io_releases_the_runtime_and_local_store_lock() {
    let (delay, entered, release, peer) = network_delay().await;
    let store = Arc::new(DelayedStore {
        local: InMemoryRuntimeStateStore::default(),
        delay,
    });
    let reader = store.clone();
    let pending = tokio::spawn(async move {
        reader
            .read(&RuntimeStateKey::binding("same"), &scope())
            .await
    });
    entered.await.unwrap();
    let started = Instant::now();
    let writer = store.clone();
    let progressed = tokio::spawn(async move {
        writer
            .compare_and_swap(
                &RuntimeStateKey::binding("same"),
                0,
                RuntimeStateEntry {
                    generation: 1,
                    ..Default::default()
                },
                &scope(),
            )
            .await
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), progressed)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CasOutcome::Applied { generation: 1 }
    );
    eprintln!(
        "T71 delayed store: independent Tokio CAS progressed in {:?} before network ACK",
        started.elapsed()
    );
    release.send(()).unwrap();
    peer.await.unwrap();
    assert_eq!(pending.await.unwrap().unwrap().generation, 0);
    assert_eq!(
        store
            .compare_and_swap(
                &RuntimeStateKey::binding("same"),
                0,
                RuntimeStateEntry {
                    generation: 1,
                    ..Default::default()
                },
                &scope()
            )
            .await
            .unwrap(),
        CasOutcome::Conflict
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_store_read_drops_inflight_io_without_holding_local_state() {
    let (delay, entered, release, peer) = network_delay().await;
    let store = Arc::new(DelayedStore {
        local: InMemoryRuntimeStateStore::default(),
        delay,
    });
    let request_scope = scope();
    let cancellation = request_scope.cancellation().clone();
    let reader = store.clone();
    let pending = tokio::spawn(async move {
        request_scope
            .run(reader.read(&RuntimeStateKey::binding("same"), &request_scope))
            .await
    });
    entered.await.unwrap();
    cancellation.cancel();
    assert!(matches!(pending.await.unwrap(), Err(ScopeError::Cancelled)));
    assert_eq!(
        store
            .compare_and_swap(
                &RuntimeStateKey::binding("same"),
                0,
                RuntimeStateEntry {
                    generation: 1,
                    ..Default::default()
                },
                &scope()
            )
            .await
            .unwrap(),
        CasOutcome::Applied { generation: 1 }
    );
    release.send(()).unwrap();
    peer.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_reserve_has_a_locator_and_drop_performs_no_network() {
    let (delay, entered, release, peer) = network_delay().await;
    let authority = Authority::new(Some((Phase::Reserve, delay)));
    let (sender, mut cleanup) = mpsc::channel(4);
    let backend = authority.clone();
    let dropped = Arc::new(AtomicUsize::new(0));
    let count = dropped.clone();
    let pending = tokio::spawn(async move {
        Reservation::reserve(backend, "cancelled-reserve".into(), sender, count).await
    });
    entered.await.unwrap();
    assert_eq!(authority.state("cancelled-reserve"), RemoteState::Reserved);
    let calls = authority.calls.load(Ordering::Relaxed);
    pending.abort();
    assert!(matches!(pending.await, Err(error) if error.is_cancelled()));
    assert_eq!(
        authority.calls.load(Ordering::Relaxed),
        calls,
        "Drop contacted authority"
    );
    let intent = cleanup.try_recv().unwrap();
    assert!(matches!(intent.settlement, Settlement::Unsent));
    authority
        .settle(&intent.id, &intent.settlement)
        .await
        .unwrap();
    release.send(()).unwrap();
    peer.await.unwrap();
    assert_eq!(authority.state(&intent.id), RemoteState::Unsent);
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn proven_unsent_settlement_is_explicit_and_a_cancelled_reply_keeps_its_proof() {
    let (delay, entered, release, peer) = network_delay().await;
    let authority = Authority::new(Some((Phase::Settle, delay)));
    let (sender, mut cleanup) = mpsc::channel(4);
    let reservation = Reservation::reserve(
        authority.clone(),
        "unsent".into(),
        sender,
        Default::default(),
    )
    .await
    .unwrap();
    let pending = tokio::spawn(async move { reservation.finish(Settlement::Unsent).await });
    entered.await.unwrap();
    let calls = authority.calls.load(Ordering::Relaxed);
    pending.abort();
    assert!(matches!(pending.await, Err(error) if error.is_cancelled()));
    assert_eq!(authority.calls.load(Ordering::Relaxed), calls);
    let intent = cleanup.try_recv().unwrap();
    assert!(matches!(intent.settlement, Settlement::Unsent));
    assert_eq!(authority.state(&intent.id), RemoteState::Unsent);
    release.send(()).unwrap();
    peer.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_mark_sent_and_sent_without_usage_remain_unknown() {
    let (delay, entered, release, peer) = network_delay().await;
    let authority = Authority::new(Some((Phase::MarkSent, delay)));
    let (sender, mut cleanup) = mpsc::channel(4);
    let mut reservation =
        Reservation::reserve(authority.clone(), "sent".into(), sender, Default::default())
            .await
            .unwrap();
    let pending = tokio::spawn(async move {
        reservation.mark_sent().await.unwrap();
        reservation
    });
    entered.await.unwrap();
    assert_eq!(authority.state("sent"), RemoteState::Sent);
    pending.abort();
    assert!(matches!(pending.await, Err(error) if error.is_cancelled()));
    let intent = cleanup.try_recv().unwrap();
    assert!(matches!(intent.settlement, Settlement::Unknown));
    authority
        .settle(&intent.id, &intent.settlement)
        .await
        .unwrap();
    assert_eq!(authority.state("sent"), RemoteState::Unknown);
    release.send(()).unwrap();
    peer.await.unwrap();
    let authority = Authority::new(None);
    let (sender, mut cleanup) = mpsc::channel(4);
    let mut reservation = Reservation::reserve(
        authority.clone(),
        "known-sent".into(),
        sender,
        Default::default(),
    )
    .await
    .unwrap();
    reservation.mark_sent().await.unwrap();
    drop(reservation);
    assert!(matches!(
        cleanup.try_recv().unwrap().settlement,
        Settlement::Unknown
    ));
    assert_eq!(authority.state("known-sent"), RemoteState::Sent);
}

#[tokio::test(flavor = "current_thread")]
async fn full_local_cleanup_queue_does_not_release_remote_unknown_reservations() {
    let authority = Authority::new(None);
    let (sender, mut cleanup) = mpsc::channel(1);
    sender
        .try_send(Cleanup {
            id: "earlier".into(),
            settlement: Settlement::Unknown,
        })
        .unwrap();
    let dropped = Arc::new(AtomicUsize::new(0));
    let mut reservation =
        Reservation::reserve(authority.clone(), "full".into(), sender, dropped.clone())
            .await
            .unwrap();
    reservation.mark_sent().await.unwrap();
    let calls = authority.calls.load(Ordering::Relaxed);
    drop(reservation);
    assert_eq!(authority.calls.load(Ordering::Relaxed), calls);
    assert_eq!(authority.state("full"), RemoteState::Sent);
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    assert_eq!(cleanup.try_recv().unwrap().id, "earlier");
}

#[tokio::test(flavor = "current_thread")]
async fn late_reserve_or_mark_cannot_reopen_an_unsent_tombstone() {
    let authority = Authority::new(None);
    authority.settle("late", &Settlement::Unsent).await.unwrap();
    assert!(authority.reserve("late").await.is_err());
    assert!(authority.mark_sent("late").await.is_err());
    assert_eq!(authority.state("late"), RemoteState::Unsent);
}
