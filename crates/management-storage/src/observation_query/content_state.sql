CASE
    WHEN {r}.content_completeness IN ('deleted','expired') THEN {r}.content_completeness
    WHEN EXISTS (
        SELECT 1 FROM observation_tier2_capture c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND (c.partial OR c.state='abort'
               OR (c.state='open' AND ({closed_epoch} OR EXISTS (
                   SELECT 1 FROM observation_tier2_binding b
                   JOIN observation_tier2_grant g USING (workspace,control_epoch,authorization_id,channel)
                   WHERE (b.workspace,b.control_epoch,b.channel,b.producer_id,b.producer_epoch,b.stream_id)
                       = (c.workspace,c.control_epoch,'conversation_content',c.producer_id,c.producer_epoch,c.stream_id)
                     AND g.revoked
               )))
               OR (c.state='finish' AND NOT EXISTS (
                   SELECT 1 FROM observation_query_transcript t
                   WHERE (t.workspace,t.control_epoch,t.request_id)=(c.workspace,c.control_epoch,c.request_id)
                     AND t.root::jsonb->>'direction'=c.direction AND t.root::jsonb->>'fork_id'=c.fork_id
                     AND t.root::jsonb->>'state'='finish'
               )))
    ) OR EXISTS (
        SELECT 1 FROM observation_query_transcript t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND t.root::jsonb->>'state' IN ('abort','partial')
    ) OR EXISTS (
        SELECT 1 FROM observation_query_content_tombstone t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
    ) OR EXISTS (
        SELECT 1 FROM observation_capture_expired_fork f
        WHERE (f.workspace,f.control_epoch,f.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
    ) THEN 'partial'
    WHEN {r}.content_capture_enabled IS FALSE THEN
        CASE WHEN EXISTS (
            SELECT 1 FROM observation_tier2_capture c
            WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
        ) OR EXISTS (
            SELECT 1 FROM observation_query_transcript t
            WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
        ) OR EXISTS (
            SELECT 1 FROM observation_query_content c
            WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
        ) THEN 'unknown' ELSE 'not_captured' END
    WHEN EXISTS (
        SELECT 1 FROM observation_tier2_capture c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND c.state<>'finish'
    ) OR EXISTS (
        SELECT 1 FROM observation_query_transcript t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND t.root::jsonb->>'state' IS DISTINCT FROM 'finish'
    ) THEN 'unknown'
    WHEN EXISTS (
        SELECT 1 FROM observation_query_transcript t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND t.root::jsonb->>'direction'='request_input' AND t.root::jsonb->>'state'='finish'
    ) AND (
        ({r}.finished_at_ms IS NOT NULL AND {r}.outcome IN ('failed','cancelled'))
        OR EXISTS (
            SELECT 1 FROM observation_query_transcript t
            WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
              AND t.root::jsonb->>'direction'='response_delivered' AND t.root::jsonb->>'state'='finish'
        )
    ) THEN 'complete'
    ELSE 'unknown'
END
