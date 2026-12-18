//! Protected operator boundary. Bearer material never enters argv, JSON or logs.
use clap::{Args, ValueEnum};
use hiroute_domain::{
    AgentAccessGrantMaterial, AgentIngressProtocolV1, AgentPlanId, GatewayPublicationRevision,
    WorkspaceId,
};
use hiroute_management_storage::{
    PgPool,
    repository::employee_grant::{EmployeeGrantError, EmployeeGrantSpec},
};
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Args)]
pub struct EmployeeGrantArgs {
    #[arg(long)]
    workspace: String,
    /// Dedicated employee namespace; for example employee/alice.
    #[arg(long)]
    grant_id: String,
    /// Exact already-published Plan ID; may be repeated up to 32 times.
    #[arg(long = "plan", required = true)]
    plans: Vec<String>,
    #[arg(long, value_enum, default_value = "responses")]
    protocol: Protocol,
    /// Active publication observed before this exact grant request.
    #[arg(long)]
    expected_publication_revision: u64,
    /// Zero creates a new employee grant; a rotation uses its current generation.
    #[arg(long, default_value_t = 0)]
    expected_generation: u64,
    /// Private absolute file, created once or reused exactly on retry.
    #[arg(long)]
    token_file: PathBuf,
}
#[derive(Clone, Copy, ValueEnum)]
enum Protocol {
    Responses,
    Messages,
    ChatCompletions,
}
impl From<Protocol> for AgentIngressProtocolV1 {
    fn from(value: Protocol) -> Self {
        match value {
            Protocol::Responses => Self::Responses,
            Protocol::Messages => Self::Messages,
            Protocol::ChatCompletions => Self::ChatCompletions,
        }
    }
}

fn read_material(path: &Path) -> Result<AgentAccessGrantMaterial, EmployeeGrantError> {
    let mut file = hiroute_platform::private_fs::open_private_file(path)
        .map_err(|_| EmployeeGrantError::SecretFile)?;
    hiroute_platform::private_fs::verify_single_link(&file)
        .map_err(|_| EmployeeGrantError::SecretFile)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file
            .metadata()
            .map_err(|_| EmployeeGrantError::SecretFile)?
            .permissions()
            .mode()
            & 0o077
            != 0
        {
            return Err(EmployeeGrantError::SecretFile);
        }
    }
    let mut bytes = Zeroizing::new(Vec::new());
    (&mut file)
        .take(129)
        .read_to_end(&mut bytes)
        .map_err(|_| EmployeeGrantError::SecretFile)?;
    // Tool-created material is exactly 43 bytes. A racing reader must never
    // publish a still-being-written prefix as another valid shorter bearer.
    if !(43..=128).contains(&bytes.len()) {
        return Err(EmployeeGrantError::SecretFile);
    }
    #[cfg(unix)]
    file.sync_all()
        .map_err(|_| EmployeeGrantError::SecretFile)?;
    hiroute_platform::durable::directory_barrier(
        path.parent().ok_or(EmployeeGrantError::SecretFile)?,
    )
    .map_err(|_| EmployeeGrantError::SecretFile)?;
    AgentAccessGrantMaterial::from_user_input(std::mem::take(&mut *bytes))
        .map_err(|_| EmployeeGrantError::SecretFile)
}
fn material(path: &Path) -> Result<AgentAccessGrantMaterial, EmployeeGrantError> {
    if !path.is_absolute() {
        return Err(EmployeeGrantError::InvalidInput);
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => return read_material(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(EmployeeGrantError::SecretFile),
    }
    let mut entropy = Zeroizing::new([0; 32]);
    getrandom::fill(entropy.as_mut()).map_err(|_| EmployeeGrantError::SecretFile)?;
    let generated = AgentAccessGrantMaterial::from_csprng_entropy(*entropy);
    match hiroute_platform::durable::write_private_new(path, generated.expose()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(EmployeeGrantError::SecretFile),
    }
    // Read through the same private no-follow/single-link boundary on creation
    // and replay. A partial or replaced file is refused, never overwritten.
    read_material(path)
}

pub async fn execute(
    pool: &PgPool,
    args: EmployeeGrantArgs,
) -> Result<serde_json::Value, EmployeeGrantError> {
    let spec = EmployeeGrantSpec {
        workspace: WorkspaceId::parse(args.workspace)
            .map_err(|_| EmployeeGrantError::InvalidInput)?,
        grant_id: args.grant_id,
        protocol: args.protocol.into(),
        plans: args
            .plans
            .into_iter()
            .map(|id| AgentPlanId::parse(id).map_err(|_| EmployeeGrantError::InvalidInput))
            .collect::<Result<_, _>>()?,
        expected_publication_revision: GatewayPublicationRevision::new(
            args.expected_publication_revision,
        )
        .map_err(|_| EmployeeGrantError::InvalidInput)?,
        expected_generation: args.expected_generation,
    };
    spec.validate()?;
    let material = material(&args.token_file)?;
    let receipt = pool.publish_employee_grant(&spec, &material).await?;
    serde_json::to_value(receipt).map_err(|_| EmployeeGrantError::StorageUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_bearer_file_is_created_once_and_reused_without_stdout_material() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("employee.token");
        let first = material(&path).unwrap();
        let replay = material(&path).unwrap();
        assert_eq!(first.expose().len(), 43);
        assert_eq!(first.sha256(), replay.sha256());
        std::fs::write(&path, b"too-short").unwrap();
        assert!(material(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"too-short");
    }
    #[cfg(unix)]
    #[test]
    fn insecure_or_linked_bearer_files_cannot_issue_employee_access() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("employee.token");
        material(&path).unwrap();
        let link = directory.path().join("linked.token");
        symlink(&path, &link).unwrap();
        assert!(material(&link).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(material(&path).is_err());
    }
}
