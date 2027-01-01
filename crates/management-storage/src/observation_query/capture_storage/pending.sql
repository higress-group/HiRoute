SELECT EXISTS (
    SELECT 1 FROM observation_upstream_wire
    WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
    UNION ALL
    SELECT 1 FROM observation_tier2_capture
    WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
    UNION ALL
    SELECT 1 FROM observation_tier2_part
    WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
    UNION ALL
    SELECT 1 FROM observation_query_content
    WHERE workspace=$1 AND control_epoch=$2 AND expires_at_ms<=$4
    UNION ALL
    SELECT 1 FROM observation_query_request r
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
)
