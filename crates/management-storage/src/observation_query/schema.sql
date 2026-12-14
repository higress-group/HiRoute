CREATE TABLE IF NOT EXISTS observation_query_version(singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),version integer NOT NULL);
INSERT INTO observation_query_version(singleton,version) VALUES(true,1) ON CONFLICT DO NOTHING;
CREATE TABLE IF NOT EXISTS observation_query_authority (
 workspace text NOT NULL, control_epoch text NOT NULL, fingerprint text NOT NULL,
 PRIMARY KEY(workspace,control_epoch)
);
CREATE TABLE IF NOT EXISTS observation_query_meta (
 workspace text NOT NULL, control_epoch text NOT NULL,
 revision bigint NOT NULL DEFAULT 0, visibility bigint NOT NULL DEFAULT 0, quality_revision bigint NOT NULL DEFAULT 0,
 PRIMARY KEY(workspace,control_epoch)
);
CREATE TABLE IF NOT EXISTS observation_query_request (
 id bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 session_id text NOT NULL, turn_id text NOT NULL,receipt_id text,receipt text,facts_completeness text NOT NULL,content_completeness text NOT NULL DEFAULT 'unknown', started_at_ms bigint NOT NULL, updated_at_ms bigint NOT NULL,
 plan_id text, plan_revision bigint, finished_at_ms bigint, accepted_ordinal integer, outcome text, native_model text, agent_id text NOT NULL DEFAULT '',
 summary text NOT NULL, valuation text, billing text, quality text, timeline_facts text,
 traffic_kind text NOT NULL DEFAULT 'unknown', correlation text NOT NULL DEFAULT 'unproven', session_scope text NOT NULL DEFAULT 'request_scoped',
 PRIMARY KEY(workspace,control_epoch,request_id)
);
-- NULL preserves the meaning of pre-marker execution facts and projections.
ALTER TABLE observation_query_request ADD COLUMN IF NOT EXISTS content_capture_enabled boolean;
CREATE INDEX IF NOT EXISTS observation_query_time ON observation_query_request(workspace,control_epoch,started_at_ms,request_id);
CREATE INDEX IF NOT EXISTS observation_query_session ON observation_query_request(workspace,control_epoch,session_id,started_at_ms,request_id);
CREATE INDEX IF NOT EXISTS observation_query_plan ON observation_query_request(workspace,control_epoch,plan_id,started_at_ms);
CREATE TABLE IF NOT EXISTS observation_query_fact (
 id bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 stream_id bigint NOT NULL, sequence numeric(20,0) NOT NULL,
 safe_fact text NOT NULL,
 PRIMARY KEY(stream_id,sequence)
);
CREATE INDEX IF NOT EXISTS observation_query_fact_request ON observation_query_fact(workspace,control_epoch,request_id,id);
CREATE TABLE IF NOT EXISTS observation_query_relation (
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 body text NOT NULL, scope_digest text NOT NULL, run_id text NOT NULL,
 conflicted boolean NOT NULL DEFAULT false,
 PRIMARY KEY(workspace,control_epoch,request_id)
);
CREATE INDEX IF NOT EXISTS observation_query_run ON observation_query_relation(workspace,control_epoch,run_id,request_id) WHERE NOT conflicted;
CREATE TABLE IF NOT EXISTS observation_query_content (
 id bigint GENERATED ALWAYS AS IDENTITY UNIQUE, catalog text,legacy_message text,
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 content_id text NOT NULL, page text NOT NULL, expires_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id)
);
CREATE INDEX IF NOT EXISTS observation_query_content_expiry ON observation_query_content(workspace,control_epoch,expires_at_ms,request_id);
CREATE TABLE IF NOT EXISTS observation_query_tombstone (
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 session_id text NOT NULL, content_only boolean NOT NULL, delete_rollups boolean NOT NULL,
 deleted_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id)
);
CREATE INDEX IF NOT EXISTS observation_query_tombstone_session ON observation_query_tombstone(workspace,control_epoch,session_id);
ALTER TABLE tier1_event ADD COLUMN IF NOT EXISTS retired_digest bytea;

CREATE TABLE IF NOT EXISTS observation_query_archive (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 workspace text NOT NULL,control_epoch text NOT NULL,session_id text NOT NULL,
 day bigint NOT NULL,plan_id text,aggregate text NOT NULL
);
CREATE INDEX IF NOT EXISTS observation_query_archive_scope ON observation_query_archive(workspace,control_epoch,day,plan_id);
CREATE INDEX IF NOT EXISTS observation_query_archive_session ON observation_query_archive(workspace,control_epoch,session_id);
CREATE TABLE IF NOT EXISTS observation_query_session_tombstone (
 workspace text NOT NULL,control_epoch text NOT NULL,session_id text NOT NULL,
 content_only boolean NOT NULL,delete_rollups boolean NOT NULL,deleted_at_ms bigint NOT NULL,through_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id)
);
CREATE TABLE IF NOT EXISTS observation_query_content_chunk (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,
 ordinal bigint NOT NULL,start_byte bigint NOT NULL,body text NOT NULL,
 search_start bigint NOT NULL,folded text NOT NULL,offsets bytea NOT NULL,grams text[] NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id,ordinal),
 FOREIGN KEY(workspace,control_epoch,request_id,content_id) REFERENCES observation_query_content ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_query_content_anchor ON observation_query_content_chunk(workspace,control_epoch,request_id,content_id,start_byte);
