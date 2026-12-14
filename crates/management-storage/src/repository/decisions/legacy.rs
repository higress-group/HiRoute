//! Recover exact decision records previously served by the active publication.
use crate::repository::{
    publication::decode_record,
    sql::{corrupt, database, field},
};
use deadpool_postgres::GenericClient;
use hiroute_domain::{
    ComplexityClassifierModeV1, DecisionServiceRecord, PortResult, RequestOwnedRouteV1, WorkspaceId,
};
use std::collections::BTreeMap;

pub(super) async fn records<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
) -> PortResult<Vec<DecisionServiceRecord>> {
    // Read both committed heads in one MVCC snapshot. Process the active head first.
    let rows = db
        .query(
            &format!(
                "SELECT p.publication_revision::text, p.digest, p.publication_bytes,
                        p.publication_revision = h.active_revision AS active
                 FROM \"{schema}\".publication_heads h
                 JOIN \"{schema}\".gateway_publications p ON p.workspace_id = h.workspace_id
                    AND p.publication_revision IN (h.active_revision, h.lkg_revision)
                 WHERE h.workspace_id = $1 ORDER BY active DESC"
            ),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    let mut active_records = BTreeMap::new();
    for row in rows {
        let active: bool = field(&row, 3)?;
        let snapshot = decode_record(&row, workspace)?
            .gateway_snapshot()
            .map_err(|_| corrupt("decision.pg.publication"))?;
        for alias in &snapshot.aliases {
            let Some(routing) = &alias.routing else {
                continue;
            };
            let classifier = match &routing.request_owned {
                RequestOwnedRouteV1::Classified { classifier, .. }
                | RequestOwnedRouteV1::Branches { classifier, .. } => &classifier.mode,
                RequestOwnedRouteV1::Ordered { .. } => continue,
            };
            let record = match classifier {
                ComplexityClassifierModeV1::LocalRules => continue,
                ComplexityClassifierModeV1::DecisionService { service } => {
                    DecisionServiceRecord::V1((**service).clone())
                }
                ComplexityClassifierModeV1::DecisionServiceV2 { service } => {
                    DecisionServiceRecord::V2((**service).clone())
                }
                ComplexityClassifierModeV1::DecisionServiceV3 { service } => {
                    DecisionServiceRecord::V3((**service).clone())
                }
            };
            if !record.validate() {
                return Err(corrupt("decision.pg.publication_record"));
            }
            let key = (record.id().to_owned(), record.revision());
            if let Some(existing) = active_records.get(&key) {
                if existing != &record {
                    return Err(corrupt("decision.pg.publication_identity"));
                }
            } else if active {
                // An LKG-only connection may already have been removed from service.
                active_records.insert(key, record);
            }
        }
    }
    Ok(active_records.into_values().collect())
}
