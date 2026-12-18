WITH analysis_members AS (
 SELECT workspace,control_epoch,scope_id,source_epoch,session_id,anchor_id
 FROM observation_analysis_epoch_member WHERE workspace=$1 AND control_epoch=$2 AND scope_id=$3
), pins AS (SELECT epoch,e FROM unnest($8::text[],$9::bigint[]) AS p(epoch,e))
SELECT s.request_id,s.session_id,s.started_at_ms,r.id,m.anchor_id,v.body,COALESCE(s.source_epoch,s.control_epoch)
FROM observation_analysis_source s
JOIN analysis_members m ON m.workspace=s.workspace AND m.control_epoch=s.control_epoch
 AND m.scope_id=s.scope_id AND m.session_id=s.session_id
 AND m.source_epoch=COALESCE(s.source_epoch,s.control_epoch)
JOIN pins p ON p.epoch=COALESCE(s.source_epoch,s.control_epoch)
LEFT JOIN observation_query_request r ON r.workspace=s.workspace
 AND r.control_epoch=COALESCE(s.source_epoch,s.control_epoch) AND r.request_id=s.request_id
 AND r.session_id=s.session_id AND r.started_at_ms=s.started_at_ms AND r.id<=$4
LEFT JOIN observation_query_numeric_version v ON v.workspace=s.workspace
 AND v.control_epoch=COALESCE(s.source_epoch,s.control_epoch) AND v.request_id=s.request_id
 AND v.e=(SELECT h.e FROM observation_query_numeric_version h WHERE h.workspace=s.workspace
          AND h.control_epoch=COALESCE(s.source_epoch,s.control_epoch) AND h.request_id=s.request_id AND h.e<=p.e ORDER BY h.e DESC LIMIT 1)
 AND (v.superseded_at IS NULL OR v.superseded_at>p.e)
WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.scope_id=$3 AND $6::bigint>=0
 AND ($5::text IS NULL OR s.request_id=$5)
 AND ($7::text IS NULL OR m.anchor_id=$7 OR m.anchor_id=(SELECT sibling.anchor_id FROM analysis_members sibling WHERE sibling.session_id=$7))
ORDER BY s.started_at_ms,s.request_id
