SELECT r.request_id,r.summary,r.finished_at_ms,r.billing,r.valuation,
       l.body,l.conflicted,r.timeline_facts
FROM observation_query_request r
LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id)
WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.session_id=$3
  AND r.started_at_ms>$4
  AND ($5::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($5)))
ORDER BY r.started_at_ms,r.request_id
