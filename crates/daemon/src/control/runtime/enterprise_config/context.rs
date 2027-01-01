use hiroute_domain::{
    DecisionContextPolicyV1, DecisionWireProtocolV2, PortError, PortErrorCode, PortResult,
    ResolvedDecisionContextV1,
};
use hiroute_integrations::TrustedReleaseCatalog;

pub(super) fn resolve(
    catalog: &TrustedReleaseCatalog,
    endpoint: &str,
    protocol: DecisionWireProtocolV2,
    model: &str,
    policy: &DecisionContextPolicyV1,
) -> PortResult<ResolvedDecisionContextV1> {
    catalog
        .resolve_decision_context(endpoint, protocol, model, policy)
        .map_err(|_| PortError::new(PortErrorCode::InvalidData, "decision.context.policy"))
}
