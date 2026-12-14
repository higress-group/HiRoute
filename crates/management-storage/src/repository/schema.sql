CREATE TABLE IF NOT EXISTS {schema}.workspace_revision_heads (
    workspace_id text PRIMARY KEY,
    revision bigint NOT NULL DEFAULT 0 CHECK(revision>=0)
);
CREATE TABLE IF NOT EXISTS {schema}.dependency_revisions (
    workspace_id text NOT NULL REFERENCES {schema}.workspace_revision_heads(workspace_id),
    dependency_key text NOT NULL,
    revision bigint NOT NULL CHECK(revision>=0),
    PRIMARY KEY(workspace_id,dependency_key)
);
CREATE TABLE IF NOT EXISTS {schema}.operations (
    operation_id text PRIMARY KEY,
    workspace_id text NOT NULL REFERENCES {schema}.workspace_revision_heads(workspace_id),
    principal text NOT NULL,
    operation_kind text NOT NULL,
    idempotency_key text NOT NULL,
    request_digest text NOT NULL,
    accepted_change_digest text NOT NULL,
    expected_revisions_json text NOT NULL,
    schema_version integer NOT NULL,
    plan_json text NOT NULL,
    state text NOT NULL,
    generation bigint NOT NULL DEFAULT 0 CHECK(generation>=0),
    steps_json text NOT NULL,
    safe_error_code text,
    finalization_pending boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE(workspace_id,principal,operation_kind,idempotency_key)
);
CREATE INDEX IF NOT EXISTS operation_recovery ON {schema}.operations(workspace_id,state,finalization_pending);
CREATE INDEX IF NOT EXISTS operation_finalization_pending ON {schema}.operations(workspace_id) WHERE finalization_pending;
CREATE TABLE IF NOT EXISTS {schema}.writer_claim (
    workspace_id text PRIMARY KEY REFERENCES {schema}.workspace_revision_heads(workspace_id),
    operation_id text NOT NULL UNIQUE REFERENCES {schema}.operations(operation_id),
    admitted_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE TABLE IF NOT EXISTS {schema}.apply_capabilities (
    capability_digest text PRIMARY KEY,
    workspace_id text NOT NULL,
    principal text NOT NULL,
    operation_kind text NOT NULL,
    accepted_digest text NOT NULL,
    expected_revisions_digest text NOT NULL,
    capability_scope text NOT NULL,
    expires_at bigint NOT NULL,
    revoked boolean NOT NULL DEFAULT false,
    consumed_operation_id text
);
CREATE TABLE IF NOT EXISTS {schema}.workspace_state (
    workspace_id text PRIMARY KEY REFERENCES {schema}.workspace_revision_heads(workspace_id),
    desired_json text NOT NULL,
    target_revision bigint NOT NULL CHECK(target_revision>=0),
    desired_digest text NOT NULL,
    owner_operation_id text,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE TABLE IF NOT EXISTS {schema}.control_effects (
    operation_id text PRIMARY KEY REFERENCES {schema}.operations(operation_id),
    workspace_id text NOT NULL,
    before_json text,
    before_digest text,
    before_owner_operation_id text,
    before_revision bigint NOT NULL CHECK(before_revision>=0),
    after_revision bigint NOT NULL CHECK(after_revision>=0),
    after_digest text NOT NULL,
    staged_json text NOT NULL,
    activated boolean NOT NULL DEFAULT false,
    compensated boolean NOT NULL DEFAULT false
);
CREATE TABLE IF NOT EXISTS {schema}.agent_surface_checks (
    workspace_id text NOT NULL,
    context_id text NOT NULL,
    surface_key text NOT NULL,
    record_json text NOT NULL,
    PRIMARY KEY(workspace_id,context_id,surface_key)
);
CREATE TABLE IF NOT EXISTS {schema}.compute_management_sources (
    workspace_id text NOT NULL,
    source_id text NOT NULL,
    revision bigint NOT NULL CHECK(revision>0),
    lineage_digest text NOT NULL,
    source_json text NOT NULL,
    source_digest text NOT NULL,
    owner_operation_id text NOT NULL,
    preferences_json text NOT NULL DEFAULT '{}',
    network_json text,
    api_links_json text NOT NULL DEFAULT '[]',
    PRIMARY KEY(workspace_id,source_id),
    UNIQUE(workspace_id,lineage_digest)
);
CREATE TABLE IF NOT EXISTS {schema}.compute_management_effects (
    operation_id text PRIMARY KEY REFERENCES {schema}.control_effects(operation_id),
    workspace_id text NOT NULL,
    source_id text NOT NULL,
    before_json text,
    after_json text,
    mutation_json text NOT NULL,
    budget_witness_json text,
    before_owner_operation_id text
);
CREATE TABLE IF NOT EXISTS {schema}.key_budget_definitions (
    workspace_id text NOT NULL,
    budget_id text NOT NULL,
    definition_json text NOT NULL,
    definition_digest text NOT NULL,
    owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,budget_id)
);
CREATE TABLE IF NOT EXISTS {schema}.control_repository_meta (
    singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
    version integer NOT NULL
);
INSERT INTO {schema}.control_repository_meta(singleton,version) VALUES(true,1)
    ON CONFLICT(singleton) DO NOTHING;

CREATE TABLE IF NOT EXISTS {schema}.key_budget_bindings (
    workspace_id text NOT NULL,
    source_id text NOT NULL,
    key_id text NOT NULL,
    budget_id text NOT NULL,
    PRIMARY KEY(workspace_id,source_id,key_id),
    FOREIGN KEY(workspace_id,source_id) REFERENCES {schema}.compute_management_sources(workspace_id,source_id) ON DELETE CASCADE,
    FOREIGN KEY(workspace_id,budget_id) REFERENCES {schema}.key_budget_definitions(workspace_id,budget_id) DEFERRABLE INITIALLY DEFERRED
);
CREATE INDEX IF NOT EXISTS key_budget_source_references ON {schema}.key_budget_bindings(workspace_id,budget_id,source_id);
CREATE TABLE IF NOT EXISTS {schema}.compute_sources (
    workspace_id text NOT NULL,
    source_id text NOT NULL,
    source_json text NOT NULL,
    source_digest text NOT NULL,
    owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,source_id)
);
CREATE TABLE IF NOT EXISTS {schema}.source_bindings (
    workspace_id text NOT NULL,
    binding_id text NOT NULL,
    source_id text NOT NULL,
    binding_json text NOT NULL,
    binding_digest text NOT NULL,
    owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,binding_id)
);
CREATE INDEX IF NOT EXISTS source_bindings_source ON {schema}.source_bindings(workspace_id,source_id);
CREATE TABLE IF NOT EXISTS {schema}.source_inventory_snapshots (
    workspace_id text NOT NULL,
    source_id text NOT NULL,
    inventory_json text NOT NULL,
    inventory_digest text NOT NULL,
    owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,source_id)
);
CREATE TABLE IF NOT EXISTS {schema}.credential_pools (
    workspace_id text NOT NULL,
    pool_id text NOT NULL,
    source_id text NOT NULL,
    pool_json text NOT NULL,
    pool_digest text NOT NULL,
    owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,pool_id)
);
CREATE INDEX IF NOT EXISTS credential_pools_source ON {schema}.credential_pools(workspace_id,source_id);
CREATE TABLE IF NOT EXISTS {schema}.typed_compute_effects (
    workspace_id text NOT NULL,
    operation_id text PRIMARY KEY REFERENCES {schema}.control_effects(operation_id),
    kind text NOT NULL CHECK(kind IN ('source','pool')),
    identity text NOT NULL,
    before_json text,
    after_json text NOT NULL,
    before_owners_json text NOT NULL
);
