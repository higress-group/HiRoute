//! One-shot management entry for the shared-session portion of deletion.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use hiroute_gateway::ports::ExecutionScope;
use hiroute_gateway::shared_redis::{RedisConfig, SharedRedis};
use hiroute_gateway::shared_state::{SessionGovernance, SessionTarget};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(about = "Invalidate shared session Store branches through the management Redis ACL")]
struct Cli {
    #[arg(long)]
    redis_url: String,
    #[arg(long)]
    redis_username: String,
    #[arg(long)]
    redis_password_file: PathBuf,
    #[arg(long)]
    redis_ca_file: PathBuf,
    #[arg(long)]
    redis_prefix: String,
    #[arg(long)]
    workspace_id: String,
    #[arg(long)]
    control_epoch: String,
    /// Retained scoped observation session ID. Linked HMAC generations are discovered automatically.
    #[arg(long)]
    session_id: String,
    /// Stable 64-character lowercase hexadecimal identity of this deletion operation.
    #[arg(long)]
    operation_id: String,
    #[arg(long, default_value_t = 5000, value_parser = clap::value_parser!(u64).range(1..=300_000))]
    timeout_ms: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let target = SessionTarget::new(&cli.workspace_id, &cli.control_epoch, &cli.session_id)?;
    let mut config = RedisConfig::new(
        cli.redis_url,
        cli.redis_username,
        cli.redis_password_file,
        cli.redis_ca_file,
        cli.redis_prefix,
    );
    let timeout = Duration::from_millis(cli.timeout_ms);
    config.connection_timeout = timeout;
    config.operation_timeout = timeout;
    let governance = SessionGovernance::new(SharedRedis::new(config)?);
    let scope = ExecutionScope::new(Instant::now() + timeout, CancellationToken::new());
    let receipt = governance
        .invalidate(&target, &cli.operation_id, &scope)
        .await?;
    println!("{}", serde_json::to_string(&receipt)?);
    Ok(())
}
