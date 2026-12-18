CREATE TABLE IF NOT EXISTS observation_tier2_version(singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),version integer NOT NULL);
ALTER TABLE observation_tier2_version DROP CONSTRAINT IF EXISTS observation_tier2_version_version_check;
INSERT INTO observation_tier2_version(singleton,version) VALUES(true,2) ON CONFLICT (singleton)
 DO UPDATE SET version=excluded.version WHERE observation_tier2_version.version=1;
ALTER TABLE observation_tier2_version ADD CONSTRAINT observation_tier2_version_version_check CHECK(version=2);
CREATE TABLE IF NOT EXISTS observation_tier2_stream (
 workspace text NOT NULL,control_epoch text NOT NULL,channel text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,
 contiguous numeric(20,0) NOT NULL DEFAULT 0,accounted numeric(20,0) NOT NULL DEFAULT 0,received numeric(20,0) NOT NULL DEFAULT 0,
 PRIMARY KEY(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id),CHECK(contiguous>=0 AND accounted>=contiguous AND received>=0)
);
CREATE TABLE IF NOT EXISTS observation_tier2_event (
 workspace text NOT NULL,control_epoch text NOT NULL,channel text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,
 sequence numeric(20,0) NOT NULL,event_id text NOT NULL,digest text NOT NULL,bundle bytea NOT NULL,request_id text,session_id text,feedback text NOT NULL,data_record boolean NOT NULL,
 PRIMARY KEY(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,sequence),UNIQUE(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,event_id)
);
-- The v1 table is the input to incremental receipt compaction. Its request
-- locator was never used for admission, replay, loss checks or erasure.
DROP INDEX IF EXISTS observation_tier2_event_request;
CREATE OR REPLACE FUNCTION observation_tier2_legacy_receipts_read_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 RAISE EXCEPTION 'Tier2 v1 receipt writes are closed' USING ERRCODE='55000';
END $$;
DROP TRIGGER IF EXISTS observation_tier2_legacy_receipts_read_only ON observation_tier2_event;
CREATE TRIGGER observation_tier2_legacy_receipts_read_only BEFORE INSERT OR UPDATE ON observation_tier2_event
 FOR EACH STATEMENT EXECUTE FUNCTION observation_tier2_legacy_receipts_read_only();
