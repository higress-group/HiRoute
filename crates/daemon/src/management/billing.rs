//! Shadow-only receipt path. No calls into the live quota or Direct writers.
use super::ManagementRedisDeployment;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::shared_redis::billing::{BillingMessage, BillingStream};
use hiroute_management_rpc::BillingAppender;
use hiroute_management_storage::{
    PgPool, snapshot::SnapshotProtectionKey, tier1::BillingShadowDisposition,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    time::Duration,
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use tonic::Status;

const PAGE: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingShadowDeployment {
    pub redis: ManagementRedisDeployment,
    pub workspaces: Vec<String>,
}

pub(super) struct Billing {
    streams: BTreeMap<String, Arc<BillingStream>>,
    key: SnapshotProtectionKey,
    consumer: String,
}

impl Billing {
    pub(super) fn new(
        config: BillingShadowDeployment,
        key: SnapshotProtectionKey,
    ) -> Result<Arc<Self>, String> {
        let redis = config.redis.config("billing shadow")?;
        let mut streams = BTreeMap::new();
        if config.workspaces.is_empty() {
            return Err("billing shadow requires explicit workspaces".into());
        }
        for workspace in config.workspaces {
            if WorkspaceId::parse(&workspace).is_err() || streams.contains_key(&workspace) {
                return Err("invalid or duplicate billing shadow workspace".into());
            }
            let stream = BillingStream::new(redis.clone(), &workspace)
                .map_err(|_| "invalid billing shadow Redis configuration")?;
            streams.insert(workspace, Arc::new(stream));
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| "billing consumer identity unavailable")?;
        Ok(Arc::new(Self {
            streams,
            key,
            consumer: format!("management-{:032x}", u128::from_be_bytes(nonce)),
        }))
    }

    pub(super) fn start(self: Arc<Self>, runtime: &Handle, pool: PgPool) -> Consumer {
        let stop = CancellationToken::new();
        let quit = stop.clone();
        let (sender, done) = mpsc::channel();
        runtime.spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for (workspace, stream) in &self.streams {
                let lane = Lane {
                    workspace: workspace.clone(),
                    stream: stream.clone(),
                    key: self.key.clone(),
                    consumer: self.consumer.clone(),
                    pool: pool.clone(),
                    stop: quit.clone(),
                };
                tasks.spawn(lane.run());
            }
            let mut success = true;
            while let Some(result) = tasks.join_next().await {
                if result.is_err() {
                    eprintln!("management billing shadow worker failed");
                    success = false;
                    quit.cancel();
                }
            }
            let _ = sender.send(success);
        });
        Consumer {
            stop,
            done,
            drained: false,
        }
    }
}

#[tonic::async_trait]
impl BillingAppender for Billing {
    fn enabled(&self, workspace: &str) -> bool {
        self.streams.contains_key(workspace)
    }
    async fn append(&self, workspace: &str, payload: &[u8]) -> Result<String, Status> {
        let stream = self
            .streams
            .get(workspace)
            .ok_or_else(|| Status::permission_denied("billing shadow unavailable"))?;
        // The first RPC can arrive concurrently with consumer startup.
        stream
            .ensure_group()
            .await
            .map_err(|_| Status::unavailable("billing stream unavailable"))?;
        let protected = self
            .key
            .seal_billing_event(stream.stream_key(), payload)
            .map_err(|_| Status::internal("billing protection unavailable"))?;
        stream
            .append(&protected)
            .await
            .map_err(|_| Status::unavailable("billing durability unconfirmed"))
    }
}

pub(super) struct Consumer {
    stop: CancellationToken,
    done: mpsc::Receiver<bool>,
    drained: bool,
}

impl Consumer {
    pub(super) fn stop(&self) {
        self.stop.cancel();
    }
    pub(super) fn join(&mut self, timeout: Duration) -> Result<(), String> {
        if !self.drained {
            match self.done.recv_timeout(timeout) {
                Ok(true) => self.drained = true,
                _ => return Err("management billing shadow drain incomplete".into()),
            }
        }
        Ok(())
    }
}

struct Lane {
    workspace: String,
    stream: Arc<BillingStream>,
    key: SnapshotProtectionKey,
    consumer: String,
    pool: PgPool,
    stop: CancellationToken,
}

impl Lane {
    async fn run(self) {
        let mut cursor = String::from("0-0");
        let mut initialized = false;
        let mut retry = Duration::from_secs(1);
        let mut next_claim = tokio::time::Instant::now();
        while !self.stop.is_cancelled() {
            let result = async {
                if !initialized {
                    self.stream.ensure_group().await.map_err(|_| "group")?;
                    initialized = true;
                }
                if tokio::time::Instant::now() >= next_claim {
                    let claim = self
                        .stream
                        .claim(&self.consumer, &cursor, PAGE)
                        .await
                        .map_err(|_| "claim")?;
                    if !claim.deleted.is_empty() {
                        eprintln!(
                            "management billing shadow pending entries missing count={}",
                            claim.deleted.len()
                        );
                    }
                    cursor = claim.cursor;
                    let delay = if cursor == "0-0" {
                        Duration::from_secs(5)
                    } else {
                        Duration::from_millis(50)
                    };
                    next_claim = tokio::time::Instant::now() + delay;
                    self.commit(claim.messages).await?;
                }
                if self.stop.is_cancelled() {
                    return Ok(false);
                }
                let rows = self
                    .stream
                    .read(&self.consumer, PAGE)
                    .await
                    .map_err(|_| "read")?;
                let busy = rows.len() == PAGE;
                self.commit(rows).await?;
                Ok::<_, &str>(busy)
            }
            .await;
            let pause = match result {
                Ok(busy) => {
                    retry = Duration::from_secs(1);
                    if busy {
                        continue;
                    }
                    Duration::from_millis(100)
                }
                Err(stage) => {
                    eprintln!("management billing shadow deferred stage={stage}");
                    let delay = retry;
                    retry = (retry * 2).min(Duration::from_secs(30));
                    delay
                }
            };
            tokio::select! {
                _=self.stop.cancelled()=>break,
                _=tokio::time::sleep(pause)=>{}
            }
        }
    }

    async fn commit(&self, rows: Vec<BillingMessage>) -> Result<(), &'static str> {
        for row in rows {
            if self.stop.is_cancelled() {
                break;
            }
            // An operator may have mounted the wrong key. Never ACK evidence
            // we cannot authenticate, even if subsequent entries are healthy.
            let Ok(payload) = self
                .key
                .open_billing_event(self.stream.stream_key(), &row.payload)
            else {
                eprintln!("management billing shadow authentication failed; retained pending");
                continue;
            };
            let bytes = if row.valid { payload.expose() } else { &[] };
            let disposition = self
                .pool
                .commit_billing_shadow(&self.workspace, &row.id, bytes)
                .await
                .map_err(|_| "postgres")?;
            if matches!(disposition, BillingShadowDisposition::Quarantined) {
                eprintln!("management billing shadow event quarantined");
            }
            self.stream
                .finish_shadow(&row.id)
                .await
                .map_err(|_| "ack")?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests;
