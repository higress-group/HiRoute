CASE
    WHEN {r}.content_completeness IN ('deleted','expired') THEN {r}.content_completeness
    WHEN EXISTS (
        SELECT 1 FROM observation_query_tombstone t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
    ) THEN 'deleted'
    WHEN EXISTS (
        SELECT 1 FROM observation_query_content_tombstone t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
    ) OR EXISTS (
        SELECT 1 FROM observation_capture_expired_fork f
        WHERE (f.workspace,f.control_epoch,f.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
    ) OR {r}.started_at_ms <= {cutoff} AND EXISTS (
        SELECT 1 FROM observation_query_transcript t
        WHERE (t.workspace,t.control_epoch,t.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
        UNION ALL
        SELECT 1 FROM observation_tier2_capture c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
        UNION ALL
        SELECT 1 FROM observation_query_content c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
    ) OR EXISTS (
        SELECT 1 FROM observation_tier2_capture c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND c.expires_at_ms <= {now}
    ) OR EXISTS (
        SELECT 1 FROM observation_query_content c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND c.expires_at_ms <= {now}
    ) THEN CASE WHEN {r}.started_at_ms > {cutoff} AND EXISTS (
        SELECT 1 FROM observation_query_content c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND c.expires_at_ms > {now}
        UNION ALL
        SELECT 1 FROM observation_tier2_capture c
        WHERE (c.workspace,c.control_epoch,c.request_id)=({r}.workspace,{r}.control_epoch,{r}.request_id)
          AND c.expires_at_ms > {now}
    ) THEN 'partial' ELSE 'expired' END
    ELSE {request_state}
END
