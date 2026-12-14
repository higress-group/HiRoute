//! Safe projections of the already committed enterprise decision consumers.
use super::EnterpriseConfig;
use hiroute_application::control::ControlReadError;
use hiroute_application_api::{
    DecisionServiceViewV2, DecisionServicesSchemaV3, DecisionServicesV3, DecisionSourceSummaryV1,
};
use hiroute_domain::{CanonicalDigest, ComputeManagementRepositoryPort, WorkspaceId};
impl EnterpriseConfig {
    pub(super) fn check_decision_workspace(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<(), ControlReadError> {
        if workspace != self.repository.workspace() {
            return Err(ControlReadError::Denied);
        }
        Ok(())
    }
    pub(super) fn decision_source(
        &self,
        id: &str,
    ) -> Result<DecisionSourceSummaryV1, ControlReadError> {
        use super::super::decision_connections::{eligible, missing, summary, unavailable};
        match self
            .repository
            .compute_management_source(id)
            .map_err(super::super::map_port)?
        {
            Some(source) if eligible(&source) => summary(&source),
            Some(_) => Ok(unavailable(id)),
            None => Ok(missing(id)),
        }
    }
    pub(super) fn saved_decisions(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<DecisionServicesV3, ControlReadError> {
        self.check_decision_workspace(workspace)?;
        let records = self
            .repository
            .saved_decision_services()
            .map_err(super::super::map_port)?;
        let mut services = Vec::with_capacity(records.len());
        for service in records {
            let source = service
                .credential_binding()
                .map_err(|_| ControlReadError::Corrupt)?
                .map(|binding| self.decision_source(&binding.source_id))
                .transpose()?;
            services.push(DecisionServiceViewV2 {
                configuration_digest: CanonicalDigest::of(&service)
                    .map_err(|_| ControlReadError::Corrupt)?,
                credential_state_revision: match (&source, service.auth_header()) {
                    (Some(source), _) => source.credential_state_revision.clone(),
                    (None, Some(header)) => self
                        .repository
                        .saved_decision_header_generation(&header.value_secret_ref)
                        .map_err(super::super::map_port)?
                        .map(|generation| {
                            hiroute_domain::decision_header_state_revision(
                                &header.value_secret_ref,
                                generation,
                            )
                            .map_err(|_| ControlReadError::Corrupt)
                        })
                        .transpose()?,
                    (None, None) => None,
                },
                related_sources: source.clone().into_iter().collect(),
                source,
                service,
            });
        }
        Ok(DecisionServicesV3 {
            schema: DecisionServicesSchemaV3::V3,
            services,
        })
    }
}
