INSERT INTO hiroute.observation_query_legacy_session
    (workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,
     facts_completeness,content_completeness)
SELECT '{workspace}','{epoch}',session,'','agent_supplied',{started},{finished},'complete',
       CASE WHEN session IN ('expired','deleted') THEN session ELSE 'partial' END
FROM (
    SELECT 'legacy-'||n AS session FROM generate_series(1,9) n
    UNION ALL
    SELECT unnest(ARRAY[
        'disabled','enabled-empty','contradiction','pending','open-fork','aborted','lost',
        'missing-root','interrupted','complete','input-only','expired','deleted','mixed','sibling-loss'
    ])
) sessions;

INSERT INTO hiroute.observation_query_request
    (workspace,control_epoch,session_id,request_id,turn_id,started_at_ms,updated_at_ms,
     finished_at_ms,outcome,facts_completeness,content_completeness,summary,content_capture_enabled)
SELECT '{workspace}','{epoch}',session,request,'turn-'||request,{started},{finished},
       {finished},outcome,'complete','partial',jsonb_build_object('attempted_model_count',1)::text,policy
FROM (
    SELECT 'legacy-'||least(n,9) AS session, 'historical-'||n AS request,
           'accepted' AS outcome, NULL::boolean AS policy
    FROM generate_series(1,11) n
    UNION ALL
    SELECT * FROM (VALUES
        ('disabled','disabled','accepted',false),
        ('enabled-empty','enabled-empty','accepted',true),
        ('contradiction','contradiction','accepted',false),
        ('pending','pending','accepted',true),
        ('open-fork','open-fork','accepted',true),
        ('aborted','aborted','accepted',NULL),
        ('lost','lost','accepted',false),
        ('missing-root','missing-root','accepted',true),
        ('interrupted','interrupted','accepted',true),
        ('complete','complete','accepted',NULL),
        ('input-only','input-only','failed',true),
        ('expired','expired','accepted',false),
        ('deleted','deleted','accepted',true),
        ('mixed','mixed-off','accepted',false),
        ('mixed','mixed-complete','accepted',true),
        ('sibling-loss','sibling-legacy','accepted',NULL),
        ('sibling-loss','sibling-abort','accepted',NULL)
    ) cases
) requests;

INSERT INTO hiroute.observation_query_transcript
    (workspace,control_epoch,request_id,transcript_root,root,occurred_at_ms)
SELECT '{workspace}','{epoch}',request,request||'-'||fork,
       jsonb_build_object('transcript_root',request||'-'||fork,'request_id',request,
           'fork_id',fork,'direction',direction,'state',state)::text,{finished}
FROM (
    SELECT request,'input' AS fork,'request_input' AS direction,'finish' AS state
    FROM unnest(ARRAY['pending','open-fork','lost','complete','input-only','contradiction','mixed-complete']) r(request)
    UNION ALL
    SELECT request,'response','response_delivered','finish'
    FROM unnest(ARRAY['open-fork','complete','contradiction','mixed-complete']) r(request)
    UNION ALL
    SELECT request,'aborted-response','response_delivered','abort'
    FROM unnest(ARRAY['aborted','sibling-abort']) r(request)
) roots;

INSERT INTO hiroute.observation_tier2_capture
    (workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,
     begin_sequence,metadata,bundle,state,partial,terminal_sequence,expires_at_ms)
SELECT '{workspace}','{epoch}',request,direction,fork,'producer','producer-epoch',stream,
       1,'unused',decode('','hex'),state,partial,terminal,{expires}
FROM (VALUES
    ('open-fork','response_delivered','other-response','live-stream','open',false,NULL::integer),
    ('lost','request_input','input','loss-stream','finish',true,2),
    ('missing-root','request_input','input','missing-root-stream','finish',false,2),
    ('interrupted','request_input','input','retired-stream','open',false,NULL)
) captures(request,direction,fork,stream,state,partial,terminal);

-- A possible tail is insufficient on an otherwise open stream.
INSERT INTO hiroute.observation_tier2_tail VALUES
    ('{workspace}','{epoch}','conversation_content','producer','producer-epoch','live-stream','"producer_replaced"');

INSERT INTO hiroute.observation_tier2_grant
    (workspace,control_epoch,authorization_id,channel,claim_uid,namespace,service_account,pod_name,pod_uid,grant_digest,revoked)
VALUES ('{workspace}','{epoch}','retired-holder','conversation_content','claim','ns','sa','pod','pod-uid','retired',true);
INSERT INTO hiroute.observation_tier2_binding
    (workspace,control_epoch,authorization_id,channel,process_epoch,producer_id,producer_epoch,stream_id)
VALUES ('{workspace}','{epoch}','retired-holder','conversation_content','process-epoch','producer','producer-epoch','retired-stream');