CREATE TABLE IF NOT EXISTS observation_query_content_tombstone (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id)
);
CREATE TABLE IF NOT EXISTS observation_query_attempt_model (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,model text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,model)
);
CREATE INDEX IF NOT EXISTS observation_query_attempt_model_name ON observation_query_attempt_model(workspace,control_epoch,model,request_id);
CREATE TABLE IF NOT EXISTS observation_query_quality_member (
 workspace text NOT NULL,control_epoch text NOT NULL,segment_id text NOT NULL,request_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,segment_id,request_id)
);
CREATE TABLE IF NOT EXISTS observation_query_quality_owner (
 workspace text NOT NULL,control_epoch text NOT NULL,segment_id text NOT NULL,
 first_request_id text,first_turn_ordinal numeric(20,0) NOT NULL,execution_witness text,
 session_id text NOT NULL,plan_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,segment_id)
);
CREATE INDEX IF NOT EXISTS observation_query_quality_first_request ON observation_query_quality_owner(workspace,control_epoch,first_request_id,segment_id);

CREATE TABLE IF NOT EXISTS observation_query_transcript (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 transcript_root text NOT NULL,root text NOT NULL,parent_root text,occurred_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,transcript_root)
);
CREATE INDEX IF NOT EXISTS observation_query_transcript_request ON observation_query_transcript(workspace,control_epoch,request_id);

CREATE INDEX IF NOT EXISTS observation_query_content_lookup ON observation_query_content_chunk USING gin(grams);

CREATE TABLE IF NOT EXISTS observation_query_turn_member(workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,state text NOT NULL,PRIMARY KEY(workspace,control_epoch,request_id));
CREATE INDEX IF NOT EXISTS observation_query_content_directory ON observation_query_content(workspace,control_epoch,id);
CREATE INDEX IF NOT EXISTS observation_query_request_watermark ON observation_query_request(workspace,control_epoch,id);
CREATE INDEX IF NOT EXISTS observation_query_quality_plan ON observation_query_quality_owner(workspace,control_epoch,plan_id,segment_id);
CREATE INDEX IF NOT EXISTS observation_query_session_activity ON observation_query_request(workspace,control_epoch,session_id,updated_at_ms DESC);

CREATE UNIQUE INDEX IF NOT EXISTS observation_query_receipt ON observation_query_request(workspace,control_epoch,receipt_id) WHERE receipt_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS observation_query_turn ON observation_query_request(workspace,control_epoch,session_id,turn_id,started_at_ms,request_id);
CREATE INDEX IF NOT EXISTS observation_query_session_facts ON observation_query_request(workspace,control_epoch,session_id,facts_completeness);
CREATE INDEX IF NOT EXISTS observation_query_session_content ON observation_query_request(workspace,control_epoch,session_id,content_completeness);
CREATE TABLE IF NOT EXISTS observation_query_legacy_session(workspace text NOT NULL,control_epoch text NOT NULL,session_id text NOT NULL,agent_id text NOT NULL,correlation text NOT NULL,started_at_ms bigint NOT NULL,updated_at_ms bigint NOT NULL,facts_completeness text NOT NULL,content_completeness text NOT NULL,tombstone_reason text,PRIMARY KEY(workspace,control_epoch,session_id));
CREATE INDEX IF NOT EXISTS observation_query_legacy_session_time ON observation_query_legacy_session(workspace,control_epoch,updated_at_ms DESC,session_id);

CREATE INDEX IF NOT EXISTS observation_query_quality_session ON observation_query_quality_owner(workspace,control_epoch,session_id);
CREATE TABLE IF NOT EXISTS observation_query_execution_delivery (
 position bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
 workspace text NOT NULL,control_epoch text NOT NULL,producer_epoch text NOT NULL,
 sequence numeric(20,0) NOT NULL,stream_id bigint NOT NULL,event_id text NOT NULL,digest bytea NOT NULL,
 PRIMARY KEY(workspace,control_epoch,producer_epoch,sequence)
);
CREATE TABLE IF NOT EXISTS observation_query_delete_job (
 workspace text NOT NULL,control_epoch text NOT NULL,change_digest text NOT NULL,outcome text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,change_digest)
);
