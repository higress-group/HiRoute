use super::*;
use std::{
    future::Future,
    pin::Pin,
    sync::mpsc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc as channel, task::JoinSet};
type Job = Box<dyn FnOnce(PgPool) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;
pub(super) struct Bridge {
    sender: channel::Sender<Job>,
    budget: Duration,
}
impl Bridge {
    pub(super) fn open(config: PgConfig) -> Result<Self, Error> {
        config.validate().map_err(storage)?;
        Self::start(config, None)
    }
    pub(super) fn from_pool(pool: PgPool) -> Result<Self, Error> {
        Self::start((*pool.config).clone(), Some(pool))
    }
    fn start(config: PgConfig, pool: Option<PgPool>) -> Result<Self, Error> {
        let budget = Duration::from_millis(config.statement_timeout_ms);
        let startup = budget + Duration::from_millis(config.acquire_timeout_ms);
        let active = config.pool_max_size;
        let (sender, mut receiver) = channel::channel::<Job>(64);
        let (started, ready) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("hiroute-observation-pg".into()).spawn(move||{
   let Ok(runtime)=tokio::runtime::Builder::new_current_thread().enable_all().build() else {let _=started.send(Err(Error::Unavailable));return};
   runtime.block_on(async move {
    let pool=match pool {Some(pool)=>pool,None=>match PgPool::open(config).await{Ok(pool)=>pool,Err(_)=>{let _=started.send(Err(Error::Unavailable));return}}};
    if pool.require_import_cutover().await.is_err(){let _=started.send(Err(Error::Unavailable));return}
    let version=async {let db=pool.get().await.map_err(storage)?;super::schema::validate(&db,&pool.config.schema).await.map_err(storage)}.await;
    if let Err(error)=version {let _=started.send(Err(error));return}
    let _=started.send(Ok(()));let mut jobs=JoinSet::new();
    loop {if jobs.len()>=active {jobs.join_next().await;continue}
      tokio::select! {job=receiver.recv()=>match job {Some(job)=>{jobs.spawn(job(pool.clone()));},None=>break},_=jobs.join_next(),if !jobs.is_empty()=>{}}
    }
    while jobs.join_next().await.is_some(){};
   });
  }).map_err(storage)?;
        ready.recv_timeout(startup).map_err(storage)??;
        Ok(Self { sender, budget })
    }
    pub(super) fn run<T, F, Fut>(&self, deadline: Option<Instant>, f: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(PgPool) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Error>> + Send + 'static,
    {
        let deadline = deadline
            .unwrap_or_else(|| Instant::now() + self.budget)
            .min(Instant::now() + self.budget);
        let (send, receive) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |pool| {
            Box::pin(async move {
                if Instant::now() >= deadline {
                    let _ = send.send(Err(Error::ReadTimeout));
                    return;
                }
                let value = tokio::time::timeout_at(deadline.into(), f(pool))
                    .await
                    .unwrap_or(Err(Error::ReadTimeout));
                let _ = send.send(value);
            })
        });
        self.sender.try_send(job).map_err(|e| match e {
            channel::error::TrySendError::Full(_) => Error::ReaderBusy,
            channel::error::TrySendError::Closed(_) => Error::Unavailable,
        })?;
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| Error::ReadTimeout)?
    }
}
