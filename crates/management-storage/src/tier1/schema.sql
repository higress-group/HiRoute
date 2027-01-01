CREATE TABLE IF NOT EXISTS tier1_stream (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    producer_epoch text NOT NULL,
    stream integer NOT NULL CHECK (stream IN (1, 2, 3)),
    through_sequence numeric(20,0) NOT NULL DEFAULT 0 CHECK (through_sequence >= 0),
    UNIQUE (workspace, control_epoch, producer_epoch, stream)
);
CREATE TABLE IF NOT EXISTS tier1_event (
    stream_id bigint NOT NULL REFERENCES tier1_stream(id),
    sequence numeric(20,0) NOT NULL CHECK (sequence > 0),
    event_id text NOT NULL,
    request_id text NOT NULL,
    record bytea NOT NULL,
    workspace text,
    control_epoch text,
    stream integer,
    PRIMARY KEY (stream_id, sequence),
    UNIQUE (stream_id, event_id)
);
CREATE INDEX IF NOT EXISTS tier1_event_request ON tier1_event (request_id, stream_id);
CREATE UNIQUE INDEX IF NOT EXISTS tier1_event_direct_idempotency
    ON tier1_event (workspace, control_epoch, stream, event_id)
    WHERE workspace IS NOT NULL;
