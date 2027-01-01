//! Management has no model runtime or ambient native credential authority.
use super::*;
use hiroute_application::{
    ConnectionOptionAuthorizationPort, ConnectionOptionAuthorizationV1,
    RegisteredComputeSourceMaterializationV1,
};
impl ConnectionOptionAuthorizationPort for EnterpriseMutation {
    fn resolve_decision_context(
        &self,
        endpoint: &str,
        protocol: DecisionWireProtocolV2,
        model: &str,
        policy: &DecisionContextPolicyV1,
    ) -> PortResult<ResolvedDecisionContextV1> {
        super::super::context::resolve(&self.config.catalog, endpoint, protocol, model, policy)
    }
    fn decision_source(&self, id: &str) -> PortResult<Option<ComputeManagementSourceV2>> {
        self.config.repository.compute_management_source(id)
    }
    fn decision_service_record(
        &self,
        id: &str,
        revision: u64,
    ) -> PortResult<Option<DecisionServiceRecord>> {
        self.config.repository.saved_decision_service(id, revision)
    }

    fn connection_option_authorization(
        &self,
        id: &str,
    ) -> PortResult<Option<ConnectionOptionAuthorizationV1>> {
        Ok(self
            .config
            .catalog
            .resolve_connection_option(id)
            .ok()
            .map(|resolved| ConnectionOptionAuthorizationV1 {
                requires_explicit_materialization: resolved
                    .option
                    .billing_class
                    .requires_explicit_materialization(),
                accepts_native_secret: resolved.connector.authentication
                    == AuthenticationKind::ProviderApiKey,
            }))
    }
    fn source_uses_connection_option(&self, source: &str, option: &str) -> PortResult<bool> {
        Ok(self
            .config
            .repository
            .price_source_bindings()?
            .into_iter()
            .map(|(source, _)| source)
            .find(|value| value.source_id == source)
            .is_some_and(|s| s.connection_option_id == option))
    }
    fn is_registered_compute_source(&self, source: &str) -> PortResult<bool> {
        Ok(self
            .config
            .repository
            .price_source_bindings()?
            .into_iter()
            .any(|(value, _)| value.source_id == source))
    }
    fn is_registered_price_target(
        &self,
        offer: &str,
        model: &str,
        currency: &str,
        rule: Option<&str>,
    ) -> PortResult<bool> {
        Ok(self
            .config
            .catalog
            .model_data()
            .price_rates
            .iter()
            .any(|rate| {
                rate.offer_ref == offer
                    && rate.model_configuration_id == model
                    && rate.currency == currency
                    && rule.is_none_or(|id| id == rate.price_rate_id)
            }))
    }
    fn credential_pool_identity(
        &self,
        pool: &str,
        binding: &str,
    ) -> PortResult<Option<CredentialPoolIdentityV1>> {
        let Some((source, binding)) = self
            .config
            .repository
            .price_source_bindings()?
            .into_iter()
            .find(|(_, value)| value.binding_id == binding)
        else {
            return Ok(None);
        };
        if binding.credential_pool_id.as_deref() != Some(pool) {
            return Ok(None);
        }
        CredentialPoolIdentityV1::for_registered_binding(
            &binding,
            &source,
            self.config.catalog.registry(),
            self.config.catalog.model_data(),
        )
        .map(Some)
        .map_err(|_| invalid())
    }
    fn credential_pool(&self, pool: &str) -> PortResult<Option<CredentialPoolV1>> {
        self.config.repository.credential_pool(pool)
    }
    fn credential_reference_count(&self, _id: &str) -> PortResult<u64> {
        Err(unavailable())
    }
    fn compute_source_materialization(
        &self,
        _option: &str,
        _source: &str,
        _revision: u64,
        _explicit: bool,
    ) -> PortResult<Option<RegisteredComputeSourceMaterializationV1>> {
        Err(unavailable())
    }
}
impl RuntimeStatePort for EnterpriseMutation {
    fn generation(&self, _key: &str) -> PortResult<u64> {
        Err(unavailable())
    }
    fn apply_runtime(
        &self,
        _id: &OperationId,
        _mutation: &RuntimeMutationV1,
    ) -> PortResult<OwnedEffectV1> {
        Err(unavailable())
    }
    fn observe_runtime(
        &self,
        _id: &OperationId,
        _mutation: &RuntimeMutationV1,
    ) -> PortResult<EffectReconciliation> {
        Err(unavailable())
    }
    fn activate_runtime(&self, _effect: &OwnedEffectV1) -> PortResult<OwnedEffectV1> {
        Err(unavailable())
    }
    fn compensate_runtime(&self, _effect: &OwnedEffectV1) -> PortResult<CompensationOutcome> {
        Err(unavailable())
    }
}
