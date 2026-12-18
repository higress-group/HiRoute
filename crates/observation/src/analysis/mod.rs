//! Shared retained analysis. These tables are projections of existing source
//! facts, never session identity, billing or routing authority.
mod comparison;
mod comparison_projected;
pub use comparison_projected::{
    ApiComparisonAccumulator, ApiComparisonInputV1, ApiComparisonPricingV1,
};
mod cost;
mod cost_projected;
pub use comparison_projected::{
    Comparison as ProjectedAnalysisComparison, RequestCost as ProjectedAnalysisRequestCost,
};
pub use cost_projected::{
    ProjectedAnalysisCostReport, ProjectedAnalysisCostSelection, ProjectedRecordedCostRow,
    evaluate_projected_analysis_costs,
};
pub use routing::transitions as project_analysis_transitions;
pub use views::Row as ProjectedAnalysisRoutingRow;
mod legacy;
mod trust_cost;
pub use legacy::ProjectedComparison;
pub(crate) use legacy::projected_comparison;
pub(crate) use trust_cost::trust_comparison;
mod members;
mod metadata;
mod native;
mod native_origin;
mod prices;
mod projection;
mod read;
#[cfg(test)]
mod read_admission_tests;
mod routing;
pub(crate) use routing::transitions as routing_transitions;
pub(crate) use views::Row as RoutingRow;
mod schema;
mod scope;
mod selection;
mod turn_projection;
mod turns;
pub use turn_projection::ProjectedTurnMember;
mod views;
pub(crate) use metadata::project as project_metadata;
pub(crate) use native::full_delete;
pub use native::validate_native_continuation;

pub(crate) use projection::sync;
pub(crate) use schema::migrate;

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|n| i64::try_from(n.as_millis()).ok())
        .unwrap_or(0)
}
