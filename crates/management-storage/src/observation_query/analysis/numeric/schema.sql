-- Fragment for the schema owner's migration transaction (after the PG query tables).
ALTER TABLE observation_query_meta ADD COLUMN IF NOT EXISTS numeric_revision bigint NOT NULL DEFAULT 0 CHECK (numeric_revision >= 0);
CREATE TABLE IF NOT EXISTS observation_query_numeric_version (
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 e bigint NOT NULL CHECK (e > 0), superseded_at bigint CHECK (superseded_at > e),
 projected_ms bigint NOT NULL, body text NOT NULL, metadata text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,e),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request ON DELETE CASCADE
);
CREATE UNIQUE INDEX IF NOT EXISTS observation_query_numeric_current ON observation_query_numeric_version(workspace,control_epoch,request_id) WHERE superseded_at IS NULL;
CREATE INDEX IF NOT EXISTS observation_query_numeric_gc ON observation_query_numeric_version(workspace,control_epoch,superseded_at) WHERE superseded_at IS NOT NULL;
CREATE TABLE IF NOT EXISTS observation_query_numeric_dirty (
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 queue_sequence bigint GENERATED ALWAYS AS IDENTITY,
 queued_ms bigint NOT NULL DEFAULT (floor(extract(epoch FROM clock_timestamp())*1000)::bigint),
 PRIMARY KEY(workspace,control_epoch,request_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_query_numeric_fifo ON observation_query_numeric_dirty(workspace,control_epoch,queued_ms,request_id);
CREATE INDEX IF NOT EXISTS observation_query_numeric_target_fifo ON observation_query_numeric_dirty(workspace,control_epoch,queue_sequence,request_id);
CREATE TABLE IF NOT EXISTS observation_query_numeric_progress (
 workspace text NOT NULL, control_epoch text NOT NULL,
 target_sequence bigint NOT NULL CHECK(target_sequence>0),
 started_ms bigint NOT NULL CHECK(started_ms>=0),
 last_progress_ms bigint NOT NULL CHECK(last_progress_ms>=0),
 running boolean NOT NULL,
 PRIMARY KEY(workspace,control_epoch)
);

CREATE OR REPLACE FUNCTION observation_query_numeric_enqueue() RETURNS trigger
LANGUAGE plpgsql SET search_path FROM CURRENT AS $fn$
BEGIN
 IF TG_OP = 'DELETE' THEN
   INSERT INTO observation_query_numeric_dirty(workspace,control_epoch,request_id)
    SELECT workspace,control_epoch,request_id FROM observation_query_request
    WHERE workspace=OLD.workspace AND control_epoch=OLD.control_epoch AND request_id=OLD.request_id
    ON CONFLICT DO NOTHING;
 ELSE
   INSERT INTO observation_query_numeric_dirty(workspace,control_epoch,request_id)
    VALUES(NEW.workspace,NEW.control_epoch,NEW.request_id) ON CONFLICT DO NOTHING;
 END IF;
 RETURN NULL;
END
$fn$;

-- Seed retained inputs (including content-only tombstones) only on first admission.
DO $install$
BEGIN
 IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid='observation_query_request'::regclass AND tgname='numeric_request_insert') THEN
   CREATE TRIGGER numeric_request_insert AFTER INSERT ON observation_query_request
    FOR EACH ROW EXECUTE FUNCTION observation_query_numeric_enqueue();
   INSERT INTO observation_query_numeric_dirty(workspace,control_epoch,request_id)
    SELECT workspace,control_epoch,request_id FROM observation_query_request ON CONFLICT DO NOTHING;
 END IF;
END
$install$;
CREATE OR REPLACE TRIGGER numeric_request_update AFTER UPDATE OF session_id,turn_id,started_at_ms,finished_at_ms,plan_id,agent_id,traffic_kind,accepted_ordinal,native_model,outcome,receipt_id,valuation,billing,timeline_facts ON observation_query_request
 FOR EACH ROW EXECUTE FUNCTION observation_query_numeric_enqueue();
CREATE OR REPLACE TRIGGER numeric_turn_change AFTER INSERT OR UPDATE OR DELETE ON observation_query_turn_member
 FOR EACH ROW EXECUTE FUNCTION observation_query_numeric_enqueue();
CREATE OR REPLACE FUNCTION observation_query_numeric_session_enqueue() RETURNS trigger
LANGUAGE plpgsql SET search_path FROM CURRENT AS $fn$
BEGIN
 INSERT INTO observation_query_numeric_dirty(workspace,control_epoch,request_id)
 SELECT workspace,control_epoch,request_id FROM observation_query_request
 WHERE workspace=NEW.workspace AND control_epoch=NEW.control_epoch AND session_id=NEW.session_id
 ON CONFLICT DO NOTHING;
 UPDATE observation_query_meta SET revision=revision+1
 WHERE workspace=NEW.workspace AND control_epoch=NEW.control_epoch;
 RETURN NULL;
END
$fn$;
CREATE OR REPLACE TRIGGER numeric_session_attribution AFTER UPDATE OF agent_id ON observation_query_legacy_session
 FOR EACH ROW WHEN (OLD.agent_id IS DISTINCT FROM NEW.agent_id)
 EXECUTE FUNCTION observation_query_numeric_session_enqueue();
