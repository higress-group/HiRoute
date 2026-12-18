//! Separate financial identity for fresh, explicitly funded Key ledger grants.
#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use hiroute_domain::WorkspaceId;
use hiroute_management_storage::{PgConfig, PgPool, quota_provision::QuotaProvisionGrant};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(about = "Inspect budget authority or issue an explicit fresh Key ledger grant")]
struct Arguments {
    /// Existing PgConfig JSON, using the separately installed issuer identity.
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    workspace: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Inspect {
        #[arg(long)]
        budget_id: String,
    },
    Issue {
        /// Complete QuotaProvisionGrant JSON; opening_micros is required even for zero.
        #[arg(long)]
        grant_file: PathBuf,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match authorize(Arguments::parse()).await {
        Ok(receipt) => println!("{receipt}"),
        Err(error) => {
            eprintln!("{}", json!({"error": error}));
            std::process::exit(1);
        }
    }
}

fn read_private_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let file = std::fs::canonicalize(path)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| "authorization input unavailable")?;
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|_| "authorization input unavailable")?;
    if bytes.len() > 65536 {
        return Err("authorization input too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid authorization input".into())
}

async fn authorize(args: Arguments) -> Result<Value, String> {
    let workspace = WorkspaceId::parse(args.workspace).map_err(|_| "invalid workspace")?;
    let config: PgConfig = read_private_json(&args.config)?;
    // This credential has no Redis access and does not belong to ordinary runtime.
    let pool = PgPool::open(config).await.map_err(|e| e.to_string())?;
    match args.command {
        Command::Inspect { budget_id } => {
            let witness = pool
                .quota_budget_witness(&workspace, &budget_id)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(witness).map_err(|_| "authorization output unavailable".into())
        }
        Command::Issue { grant_file } => {
            let grant: QuotaProvisionGrant = read_private_json(&grant_file)?;
            let receipt = pool
                .authorize_quota_provision(&workspace, &grant)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(receipt).map_err(|_| "authorization output unavailable".into())
        }
    }
}
