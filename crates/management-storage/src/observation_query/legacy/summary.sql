WITH source AS (
    SELECT r.request_id,r.turn_id,r.facts_completeness,
           s.agent_id AS session_agent,s.correlation AS session_correlation,
           s.started_at_ms AS session_started,s.updated_at_ms AS session_updated,
           s.tombstone_reason,
           CASE WHEN fence.content_only THEN 'deleted'
                WHEN s.content_completeness IN ('deleted','expired') THEN s.content_completeness
                ELSE {request_state} END AS content_state,
           fence.content_only AS deleted,
           (SELECT count(DISTINCT model) FROM observation_query_attempt_model a
            WHERE a.workspace=r.workspace AND a.control_epoch=r.control_epoch
              AND a.request_id=r.request_id AND a.model<>'') AS models,
           EXISTS(SELECT 1 FROM observation_query_request other
                  WHERE other.workspace=r.workspace AND other.control_epoch=ANY($2)
                    AND other.request_id=r.request_id AND other.control_epoch<>r.control_epoch) AS ambiguous
    FROM observation_query_request r
    JOIN observation_query_legacy_session s USING(workspace,control_epoch,session_id)
    LEFT JOIN LATERAL (
        SELECT bool_and(content_only) AS content_only FROM (
            SELECT content_only FROM observation_query_tombstone
            WHERE workspace=r.workspace AND control_epoch=ANY($2) AND request_id=r.request_id
            UNION ALL
            SELECT content_only FROM observation_query_session_tombstone
            WHERE workspace=r.workspace AND control_epoch=ANY($2)
              AND session_id=r.session_id AND through_ms>=r.started_at_ms
        ) tombstones
    ) fence ON r.control_epoch<>$4
    WHERE r.workspace=$1 AND r.control_epoch=ANY($2) AND r.session_id=$3
), visible AS (
    SELECT * FROM source WHERE deleted IS DISTINCT FROM FALSE
)
SELECT (SELECT coalesce(bool_or(ambiguous),false) FROM source) AS ambiguous,
       CASE WHEN count(DISTINCT session_agent)=1 THEN min(session_agent) ELSE '' END AS agent,
       CASE WHEN count(DISTINCT session_correlation)=1 THEN min(session_correlation) ELSE 'unproven' END AS correlation,
       min(session_started) AS started,max(session_updated) AS updated,
       count(*) AS requests,count(DISTINCT turn_id) AS turns,
       CASE WHEN bool_or(models>0) THEN bool_or(models>1) END AS model_switch,
       CASE WHEN bool_or(facts_completeness='partial') THEN 'partial'
            WHEN bool_or(facts_completeness='unknown') THEN 'unknown' ELSE 'complete' END AS facts,
       {session_state} AS content,
       CASE WHEN bool_or(deleted OR tombstone_reason='user_deleted') THEN 'user_deleted'
            WHEN bool_or(tombstone_reason='retention_expired') THEN 'retention_expired' END AS tombstone
FROM visible
