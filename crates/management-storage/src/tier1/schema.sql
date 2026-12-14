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
    PRIMARY KEY (stream_id, sequence),
    UNIQUE (stream_id, event_id)
);
CREATE INDEX IF NOT EXISTS tier1_event_request ON tier1_event (request_id, stream_id);

-- Loss evidence has no event or watermark write authority.
CREATE TABLE IF NOT EXISTS tier1_loss_cohort (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    registration_key text NOT NULL,
    claim_uid text NOT NULL,
    registration bytea NOT NULL,
    UNIQUE (workspace, control_epoch, registration_key)
);
CREATE INDEX IF NOT EXISTS tier1_loss_cohort_page
    ON tier1_loss_cohort (workspace, control_epoch, id);
CREATE TABLE IF NOT EXISTS tier1_loss_identity (
    cohort_id bigint NOT NULL REFERENCES tier1_loss_cohort(id),
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    channel text NOT NULL CHECK (channel IN ('execution_fact','run_relation','native_continuation')),
    producer_epoch text NOT NULL,
    producer_id text NOT NULL,
    stream_id text NOT NULL,
    PRIMARY KEY (workspace, control_epoch, channel, producer_epoch),
    UNIQUE (cohort_id, channel)
);
CREATE TABLE IF NOT EXISTS tier1_loss_declaration (
    cohort_id bigint NOT NULL REFERENCES tier1_loss_cohort(id),
    channel text NOT NULL,
    event_id text NOT NULL,
    record bytea NOT NULL,
    PRIMARY KEY (cohort_id, channel, event_id)
);
