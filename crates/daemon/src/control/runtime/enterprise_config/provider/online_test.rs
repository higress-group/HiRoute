//! Reuse saved Native recheck authority without creating candidates or persisting a result.
use super::*;
use hiroute_integrations::{
    ModelConnectionProbeCredentialV1, ModelTestError as Failure, ModelTestReply, test_direct_model,
};

fn failure(error: Error) -> Failure {
    match error {
        Error::Conflict
        | Error::NotFound
        | Error::SavedSourceMismatch
        | Error::RegisteredSourceMismatch
        | Error::RegisteredCatalogChanged => Failure::Stale,
        Error::ActionRequired => Failure::Authorization,
        _ => Failure::Unavailable,
    }
}

impl EnterpriseProvider {
    pub(crate) fn test_saved_model(
        &self,
        source_id: String,
        expected_source_revision: u64,
        binding_id: &str,
        expected_model_revision: u64,
        message: &str,
        active: impl FnOnce() -> bool,
    ) -> Result<ModelTestReply, Failure> {
        self.require_provider().map_err(failure)?;
        let request = SavedModelConnectionCheckRequestV1 {
            source_id,
            expected_source_revision,
            candidate_ref: None,
            edit_revision: 1,
            check_id: "console-online-test".into(),
        };
        let source = self
            .check_source(Some(&request.source_id), Some(expected_source_revision))
            .map_err(failure)?
            .ok_or(Failure::Stale)?;
        if source.state != MaterializationState::Ready {
            return Err(Failure::Stale);
        }
        let model = source
            .models
            .iter()
            .find(|m| {
                m.binding_id == binding_id
                    && m.revision == expected_model_revision
                    && m.execution_eligible
            })
            .ok_or(Failure::Stale)?;
        let network = self.check_network(Some(&source), None).map_err(failure)?;
        let draft = self.saved_draft(&request, &source).map_err(failure)?;
        let (target, destination) = saved_check::checked_target(&source, &draft)
            .map_err(failure)?
            .ok_or(Failure::Stale)?;
        let secret = if source.authentication == GatewayAuthenticationSemanticsV1::None {
            None
        } else {
            let key = source
                .enabled_credentials()
                .next()
                .ok_or(Failure::Authorization)?;
            self.admit_check_inference(&source, &key.key_id)
                .map_err(|error| {
                    if error.code == PortErrorCode::PermissionDenied {
                        Failure::Budget
                    } else {
                        Failure::Unavailable
                    }
                })?;
            Some(
                self.resolve_check_key(&source, key, &destination)
                    .map_err(failure)?,
            )
        };
        self.confirm_inference_scope(&source, network.edit.expected_network_revision)
            .map_err(|error| {
                if error.code == PortErrorCode::Conflict {
                    Failure::Stale
                } else {
                    Failure::Unavailable
                }
            })?;
        if !active() {
            return Err(Failure::Unavailable);
        }
        test_direct_model(
            &target,
            &model.upstream_model_id,
            message,
            secret
                .as_ref()
                .map(|secret| ModelConnectionProbeCredentialV1 {
                    authentication: &source.authentication,
                    secret,
                }),
        )
    }
}
