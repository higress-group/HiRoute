, visible AS (
    SELECT r.workspace,r.control_epoch,r.request_id,r.session_id,r.agent_id,r.started_at_ms,
           r.session_scope,r.correlation,r.content_completeness,r.content_capture_enabled,
           r.finished_at_ms,r.outcome,
           {content_deleted} AS content_deleted, s.content_completeness AS session_content,
           l.run_id, l.conflicted,
           l.body::jsonb->>'harness_id' AS harness,
           (r.summary::jsonb->>'attempted_model_count')::bigint AS models
    FROM {requests} r
    JOIN observation_query_legacy_session s USING (workspace,control_epoch,session_id)
    LEFT JOIN observation_query_relation l USING (workspace,control_epoch,request_id)
    LEFT JOIN turn_changes n ON n.control_epoch=r.control_epoch AND n.request_id=r.request_id
    WHERE r.workspace=$1 AND {scope}
      AND r.started_at_ms >= $3 AND r.started_at_ms < $4 AND r.id <= $5
      AND ($6::text IS NULL OR r.session_id=$6)
      AND ($7::text IS NULL OR r.request_id=$7)
      AND ($8::text IS NULL OR r.agent_id=$8)
      AND ($9::text IS NULL OR r.plan_id=$9)
      AND ($10::text IS NULL OR EXISTS (
          SELECT 1 FROM observation_query_attempt_model a
          WHERE a.workspace=r.workspace AND a.control_epoch=r.control_epoch
            AND a.request_id=r.request_id AND a.model=$10
      ))
      AND ($11::text IS NULL OR r.outcome=$11)
      AND ($12::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($12)))
      AND (NOT $13 OR (r.summary::jsonb->>'attempted_model_count')::bigint>1 OR n.changed)
), grouped AS (
    SELECT session_id, min(agent_id) AS agent, min(started_at_ms) AS first_at,
           max(started_at_ms) AS last_at, count(*) AS requests,
           count(*) FILTER (WHERE models>1) AS fallback,
           count(*) FILTER (WHERE models=0) AS unknown_model,
           CASE WHEN bool_and(NOT coalesce(conflicted,true) AND harness IS NOT NULL)
                 AND count(DISTINCT harness)=1 THEN min(harness) END AS executor,
           CASE WHEN bool_or(coalesce(conflicted,false)) THEN 'unknown'
                WHEN bool_and(session_scope='conversation' AND correlation='protocol_state'
                              AND run_id IS NOT NULL AND NOT conflicted)
                     AND count(DISTINCT run_id)=1 THEN 'verified_worker'
                WHEN bool_and(session_scope='conversation' AND correlation='agent_supplied') THEN 'agent_supplied'
                WHEN bool_and(session_scope='conversation' AND correlation='gateway_generated') THEN 'inferred'
                WHEN bool_and(session_scope='request_scoped' AND correlation='unproven') THEN 'request_scoped'
                ELSE 'unknown' END AS correlation
    FROM visible
    GROUP BY session_id
), page AS (
    SELECT * FROM grouped
    WHERE last_at < $14 OR (last_at=$14 AND session_id>$15)
    ORDER BY last_at DESC, session_id LIMIT $16
), request_states AS MATERIALIZED (
    SELECT r.session_id,
           CASE WHEN r.content_deleted THEN 'deleted'
                WHEN r.session_content IN ('deleted','expired') THEN r.session_content
                ELSE {request_state} END AS content_state
    FROM visible r JOIN page USING (session_id)
), content AS (
    SELECT session_id,{session_state} AS content
    FROM request_states
    GROUP BY session_id
)
SELECT page.*,content.content FROM page JOIN content USING (session_id)
ORDER BY last_at DESC, session_id
