use super::EnterpriseConfig;
use crate::control::runtime::model_feed::{metadata, project_availability, registered_bindings};
use hiroute_application::model_feed::ModelFeedPort;
use hiroute_application_api::{
    ErrorCode, GetModelMetadataV1, ListModelMetadataV1, ModelAvailabilityResultV2,
    ModelMetadataDetailV1, ModelMetadataPageV1,
};
use hiroute_domain::{ComputeManagementRepositoryPort, ControlRepositoryPort};
use std::collections::BTreeMap;

impl ModelFeedPort for EnterpriseConfig {
    fn list_model_metadata(
        &self,
        request: ListModelMetadataV1,
    ) -> Result<ModelMetadataPageV1, ErrorCode> {
        metadata::page(
            &self.catalog,
            self.catalog.release_facts_manifest().sequence,
            request,
        )
    }

    fn get_model_metadata(
        &self,
        request: GetModelMetadataV1,
    ) -> Result<ModelMetadataDetailV1, ErrorCode> {
        metadata::detail(
            &self.catalog,
            self.catalog.release_facts_manifest().sequence,
            request,
        )
    }

    fn model_availability(&self) -> Result<ModelAvailabilityResultV2, ErrorCode> {
        let workspace = self.repository.workspace();
        let management = self
            .repository
            .compute_management_snapshot(workspace)
            .map_err(|_| ErrorCode::DaemonUnavailable)?;
        let versions = self
            .repository
            .published_plan_versions(workspace)
            .map_err(|_| ErrorCode::DaemonUnavailable)?;
        let preferences = management
            .sources
            .iter()
            .map(|source| {
                self.repository
                    .source_default_preferences(&source.source_id)
                    .map(|preferences| (source.source_id.clone(), preferences))
                    .map_err(|_| ErrorCode::DaemonUnavailable)
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let revisions = self
            .repository
            .current_revisions(workspace)
            .map_err(|_| ErrorCode::DaemonUnavailable)?;
        if revisions != management.revisions {
            return Err(ErrorCode::ChangePreviewStale);
        }

        let bindings = registered_bindings(&self.catalog, &management.sources, &preferences);
        Ok(project_availability(&self.catalog, bindings, &versions))
    }
}
