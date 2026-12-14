//! Reconcile one lost lease-refresh CAS with the committed successor.
use super::{ManagementSync, SnapshotStamp, failure, unavailable, v1};
use hiroute_domain::{PortErrorCode, PortResult};

impl ManagementSync {
    pub(super) fn reconcile_refresh(
        &self,
        stamp: &SnapshotStamp,
        candidate: v1::BundleManifest,
    ) -> PortResult<v1::BundleVersion> {
        #[cfg(test)]
        self.at_refresh_checkpoint(Some(stamp), RefreshCheckpoint::Readback);
        // This is one bounded PG read. An uncertain write, rollback, or a
        // different publication cannot cause another write attempt here.
        let active = self.store.active_bundle()?.ok_or_else(|| {
            failure(
                PortErrorCode::Conflict,
                "snapshot.bundle.refresh_head_missing",
            )
        })?;
        if !stamp.has_same_dependencies(&active.current_stamp)
            || !active.matches_current_dependencies()
        {
            return Err(failure(
                PortErrorCode::Conflict,
                "snapshot.bundle.refresh_dependencies_changed",
            ));
        }
        let version = active
            .manifest
            .version
            .clone()
            .ok_or_else(|| failure(PortErrorCode::Corrupt, "snapshot.bundle.version"))?;
        // CAS established the candidate was the immediate successor. Require
        // that same revision after the read, with the actual committed digest.
        if !candidate.version.as_ref().is_some_and(|pending| {
            pending.workspace_id == version.workspace_id
                && pending.control_epoch == version.control_epoch
                && pending.bundle_revision == version.bundle_revision
        }) {
            return Err(failure(
                PortErrorCode::Conflict,
                "snapshot.bundle.refresh_revision_changed",
            ));
        }
        let now = self.clock.sample().unix_ms;
        if !active.has_live_material(now) {
            return Err(unavailable("snapshot.bundle.material_expired"));
        }
        if self.needs_refresh(&active, now) {
            return Err(failure(
                PortErrorCode::Conflict,
                "snapshot.bundle.refresh_still_due",
            ));
        }
        if !same_refresh_payload(candidate, active.manifest) {
            return Err(failure(
                PortErrorCode::Conflict,
                "snapshot.bundle.refresh_payload_changed",
            ));
        }
        eprintln!("management snapshot sync stage=publish outcome=refresh_reused");
        Ok(version)
    }
}

fn same_refresh_payload(
    mut candidate: v1::BundleManifest,
    mut committed: v1::BundleManifest,
) -> bool {
    // Replicas can sample different times when creating leases. Compare all
    // other fields, including component bytes, key epochs, material and policy.
    for manifest in [&mut candidate, &mut committed] {
        manifest.validity = None;
        if let Some(version) = manifest.version.as_mut() {
            version.bundle_sha256.clear();
        }
        for key in &mut manifest.credentials {
            key.validity = None;
        }
        for key in [
            &mut manifest.write_hmac_key,
            &mut manifest.previous_read_hmac_key,
        ]
        .into_iter()
        .flatten()
        {
            key.validity = None;
        }
    }
    candidate == committed
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RefreshCheckpoint {
    Capture,
    Publish,
    Readback,
}

#[cfg(test)]
impl ManagementSync {
    pub(super) fn at_refresh_checkpoint(
        &self,
        refresh: Option<&SnapshotStamp>,
        checkpoint: RefreshCheckpoint,
    ) {
        if refresh.is_some()
            && let Some(hook) = &self.refresh_checkpoint
        {
            hook(checkpoint);
        }
    }
}
