-- Shadow observations never participate in financial totals or quota mutations.
CREATE TABLE IF NOT EXISTS billing_shadow_receipt (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    attempt_id text NOT NULL,
    kind text NOT NULL CHECK(kind IN ('intent','usage','unsent','unknown')),
    request_id text NOT NULL,
    session_id text,
    occurred_at_ms bigint NOT NULL,
    digest bytea NOT NULL CHECK(octet_length(digest)=32),
    payload bytea NOT NULL,
    stream_id text NOT NULL,
    PRIMARY KEY(workspace,control_epoch,attempt_id,kind)
);
CREATE INDEX IF NOT EXISTS billing_shadow_receipt_request
    ON billing_shadow_receipt(workspace,control_epoch,request_id);
CREATE INDEX IF NOT EXISTS billing_shadow_receipt_session
    ON billing_shadow_receipt(workspace,control_epoch,session_id,occurred_at_ms);
CREATE TABLE IF NOT EXISTS billing_shadow_attempt (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    attempt_id text NOT NULL,
    request_id text NOT NULL,
    state text NOT NULL,
    valuation text,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(workspace,control_epoch,attempt_id)
);
CREATE INDEX IF NOT EXISTS billing_shadow_attempt_pending
    ON billing_shadow_attempt(workspace,updated_at,control_epoch,attempt_id)
    WHERE state NOT IN ('valued','unsent');
CREATE INDEX IF NOT EXISTS billing_shadow_attempt_request
    ON billing_shadow_attempt(workspace,control_epoch,request_id);
CREATE TABLE IF NOT EXISTS billing_shadow_quarantine (
    workspace text NOT NULL,
    stream_id text NOT NULL,
    digest bytea NOT NULL CHECK(octet_length(digest)=32),
    reason text NOT NULL,
    PRIMARY KEY(workspace,stream_id,digest)
);
