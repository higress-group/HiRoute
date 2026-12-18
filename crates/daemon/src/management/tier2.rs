//! Optional internal Tier2 composition on the existing authenticated listener.
//! Trusted holder policy remains separate from producer announcements.
use hiroute_management_rpc::tier2::{Tier2ProducerAssignment, Tier2Receiver, Tier2ReceiverLimits};
use hiroute_management_storage::{
    observation_query::tier2::PgTier2Store, snapshot::PgGatewaySnapshots,
};
use std::{io::Read, sync::Arc};

const MAX_BYTES: u64 = 1024 * 1024;

/// Optional management-owned policy; absence registers no Tier 2 service.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2Deployment {
    #[serde(default)]
    pub managed_capture: bool,
    pub authority_file: Option<std::path::PathBuf>,
    pub capture_content: Option<bool>,
    pub max_batch_records: usize,
    pub max_batch_bytes: usize,
    pub max_in_flight: usize,
    pub timeout_ms: u64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorityFile {
    schema: String,
    workspace_id: String,
    control_epoch: String,
    #[serde(default)]
    producers: Vec<Producer>,
    #[serde(default)]
    holders: Vec<HolderGrant>,
    #[serde(default)]
    revoked_authorization_ids: Vec<String>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HolderGrant {
    authorization_id: String,
    claim_uid: String,
    holder: Holder,
    channels: Vec<hiroute_management_storage::observation_query::tier2::Tier2Channel>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Producer {
    channel: hiroute_management_storage::observation_query::tier2::Tier2Channel,
    producer_id: String,
    producer_epoch: String,
    stream_id: String,
    holder: Holder,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Holder {
    namespace: String,
    service_account: String,
    pod_name: String,
    pod_uid: String,
}

pub(super) fn read_receiver(
    config: &Tier2Deployment,
    snapshots: PgGatewaySnapshots,
    namespace: &str,
    service_account: &str,
    mounts: &[hiroute_management_rpc::usage::registration::WalMount],
    live_wal_authority: bool,
) -> Result<Tier2Receiver, String> {
    let limits = Tier2ReceiverLimits {
        max_batch_records: config.max_batch_records,
        max_batch_bytes: config.max_batch_bytes,
        max_in_flight: config.max_in_flight,
        timeout: std::time::Duration::from_millis(config.timeout_ms),
    };
    if config.managed_capture {
        if config.authority_file.is_some() || config.capture_content.is_some() {
            return Err("management Tier2 managed capture conflicts with static authority".into());
        }
        let store = Arc::new(
            PgTier2Store::new_managed(snapshots)
                .map_err(|_| "management Tier2 storage unavailable")?,
        );
        return Tier2Receiver::new_managed(store, mounts, limits, live_wal_authority)
            .map_err(|_| "management Tier2 WAL mount policy invalid".into());
    }
    let path = config
        .authority_file
        .as_deref()
        .filter(|path| path.is_absolute())
        .ok_or("management Tier2 authority path must be absolute")?;
    let capture_content = config
        .capture_content
        .ok_or("management Tier2 capture_content is required")?;
    let file = std::fs::canonicalize(path)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| "management Tier2 authority unavailable")?;
    let authority = read_authority(file)?;
    let store = Arc::new(
        PgTier2Store::new(snapshots, capture_content)
            .map_err(|_| "management Tier2 storage unavailable")?,
    );
    if !matches!(
        authority.schema.as_str(),
        "hiroute.management-tier2-registrations/v1" | "hiroute.management-tier2-registrations/v2"
    ) || (authority.schema.ends_with("/v1")
        && (!authority.holders.is_empty() || !authority.revoked_authorization_ids.is_empty()))
        || authority.workspace_id != store.workspace().as_str()
        || authority.control_epoch != store.control_epoch()
    {
        return Err("management Tier2 authority generation mismatch".into());
    }
    let grants = authority
        .holders
        .into_iter()
        .map(|grant| {
            let holder = hiroute_management_rpc::WorkloadIdentity {
                namespace: grant.holder.namespace,
                service_account: grant.holder.service_account,
                pod_name: grant.holder.pod_name,
                pod_uid: grant.holder.pod_uid,
            };
            if !mounts
                .iter()
                .any(|mount| mount.volume.claim_uid == grant.claim_uid && mount.holder == holder)
            {
                return Err("Tier2 holder has no matching trusted WAL volume assignment");
            }
            Ok(
                hiroute_management_storage::observation_query::tier2::Tier2HolderGrant {
                    authorization_id: grant.authorization_id,
                    claim_uid: grant.claim_uid,
                    namespace: holder.namespace,
                    service_account: holder.service_account,
                    pod_name: holder.pod_name,
                    pod_uid: holder.pod_uid,
                    channels: grant.channels,
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let assignments = authority
        .producers
        .into_iter()
        .map(|producer| {
            if producer.holder.namespace != namespace
                || producer.holder.service_account != service_account
            {
                return Err("management Tier2 holder outside allowed workload scope");
            }
            Ok(Tier2ProducerAssignment {
                channel: producer.channel,
                producer_id: producer.producer_id,
                producer_epoch: producer.producer_epoch,
                stream_id: producer.stream_id,
                holder: hiroute_management_rpc::WorkloadIdentity {
                    namespace: producer.holder.namespace,
                    service_account: producer.holder.service_account,
                    pod_name: producer.holder.pod_name,
                    pod_uid: producer.holder.pod_uid,
                },
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Tier2Receiver::new_with_holder_grants(
        store,
        assignments,
        grants,
        authority.revoked_authorization_ids,
        limits,
    )
    .map_err(|_| "management Tier2 policy invalid".into())
}

fn read_authority(file: impl Read) -> Result<AuthorityFile, &'static str> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "management Tier2 authority unavailable")?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("management Tier2 authority is too large");
    }
    serde_json::from_slice(&bytes).map_err(|_| "management Tier2 authority invalid")
}

#[cfg(test)]
mod tests {
    use super::{MAX_BYTES, Tier2Deployment, read_authority};
    use serde_json::json;

    #[test]
    fn managed_receiver_config_is_opt_in() {
        let mut config = json!({
            "max_batch_records": 1,
            "max_batch_bytes": 1024,
            "max_in_flight": 1,
            "timeout_ms": 1000,
            "authority_file": "/static/tier2.json",
            "capture_content": false
        });
        let legacy: Tier2Deployment = serde_json::from_value(config.clone()).unwrap();
        assert!(!legacy.managed_capture);
        assert_eq!(legacy.capture_content, Some(false));
        assert!(legacy.authority_file.is_some());

        let fields = config.as_object_mut().unwrap();
        fields.remove("authority_file");
        fields.remove("capture_content");
        fields.insert("managed_capture".into(), json!(true));
        let managed: Tier2Deployment = serde_json::from_value(config).unwrap();
        assert!(managed.managed_capture);
        assert!(managed.capture_content.is_none());
        assert!(managed.authority_file.is_none());
    }

    #[test]
    fn static_authority_rejects_input_beyond_the_read_limit() {
        let mut input = br#"{"schema":"hiroute.management-tier2-registrations/v1","workspace_id":"workspace","control_epoch":"epoch"}"#.to_vec();
        input.resize(MAX_BYTES as usize, b' ');
        assert!(read_authority(input.as_slice()).is_ok());
        input.extend_from_slice(b" \n");
        let mut input = std::io::Cursor::new(input);
        assert_eq!(
            read_authority(&mut input).err(),
            Some("management Tier2 authority is too large")
        );
        assert_eq!(input.position(), MAX_BYTES + 1);
    }
}
