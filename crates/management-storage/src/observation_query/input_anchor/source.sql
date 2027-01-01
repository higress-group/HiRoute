-- Count original occurrences before applying visibility. A hidden or incomplete
-- candidate cannot make a second occurrence uniquely authoritative.
SELECT p.request_id, bool_and(coalesce(
    p.published AND p.expires_at_ms>$4 AND c.expires_at_ms>$4
    AND r.started_at_ms>$5 AND r.started_at_ms<=$7
    AND r.session_scope='conversation' AND r.correlation<>'unproven'
    AND r.content_completeness NOT IN ('deleted','expired','not_captured')
    AND f.state='finish' AND NOT f.partial AND f.expires_at_ms>$4
    AND (f.input_anchor IS NULL OR jsonb_typeof(f.input_anchor)='string' AND f.input_anchor #>> '{}'=$3)
    AND t.transcript_root IS NOT NULL
    AND ($8::text IS NULL OR p.request_id=$9 OR t.transcript_root=$8)
    AND c.catalog::jsonb->>'state'='complete' AND c.catalog::jsonb->>'message_occurrence_id'=$3
    AND NOT EXISTS (SELECT 1 FROM observation_query_tombstone x
        WHERE (x.workspace,x.control_epoch,x.request_id)=(r.workspace,r.control_epoch,r.request_id))
    AND NOT EXISTS (SELECT 1 FROM observation_query_session_tombstone x
        WHERE (x.workspace,x.control_epoch,x.session_id)=(r.workspace,r.control_epoch,r.session_id)
          AND x.through_ms>=r.started_at_ms)
    AND NOT EXISTS (SELECT 1 FROM observation_capture_expired_fork x
        WHERE (x.workspace,x.control_epoch,x.request_id,x.direction,x.fork_id)=
            (f.workspace,f.control_epoch,f.request_id,f.direction,f.fork_id))
    AND NOT EXISTS (SELECT 1 FROM observation_query_content_tombstone x
        WHERE (x.workspace,x.control_epoch,x.request_id,x.content_id)=(p.workspace,p.control_epoch,p.request_id,p.content_id)),
    false)) AND count(DISTINCT t.transcript_root)=1 AS live
FROM observation_tier2_part p
JOIN observation_query_request r USING (workspace,control_epoch,request_id)
LEFT JOIN observation_query_content c USING (workspace,control_epoch,request_id,content_id)
LEFT JOIN observation_tier2_capture f
    ON (f.workspace,f.control_epoch,f.request_id)=(p.workspace,p.control_epoch,p.request_id)
    AND f.direction='request_input' AND f.fork_id=p.metadata::jsonb->>'fork_id'
LEFT JOIN observation_query_transcript t
    ON (t.workspace,t.control_epoch,t.request_id)=(f.workspace,f.control_epoch,f.request_id)
    AND t.root::jsonb->>'direction'=f.direction AND t.root::jsonb->>'fork_id'=f.fork_id
    AND t.root::jsonb->>'state'='finish' AND t.parent_root IS NOT DISTINCT FROM f.metadata::jsonb->>5
WHERE p.workspace=$1 AND p.control_epoch=$2 AND r.session_id=$6
    AND p.metadata::jsonb->>'direction'='request_input' AND p.metadata::jsonb->>'message_role'='user'
    AND p.metadata::jsonb->>'message_instance_id'=$3
    AND p.metadata::jsonb#>>'{capture,input_anchor_id}'=$3
    AND p.metadata::jsonb#>>'{capture,context_only}'='false'
GROUP BY p.request_id, p.metadata::jsonb->>'fork_id', p.metadata::jsonb->>'message_ordinal'
LIMIT 2
