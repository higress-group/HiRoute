//! One-shot management process. Its only caller input to the ledger is the
//! locator of a durable authorization; the authority supplies every money field.
#![forbid(unsafe_code)]
mod redis;
use hiroute_daemon::quota_provision;

use clap::Parser;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    ports::ExecutionScope,
    shared_redis::{RedisConfig, SharedRedis},
};
use hiroute_management_storage::{PgConfig, PgPool};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf, time::Instant};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(about = "Provision, verify or prune a management-authorized Key spending ledger")]
struct Arguments {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    workspace: String,
    #[arg(long, required_unless_present = "sweep_retired")]
    grant_id: Option<String>,
    /// Scan all eligible retired grants for this workspace and Redis binding.
    #[arg(long, conflicts_with_all = ["grant_id", "publish", "prune_retired", "cursor"])]
    sweep_retired: bool,
    /// Publish the verified period to T07 only after Redis acknowledges success.
    #[arg(long, conflicts_with = "prune_retired")]
    publish: bool,
    /// Prune ordinary terminal reservations from an authorized retired period.
    #[arg(long, conflicts_with = "publish")]
    prune_retired: bool,
    /// Opaque next_cursor from a previous retired-period pruning receipt.
    #[arg(long, requires = "prune_retired")]
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    postgres: PgConfig,
    redis: RedisSettings,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RedisSettings {
    endpoint: String,
    username: String,
    password_file: PathBuf,
    ca_file: PathBuf,
    prefix: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match provision(Arguments::parse()).await {
        Ok(receipt) => println!("{receipt}"),
        Err(error) => {
            eprintln!("{}", json!({"error": error}));
            std::process::exit(1);
        }
    }
}

async fn provision(args: Arguments) -> Result<Value, String> {
    let workspace = WorkspaceId::parse(args.workspace).map_err(|_| "invalid workspace")?;
    let file = std::fs::canonicalize(args.config)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| "provision configuration unavailable")?;
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "provision configuration unavailable")?;
    if bytes.len() > 65536 {
        return Err("provision configuration too large".into());
    }
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|_| "invalid provision configuration")?;
    let settings = config.redis;
    if !settings.password_file.is_absolute() || !settings.ca_file.is_absolute() {
        return Err("Redis mount paths must be absolute".into());
    }
    let redis_config = RedisConfig::new(
        settings.endpoint.clone(),
        settings.username,
        settings.password_file,
        settings.ca_file,
        settings.prefix,
    );
    let allowance = redis_config.connection_timeout + redis_config.operation_timeout;
    let redis = SharedRedis::new(redis_config).map_err(|e| e.to_string())?;
    let pool = PgPool::open(config.postgres)
        .await
        .map_err(|e| e.to_string())?;
    if args.sweep_retired {
        let summary = quota_provision::sweep_retired(
            &pool,
            &redis,
            &workspace,
            &settings.endpoint,
            allowance,
        )
        .await?;
        if summary.failed > 0 {
            println!("{}", json!(summary));
            return Err("retired quota sweep incomplete".into());
        }
        return Ok(json!(summary));
    }
    let grant_id = args.grant_id.as_deref().ok_or("missing grant id")?;
    if args.prune_retired {
        // This path never claims issuance authority or publishes a period.
        let claim = pool
            .retired_quota_provision(&workspace, grant_id, &settings.endpoint, redis.prefix())
            .await
            .map_err(|e| e.to_string())?;
        let scope = ExecutionScope::new(Instant::now() + allowance, CancellationToken::new());
        return quota_provision::prune_retired(
            &redis,
            &scope,
            &workspace,
            claim,
            args.cursor.as_deref(),
        )
        .await
        .map(|receipt| json!(receipt))
        .map_err(|e| e.to_string());
    }
    // No Redis write until PostgreSQL acknowledges consumption of the one-shot grant.
    let claim = pool
        .claim_quota_provision(&workspace, grant_id, &settings.endpoint, redis.prefix())
        .await
        .map_err(|e| e.to_string())?;
    let grant_digest = claim.grant_digest.clone();
    let scope = ExecutionScope::new(Instant::now() + allowance, CancellationToken::new());
    let mut receipt = redis::apply(&redis, &scope, &workspace, claim)
        .await
        .map_err(|e| e.to_string())?;
    if args.publish {
        pool.publish_quota_provision_period(grant_id, &grant_digest)
            .await
            .map_err(|_| "Redis ledger verified; period publication unavailable or stale; retry the same grant after recovery without resetting its claim")?;
        receipt["period_published"] = Value::Bool(true);
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_cannot_select_an_issuance_or_manual_cursor_path() {
        let base = [
            "quota",
            "--config",
            "example.json",
            "--workspace",
            "example",
        ];
        assert!(Arguments::try_parse_from(base).is_err());
        let sweep = || base.into_iter().chain(["--sweep-retired"]);
        assert!(Arguments::try_parse_from(sweep()).unwrap().sweep_retired);
        for extra in [
            &["--publish"][..],
            &["--grant-id", "g"],
            &["--cursor", "cursor"],
            &["--prune-retired"],
        ] {
            assert!(Arguments::try_parse_from(sweep().chain(extra.iter().copied())).is_err());
        }
    }

    #[test]
    fn retired_pruning_cannot_publish_or_accept_a_cursor_on_the_issuance_path() {
        let base = [
            "quota",
            "--config",
            "/tmp/synthetic.json",
            "--workspace",
            "workspace",
            "--grant-id",
            "grant",
        ];
        assert!(
            Arguments::try_parse_from(base.into_iter().chain(["--prune-retired"]))
                .unwrap()
                .prune_retired
        );
        assert!(
            Arguments::try_parse_from(base.into_iter().chain(["--prune-retired", "--publish"]))
                .is_err()
        );
        assert!(
            Arguments::try_parse_from(base.into_iter().chain(["--cursor", "anything"])).is_err()
        );
    }
}
