SELECT r.request_id,r.session_id,r.started_at_ms,r.summary,l.body,l.conflicted,l.run_id,
       n.changed,n.previous_turn,n.previous_model,n.final_model
FROM observation_query_request r
LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id)
LEFT JOIN turn_changes n ON n.control_epoch=r.control_epoch AND n.request_id=r.request_id
WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms >= $3 AND r.started_at_ms < $4 AND r.id <= $5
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
  AND (NOT $13 OR (r.summary::jsonb->>'within_request_fallback')::boolean OR n.changed)
  AND (r.started_at_ms {comparison} $14 OR (r.started_at_ms=$14 AND r.request_id>$15))
ORDER BY r.started_at_ms {order},r.request_id ASC LIMIT $16
