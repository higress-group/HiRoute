//! Trusted management configuration, never a ReportUsageBatch decoding path.
use std::{collections::HashMap, path::Path};

use hiroute_control_protocol::v1::UsageStream;
use hiroute_management_rpc::{
    WorkloadIdentity,
    usage::{
        UsageAuthority, WalProducer,
        registration::{ProducerBinding, WalMount, WalVolume},
    },
};
use serde::Deserialize;

const SCHEMA: &str = "hiroute.management-wal-registrations/v1";
pub(super) mod live;

#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct RegistrationFile {
    schema: String,
    workspace_id: String,
    control_epoch: String,
    mounts: Vec<Mount>,
    producers: Vec<Producer>,
}
#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Volume {
    workspace_id: String,
    control_epoch: String,
    claim_uid: String,
}
#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Identity {
    namespace: String,
    service_account: String,
    pod_name: String,
    pod_uid: String,
}
#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Mount {
    volume: Volume,
    holder: Identity,
}
#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Producer {
    volume: Volume,
    producer: Coordinates,
}
#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Coordinates {
    producer_epoch: String,
    stream: Stream,
    producer_id: String,
    stream_id: String,
}
#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Stream {
    ExecutionFact,
    RunRelation,
    NativeContinuation,
}

impl From<Volume> for WalVolume {
    fn from(value: Volume) -> Self {
        Self {
            workspace_id: value.workspace_id,
            control_epoch: value.control_epoch,
            claim_uid: value.claim_uid,
        }
    }
}

#[cfg(test)]
fn read_authority(
    path: &Path,
    workspace: &str,
    epoch: &str,
    namespace: &str,
    service_account: &str,
) -> Result<UsageAuthority, String> {
    read_authority_and_mounts(path, workspace, epoch, namespace, service_account)
        .map(|(authority, _)| authority)
}

fn authority(
    value: RegistrationFile,
    workspace: &str,
    epoch: &str,
    namespace: &str,
    service_account: &str,
) -> Result<UsageAuthority, String> {
    compile(value, workspace, epoch, namespace, service_account, None)
}

fn compile(
    value: RegistrationFile,
    workspace: &str,
    epoch: &str,
    namespace: &str,
    service_account: &str,
    sessions: Option<HashMap<String, String>>,
) -> Result<UsageAuthority, String> {
    if value.schema != SCHEMA || value.workspace_id != workspace || value.control_epoch != epoch {
        return Err("management WAL registration generation mismatch".into());
    }
    let mounts = value
        .mounts
        .into_iter()
        .map(|mount| {
            if mount.holder.namespace != namespace
                || mount.holder.service_account != service_account
            {
                return Err("management WAL holder outside allowed workload scope");
            }
            Ok(WalMount {
                volume: mount.volume.into(),
                holder: WorkloadIdentity {
                    namespace: mount.holder.namespace,
                    service_account: mount.holder.service_account,
                    pod_name: mount.holder.pod_name,
                    pod_uid: mount.holder.pod_uid,
                },
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let producers = value
        .producers
        .into_iter()
        .map(|binding| ProducerBinding {
            volume: binding.volume.into(),
            producer: WalProducer {
                producer_epoch: binding.producer.producer_epoch,
                stream: match binding.producer.stream {
                    Stream::ExecutionFact => UsageStream::ExecutionFact,
                    Stream::RunRelation => UsageStream::RunRelation,
                    Stream::NativeContinuation => UsageStream::NativeContinuation,
                },
                producer_id: binding.producer.producer_id,
                stream_id: binding.producer.stream_id,
            },
        })
        .collect();
    let result = match sessions {
        Some(sessions) => UsageAuthority::from_live_registrations(
            value.workspace_id,
            value.control_epoch,
            mounts,
            producers,
            sessions,
        ),
        None => UsageAuthority::from_management_registrations(
            value.workspace_id,
            value.control_epoch,
            mounts,
            producers,
        ),
    };
    result.map_err(|_| "management WAL assignments incomplete or ambiguous".into())
}

#[cfg(test)]
mod tests;

/// Parse the operator snapshot once so accounting and optional streams share
/// exactly the same volume/holder view even during atomic mount replacement.
pub(super) fn read_authority_and_mounts(
    path: &Path,
    workspace: &str,
    epoch: &str,
    namespace: &str,
    service_account: &str,
) -> Result<(UsageAuthority, Vec<WalMount>), String> {
    if !path.is_absolute() {
        return Err("management WAL registration path must be absolute".into());
    }
    let file = std::fs::canonicalize(path)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| "management WAL registrations unavailable")?;
    let value: RegistrationFile =
        serde_json::from_reader(file).map_err(|_| "management WAL registrations invalid")?;
    let authority = authority(value.clone(), workspace, epoch, namespace, service_account)?;
    Ok((authority, mounts(value.mounts)))
}

fn mounts(values: Vec<Mount>) -> Vec<WalMount> {
    values
        .into_iter()
        .map(|mount| WalMount {
            volume: mount.volume.into(),
            holder: WorkloadIdentity {
                namespace: mount.holder.namespace,
                service_account: mount.holder.service_account,
                pod_name: mount.holder.pod_name,
                pod_uid: mount.holder.pod_uid,
            },
        })
        .collect()
}
