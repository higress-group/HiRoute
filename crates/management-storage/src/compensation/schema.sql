-- A deletion page cursor must follow commit order within the served scope.
CREATE TABLE IF NOT EXISTS deletion_compensation_head (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    sequence bigint NOT NULL CHECK (sequence >= 0),
    PRIMARY KEY (workspace, control_epoch)
);

-- One durable operation is also one outbox job until Redis returns a receipt.
CREATE TABLE IF NOT EXISTS deletion_compensation (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    operation_id text NOT NULL CHECK (operation_id ~ '^[0-9a-f]{64}$'),
    session_id text NOT NULL,
    content_only boolean NOT NULL,
    delete_rollups boolean NOT NULL,
    through_ms bigint NOT NULL CHECK (through_ms >= 0),
    accepted_change_digest text NOT NULL,
    sequence bigint NOT NULL CHECK (sequence > 0),
    session_generation bigint NOT NULL CHECK (session_generation > 0),
    barrier_generation text,
    PRIMARY KEY (workspace, control_epoch, operation_id),
    UNIQUE (workspace, control_epoch, sequence),
    UNIQUE (workspace, control_epoch, session_id, session_generation)
);
CREATE INDEX IF NOT EXISTS deletion_compensation_pending
    ON deletion_compensation (workspace, control_epoch, sequence)
    WHERE barrier_generation IS NULL;

CREATE TABLE IF NOT EXISTS deletion_compensation_replica (
    workspace text NOT NULL,
    control_epoch text NOT NULL,
    operation_id text NOT NULL,
    pod_uid text NOT NULL,
    process_epoch text NOT NULL,
    cleared_through bigint CHECK (cleared_through > 0),
    PRIMARY KEY (workspace, control_epoch, operation_id, pod_uid, process_epoch),
    FOREIGN KEY (workspace, control_epoch, operation_id)
        REFERENCES deletion_compensation (workspace, control_epoch, operation_id)
);
CREATE INDEX IF NOT EXISTS deletion_compensation_replica_pending
    ON deletion_compensation_replica (workspace, control_epoch, pod_uid, process_epoch, operation_id)
    WHERE cleared_through IS NULL;
