-- Merge into host-owned analysis/schema.sql, with the migration lock held.
ALTER TABLE observation_query_meta
 ADD COLUMN IF NOT EXISTS relation_revision bigint NOT NULL DEFAULT 0 CHECK (relation_revision>=0);

CREATE TABLE IF NOT EXISTS observation_query_native_edge (
 workspace text NOT NULL, control_epoch text NOT NULL, revision bigint NOT NULL CHECK (revision>0),
 parent_id text NOT NULL, child_id text NOT NULL, active boolean NOT NULL,
 request_id text NOT NULL, observed_ms bigint NOT NULL CHECK (observed_ms>=0),
 observer_id text NOT NULL, sequence text NOT NULL, ingress_ms bigint NOT NULL, proof_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,revision)
);
CREATE INDEX IF NOT EXISTS observation_query_native_parent
 ON observation_query_native_edge(workspace,control_epoch,parent_id,child_id,revision DESC);
CREATE INDEX IF NOT EXISTS observation_query_native_child
 ON observation_query_native_edge(workspace,control_epoch,child_id,parent_id,revision DESC);
CREATE TABLE IF NOT EXISTS observation_query_native_stamp (
 workspace text NOT NULL, control_epoch text NOT NULL, parent_id text NOT NULL, child_id text NOT NULL, body text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,parent_id,child_id)
);
CREATE INDEX IF NOT EXISTS observation_query_native_stamp_child ON observation_query_native_stamp(workspace,control_epoch,child_id);
CREATE TABLE IF NOT EXISTS observation_query_native_state (
 workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL, state text NOT NULL, body text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id)
);
CREATE TABLE IF NOT EXISTS observation_query_native_presence (
 workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL, revision bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id)
);
CREATE TABLE IF NOT EXISTS observation_query_native_root (
 workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL, proof_id text NOT NULL,
 request_id text NOT NULL, observed_ms bigint NOT NULL, revision bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id,proof_id)
);
CREATE INDEX IF NOT EXISTS observation_query_native_root_time
 ON observation_query_native_root(workspace,control_epoch,session_id,observed_ms DESC,proof_id COLLATE "C");
CREATE INDEX IF NOT EXISTS observation_query_native_root_request
 ON observation_query_native_root(workspace,control_epoch,request_id);
CREATE TABLE IF NOT EXISTS observation_query_native_origin (
 workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL, not_before_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id)
);
CREATE TABLE IF NOT EXISTS observation_query_native_cut (
 workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL, through_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id)
);
CREATE TABLE IF NOT EXISTS observation_query_native_expiry (
 workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL, through_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id)
);
CREATE TABLE IF NOT EXISTS observation_query_native_event (
 workspace text NOT NULL, control_epoch text NOT NULL, event_id text NOT NULL, body text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,event_id)
);
CREATE TABLE IF NOT EXISTS observation_query_native_event_member (
 workspace text NOT NULL, control_epoch text NOT NULL, event_id text NOT NULL, session_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id,event_id),
 FOREIGN KEY(workspace,control_epoch,event_id) REFERENCES observation_query_native_event ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_query_native_event_reverse ON observation_query_native_event_member(workspace,control_epoch,event_id);
CREATE TABLE IF NOT EXISTS observation_query_native_ready (
 workspace text NOT NULL,control_epoch text NOT NULL,ready boolean NOT NULL,
 PRIMARY KEY(workspace,control_epoch)
);
CREATE TABLE IF NOT EXISTS observation_query_native_applied (
 position bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
 workspace text NOT NULL,control_epoch text NOT NULL,event_id text NOT NULL,digest text NOT NULL,
 stream_id bigint NOT NULL,sequence numeric(20,0) NOT NULL,
 PRIMARY KEY(workspace,control_epoch,event_id)
);
-- Historical journals have no cross-stream delivery ordinal. Preserve them and
-- require a separately verified backfill rather than manufacturing R history.
INSERT INTO observation_query_native_ready(workspace,control_epoch,ready)
 SELECT DISTINCT s.workspace,s.control_epoch,false FROM tier1_stream s
 JOIN tier1_event e ON e.stream_id=s.id
 WHERE s.stream=3 AND e.sequence<=s.through_sequence AND octet_length(e.record)>0
 AND NOT EXISTS(SELECT 1 FROM observation_query_native_applied a
   WHERE a.workspace=s.workspace AND a.control_epoch=s.control_epoch AND a.event_id=e.event_id)
 ON CONFLICT(workspace,control_epoch) DO UPDATE SET ready=false;
