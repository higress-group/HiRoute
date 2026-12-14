WITH recovered_requests AS (
    SELECT r.*, t.content_only AS content_deleted
    FROM observation_query_request r
    LEFT JOIN LATERAL (
        SELECT bool_and(content_only) AS content_only FROM (
            SELECT content_only FROM observation_query_tombstone
            WHERE workspace=r.workspace AND control_epoch=ANY({epochs}) AND request_id=r.request_id
            UNION ALL
            SELECT content_only FROM observation_query_session_tombstone
            WHERE workspace=r.workspace AND control_epoch=ANY({epochs}) AND session_id=r.session_id
              AND through_ms>=r.started_at_ms
        ) fences
    ) t ON r.control_epoch<>({epochs}::text[])[cardinality({epochs})]
    WHERE r.workspace=$1 AND r.control_epoch=ANY({epochs}) AND r.started_at_ms >= {from}
      AND r.started_at_ms < {to} AND r.id <= {watermark} AND t.content_only IS DISTINCT FROM FALSE
),
