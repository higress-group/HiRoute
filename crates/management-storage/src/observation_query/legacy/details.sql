SELECT r.control_epoch,r.request_id,r.turn_id,r.started_at_ms,r.receipt_id,r.finished_at_ms,
       r.facts_completeness,s.agent_id,s.correlation,
       s.started_at_ms AS session_started,s.updated_at_ms AS session_updated,
       CASE WHEN fence.content_only THEN 'deleted'
            WHEN s.content_completeness IN ('deleted','expired') THEN s.content_completeness
            ELSE {request_state} END AS content_state,
       s.tombstone_reason,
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
ORDER BY r.started_at_ms,r.request_id,r.control_epoch LIMIT 201
