//! PostgreSQL form of Local query_v2::turns' native endpoint calculation.
//! Display filters run after this scoped population; opaque native IDs alone
//! never prove reliable adjacency or an accepted final model.
// Fragments are selected by the query modules; all request values remain SQL parameters.
pub(super) fn scoped_cte(from: &str, to: &str, watermark: Option<&str>, runs: &str) -> String {
    let watermark = watermark.map_or_else(String::new, |param| format!(" AND r.id<={param}"));
    format!(
        r#"WITH turn_input AS (
 SELECT r.control_epoch,r.request_id,r.session_id,r.started_at_ms,l.run_id,l.conflicted,
 l.body::jsonb->>'native_session_id' AS native_session,l.body::jsonb->>'native_turn_id' AS native_turn,l.body::jsonb->>'harness_id' AS harness,
 (r.valuation::jsonb->>'terminal_observed')::boolean AS terminal,(r.valuation::jsonb->>'facts_partial')::boolean AS partial,r.summary::jsonb->>'final_native_model' AS model_id,
 row_number() OVER(PARTITION BY r.control_epoch,r.session_id,l.run_id,l.body::jsonb->>'native_session_id',l.body::jsonb->>'native_turn_id',l.body::jsonb->>'harness_id' ORDER BY r.started_at_ms DESC,r.request_id DESC) AS latest
 FROM observation_query_request r LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id)
 WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms>={from} AND r.started_at_ms<{to}{watermark}
 AND ({runs}::text[] IS NULL OR(NOT l.conflicted AND l.run_id=ANY({runs})))
 ), turn_groups AS(
 SELECT control_epoch,session_id,run_id,native_session,native_turn,harness,min(started_at_ms) AS first_at,max(started_at_ms) AS last_at,
 max(model_id) FILTER(WHERE latest=1) AS final_model,
 count(model_id)=count(*) AND count(DISTINCT started_at_ms)=count(*) AND bool_and(coalesce(terminal,false)) AND NOT bool_or(coalesce(partial,true)) AND NOT bool_or(coalesce(conflicted,true)) AND native_session IS NOT NULL AND native_turn IS NOT NULL AS confirmed
 FROM turn_input GROUP BY control_epoch,session_id,run_id,native_session,native_turn,harness
 ), turn_neighbors AS(
 SELECT *,lag(final_model) OVER w AS previous_model,lag(native_turn) OVER w AS previous_turn,lag(last_at) OVER w AS previous_last,lag(confirmed) OVER w AS previous_confirmed
 FROM turn_groups WINDOW w AS(PARTITION BY control_epoch,session_id,run_id,native_session,harness ORDER BY first_at,native_turn)
 ), turn_changes AS(
 SELECT i.control_epoch,i.request_id,n.final_model,n.previous_model,n.previous_turn,
 CASE WHEN n.confirmed AND n.previous_confirmed AND n.previous_last<n.first_at AND NOT EXISTS(SELECT 1 FROM turn_input gap WHERE gap.control_epoch=n.control_epoch AND gap.session_id=n.session_id AND gap.started_at_ms>n.previous_last AND gap.started_at_ms<n.first_at AND(gap.native_turn IS NULL OR gap.native_session IS NULL OR gap.conflicted)) THEN n.final_model<>n.previous_model END AS changed
 FROM turn_input i JOIN turn_neighbors n ON n.control_epoch=i.control_epoch AND n.session_id=i.session_id AND n.run_id=i.run_id AND n.native_session=i.native_session AND n.native_turn=i.native_turn AND n.harness=i.harness
 ) "#
    )
}
