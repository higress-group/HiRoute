//! One scheduled pass. No scheduler state or credentials live in the Gateway.
use super::prune;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::{ports::ExecutionScope, shared_redis::SharedRedis};
use hiroute_management_storage::PgPool;
use std::time::Instant;
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Default, serde::Serialize)]
pub struct Summary {
    outcome: &'static str,
    grants: u64,
    pages: u64,
    inspected: u64,
    removed: u64,
    retained: u64,
    pub failed: u64,
}

impl Summary {
    pub(crate) fn merge(&mut self, other: &Self) {
        if self.outcome.is_empty() {
            self.outcome = other.outcome;
        }
        self.grants = self.grants.saturating_add(other.grants);
        self.pages = self.pages.saturating_add(other.pages);
        self.inspected = self.inspected.saturating_add(other.inspected);
        self.removed = self.removed.saturating_add(other.removed);
        self.retained = self.retained.saturating_add(other.retained);
        self.failed = self.failed.saturating_add(other.failed);
    }
}

pub async fn run(
    pool: &PgPool,
    redis: &Arc<SharedRedis>,
    workspace: &WorkspaceId,
    endpoint: &str,
    allowance: Duration,
) -> Result<Summary, String> {
    scan(pool, redis, workspace, endpoint, allowance, None).await
}

// The management path uses its own read-only PG verification. Never fall
// back to provisioner authority, or cancel a Redis write already dispatched.
pub(crate) async fn scan(
    pool: &PgPool,
    redis: &Arc<SharedRedis>,
    workspace: &WorkspaceId,
    endpoint: &str,
    allowance: Duration,
    management_stop: Option<&CancellationToken>,
) -> Result<Summary, String> {
    let mut summary = Summary {
        outcome: "swept_retired",
        ..Default::default()
    };
    let mut after = None;
    loop {
        let ids = if let Some(stop) = management_stop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return Err("stopping".into()),
                page = pool.managed_retired_quota_candidates(
                    workspace, endpoint, redis.prefix(), after.as_deref()
                ) => page,
            }
        } else {
            pool.retired_quota_candidates(workspace, endpoint, redis.prefix(), after.as_deref())
                .await
        }
        .map_err(|error| error.to_string())?;
        let Some(last) = ids.last() else {
            return Ok(summary);
        };
        after = Some(last.clone());
        // Round robin within a bounded PG page. A rejected ledger cannot prevent
        // subsequent grants from running. Never log grant IDs, cursors or balances.
        let mut work: VecDeque<_> = ids.into_iter().map(|id| (id, None::<String>)).collect();
        while let Some((id, cursor)) = work.pop_front() {
            // Discovery is not authority. Revalidate before EVERY Redis page.
            // The PG transaction has ended before any network wait on Redis.
            let claim = if let Some(stop) = management_stop {
                // Leave capacity for foreground balance reads between pages.
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Err("stopping".into()),
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
                pool.managed_retired_quota_provision(workspace, &id, endpoint, redis.prefix())
                    .await
            } else {
                pool.retired_quota_provision(workspace, &id, endpoint, redis.prefix())
                    .await
            };
            if management_stop.is_some_and(CancellationToken::is_cancelled) {
                return Err("stopping".into());
            }
            let claim = match claim {
                Ok(claim) => claim,
                Err(error) => {
                    if summary.failed == 0 {
                        eprintln!("retired quota grant skipped: {error}");
                    }
                    summary.failed += 1;
                    continue;
                }
            };
            let scope = ExecutionScope::new(Instant::now() + allowance, CancellationToken::new());
            match prune::prune_retired(redis, &scope, workspace, claim, cursor.as_deref()).await {
                Ok(page) => {
                    summary.pages += 1;
                    summary.inspected += page.inspected;
                    summary.removed += page.removed;
                    summary.retained += page.retained;
                    if page.next_cursor.is_some() {
                        work.push_back((id, page.next_cursor));
                    } else {
                        summary.grants += 1;
                    }
                }
                Err(error) => {
                    if summary.failed == 0 {
                        eprintln!("retired quota ledger skipped: {error}");
                    }
                    summary.failed += 1;
                }
            }
        }
    }
}
