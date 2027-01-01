-- Take distinct requests before limiting any source. Multiple expired rows
-- belonging to one request must not consume the other requests' slots.
WITH candidates AS (
    (SELECT r.request_id,r.started_at_ms AS eligible_at
     FROM observation_query_request r
     WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms<=$3
       AND (
           EXISTS (SELECT 1 FROM observation_upstream_wire c
                   WHERE (c.workspace,c.control_epoch,c.request_id)=(r.workspace,r.control_epoch,r.request_id))
        OR EXISTS (SELECT 1 FROM observation_tier2_capture c
                   WHERE (c.workspace,c.control_epoch,c.request_id)=(r.workspace,r.control_epoch,r.request_id))
        OR EXISTS (SELECT 1 FROM observation_tier2_part c
                   WHERE (c.workspace,c.control_epoch,c.request_id)=(r.workspace,r.control_epoch,r.request_id))
        OR EXISTS (SELECT 1 FROM observation_query_content c
                   WHERE (c.workspace,c.control_epoch,c.request_id)=(r.workspace,r.control_epoch,r.request_id))
        OR EXISTS (SELECT 1 FROM observation_query_transcript c
                   WHERE (c.workspace,c.control_epoch,c.request_id)=(r.workspace,r.control_epoch,r.request_id))
       )
     ORDER BY eligible_at,r.request_id LIMIT $5)
    UNION ALL
    (SELECT request_id,min(expires_at_ms) AS eligible_at FROM observation_upstream_wire
     WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
     GROUP BY request_id ORDER BY eligible_at,request_id LIMIT $5)
    UNION ALL
    (SELECT request_id,min(expires_at_ms) AS eligible_at FROM observation_tier2_capture
     WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
     GROUP BY request_id ORDER BY eligible_at,request_id LIMIT $5)
    UNION ALL
    (SELECT request_id,min(expires_at_ms) AS eligible_at FROM observation_tier2_part
     WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
     GROUP BY request_id ORDER BY eligible_at,request_id LIMIT $5)
    UNION ALL
    (SELECT request_id,min(expires_at_ms) AS eligible_at FROM observation_query_content
     WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
     GROUP BY request_id ORDER BY eligible_at,request_id LIMIT $5)
)
SELECT request_id FROM candidates
GROUP BY request_id ORDER BY min(eligible_at),request_id LIMIT $5
