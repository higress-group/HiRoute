//! Explicit stopped-source budget cutover. No amount, reset or success flag is
//! accepted from CLI; the issuer supplies a durable grant and the archive money.
#![forbid(unsafe_code)]
#[path = "../quota_provision/redis.rs"]
mod redis;
use clap::Parser;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    ports::ExecutionScope,
    shared_redis::{RedisConfig, SharedRedis},
};
use hiroute_management_storage::{
    PgConfig,
    offline_import::{ImportError, OfflineImportTarget},
    snapshot::SnapshotProtectionKey,
};
use serde::Deserialize;
use std::{io::Read, path::PathBuf, time::Instant};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(about = "Migrate a frozen local budget into its trusted one-time Redis account")]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    protection_key: PathBuf,
    #[arg(long)]
    source: PathBuf,
    #[arg(long)]
    scratch: PathBuf,
    #[arg(long)]
    workspace: String,
    #[arg(long)]
    grant_id: String,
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
    connection_timeout_ms: u64,
    operation_timeout_ms: u64,
}
fn main() {
    match execute(Args::parse()) {
        Ok(receipt) => println!("{receipt}"),
        Err(error) => {
            eprintln!("{}", serde_json::json!({"error":error}));
            std::process::exit(1);
        }
    }
}
fn execute(args: Args) -> Result<serde_json::Value, String> {
    let mut bytes = Vec::new();
    hiroute_platform::private_fs::open_private_file(&args.config)
        .map_err(|_| "quota import configuration unavailable")?
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "quota import configuration unavailable")?;
    if bytes.len() > 65536 {
        return Err("quota import configuration too large".into());
    }
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|_| "invalid quota import configuration")?;
    let workspace = WorkspaceId::parse(args.workspace).map_err(|_| "invalid workspace")?;
    let settings = config.redis;
    if !settings.password_file.is_absolute() || !settings.ca_file.is_absolute() {
        return Err("Redis mount paths must be absolute".into());
    }
    let mut redis_config = RedisConfig::new(
        settings.endpoint.clone(),
        settings.username,
        settings.password_file,
        settings.ca_file,
        settings.prefix,
    );
    redis_config.connection_timeout =
        std::time::Duration::from_millis(settings.connection_timeout_ms);
    redis_config.operation_timeout =
        std::time::Duration::from_millis(settings.operation_timeout_ms);
    let allowance = redis_config
        .connection_timeout
        .checked_add(redis_config.operation_timeout)
        .ok_or("invalid Redis deadline")?;
    let redis = SharedRedis::new(redis_config).map_err(|_| "invalid Redis import configuration")?;
    let key =
        SnapshotProtectionKey::read(&args.protection_key).map_err(|_| "import key unavailable")?;
    let target = OfflineImportTarget::open(config.postgres, key).map_err(|e| e.to_string())?;
    let source = target
        .resume_source(&args.source, &args.scratch)
        .map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "quota import runtime unavailable")?;
    let mut receipt = None;
    target
        .provision_budget_opening(
            &source,
            &workspace,
            &args.grant_id,
            &settings.endpoint,
            redis.prefix(),
            |claim| {
                let scope = ExecutionScope::new(
                    Instant::now()
                        .checked_add(allowance)
                        .ok_or(ImportError::Runtime)?,
                    CancellationToken::new(),
                );
                let value = runtime
                    .block_on(redis::apply(&redis, &scope, &workspace, claim))
                    .map_err(|_| ImportError::Reconciliation)?;
                receipt = Some(value);
                Ok(())
            },
        )
        .map_err(|e| e.to_string())?;
    receipt.ok_or_else(|| "quota import receipt unavailable".into())
}
