-- The retained source set precedes the version lookup. A missing live source
-- or historical interval must survive the joins for the reader's error checks.
SELECT s.request_id, s.session_id, s.started_at_ms, r.id, m.anchor_id, v.body
FROM observation_analysis_source s
JOIN observation_analysis_member m
  ON m.workspace=s.workspace AND m.control_epoch=s.control_epoch
 AND m.scope_id=s.scope_id AND m.session_id=s.session_id
LEFT JOIN observation_query_request r
  ON r.workspace=s.workspace AND r.control_epoch=s.control_epoch
 AND r.request_id=s.request_id AND r.session_id=s.session_id
 AND r.started_at_ms=s.started_at_ms AND r.id<=$4
LEFT JOIN observation_query_numeric_version v
  ON v.workspace=s.workspace AND v.control_epoch=s.control_epoch AND v.request_id=s.request_id
 AND v.e=(SELECT h.e FROM observation_query_numeric_version h
          WHERE h.workspace=s.workspace AND h.control_epoch=s.control_epoch
            AND h.request_id=s.request_id AND h.e<=$6 ORDER BY h.e DESC LIMIT 1)
 AND (v.superseded_at IS NULL OR v.superseded_at>$6)
WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.scope_id=$3
  AND (CAST($5 AS text) IS NULL OR s.request_id=$5)
  AND (CAST($7 AS text) IS NULL OR m.anchor_id=$7 OR m.anchor_id=(
    SELECT sibling.anchor_id FROM observation_analysis_member sibling
    WHERE sibling.workspace=$1 AND sibling.control_epoch=$2 AND sibling.scope_id=$3
      AND sibling.session_id=$7))
ORDER BY s.started_at_ms,s.request_id
