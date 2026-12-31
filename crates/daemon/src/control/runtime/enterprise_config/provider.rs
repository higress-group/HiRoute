//! Management reuses the normal Native check/candidate/planner pipeline. No
//! workstation discovery, subscription authority or provider runtime is assumed.
use super::super::model_connections::{map_planning, map_port, trusted_draft};
use super::EnterpriseConfig;
use hiroute_application::control::{
    ComputeManagementControlError as Error, ComputeManagementControlPort,
};
use hiroute_application::{
    ProtectedInputPort,
    compute_management::{
        ComputeCandidatePort, ComputeManagementPlanner, TrustedComputeCandidateRegistry,
    },
};
use hiroute_application_api::*;
use hiroute_domain::*;
use hiroute_integrations::{
    NativeModelConnectionCredentialV1, NativeModelConnectionServiceV1,
    ReqwestModelDirectoryTransportV1,
};
use hiroute_management_storage::provider_secrets::PgProviderSecrets;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
mod budget;
mod check;
mod inputs;
mod online_test;
mod read;
mod save;
pub(in crate::control::runtime) mod saved_check;

pub(crate) struct EnterpriseProvider {
    pub(super) config: Arc<EnterpriseConfig>,
    pub(crate) secrets: Option<PgProviderSecrets>,
    budget_read: Option<Arc<crate::management::budget::ManagementBudgetReader>>,
    checks: Arc<ProviderChecks>,
    saved_check_proofs: Mutex<BTreeMap<String, save::SavedCheckProof>>,
    inputs: inputs::ProviderInputs,
    check_slots: check::CheckSlots,
}

type ProviderChecks<T = ReqwestModelDirectoryTransportV1> =
    NativeModelConnectionServiceV1<TrustedComputeCandidateRegistry, T>;

