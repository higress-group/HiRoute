CREATE TABLE IF NOT EXISTS observation_analysis_reason_stage (
 workspace text NOT NULL,control_epoch text NOT NULL,segment_id text NOT NULL,
 session_id text NOT NULL,plan_id text NOT NULL,
 first_at_ms bigint NOT NULL,last_at_ms bigint NOT NULL,
 first_turn_id text NOT NULL,last_turn_id text NOT NULL,
 first_ordinal numeric(20,0) NOT NULL,last_ordinal numeric(20,0) NOT NULL,
 last_sequence numeric(20,0) NOT NULL,
 first_request_id text,last_request_id text,history text,
 PRIMARY KEY(workspace,control_epoch,segment_id),
 FOREIGN KEY(workspace,control_epoch,segment_id)
 REFERENCES observation_query_quality_owner(workspace,control_epoch,segment_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_analysis_reason_member (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 segment_id text NOT NULL,session_id text NOT NULL,first_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,segment_id),
 FOREIGN KEY(workspace,control_epoch,segment_id)
 REFERENCES observation_analysis_reason_stage(workspace,control_epoch,segment_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_analysis_reason_lookup
 ON observation_analysis_reason_member(workspace,control_epoch,request_id,session_id,first_at_ms DESC,segment_id);
CREATE INDEX IF NOT EXISTS observation_analysis_reason_segment_members
 ON observation_analysis_reason_member(workspace,control_epoch,segment_id,request_id);
CREATE TABLE IF NOT EXISTS observation_analysis_reason_event (
 workspace text NOT NULL,control_epoch text NOT NULL,event_key text NOT NULL,
 digest text NOT NULL,segment_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,event_key),
 FOREIGN KEY(workspace,control_epoch,segment_id)
 REFERENCES observation_analysis_reason_stage(workspace,control_epoch,segment_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_analysis_reason_decision (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 event_key text NOT NULL,session_id text NOT NULL,digest text NOT NULL,
 carrier_bytes bigint NOT NULL CHECK(carrier_bytes>=0),detail text,
 PRIMARY KEY(workspace,control_epoch,request_id,event_key),
 FOREIGN KEY(workspace,control_epoch,request_id)
 REFERENCES observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
