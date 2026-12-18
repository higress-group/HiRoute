//! Operator-only import binary, excluded from ordinary management builds.
use clap::{Parser, Subcommand};
use hiroute_local_storage::offline_import::OfflineImportSource;
use hiroute_management_storage::{
    PgConfig,
    offline_import::{ImportError, ObservationVerifier, OfflineImportTarget},
    snapshot::SnapshotProtectionKey,
};
use std::{io::Read, path::PathBuf};

#[derive(Parser)]
#[command(about = "Import an explicitly stopped local store into an isolated PostgreSQL target")]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    protection_key: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Status,
    /// Resume an original accepted control operation with verified effects.
    ResumeControl {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long, required = true)]
        operation_id: Vec<String>,
    },
    /// Recover an original grant only after its authorized publication is active.
    RecoverGrants {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
    },
    /// Complete supported original terminal journal tails without replaying effects.
    RecoverTerminal {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long, required = true)]
        operation_id: Vec<String>,
    },
    /// Install explicit portable Native routes under the target operator identity.
    BindNative {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        bindings: PathBuf,
    },
    /// Compare target business facts. Enable only when every production mapping is complete.
    Reconcile {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        enable: bool,
    },
    /// Map current production control and historical observation data.
    Map {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        observation_key: PathBuf,
    },
    /// Capture and stage the source. Stop all source and target writers first.
    Stage {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        /// Required only for the first capture; resume always uses the stored cutoff.
        #[arg(long)]
        cutoff_ms: Option<i64>,
    },
}
fn main() {
    match execute(Args::parse()) {
        Ok(value) => {
            println!("{value}");
            if value
                .get("cutover_requested")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                && value["reconciliation"]["ready"] != true
            {
                std::process::exit(2)
            }
            if value
                .get("grant_recovery")
                .and_then(|report| report.get("pending"))
                .and_then(serde_json::Value::as_array)
                .is_some_and(|pending| !pending.is_empty())
            {
                std::process::exit(2)
            }
        }
        Err(error) => {
            eprintln!("{}", serde_json::json!({"ready":false,"error":error}));
            std::process::exit(1)
        }
    }
}
fn execute(args: Args) -> Result<serde_json::Value, ImportError> {
    let bytes = std::fs::read(args.config).map_err(|_| ImportError::Database)?;
    let config: PgConfig = serde_json::from_slice(&bytes).map_err(|_| ImportError::Database)?;
    let key =
        SnapshotProtectionKey::read(&args.protection_key).map_err(|_| ImportError::Protection)?;
    let target = OfflineImportTarget::open(config, key)?;
    match args.command {
        Command::RecoverGrants { source, scratch } => {
            let reader = target.resume_source(&source, &scratch)?;
            let report = target.recover_unpublished_grants(&reader)?;
            Ok(serde_json::json!({"grant_recovery":report}))
        }
        Command::Reconcile {
            source,
            scratch,
            enable,
        } => {
            let reader = target.resume_source(&source, &scratch)?;
            Ok(
                serde_json::json!({"cutover_requested":enable,"reconciliation":target.reconcile(&reader,enable)?}),
            )
        }
        Command::BindNative {
            source,
            scratch,
            bindings,
        } => {
            let reader = target.resume_source(&source, &scratch)?;
            let file = hiroute_platform::private_fs::open_private_file(&bindings)
                .map_err(|_| ImportError::Identity)?;
            let input: hiroute_management_storage::offline_import::NativeImportBindings =
                serde_json::from_reader(file.take(8 * 1024 * 1024))
                    .map_err(|_| ImportError::Identity)?;
            target.bind_native_routes(&reader, &input)?;
            Ok(serde_json::json!({"native_routes_bound":input.routes.len()}))
        }
        Command::RecoverTerminal {
            source,
            scratch,
            operation_id,
        } => {
            let reader = target.resume_source(&source, &scratch)?;
            target.recover_terminal_tails(&reader, &operation_id)?;
            Ok(serde_json::json!({"recovered_terminal_tails":operation_id.len()}))
        }
        Command::ResumeControl {
            source,
            scratch,
            operation_id,
        } => {
            let reader = target.resume_source(&source, &scratch)?;
            target.resume_original_control(&reader, &operation_id)?;
            Ok(serde_json::json!({"resumed_committed_control_operations":operation_id.len()}))
        }
        Command::Status => Ok(serde_json::json!({"import":target.status()?})),
        Command::Map {
            source,
            scratch,
            observation_key,
        } => {
            let reader = target.resume_source(&source, &scratch)?;
            target.map_control(&reader)?;
            target.map_legacy_rollups(&reader)?;
            target.map_pending_valuations(&reader)?;
            let mut key = zeroize::Zeroizing::new(Vec::new());
            hiroute_platform::private_fs::open_private_file(&observation_key)
                .map_err(|_| ImportError::Protection)?
                .take(33)
                .read_to_end(&mut key)
                .map_err(|_| ImportError::Protection)?;
            Ok(serde_json::json!({"import":target.map_content(&reader,&key)?}))
        }
        Command::Stage {
            source,
            scratch,
            cutoff_ms,
        } => {
            let reader = if target.status()?.is_some() {
                if let Some(cutoff) = cutoff_ms
                    && Some(cutoff) != target.status()?.map(|s| s.cutoff_ms)
                {
                    return Err(ImportError::Identity);
                }
                target.resume_source(&source, &scratch)?
            } else {
                OfflineImportSource::open(
                    &source,
                    &scratch,
                    cutoff_ms.ok_or(ImportError::Source)?,
                    &ObservationVerifier,
                )?
            };
            Ok(serde_json::json!({"import":target.stage(&reader)?}))
        }
    }
}
