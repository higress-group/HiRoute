WITH old_requests AS (
    SELECT request_id FROM observation_query_request
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3) AND started_at_ms<=$4
), expired_wire AS (
    DELETE FROM observation_upstream_wire
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3)
      AND (expires_at_ms<=$5 OR request_id IN (SELECT request_id FROM old_requests))
    RETURNING request_id,attempt_ordinal,capture_id
), remember_wire AS (
    INSERT INTO observation_capture_expired_wire(workspace,control_epoch,request_id,attempt_ordinal,capture_id)
    SELECT $1,$2,request_id,attempt_ordinal,capture_id FROM expired_wire ON CONFLICT DO NOTHING
), expired_forks AS (
    DELETE FROM observation_tier2_capture
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3)
      AND (expires_at_ms<=$5 OR request_id IN (SELECT request_id FROM old_requests))
    RETURNING request_id,direction,fork_id
), expired_roots AS (
    DELETE FROM observation_query_transcript t
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3)
      AND (request_id IN (SELECT request_id FROM old_requests)
           OR EXISTS (
               SELECT 1 FROM expired_forks f WHERE f.request_id=t.request_id
                 AND f.direction=t.root::jsonb->>'direction' AND f.fork_id=t.root::jsonb->>'fork_id'
           ))
    RETURNING request_id,root::jsonb->>'direction' AS direction,root::jsonb->>'fork_id' AS fork_id
), remember_forks AS (
    INSERT INTO observation_capture_expired_fork(workspace,control_epoch,request_id,direction,fork_id)
    SELECT $1,$2,request_id,direction,fork_id FROM expired_forks
    UNION ALL
    SELECT $1,$2,request_id,direction,fork_id FROM expired_roots
    WHERE direction IS NOT NULL AND fork_id IS NOT NULL
    ON CONFLICT DO NOTHING
), expired_parts AS (
    DELETE FROM observation_tier2_part p
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3)
      AND (expires_at_ms<=$5 OR request_id IN (SELECT request_id FROM old_requests)
           -- A part and its public projection share one content identity.
           -- For binary content the part still owns the physical bytes.
           OR EXISTS (
               SELECT 1 FROM observation_query_content c
               WHERE (c.workspace,c.control_epoch,c.request_id,c.content_id)
                   = (p.workspace,p.control_epoch,p.request_id,p.content_id)
                 AND c.expires_at_ms<=$5
           ))
    RETURNING request_id,content_id
), expired_content AS (
    DELETE FROM observation_query_content c
    WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3)
      AND (expires_at_ms<=$5 OR request_id IN (SELECT request_id FROM old_requests)
           OR EXISTS (
               SELECT 1 FROM expired_parts p
               WHERE p.request_id=c.request_id AND p.content_id=c.content_id
           ))
    RETURNING request_id,content_id
)
INSERT INTO observation_query_content_tombstone(workspace,control_epoch,request_id,content_id)
SELECT $1,$2,request_id,content_id FROM expired_parts
UNION ALL
SELECT $1,$2,request_id,content_id FROM expired_content
ON CONFLICT DO NOTHING
