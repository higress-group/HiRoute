//! Read-only authentication of the production artifact recovery closure.
use super::*;
use hiroute_domain::NativeAgentArtifactPort;

pub(crate) struct RestoreAudit {
    pub key_id: Option<CanonicalDigest>,
    pub required_marker_count: u64,
    pub native_rebind_required: bool,
}

/// Decode one captured journal through its real payload reader and exact
/// idempotency/step head checks. No constructor, migration or writer is opened.
pub(crate) fn operation(
    connection: &Connection,
    id: &OperationId,
) -> Result<OperationV1, LocalStorageError> {
    let value = load_operation_where(
        &Default::default(),
        connection,
        "operation_id=?1",
        [id.as_str()],
    )
    .map_err(|_| LocalStorageError::InvalidData)?
    .ok_or(LocalStorageError::InvalidData)?;
    if value.operation_id != *id
        || !journal::is_current(connection, &value).map_err(|_| LocalStorageError::InvalidData)?
    {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(value)
}

/// `database` is the importer's private SQLite copy. The canonical selector
/// authenticates current heads, unresolved journals and their direct dependencies.
pub(crate) fn audit(
    storage_root: &Path,
    database: &Path,
) -> Result<RestoreAudit, LocalStorageError> {
    let connection = Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN;")?;
    let control = ControlStore {
        completed_operation_cache: Default::default(),
        agent_history_cache: Default::default(),
        active_publication_cache: Default::default(),
        diagnostics: Default::default(),
        connection: RefCell::new(connection),
        physical_binding: crate::physical_read_stamp::DatabaseBinding::new(database)?,
        startup_lock: None,
    };
    let dependencies = control
        .artifact_dependencies()
        .map_err(|_| LocalStorageError::InvalidData)?;
    let restore_root = storage_root.join("artifact-restores");
    let key_path = restore_root.join(".restore-key");
    let key = match fs::symlink_metadata(&key_path) {
        Ok(_) => Some(read_restore_key(&key_path)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut output = RestoreAudit {
        key_id: key.as_ref().map(|key| key.key_id.clone()),
        required_marker_count: 0,
        native_rebind_required: false,
    };
    for dependency in dependencies {
        let intent = &dependency.intent;
        let receipt = dependency.receipt.as_ref();
        let catalog = intent.desired()["payload"]["schema"] == "hiroute.codex-catalog-artifact/v1";
        let marker_path = restore_root.join(format!(
            "{}.json",
            ManagedArtifactStore::marker_key(&dependency.operation, intent.effect_id())
        ));
        let marker_exists = marker_path.try_exists()?;
        let native_record = marker_path.with_extension("native-restore");
        let markerless = receipt.is_some_and(|receipt| {
            matches!(
                receipt.compensation["schema"].as_str(),
                Some("hiroute.native-file-reference/v1" | "hiroute.native-restoration-ack/v1")
            )
        });
        if !marker_exists {
            if (dependency.required || receipt.is_some()) && !markerless {
                return Err(LocalStorageError::Locked);
            }
            let has_record = native_record.try_exists()?;
            if (markerless && !has_record) || (has_record && key.is_none()) {
                return Err(LocalStorageError::Locked);
            }
            if has_record {
                output.native_rebind_required = true;
            }
            continue;
        }
        let key = key.as_ref().ok_or(LocalStorageError::Locked)?;
        let store = ManagedArtifactStore {
            root: storage_root.join("managed-artifacts"),
            restore_root: restore_root.clone(),
            restore_key: key.bytes.clone(),
            restore_store_uuid: key.store_uuid.clone(),
            restore_key_id: key.key_id.clone(),
            external_targets: Default::default(),
            untouched_deletions: Default::default(),
        };
        let mut file = hiroute_platform::private_fs::open_regular_file(&marker_path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let (marker, _) = artifact_validation::decode_marker(&bytes)?;
        if marker.operation_id != dependency.operation.as_str()
            || marker.effect_id != intent.effect_id()
            || marker.restore_store_uuid != key.store_uuid
            || marker.restore_key_id != key.key_id
            || marker.kind != intent.kind()
            || marker.target != intent.target()
            || marker.before_digest.as_ref() != intent.before_fingerprint()
            || marker.after_mode != intent.desired_mode()
            || (marker.rendered
                && marker.intent_digest.as_ref()
                    != Some(
                        &CanonicalDigest::of(intent.desired())
                            .map_err(|_| LocalStorageError::InvalidData)?,
                    ))
            || (!marker.rendered && marker.sensitive != intent.sensitive())
            || receipt.is_some_and(|receipt| receipt != &ManagedArtifactStore::effect(&marker))
            || (dependency.required && (!marker.activated || marker.compensated))
        {
            return Err(LocalStorageError::Locked);
        }
        store
            .validate_marker_shape_with_path_digest(&marker, marker.external_path_digest.clone())?;
        if !marker.rendered {
            let desired =
                serde_json::to_vec(intent.desired()).map_err(|_| LocalStorageError::InvalidData)?;
            if artifact_fingerprint(&desired, intent.desired_mode())? != marker.after_digest {
                return Err(LocalStorageError::Locked);
            }
        }
        drop(store.read_validated_backup(&marker)?);
        let required_record = (catalog || artifact_dependencies::native_payload(intent))
            && (catalog || intent.desired()["payload"]["change"]["action"] == "configure")
            && (dependency.required || receipt.is_some());
        if required_record || markerless {
            if !native_record.try_exists()? {
                return Err(LocalStorageError::Locked);
            }
            if marker.external_path_digest.is_none() {
                let record = store
                    .load_native_restore(&dependency.operation, intent)
                    .map_err(|_| LocalStorageError::Locked)?
                    .ok_or(LocalStorageError::Locked)?;
                if catalog {
                    let expected: CanonicalDigest = serde_json::from_value(
                        intent.desired()["payload"]["content_digest"].clone(),
                    )
                    .map_err(|_| LocalStorageError::InvalidData)?;
                    if CanonicalDigest::of_bytes(&record) != expected {
                        return Err(LocalStorageError::Locked);
                    }
                }
            }
        }
        let is_head: bool = control.connection.borrow().query_row(
            "SELECT EXISTS(SELECT 1 FROM artifact_heads WHERE owner_operation_id=?1
             AND target=?2 AND json_extract(owner_json,'$.effect')=?3)",
            params![
                dependency.operation.as_str(),
                intent.target(),
                intent.effect_id()
            ],
            |row| row.get(0),
        )?;
        // A predecessor's bytes may have been superseded. Its authenticated
        // backup is required, while current owned targets must match their owner.
        if marker.external_path_digest.is_none()
            && (is_head || (dependency.required && catalog) || !dependency.required)
        {
            let current = read_artifact(&store.target_path(&marker.target)?)?
                .map(|snapshot| snapshot.fingerprint);
            let after = ManagedArtifactStore::effect(&marker).after_fingerprint;
            let matches = if marker.compensated {
                current == marker.before_digest
            } else if is_head || marker.activated {
                current == after
            } else {
                current == marker.before_digest || current == after
            };
            if !matches {
                return Err(LocalStorageError::Locked);
            }
        }
        output.required_marker_count += 1;
        output.native_rebind_required |= marker.external_path_digest.is_some();
    }
    Ok(output)
}