impl EnterpriseProvider {
    pub(crate) fn new(
        config: Arc<EnterpriseConfig>,
        secrets: Option<PgProviderSecrets>,
        budget_read: Option<Arc<crate::management::budget::ManagementBudgetReader>>,
    ) -> Self {
        Self {
            config,
            secrets,
            budget_read,
            checks: Arc::new(
                NativeModelConnectionServiceV1::new(
                    TrustedComputeCandidateRegistry::new(),
                    ReqwestModelDirectoryTransportV1,
                )
                .with_candidate_eviction(),
            ),
            saved_check_proofs: Mutex::new(BTreeMap::new()),
            inputs: inputs::ProviderInputs::default(),
            check_slots: check::CheckSlots::default(),
        }
    }
    fn require_provider(&self) -> Result<&PgProviderSecrets, Error> {
        self.secrets.as_ref().ok_or(Error::Unavailable)
    }
    fn planner(
        &self,
    ) -> Result<
        ComputeManagementPlanner<
            '_,
            TrustedComputeCandidateRegistry,
            hiroute_management_storage::repository::PgControlRepository,
            PgProviderSecrets,
            Self,
        >,
        Error,
    > {
        Ok(ComputeManagementPlanner::new(
            self.checks.candidate_port(),
            &self.config.repository,
            self.require_provider()?,
            self,
        )
        .with_workspace(self.config.repository.workspace().clone())
        .with_sealed_key_replacement())
    }
}
impl ComputeManagementControlPort for EnterpriseProvider {
    fn compute_subscriptions(&self) -> Result<ComputeSubscriptionCandidatesV2, Error> {
        Err(Error::Unavailable)
    }
    fn preview_subscription_check(
        &self,
        _: ComputeCandidateRefV2,
    ) -> Result<ComputeSubscriptionCheckPreviewV2, Error> {
        Err(Error::Unavailable)
    }
    fn prepare_subscription_check(
        &self,
        _: ComputeConnectionApplyRequestV1,
        _: Option<String>,
    ) -> Result<hiroute_application::PreparedTransactionV1, Error> {
        Err(Error::Unavailable)
    }
    fn compute_subscription_check_result(
        &self,
        _: &OperationReferenceV1,
    ) -> Result<ComputeSubscriptionCheckResultV2, Error> {
        Err(Error::Unavailable)
    }
    fn release_subscription_check(
        &self,
        _: &ComputeValidationRefV2,
    ) -> Result<ComputeSubscriptionCheckResultV2, Error> {
        Err(Error::Unavailable)
    }
    fn check_native_model_connection(
        &self,
        request: NativeModelConnectionCheckRequestV1,
    ) -> Result<ModelConnectionCheckViewV1, Error> {
        self.native(request, None).map(|v| v.check)
    }
    fn check_native_model_connection_v2(
        &self,
        request: NativeModelConnectionCheckRequestV2,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.native(request.request, Some(request.network_edit))
    }
    fn check_registered_model_connection(
        &self,
        request: RegisteredModelConnectionCheckRequestV1,
    ) -> Result<ModelConnectionCheckViewV1, Error> {
        self.registered(request, None).map(|v| v.check)
    }
    fn check_registered_model_connection_v2(
        &self,
        request: RegisteredModelConnectionCheckRequestV2,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.registered(request.request, Some(request.network_edit))
    }
    fn check_saved_model_connection(
        &self,
        request: SavedModelConnectionCheckRequestV1,
    ) -> Result<ModelConnectionCheckViewV1, Error> {
        self.saved(request, None).map(|v| v.check)
    }
    fn check_saved_model_connection_v2(
        &self,
        request: SavedModelConnectionCheckRequestV2,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.saved(request.request, request.network_edit)
    }
    fn cancel_native_model_connection_check(&self, id: &str) -> Result<(), Error> {
        self.require_provider()?;
        self.check_slots.cancel(id)
    }
    fn get_compute_candidate(
        &self,
        candidate: &ComputeCandidateRefV2,
    ) -> Result<ComputeCandidateViewV2, Error> {
        self.require_provider()?;
        self.checks
            .candidate_port()
            .get_compute_candidate(candidate)
            .map_err(map_port)
    }
    fn compute_management_snapshot_v3(
        &self,
        query: &ComputeManagementQueryV2,
    ) -> Result<ComputeManagementSnapshotV3, Error> {
        self.require_provider()?;
        self.snapshot_v3(query)
    }
    fn compute_management_snapshot(
        &self,
        query: &ComputeManagementQueryV2,
    ) -> Result<ComputeManagementSnapshotV2, Error> {
        self.require_provider()?;
        self.snapshot(query)
    }
    fn get_native_source_network(
        &self,
        query: NativeSourceNetworkQueryV1,
    ) -> Result<NativeSourceNetworkViewV1, Error> {
        self.require_provider()?;
        self.saved_native_network(query)
    }
    fn preview_compute_save(
        &self,
        change: ComputeManagementChangeV2,
    ) -> Result<ComputeSavePreviewV2, Error> {
        self.preview_candidate_save(
            serde_json::to_value(change).map_err(|_| Error::Invalid)?,
            None,
        )
    }
    fn preview_compute_save_v3(
        &self,
        change: ComputeManagementChangeV3,
    ) -> Result<ComputeSavePreviewV2, Error> {
        if change.schema != COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3 {
            return Err(Error::Invalid);
        }
        self.preview_candidate_save(
            serde_json::to_value(change).map_err(|_| Error::Invalid)?,
            None,
        )
    }
    fn preview_compute_save_v4(
        &self,
        change: ComputeManagementChangeV4,
    ) -> Result<ComputeSavePreviewV2, Error> {
        if change.schema != COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V4 {
            return Err(Error::Invalid);
        }
        self.preview_candidate_save(change.change, Some(change.network_edit))
    }
    fn compute_key_budgets(
        &self,
        query: ComputeKeyBudgetsQueryV1,
    ) -> Result<ComputeKeyBudgetsResultV1, Error> {
        self.read_key_budgets(query)
    }

    fn preview_compute_key_budgets(
        &self,
        request: ComputeKeyBudgetSaveRequestV1,
    ) -> Result<ComputeSavePreviewV2, Error> {
        self.require_provider()?;
        if request.network_edit.is_some() {
            return Err(Error::Invalid);
        }
        self.check_budget_edit(&request.change, &request.key_budget_edits)?;
        self.planner()?
            .preview_key_budgets(request)
            .map(|preview| preview.result)
            .map_err(map_planning)
    }

    fn prepare_compute_save(
        &self,
        request: ComputeConnectionApplyRequestV1,
    ) -> Result<hiroute_application::PreparedTransactionV1, Error> {
        self.require_provider()?;
        if request.spec.desired_state["schema"] == COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V6 {
            let saved: ComputeManagementChangeV6 =
                serde_json::from_value(request.spec.desired_state.clone())
                    .map_err(|_| Error::Invalid)?;
            let inner: ComputeManagementChangeV3 =
                serde_json::from_value(saved.change).map_err(|_| Error::Invalid)?;
            self.check_budget_edit(&inner, &saved.key_budget_edits)?;
            return self.planner()?.prepare_apply(request).map_err(map_planning);
        }
        self.prepare_candidate_save(request)
    }
    fn compute_save_result(
        &self,
        operation: &OperationReferenceV1,
    ) -> Result<ComputeSaveResultV2, Error> {
        self.require_provider()?;
        self.saved_result(operation)
    }
}
