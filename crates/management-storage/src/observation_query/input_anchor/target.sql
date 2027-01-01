WITH captures AS MATERIALIZED (
    SELECT * FROM observation_tier2_capture
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND direction='request_input'
    LIMIT 2
)
SELECT r.session_id, r.started_at_ms, t.parent_root,
    CASE WHEN jsonb_typeof(f.input_anchor)='string' THEN f.input_anchor #>> '{}'
         WHEN f.input_anchor IS NULL AND old.witnesses=old.parts AND old.first_id=old.last_id AND old.live
             THEN old.first_id END AS anchor,
    (coalesce(jsonb_typeof(f.input_anchor)='string',false) OR coalesce(old.witnesses,0)>0) AS expected,
    (f.state='finish' AND NOT f.partial AND f.expires_at_ms>$4 AND r.started_at_ms>$5
        AND r.session_scope='conversation' AND r.correlation<>'unproven'
        AND r.content_completeness NOT IN ('deleted','expired','not_captured')
        AND t.transcript_root IS NOT NULL
        AND t.parent_root IS NOT DISTINCT FROM f.metadata::jsonb->>5
        AND NOT EXISTS (SELECT 1 FROM observation_query_tombstone x
            WHERE (x.workspace,x.control_epoch,x.request_id)=(r.workspace,r.control_epoch,r.request_id))
        AND NOT EXISTS (SELECT 1 FROM observation_query_session_tombstone x
            WHERE (x.workspace,x.control_epoch,x.session_id)=(r.workspace,r.control_epoch,r.session_id)
              AND x.through_ms>=r.started_at_ms)
        AND NOT EXISTS (SELECT 1 FROM observation_capture_expired_fork x
            WHERE (x.workspace,x.control_epoch,x.request_id,x.direction,x.fork_id)=
                (f.workspace,f.control_epoch,f.request_id,f.direction,f.fork_id))) AS live
FROM captures f
JOIN observation_query_request r USING (workspace,control_epoch,request_id)
LEFT JOIN observation_query_transcript t
    ON (t.workspace,t.control_epoch,t.request_id)=(f.workspace,f.control_epoch,f.request_id)
    AND t.root::jsonb->>'direction'=f.direction AND t.root::jsonb->>'fork_id'=f.fork_id
    AND t.root::jsonb->>'state'='finish'
LEFT JOIN LATERAL (
    SELECT count(*) AS parts, count(w.id) AS witnesses, min(w.id) AS first_id, max(w.id) AS last_id,
        bool_and(p.expires_at_ms>$4) AS live
    FROM observation_tier2_part p
    CROSS JOIN LATERAL (SELECT p.metadata::jsonb#>>'{capture,input_anchor_id}' AS id) w
    WHERE f.input_anchor IS NULL AND (p.workspace,p.control_epoch,p.request_id)=(f.workspace,f.control_epoch,f.request_id)
        AND p.metadata::jsonb->>'direction'='request_input' AND p.metadata::jsonb->>'fork_id'=f.fork_id
        AND p.published
) old ON f.input_anchor IS NULL
LIMIT 2
