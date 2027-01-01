-- Expiry reserves individual capture identities until the request itself
-- retires. These rows carry neither payloads nor a request deletion fence.
CREATE TABLE IF NOT EXISTS observation_capture_expired_wire (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    request_id text NOT NULL,
    attempt_ordinal bigint NOT NULL,
    capture_id text NOT NULL,
    PRIMARY KEY (workspace,control_epoch,request_id,attempt_ordinal),
    UNIQUE (workspace,control_epoch,capture_id),
    FOREIGN KEY (workspace,control_epoch,request_id)
        REFERENCES observation_query_request ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS observation_capture_expired_fork (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    request_id text NOT NULL,
    direction text NOT NULL,
    fork_id text NOT NULL,
    PRIMARY KEY (workspace,control_epoch,request_id,direction,fork_id),
    FOREIGN KEY (workspace,control_epoch,request_id)
        REFERENCES observation_query_request ON DELETE CASCADE
);

-- Treat a fresh Begin at a retired coordinate as a duplicate. The receiver
-- already handles a zero-row insert as a permanent rejection. Previously
-- recorded sequence ACKs are independent of whether the capture still exists.
CREATE OR REPLACE FUNCTION observation_capture_guard_begin() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE retired boolean;
BEGIN
    EXECUTE format('SELECT EXISTS(
        SELECT 1 FROM %I.observation_capture_expired_fork
        WHERE (workspace,control_epoch,request_id,direction,fork_id)=($1,$2,$3,$4,$5)
    )', TG_TABLE_SCHEMA) INTO retired
    USING NEW.workspace,NEW.control_epoch,NEW.request_id,NEW.direction,NEW.fork_id;
    IF retired THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS observation_capture_guard_begin ON observation_tier2_capture;
CREATE TRIGGER observation_capture_guard_begin BEFORE INSERT ON observation_tier2_capture
    FOR EACH ROW EXECUTE FUNCTION observation_capture_guard_begin();

CREATE INDEX IF NOT EXISTS observation_capture_fork_expiry
    ON observation_tier2_capture(workspace,control_epoch,expires_at_ms,request_id);
