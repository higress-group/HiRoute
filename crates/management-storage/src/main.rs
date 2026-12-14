use clap::{Parser, Subcommand};
use hiroute_management_storage::{PgConfig, PgError, PgPool};
use std::path::PathBuf;
mod employee_grant_cli;
mod recovery_read_cli;

#[derive(serde::Serialize)]
#[serde(untagged)]
enum CommandError {
    Postgres(PgError),
    EmployeeGrant(hiroute_management_storage::repository::employee_grant::EmployeeGrantError),
}
impl From<PgError> for CommandError {
    fn from(error: PgError) -> Self {
        Self::Postgres(error)
    }
}
impl From<hiroute_management_storage::repository::employee_grant::EmployeeGrantError>
    for CommandError
{
    fn from(
        error: hiroute_management_storage::repository::employee_grant::EmployeeGrantError,
    ) -> Self {
        Self::EmployeeGrant(error)
    }
}

#[derive(Parser)]
#[command(about = "Management-only PostgreSQL bootstrap, employee grants and diagnostics")]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Issue or rotate a narrowly published employee bearer from trusted management.
    EmployeeGrant(employee_grant_cli::EmployeeGrantArgs),
    /// Qualify restored observation bindings on a closed operator-owned target.
    QualifyRecoveryReads(recovery_read_cli::RecoveryReadArgs),
    /// Qualify restored compensation jobs, replica obligations and generation floors.
    QualifyRecoveryObligations(recovery_read_cli::RecoveryOwnerArgs),
    Probe,
    /// Read the current Gateway accounting epoch without initializing or changing it.
    GatewayEpoch {
        #[arg(long)]
        workspace: String,
    },
    /// Check a rollback target against the installed management schema.
    CheckRollback {
        #[arg(long)]
        target_version: i32,
    },
    Bootstrap {
        #[arg(long)]
        runtime_role: String,
    },
    BootstrapGatewaySync {
        #[arg(long)]
        runtime_role: String,
    },
    /// Provision current control, Tier 1, observation and deletion schemas.
    BootstrapObservation {
        #[arg(long)]
        runtime_role: String,
    },
    BootstrapControl {
        #[arg(long)]
        runtime_role: String,
    },
    BootstrapQuotaProvision {
        #[arg(long)]
        provisioner_role: String,
        #[arg(long)]
        authorizer_role: String,
    },
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let result = execute(args).await;
    match result {
        Ok(value) => println!("{value}"),
        Err(error) => {
            // Driver errors can carry server text or connection inputs. Publish
            // only a closed code, never Debug/source-chain/DSN diagnostics.
            eprintln!("{}", serde_json::json!({"ready":false,"error":error}));
            std::process::exit(1);
        }
    }
}

async fn execute(args: Args) -> Result<serde_json::Value, CommandError> {
    let bytes = tokio::fs::read(args.config)
        .await
        .map_err(|_| PgError::Configuration)?;
    let config: PgConfig = serde_json::from_slice(&bytes).map_err(|_| PgError::Configuration)?;
    let pool = PgPool::open(config).await?;
    match args.command {
        Command::EmployeeGrant(employee) => Ok(employee_grant_cli::execute(&pool, employee).await?),
        Command::QualifyRecoveryReads(input) => Ok(recovery_read_cli::execute(&pool, input).await?),
        Command::QualifyRecoveryObligations(input) => {
            Ok(recovery_read_cli::execute_obligations(&pool, input).await?)
        }
        Command::Probe => Ok(serde_json::json!({"ready":true,"identity":pool.probe().await?})),
        Command::GatewayEpoch { workspace } => {
            Ok(serde_json::json!(pool.gateway_epoch(&workspace).await?))
        }
        Command::CheckRollback { target_version } => {
            let range = pool.check_rollback(target_version).await?;
            Ok(serde_json::json!({"rollback":range,"target_version":target_version}))
        }
        Command::Bootstrap { runtime_role } => {
            Ok(serde_json::json!({"bootstrap":pool.bootstrap(&runtime_role).await?}))
        }
        Command::BootstrapGatewaySync { runtime_role } => {
            pool.bootstrap_gateway_sync(&runtime_role).await?;
            Ok(serde_json::json!({"gateway_sync_ready":true}))
        }
        Command::BootstrapObservation { runtime_role } => {
            pool.bootstrap_gateway_sync(&runtime_role).await?;
            pool.install_tier1_schema().await?;
            pool.install_observation_query_schema().await?;
            Ok(serde_json::json!({"observation_and_deletion_ready":true}))
        }
        Command::BootstrapControl { runtime_role } => {
            pool.bootstrap_control_repository(&runtime_role).await?;
            Ok(serde_json::json!({"control_repository_ready":true}))
        }
        Command::BootstrapQuotaProvision {
            provisioner_role,
            authorizer_role,
        } => {
            pool.bootstrap_quota_provision(&provisioner_role, &authorizer_role)
                .await?;
            Ok(serde_json::json!({"quota_provision_ready":true}))
        }
    }
}