CREATE TABLE IF NOT EXISTS observation_tier2_receipt_stream (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 workspace text NOT NULL,control_epoch text NOT NULL,channel text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,
 UNIQUE(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
);
CREATE TABLE IF NOT EXISTS observation_tier2_receipt (
 receipt_stream_id bigint NOT NULL REFERENCES observation_tier2_receipt_stream(id),
 sequence numeric(20,0) NOT NULL CHECK(sequence BETWEEN 1 AND 18446744073709551615),
 event_id text NOT NULL,digest bytea NOT NULL CHECK(octet_length(digest)=32),bundle bytea NOT NULL,
 contiguous numeric(20,0) NOT NULL CHECK(contiguous BETWEEN 0 AND sequence),
 content_ack text,data_record boolean NOT NULL,
 PRIMARY KEY(receipt_stream_id,sequence),UNIQUE(receipt_stream_id,event_id)
);
CREATE INDEX IF NOT EXISTS observation_tier2_receipt_data_sequence
 ON observation_tier2_receipt(receipt_stream_id,sequence) WHERE data_record;
CREATE TABLE IF NOT EXISTS observation_tier2_receipt_compaction (
 workspace text NOT NULL,control_epoch text NOT NULL,
 channel text NOT NULL DEFAULT '',producer_id text NOT NULL DEFAULT '',
 producer_epoch text NOT NULL DEFAULT '',stream_id text NOT NULL DEFAULT '',
 sequence numeric(20,0) NOT NULL DEFAULT 0,
 moved bigint NOT NULL DEFAULT 0 CHECK(moved>=0),
 drained boolean NOT NULL DEFAULT false,
 PRIMARY KEY(workspace,control_epoch)
);
CREATE TABLE IF NOT EXISTS observation_tier2_capacity_rejection (
 workspace text NOT NULL,control_epoch text NOT NULL,channel text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,
 sequence numeric(20,0) NOT NULL CHECK(sequence>0),
 PRIMARY KEY(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,sequence),
 FOREIGN KEY(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
 REFERENCES observation_tier2_stream(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_tier2_gap (
 workspace text NOT NULL,control_epoch text NOT NULL,channel text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,
 first_sequence numeric(20,0) NOT NULL,last_sequence numeric(20,0) NOT NULL,known_loss boolean NOT NULL,session_id text,reason text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,first_sequence),CHECK(first_sequence>0 AND last_sequence>=first_sequence)
);
CREATE TABLE IF NOT EXISTS observation_tier2_capture (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,direction text NOT NULL,fork_id text NOT NULL,
 producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,begin_sequence numeric(20,0) NOT NULL,
 metadata text NOT NULL,bundle bytea NOT NULL,next_chunk bigint NOT NULL DEFAULT 0,state text NOT NULL DEFAULT 'open',partial boolean NOT NULL DEFAULT false,
 active_content text,terminal_sequence numeric(20,0),expires_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,direction,fork_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_tier2_capture_stream ON observation_tier2_capture(workspace,control_epoch,producer_id,producer_epoch,stream_id,state);
-- SQL NULL identifies captures written before Begin anchors were projected.
ALTER TABLE observation_tier2_capture ADD COLUMN IF NOT EXISTS input_anchor jsonb;
CREATE TABLE IF NOT EXISTS observation_tier2_part (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,metadata text NOT NULL,
 byte_count bigint NOT NULL DEFAULT 0,body_sha256 text,published boolean NOT NULL DEFAULT false,expires_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_tier2_part_expiry ON observation_tier2_part(workspace,control_epoch,expires_at_ms,request_id);
CREATE UNIQUE INDEX IF NOT EXISTS observation_tier2_part_coordinates ON observation_tier2_part(workspace,control_epoch,request_id,(metadata::jsonb->>'direction'),(metadata::jsonb->>'fork_id'),(metadata::jsonb->>'message_ordinal'),(metadata::jsonb->>'part_ordinal'));
CREATE INDEX IF NOT EXISTS observation_tier2_part_input_occurrence
 ON observation_tier2_part(workspace,control_epoch,(metadata::jsonb->>'message_instance_id'))
 WHERE metadata::jsonb->>'direction'='request_input' AND metadata::jsonb->>'message_role'='user';
CREATE TABLE IF NOT EXISTS observation_tier2_tail (
 workspace text NOT NULL,control_epoch text NOT NULL,channel text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,cause text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
);
CREATE TABLE IF NOT EXISTS observation_tier2_chunk (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,ordinal bigint NOT NULL,body bytea NOT NULL,sha256 text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id,ordinal),
 FOREIGN KEY(workspace,control_epoch,request_id,content_id) REFERENCES observation_tier2_part(workspace,control_epoch,request_id,content_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_tier2_usage (
 workspace text NOT NULL,control_epoch text NOT NULL,retained_bytes bigint NOT NULL DEFAULT 0 CHECK(retained_bytes>=0),
 PRIMARY KEY(workspace,control_epoch)
);
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS policy_revision bigint NOT NULL DEFAULT 0 CHECK(policy_revision>=0);
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS capacity_bytes bigint NOT NULL DEFAULT 536870912 CHECK(capacity_bytes BETWEEN 1048576 AND 1099511627776);
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS retention_days integer NOT NULL DEFAULT 7 CHECK(retention_days BETWEEN 1 AND 7);
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS expired_before_ms bigint NOT NULL DEFAULT -1 CHECK(expired_before_ms>=-1);
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS rejected_captures bigint NOT NULL DEFAULT 0 CHECK(rejected_captures>=0);
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS last_rejected_at_ms bigint;
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS last_rejected_bytes bigint;
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS last_cleanup_at_ms bigint;
ALTER TABLE observation_tier2_usage ADD COLUMN IF NOT EXISTS last_cleanup_bytes bigint NOT NULL DEFAULT 0 CHECK(last_cleanup_bytes>=0);
CREATE OR REPLACE FUNCTION observation_tier2_account_bytes() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE ws text; epoch text; delta bigint; changed bigint; limit_bytes bigint;
BEGIN
 IF TG_OP='INSERT' THEN ws:=NEW.workspace;epoch:=NEW.control_epoch;delta:=octet_length(NEW.body);
 ELSE ws:=OLD.workspace;epoch:=OLD.control_epoch;delta:=-octet_length(OLD.body);END IF;
 IF TG_OP='INSERT' THEN
  -- The upsert locks the shared workspace/epoch counter. Its predicate is
  -- rechecked after a concurrent writer commits, for both staged chunks and wire
  -- captures. Existing over-limit rows can still shrink through DELETE.
  EXECUTE format('INSERT INTO %I.observation_tier2_usage(workspace,control_epoch) VALUES($1,$2) ON CONFLICT DO NOTHING',TG_TABLE_SCHEMA) USING ws,epoch;
  EXECUTE format('SELECT capacity_bytes FROM %I.observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE',TG_TABLE_SCHEMA) INTO limit_bytes USING ws,epoch;
  IF delta>limit_bytes THEN
   RAISE EXCEPTION 'Tier2 retained byte capacity exceeded' USING ERRCODE='23514',CONSTRAINT='observation_tier2_retained_capacity';
  END IF;
  EXECUTE format('UPDATE %I.observation_tier2_usage SET retained_bytes=retained_bytes+$3 WHERE workspace=$1 AND control_epoch=$2 AND retained_bytes<=capacity_bytes-$3',TG_TABLE_SCHEMA) USING ws,epoch,delta;
  GET DIAGNOSTICS changed=ROW_COUNT;
  IF changed<>1 THEN
   RAISE EXCEPTION 'Tier2 retained byte capacity exceeded' USING ERRCODE='23514',CONSTRAINT='observation_tier2_retained_capacity';
  END IF;
 ELSE
  EXECUTE format('UPDATE %I.observation_tier2_usage SET retained_bytes=retained_bytes+$3 WHERE workspace=$1 AND control_epoch=$2',TG_TABLE_SCHEMA) USING ws,epoch,delta;
  GET DIAGNOSTICS changed=ROW_COUNT;
  IF changed<>1 THEN RAISE EXCEPTION 'missing Tier2 byte accounting';END IF;
 END IF;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS observation_tier2_chunk_bytes ON observation_tier2_chunk;
CREATE TRIGGER observation_tier2_chunk_bytes AFTER INSERT OR DELETE ON observation_tier2_chunk FOR EACH ROW EXECUTE FUNCTION observation_tier2_account_bytes();
CREATE TABLE IF NOT EXISTS observation_tier2_integrity (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,body_sha256 text NOT NULL,source_bundle bytea NOT NULL,key_epoch numeric(20,0) NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id),
 FOREIGN KEY(workspace,control_epoch,request_id,content_id) REFERENCES observation_query_content(workspace,control_epoch,request_id,content_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_tier2_live_chunk (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,ordinal bigint NOT NULL,sha256 text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id,ordinal),
 FOREIGN KEY(workspace,control_epoch,request_id,content_id,ordinal) REFERENCES observation_query_content_chunk(workspace,control_epoch,request_id,content_id,ordinal) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_tier2_context_owner (
 workspace text NOT NULL,control_epoch text NOT NULL,session_id text NOT NULL,request_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_tier2_lifecycle (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,event_id text NOT NULL,envelope text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,producer_id,producer_epoch,stream_id,event_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_tier2_revoked (
 workspace text NOT NULL,control_epoch text NOT NULL,authorization_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,authorization_id)
);
CREATE TABLE IF NOT EXISTS observation_tier2_grant (
 workspace text NOT NULL,control_epoch text NOT NULL,authorization_id text NOT NULL,channel text NOT NULL,
 claim_uid text NOT NULL,namespace text NOT NULL,service_account text NOT NULL,pod_name text NOT NULL,pod_uid text NOT NULL,grant_digest text NOT NULL,revoked boolean NOT NULL DEFAULT false,
 PRIMARY KEY(workspace,control_epoch,authorization_id,channel)
);
CREATE UNIQUE INDEX IF NOT EXISTS observation_tier2_grant_volume ON observation_tier2_grant(workspace,control_epoch,claim_uid,channel) WHERE NOT revoked;
CREATE UNIQUE INDEX IF NOT EXISTS observation_tier2_grant_holder ON observation_tier2_grant(workspace,control_epoch,namespace,pod_name,pod_uid,channel) WHERE NOT revoked;
CREATE TABLE IF NOT EXISTS observation_tier2_binding (
 workspace text NOT NULL,control_epoch text NOT NULL,authorization_id text NOT NULL,channel text NOT NULL,process_epoch text NOT NULL,
 producer_id text NOT NULL,producer_epoch text NOT NULL,stream_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,authorization_id,channel),
 UNIQUE(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id),
 FOREIGN KEY(workspace,control_epoch,authorization_id,channel) REFERENCES observation_tier2_grant(workspace,control_epoch,authorization_id,channel)
);
