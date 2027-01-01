INSERT INTO hiroute.observation_query_legacy_session
    (workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,
     facts_completeness,content_completeness)
SELECT '{workspace}','{epoch}',session,'','agent_supplied',{old},{shorten},'complete','unknown'
FROM unnest(ARRAY['mixed-age','old-disabled','old-missing','explicit-delete']) s(session);

INSERT INTO hiroute.observation_query_request
    (workspace,control_epoch,session_id,request_id,turn_id,started_at_ms,updated_at_ms,
     finished_at_ms,outcome,facts_completeness,content_completeness,summary,content_capture_enabled)
SELECT '{workspace}','{epoch}',session,request,'turn-'||request,started,started,
       started,'accepted','complete','complete',jsonb_build_object('attempted_model_count',1)::text,enabled
FROM (VALUES
    ('mixed-age','cutoff',{old},true),
    ('mixed-age','content-deadline',{original_start},true),
    ('mixed-age','capture-deadline',{original_start},true),
    ('mixed-age','live-sibling',{recent},true),
    ('old-disabled','old-disabled',{old},false),
    ('old-missing','old-missing',{old},true),
    ('explicit-delete','explicit-delete',{old},true)
) cases(session,request,started,enabled);

INSERT INTO hiroute.observation_query_transcript
    (workspace,control_epoch,request_id,transcript_root,root,occurred_at_ms)
SELECT r.workspace,r.control_epoch,r.request_id,r.request_id||'-'||fork,
       jsonb_build_object('transcript_root',r.request_id||'-'||fork,'request_id',r.request_id,
           'fork_id',fork,'direction',direction,'state','finish')::text,r.started_at_ms
FROM hiroute.observation_query_request r
CROSS JOIN (VALUES ('input','request_input'),('response','response_delivered')) forks(fork,direction)
WHERE (r.workspace,r.control_epoch)=('{workspace}','{epoch}')
  AND r.request_id NOT IN ('old-disabled','old-missing','explicit-delete');

INSERT INTO hiroute.observation_tier2_capture
    (workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,
     begin_sequence,metadata,bundle,state,terminal_sequence,expires_at_ms)
VALUES ('{workspace}','{epoch}','capture-deadline','request_input','input',
        'producer','producer-epoch','deadline-stream',1,'unused',''::bytea,'finish',2,{deadline});

INSERT INTO hiroute.observation_query_tombstone
    (workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms)
VALUES ('{workspace}','{epoch}','explicit-delete','explicit-delete',true,false,{shorten});

WITH stream AS (
    INSERT INTO hiroute.tier1_stream (workspace,control_epoch,producer_epoch,stream,through_sequence)
    VALUES ('{workspace}','{epoch}','expiry-producer',1,1) RETURNING id
)
INSERT INTO hiroute.observation_query_fact (workspace,control_epoch,request_id,stream_id,sequence,safe_fact)
SELECT '{workspace}','{epoch}','cutoff',id,1,
       '{{"event_id":"event-cutoff","sequence":1,"original_digest":"opaque","event_kind":"request_finished",
         "input_tokens":42,"outcome":"accepted","sensitive_fields_deleted":false}}'
FROM stream;
