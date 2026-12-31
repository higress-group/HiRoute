//! A single serial timer on the shared Management runtime.
//! No credential fallback and no work on the model request path.
use super::budget::ManagementBudgetReader;
use crate::quota_provision::{Summary, sweep};
use hiroute_domain::WorkspaceId;
use hiroute_gateway::shared_redis::SharedRedis;
use hiroute_management_storage::PgPool;
use std::{
    sync::{Arc, mpsc},
    time::Duration,
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

const START_DELAY: Duration = Duration::from_secs(60);
const NORMAL: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(15 * 60);

pub(crate) struct Target {
    runtime: Handle,
    redis: Arc<SharedRedis>,
    endpoint: String,
    allowance: Duration,
}

impl From<&ManagementBudgetReader> for Target {
    fn from(reader: &ManagementBudgetReader) -> Self {
        Self {
            runtime: reader.runtime().clone(),
            redis: reader.redis.clone(),
            endpoint: reader.target.clone(),
            allowance: reader.call_budget,
        }
    }
}

pub(crate) struct Cleanup {
    stop: CancellationToken,
    done: mpsc::Receiver<()>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        // Management owns this handle and drops it before the runtime
        // and before certifying the database backup drain.
        self.stop.cancel();
        let _ = self.done.recv();
    }
}

fn next_delay(result: &Result<Summary, String>) -> Duration {
    match result {
        Ok(summary) if summary.failed == 0 => NORMAL,
        _ => RETRY,
    }
}

impl Target {
    pub(crate) fn start(self, pool: PgPool, workspace: WorkspaceId) -> Cleanup {
        self.schedule(pool, workspace, START_DELAY, |result| match result {
            Ok(summary) => eprintln!("management quota cleanup {}", serde_json::json!(summary)),
            Err(error) => eprintln!("management quota cleanup deferred: {error}"),
        })
    }

    fn schedule(
        self,
        pool: PgPool,
        workspace: WorkspaceId,
        mut delay: Duration,
        report: impl Fn(&Result<Summary, String>) + Send + 'static,
    ) -> Cleanup {
        let stop = CancellationToken::new();
        let token = stop.clone();
        let (finished, done) = mpsc::channel();
        self.runtime.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
                let workspaces = match pool.list_active_workspace_ids().await {
                    Ok(mut list) if !list.is_empty() => {
                        if !list.contains(&workspace) {
                            list.push(workspace.clone());
                        }
                        list
                    }
                    _ => vec![workspace.clone()],
                };
                let mut combined = Summary::default();
                let mut first_error: Option<String> = None;
                for ws in &workspaces {
                    if token.is_cancelled() {
                        break;
                    }
                    match sweep::scan(
                        &pool,
                        &self.redis,
                        ws,
                        &self.endpoint,
                        self.allowance,
                        Some(&token),
                    )
                    .await
                    {
                        Ok(summary) => {
                            combined.merge(&summary);
                        }
                        Err(error) => {
                            eprintln!(
                                "management quota cleanup workspace={} deferred: {error}",
                                ws.as_str()
                            );
                            combined.failed = combined.failed.saturating_add(1);
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                }
                if token.is_cancelled() {
                    break;
                }
                let result = if workspaces.len() == 1 {
                    match first_error {
                        Some(error) => Err(error),
                        None => Ok(combined),
                    }
                } else {
                    Ok(combined)
                };
                delay = next_delay(&result);
                report(&result);
            }
            let _ = finished.send(());
        });
        Cleanup { stop, done }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::ManagementBudgetRedisDeployment;
    use hiroute_management_storage::PgConfig;

    #[test]
    fn retries_failures_and_waits_a_day_after_success() {
        assert_eq!(next_delay(&Err("unavailable".into())), RETRY);
        let mut summary = Summary::default();
        assert_eq!(next_delay(&Ok(summary)), NORMAL);
        summary = Summary::default();
        summary.failed = 1;
        assert_eq!(next_delay(&Ok(summary)), RETRY);
    }

    #[test]
    #[ignore = "requires the private PostgreSQL and TLS Redis quota sweep fixture"]
    fn managed_sweep_on_isolated_stores() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            postgres: PgConfig,
            workspace: String,
            budget_redis: ManagementBudgetRedisDeployment,
        }
        let path = std::env::var_os("HIROUTE_MANAGED_SWEEP_CONFIG").unwrap();
        let input: Fixture = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let workspace = WorkspaceId::parse(input.workspace).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let reader = ManagementBudgetReader::open(input.budget_redis, runtime.handle()).unwrap();
        let pool = reader
            .runtime()
            .block_on(PgPool::open(input.postgres))
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let worker =
            Target::from(&reader).schedule(pool, workspace, Duration::ZERO, move |result| {
                tx.send(
                    result
                        .as_ref()
                        .map(|summary| serde_json::json!(summary))
                        .map_err(Clone::clone),
                )
                .unwrap();
            });
        let receipt = rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
        drop(worker);
        assert!(rx.try_recv().is_err());
        println!("MANAGED_SWEEP_JSON={receipt}");
    }
}
