CREATE TABLE IF NOT EXISTS {schema}.decision_services (
    workspace_id text NOT NULL,
    service_id text NOT NULL,
    revision bigint NOT NULL CHECK(revision>0),
    service_json text NOT NULL,
    service_digest text NOT NULL,
    owner_operation_id text,
    PRIMARY KEY(workspace_id,service_id,revision)
);
CREATE TABLE IF NOT EXISTS {schema}.decision_service_heads (
    workspace_id text NOT NULL,
    service_id text NOT NULL,
    revision bigint NOT NULL CHECK(revision>0),
    deleted boolean NOT NULL DEFAULT false,
    owner_operation_id text,
    PRIMARY KEY(workspace_id,service_id)
);
CREATE TABLE IF NOT EXISTS {schema}.decision_source_effects (
    workspace_id text NOT NULL,
    operation_id text NOT NULL REFERENCES {schema}.control_effects(operation_id),
    source_id text NOT NULL,
    before_json text NOT NULL,
    after_json text NOT NULL,
    before_owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,operation_id,source_id)
);
