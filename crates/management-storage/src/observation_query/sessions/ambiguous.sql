SELECT EXISTS (
    SELECT 1 FROM observation_query_request r
    LEFT JOIN observation_query_relation l USING (workspace, control_epoch, request_id)
    WHERE r.workspace=$1 AND r.control_epoch=ANY($2) AND r.started_at_ms >= $3
      AND r.started_at_ms < $4 AND r.id <= $5
      AND ($6::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($6)))
      AND EXISTS (
          SELECT 1 FROM observation_query_request other
          WHERE other.workspace=r.workspace AND other.request_id=r.request_id
            AND other.control_epoch=ANY($2) AND other.control_epoch<>r.control_epoch
      )
)
