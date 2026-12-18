//! Enterprise checks issue the shared Native candidate proof against the admitted PG source.
use super::{
    saved_check::{checked_destination, saved_candidate},
    *,
};
use crate::control::runtime::model_connections::{
    error::map_check_error, registered::registered_draft,
};
use hiroute_application::compute_management::ProtectedInputSourceDescriptorV1;
use hiroute_integrations::{
    ModelConnectionProbeCancellationV1, NativeModelConnectionDraftV1, NativeModelConnectionErrorV1,
};

#[derive(Default)]
pub(super) struct CheckSlots(Mutex<BTreeMap<String, ModelConnectionProbeCancellationV1>>);

struct CheckSlot<'a> {
    slots: &'a CheckSlots,
    check_id: &'a str,
    input_lock: Option<String>,
}

impl Drop for CheckSlot<'_> {
    fn drop(&mut self) {
        let mut active = self
            .slots
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        active.remove(self.check_id);
        if let Some(id) = &self.input_lock {
            active.remove(id);
        }
    }
}

fn validate_check_id(id: &str) -> Result<(), Error> {
    if id.trim().is_empty() || id.len() > 256 || id.contains('\0') {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn input_lock_key(id: &str) -> String {
    format!("\0{id}")
}

impl CheckSlots {
    pub(super) fn cancel(&self, id: &str) -> Result<(), Error> {
        validate_check_id(id)?;
        if let Some(active) = self.0.lock().map_err(|_| Error::Unavailable)?.get(id) {
            active.cancel();
        }
        Ok(())
    }

    pub(super) fn while_input_idle<T>(
        &self,
        id: &str,
        run: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let active = self
            .0
            .lock()
            .map_err(|_| "protected provider input unavailable")?;
        if active.contains_key(&input_lock_key(id)) {
            return Err("protected provider input is in use".into());
        }
        run()
    }

    pub(super) fn with_check<T>(
        &self,
        check_id: &str,
        input: Option<&ComputeCandidateRefV2>,
        run: impl FnOnce(&ModelConnectionProbeCancellationV1) -> Result<T, Error>,
    ) -> Result<T, Error> {
        validate_check_id(check_id)?;
        if let Some(input) = input {
            input.validate_shape().map_err(|_| Error::Invalid)?;
        }
        let input_lock = input.map(|input| input_lock_key(&input.candidate_ref));
        let cancellation = ModelConnectionProbeCancellationV1::default();
        {
            let mut active = self.0.lock().map_err(|_| Error::Unavailable)?;
            if active.len() + usize::from(input_lock.is_some()) >= 256
                || active.contains_key(check_id)
                || input_lock
                    .as_ref()
                    .is_some_and(|id| active.contains_key(id))
            {
                return Err(Error::Conflict);
            }
            active.insert(check_id.to_owned(), cancellation.clone());
            if let Some(id) = &input_lock {
                active.insert(id.clone(), cancellation.clone());
            }
        }
        let _slot = CheckSlot {
            slots: self,
            check_id,
            input_lock,
        };
        run(&cancellation)
    }
}

impl EnterpriseProvider {
    pub(super) fn native(
        &self,
        request: NativeModelConnectionCheckRequestV1,
        network_edit: Option<NativeNetworkEditV1>,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.require_provider()?;
        let source = self.check_source(
            request.draft.existing_source_id.as_deref(),
            request.draft.expected_source_revision,
        )?;
        if source.as_ref().is_some_and(|source| {
            !matches!(
                source.provenance,
                ComputeManagementProvenanceV2::UserConfigured { .. }
            )
        }) {
            return Err(Error::Conflict);
        }
        let draft = trusted_draft(request.draft, Some(&self.config.catalog))?;
        let check_id = draft.check_id.clone();
        self.with_check(&check_id, request.input_candidate.as_ref(), |cancel| {
            self.check_draft(
                draft,
                request.input_candidate.as_ref(),
                source.as_ref(),
                network_edit,
                false,
                cancel,
            )
        })
    }

    pub(super) fn registered(
        &self,
        request: RegisteredModelConnectionCheckRequestV1,
        network_edit: Option<NativeNetworkEditV1>,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.require_provider()?;
        if !request.valid() {
            return Err(Error::Invalid);
        }
        let source = self.check_source(
            request.existing_source_id.as_deref(),
            request.expected_source_revision,
        )?;
        if let Some(source) = &source {
            if !matches!(
                &source.provenance,
                ComputeManagementProvenanceV2::Registered { connection_option_id, .. }
                    if connection_option_id == &request.connection_option_id
            ) {
                return Err(Error::RegisteredSourceMismatch);
            }
        } else {
            let resolved = self
                .config
                .catalog
                .resolve_connection_option(&request.connection_option_id)
                .map_err(|_| Error::RegisteredOptionUnavailable)?;
            if resolved
                .option
                .billing_class
                .requires_explicit_materialization()
            {
                return Err(Error::RegisteredOptionUnavailable);
            }
        }
        let draft = registered_draft(&self.config.catalog, &request, source.as_ref())?;
        // The released registered carrier requires an input reference. Only the exact
        // persisted reference and revision can select the PG credential in this carrier.
        let input = if let Some(source) = &source
            && request.input_candidate.candidate_ref == source.last_candidate_ref
        {
            if request.input_candidate != saved_candidate(source)? {
                return Err(Error::SavedSourceMismatch);
            }
            None
        } else {
            Some(&request.input_candidate)
        };
        self.with_check(&request.check_id, input, |cancel| {
            self.check_draft(draft, input, source.as_ref(), network_edit, false, cancel)
        })
    }

    pub(super) fn with_check(
        &self,
        check_id: &str,
        input: Option<&ComputeCandidateRefV2>,
        run: impl FnOnce(
            &ModelConnectionProbeCancellationV1,
        ) -> Result<ModelConnectionCheckViewV2, Error>,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.check_slots.with_check(check_id, input, run)
    }

    pub(super) fn check_draft(
        &self,
        mut draft: NativeModelConnectionDraftV1,
        input: Option<&ComputeCandidateRefV2>,
        source: Option<&ComputeManagementSourceV2>,
        network_edit: Option<NativeNetworkEditV1>,
        require_saved_key: bool,
        cancellation: &ModelConnectionProbeCancellationV1,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        let context = self.check_network(source, network_edit)?;
        let mut saved = None;
        let mut secret = None;
        let mut spend_key = None;
        let mut needs_fresh_input = false;
        let _saved_candidate;

        if let Some(source) = source {
            draft.trusted_lineage_digest = Some(source.lineage_digest.clone());
            self.check_source_is_current(source)?;

            if input.is_none() {
                let candidate = saved_candidate(source)?;
                if draft
                    .candidate_ref
                    .as_ref()
                    .is_some_and(|id| id != &candidate.candidate_ref)
                {
                    return Err(Error::SavedSourceMismatch);
                }
                _saved_candidate = self
                    .checks
                    .restore_saved_candidate_ref(&candidate)
                    .map_err(map_check_error)?;
                draft.candidate_ref = Some(candidate.candidate_ref);
            }

            if source.authentication != GatewayAuthenticationSemanticsV1::None
                || draft.authentication != GatewayAuthenticationSemanticsV1::None
            {
                let destination = checked_destination(source, &draft)?;
                if let Some(input) = input {
                    if input.candidate_ref == source.last_candidate_ref {
                        return Err(Error::ActionRequired);
                    }
                    needs_fresh_input = destination.is_none();
                } else {
                    let destination = destination.ok_or(Error::ActionRequired)?;
                    saved = source.enabled_credentials().next();
                    if let Some(key) = saved {
                        if draft.inference_model_id.is_some() {
                            self.admit_check_inference(source, &key.key_id)
                                .map_err(check_admission_error)?;
                            spend_key = Some(key.key_id.as_str());
                        }
                        secret = Some(self.resolve_check_key(source, key, &destination)?);
                    } else if require_saved_key {
                        return Err(Error::ActionRequired);
                    }
                }
            }
        }

        if let Some(input) = input {
            if draft.authentication == GatewayAuthenticationSemanticsV1::None {
                return Err(Error::Invalid);
            }
            if draft
                .candidate_ref
                .as_ref()
                .is_some_and(|id| id != &input.candidate_ref)
            {
                return Err(Error::Conflict);
            }
            draft.candidate_ref = Some(input.candidate_ref.clone());
            let value = self.read_secret(&input.candidate_ref).map_err(map_port)?;
            if needs_fresh_input {
                // A changed auth boundary requires an unused staged slot. Other checks
                // using that slot are excluded until this check releases its in-flight claim.
                self.checks
                    .require_unused_candidate_ref(input)
                    .map_err(|_| Error::ActionRequired)?;
            }
            if let Some(source) = source.filter(|_| draft.inference_model_id.is_some()) {
                let fingerprint = self
                    .require_provider()?
                    .fingerprint(&value)
                    .map_err(map_port)?;
                // A manually reentered copy of this source's restricted key still
                // belongs to the same accounting boundary.
                if let Some(key) = source
                    .credentials
                    .iter()
                    .find(|key| key.fingerprint == fingerprint)
                {
                    self.admit_check_inference(source, &key.key_id)
                        .map_err(check_admission_error)?;
                    spend_key = Some(key.key_id.as_str());
                }
            }
            secret = Some(value);
        }

        let credential = match (&draft.authentication, input, saved, secret.as_ref()) {
            (GatewayAuthenticationSemanticsV1::None, None, None, None) => {
                NativeModelConnectionCredentialV1::NotRequired
            }
            (_, Some(input), None, Some(secret)) => NativeModelConnectionCredentialV1::Protected {
                descriptor: ProtectedInputSourceDescriptorV1::ManualInput,
                input_slot: input.candidate_ref.clone(),
                secret,
            },
            (_, None, Some(key), Some(secret)) => NativeModelConnectionCredentialV1::Saved {
                credential_id: key.credential.credential_id().to_owned(),
                expected_generation: key.credential.generation(),
                secret,
            },
            (_, None, None, None) => NativeModelConnectionCredentialV1::PendingInput,
            _ => return Err(Error::Invalid),
        };
        let expected_network_revision = context.edit.expected_network_revision;
        let checked = self
            .checks
            .check_with_network_before_inference(draft, credential, cancellation, context, || {
                if let Some(source) = source {
                    self.confirm_inference_scope(source, expected_network_revision)?;
                    if let Some(key_id) = spend_key {
                        self.admit_check_inference(source, key_id)?;
                    }
                }
                Ok(())
            })
            .map_err(|error| match error {
                NativeModelConnectionErrorV1::Candidate(error) => check_admission_error(error),
                other => map_check_error(other),
            })?;
        if let Some(source) = source {
            self.record_saved_check(&checked, source, input.and(secret.as_ref()))?;
        }
        Ok(checked)
    }
}

pub(super) const RESTRICTED_INFERENCE: &str = "management.provider.inference_reservation_required";

fn check_admission_error(error: PortError) -> Error {
    if error.context == RESTRICTED_INFERENCE {
        Error::ActionRequired
    } else {
        map_port(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> ComputeCandidateRefV2 {
        ComputeCandidateRefV2 {
            candidate_ref: "candidate/native/input".into(),
            candidate_revision: 1,
        }
    }

    #[test]
    fn public_cancel_cannot_address_a_protected_input_lock() {
        let slots = CheckSlots::default();
        let input = input();
        slots
            .with_check("active", Some(&input), |cancel| {
                for invalid in [
                    input_lock_key(&input.candidate_ref),
                    String::new(),
                    "x".repeat(257),
                ] {
                    assert!(matches!(slots.cancel(&invalid), Err(Error::Invalid)));
                }
                assert!(!cancel.is_cancelled());
                assert!(matches!(
                    slots.with_check("other", Some(&input), |_| Ok(())),
                    Err(Error::Conflict)
                ));
                slots.cancel("active")?;
                assert!(cancel.is_cancelled());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn with_check_releases_check_id_and_input_lock_during_unwind() {
        let slots = CheckSlots::default();
        let input = input();
        let result = std::panic::catch_unwind(|| {
            let _: Result<(), Error> = slots.with_check("active", Some(&input), |_| {
                panic!("fixture panic");
            });
        });
        assert!(result.is_err());
        slots
            .with_check("active", Some(&input), |_| Ok(()))
            .unwrap();
    }
}
