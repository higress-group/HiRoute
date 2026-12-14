//! Previously validated remote prefixes can authorize an identical cumulative ACK.
use super::*;

const PREFIX_SCHEMA: &str = "hiroute.gateway.tier1-confirmed-prefix/v1";
const MAX_PREFIX_BYTES: u64 = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConfirmedPrefix {
    schema_version: String,
    workspace: String,
    control_epoch: String,
    producer_epoch: String,
    stream: i32,
    through: u64,
    sha256: String,
}

impl ConfirmedPrefix {
    fn checksum(&self) -> Result<String, WalError> {
        let bytes = serde_json::to_vec(&(
            &self.schema_version,
            &self.workspace,
            &self.control_epoch,
            &self.producer_epoch,
            self.stream,
            self.through,
        ))
        .map_err(|_| invalid())?;
        Ok(digest(&bytes))
    }
}

impl Tier1Wal {
    pub(in super::super) fn confirmed_prefix(
        &self,
        workspace: &str,
        epoch: &str,
        producer: &str,
        stream: i32,
    ) -> Result<u64, WalError> {
        self.check_root()?;
        let name = prefix_file(workspace, epoch, producer, stream)?;
        let Some((_, bytes)) = self.read_optional_held(&name, MAX_PREFIX_BYTES)? else {
            return Ok(0);
        };
        let value: ConfirmedPrefix = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if value.schema_version != PREFIX_SCHEMA
            || value.workspace != workspace
            || value.control_epoch != epoch
            || value.producer_epoch != producer
            || value.stream != stream
            || value.through == 0
            || value.sha256 != value.checksum()?
        {
            return Err(invalid());
        }
        self.check_root()?;
        Ok(value.through)
    }

    pub(in super::super) fn record_confirmed_prefix(
        &self,
        workspace: &str,
        epoch: &str,
        producer: &str,
        stream: i32,
        through: u64,
    ) -> Result<(), WalError> {
        let _reclamation = self.reclamation.write();
        let previous = self.confirmed_prefix(workspace, epoch, producer, stream)?;
        if through <= previous {
            return Ok(());
        }
        let mut value = ConfirmedPrefix {
            schema_version: PREFIX_SCHEMA.into(),
            workspace: workspace.into(),
            control_epoch: epoch.into(),
            producer_epoch: producer.into(),
            stream,
            through,
            sha256: String::new(),
        };
        value.sha256 = value.checksum()?;
        let bytes = serde_json::to_vec(&value).map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_PREFIX_BYTES {
            return Err(invalid());
        }
        self.publish_ack(&prefix_file(workspace, epoch, producer, stream)?, &bytes)
    }
}

fn prefix_file(
    workspace: &str,
    epoch: &str,
    producer: &str,
    stream: i32,
) -> Result<String, WalError> {
    if workspace.is_empty() || epoch.is_empty() || producer.is_empty() || !(1..=3).contains(&stream)
    {
        return Err(invalid());
    }
    let identity =
        serde_json::to_vec(&(workspace, epoch, producer, stream)).map_err(|_| invalid())?;
    Ok(format!("confirmed-prefix-{}.json", digest(&identity)))
}

pub(super) fn is_prefix_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|v| v.to_str())
        .and_then(|name| {
            name.strip_prefix("confirmed-prefix-")?
                .strip_suffix(".json")
        })
        .is_some_and(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

#[cfg(test)]
#[path = "prefix_tests.rs"]
mod tests;
