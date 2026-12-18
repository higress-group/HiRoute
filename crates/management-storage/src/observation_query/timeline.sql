SELECT r.request_id,
       CASE WHEN fence.content_only IS DISTINCT FROM FALSE THEN r.summary END AS summary,
       r.finished_at_ms,
       CASE WHEN fence.content_only IS DISTINCT FROM FALSE THEN r.billing END AS billing,
       CASE WHEN fence.content_only IS DISTINCT FROM FALSE THEN r.valuation END AS valuation,
       l.body,l.conflicted,
       CASE WHEN fence.content_only IS DISTINCT FROM FALSE THEN r.timeline_facts END AS timeline_facts,
       fence.content_only AS deleted,
       EXISTS(SELECT 1 FROM observation_query_request other
              WHERE other.workspace=r.workspace AND other.control_epoch=ANY($2)
                AND other.request_id=r.request_id AND other.control_epoch<>r.control_epoch) AS ambiguous
FROM observation_query_request r
LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id)
LEFT JOIN LATERAL (
    SELECT bool_and(content_only) AS content_only FROM (
        SELECT content_only FROM observation_query_tombstone
        WHERE workspace=r.workspace AND control_epoch=ANY($2) AND request_id=r.request_id
        UNION ALL
        SELECT content_only FROM observation_query_session_tombstone
        WHERE workspace=r.workspace AND control_epoch=ANY($2)
          AND session_id=r.session_id AND through_ms>=r.started_at_ms
    ) tombstones
) fence ON r.control_epoch<>($2::text[])[cardinality($2)]
WHERE r.workspace=$1 AND r.control_epoch=ANY($2) AND r.session_id=$3
  AND r.started_at_ms>$4
  AND ($5::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($5)))
ORDER BY r.started_at_ms,r.request_id,r.control_epoch
