//! Protected recovery-owner artifact boundary; all database work is in the
//! library's closed-target qualifier, with no normal admission side effects.
use clap::Args;
use hiroute_management_storage::{
    PgError, PgPool,
    recovery_qualification::{RecoveryOwnerReceipt, RecoveryQualification},
};
use hiroute_observation::DigestAuthority;
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Args)]
pub struct RecoveryOwnerArgs {
    /// Protected output of management-epoch-recovery.py prepare.
    #[arg(long)]
    prepared_plan: PathBuf,
    /// Independently retained canonical SHA-256 of the prepared plan.
    #[arg(long)]
    plan_sha256: String,
    /// Existing management runtime role; no privileges are added.
    #[arg(long)]
    runtime_role: String,
    /// New protected owner artifact; an existing path is never overwritten.
    #[arg(long)]
    owner_receipt: PathBuf,
}

#[derive(Args)]
pub struct RecoveryReadArgs {
    #[command(flatten)]
    owner: RecoveryOwnerArgs,
    /// Original management observation cursor key (exactly 32 raw bytes).
    #[arg(long)]
    observation_key_file: PathBuf,
}

fn read_private(path: &Path, limit: u64) -> Result<Vec<u8>, PgError> {
    if !path.is_absolute() {
        return Err(PgError::Configuration);
    }
    let file =
        hiroute_platform::private_fs::open_private_file(path).map_err(|_| PgError::Secret)?;
    hiroute_platform::private_fs::verify_single_link(&file).map_err(|_| PgError::Secret)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file
            .metadata()
            .map_err(|_| PgError::Secret)?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err(PgError::Secret);
        }
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PgError::Secret)?;
    if bytes.len() as u64 > limit {
        return Err(PgError::Secret);
    }
    Ok(bytes)
}

fn input(args: &RecoveryOwnerArgs) -> Result<RecoveryQualification, PgError> {
    if !args.owner_receipt.is_absolute()
        || args.plan_sha256.len() != 64
        || !args
            .plan_sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(PgError::Configuration);
    }
    let prepared = serde_json::from_slice(&read_private(&args.prepared_plan, 16 * 1024 * 1024)?)
        .map_err(|_| PgError::Configuration)?;
    Ok(RecoveryQualification {
        prepared,
        plan_sha256: args.plan_sha256.clone(),
        runtime_role: args.runtime_role.clone(),
    })
}

fn publish(path: &Path, receipt: &RecoveryOwnerReceipt) -> Result<serde_json::Value, PgError> {
    let raw = serde_json::to_vec(receipt).map_err(|_| PgError::Database)?;
    // The qualifier has rolled back and requested detach/connection-task abort.
    // Server-side PID exit is checked independently before consuming this proof.
    // Private durable creation never overwrites an earlier owner's proof.
    hiroute_platform::durable::write_private_new(path, &raw).map_err(|_| PgError::Secret)?;
    Ok(
        serde_json::json!({"owner":receipt.owner,"complete":receipt.complete,
        "evidence_sha256":hiroute_domain::CanonicalDigest::of_bytes(&raw).as_str()[7..].to_owned()}),
    )
}

fn authority(path: &Path) -> Result<DigestAuthority, PgError> {
    if !path.is_absolute() {
        return Err(PgError::Configuration);
    }
    // Match management Keys::read: borrowed projected Secrets may be symlinks.
    // Resolve once, then hold a regular no-follow file without chmod/adoption.
    let canonical = std::fs::canonicalize(path).map_err(|_| PgError::Secret)?;
    let file =
        hiroute_platform::private_fs::open_regular_file(&canonical).map_err(|_| PgError::Secret)?;
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(33)
        .read_to_end(&mut bytes)
        .map_err(|_| PgError::Secret)?;
    let key = Zeroizing::new(<[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| PgError::Secret)?);
    if key.iter().all(|b| *b == 0) {
        return Err(PgError::Secret);
    }
    Ok(DigestAuthority::new(*key))
}

pub async fn execute(pool: &PgPool, args: RecoveryReadArgs) -> Result<serde_json::Value, PgError> {
    let input = input(&args.owner)?;
    let authority = authority(&args.observation_key_file)?;
    let receipt = pool
        .qualify_observation_recovery(&input, &authority)
        .await?;
    publish(&args.owner.owner_receipt, &receipt)
}

pub async fn execute_obligations(
    pool: &PgPool,
    args: RecoveryOwnerArgs,
) -> Result<serde_json::Value, PgError> {
    let input = input(&args)?;
    let receipt = pool.qualify_compensation_recovery(&input).await?;
    publish(&args.owner_receipt, &receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deployed_owner_commands_keep_their_exact_authority_inputs() {
        use clap::Parser;
        let common = [
            "hiroute-management-db",
            "--config",
            "/protected/operator.json",
            "qualify-recovery-obligations",
            "--prepared-plan",
            "/protected/prepared.json",
            "--plan-sha256",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--runtime-role",
            "hiroute_runtime",
            "--owner-receipt",
            "/protected/owner.json",
        ];
        assert!(crate::Args::try_parse_from(common).is_ok());
        let mut reads = common.to_vec();
        reads[3] = "qualify-recovery-reads";
        assert!(crate::Args::try_parse_from(&reads).is_err());
        reads.extend(["--observation-key-file", "/protected/original-key"]);
        assert!(crate::Args::try_parse_from(&reads).is_ok());
        reads.extend(["--read-epoch", "untrusted-epoch"]);
        assert!(crate::Args::try_parse_from(&reads).is_err());
    }

    #[test]
    fn original_mounted_observation_key_is_borrowed_without_changing_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("original.key");
        hiroute_platform::durable::write_private_new(&key, &[47; 32]).unwrap();
        let original = authority(&key).unwrap();
        assert_eq!(
            original.worker_cursor_signature("probe", b"same"),
            DigestAuthority::new([47; 32]).worker_cursor_signature("probe", b"same")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let projected = dir.path().join("projected.key");
            symlink(&key, &projected).unwrap();
            assert_eq!(
                original.worker_cursor_signature("probe", b"same"),
                authority(&projected)
                    .unwrap()
                    .worker_cursor_signature("probe", b"same")
            );
            assert!(
                std::fs::symlink_metadata(&projected)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert_eq!(std::fs::read(&key).unwrap(), vec![47; 32]);
        std::fs::write(&key, [47; 31]).unwrap();
        assert!(authority(&key).is_err());
    }

    #[test]
    fn operator_inputs_are_private_bounded_and_not_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plan.json");
        hiroute_platform::durable::write_private_new(&file, b"{}").unwrap();
        assert_eq!(read_private(&file, 2).unwrap(), b"{}");
        assert!(read_private(&file, 1).is_err());
        assert!(read_private(Path::new("relative.json"), 2).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let linked = dir.path().join("linked.json");
            symlink(&file, &linked).unwrap();
            assert!(read_private(&linked, 2).is_err());
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_private(&file, 2).is_err());
        }
    }
}
