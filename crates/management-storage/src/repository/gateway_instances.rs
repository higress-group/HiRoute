//! A workspace's last observed certificate-authenticated node sessions.
use super::{PgControlRepository, sql::*};
use hiroute_control_protocol::v1::RejectionReason;
use hiroute_domain::PortResult;
use serde::Serialize;
use tokio_postgres::Row;

const MAX_INSTANCES: usize = 100;
// Display threshold only. Never retire a session or infer readiness from it.
const CONTACT_WINDOW_MS: u64 = 60_000;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayInstances {
    instances: Vec<Observation>,
    truncated: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    instance: String,
    node_id: Option<String>,
    target: Option<Version>,
    confirmed: Option<Version>,
    rejected: Option<Version>,
    rejection_reason: Option<&'static str>,
    last_contact_ms: u64,
    contact: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Version {
    control_epoch: String,
    revision: String,
    digest: String,
}

fn version(row: &Row, start: usize) -> PortResult<Option<Version>> {
    let Some(revision) = field::<Option<String>>(row, start + 1)? else {
        return Ok(None);
    };
    let digest: String = field(row, start + 2)?;
    let control_epoch: String = field(row, start)?;
    if control_epoch.is_empty() || digest.len() != 64 || revision.parse::<u64>().unwrap_or(0) == 0 {
        return Err(corrupt("sync_instance.version"));
    }
    Ok(Some(Version {
        control_epoch,
        revision,
        digest,
    }))
}

fn observation(row: &Row) -> PortResult<Observation> {
    let namespace: String = field(row, 0)?;
    let pod: String = field(row, 1)?;
    let last_contact_ms = unsigned(field(row, 2)?)?;
    let now = unsigned(field(row, 3)?)?;
    let rejection_reason = RejectionReason::try_from(field::<i32>(row, 13)?)
        .ok()
        .and_then(|reason| reason.as_str_name().strip_prefix("REJECTION_REASON_"))
        .filter(|reason| *reason != "UNSPECIFIED");
    Ok(Observation {
        instance: if namespace == crate::node_identity::NODE_NAMESPACE {
            pod.clone()
        } else {
            format!("{namespace}/{pod}")
        },
        node_id: (namespace == crate::node_identity::NODE_NAMESPACE).then_some(pod),
        last_contact_ms,
        contact: if now.saturating_sub(last_contact_ms) > CONTACT_WINDOW_MS {
            "stale"
        } else {
            "recent"
        },
        target: version(row, 4)?,
        confirmed: version(row, 7)?,
        rejected: version(row, 10)?,
        rejection_reason,
    })
}

impl PgControlRepository {
    pub fn gateway_instances(&self) -> PortResult<GatewayInstances> {
        let schema = self.schema();
        // Read the active target and all three version coordinates in one snapshot.
        // Process restarts leave historical session rows behind. Bound the response and
        // prefer recent contacts, then stabilize display order across heartbeats.
        let query = format!(
            r#"SELECT s.namespace, s.pod_name, s.last_contact_at_ms,
                      floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint,
                      w.control_epoch, w.active_bundle_revision::text, encode(b.bundle_sha256,'hex'),
                      s.control_epoch, s.confirmed_revision::text, encode(s.confirmed_sha256,'hex'),
                      s.rejected_control_epoch, s.rejected_revision::text, encode(s.rejected_sha256,'hex'),
                      s.rejection
               FROM "{schema}".gateway_sync_sessions s
               JOIN "{schema}".gateway_sync_workspaces w USING (workspace_id)
               LEFT JOIN "{schema}".gateway_bundle_versions b
                 ON b.workspace_id=w.workspace_id AND b.control_epoch=w.control_epoch
                AND b.bundle_revision=w.active_bundle_revision
               WHERE s.workspace_id=$1 AND NOT s.superseded
               ORDER BY s.last_contact_at_ms DESC, s.namespace, s.pod_name LIMIT $2"#
        );
        let workspace = self.workspace().to_string();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            let rows = client
                .query(&query, &[&workspace, &(MAX_INSTANCES as i64 + 1)])
                .await
                .map_err(database)?;
            let mut instances = rows
                .iter()
                .take(MAX_INSTANCES)
                .map(observation)
                .collect::<PortResult<Vec<_>>>()?;
            instances.sort_by(|a, b| a.instance.cmp(&b.instance));
            Ok(GatewayInstances {
                instances,
                truncated: rows.len() > MAX_INSTANCES,
            })
        })
    }
}
