CREATE TABLE IF NOT EXISTS {schema}.plan_versions (
    workspace_id text NOT NULL, plan_id text NOT NULL,
    content_revision bigint NOT NULL CHECK(content_revision>0), content_digest text NOT NULL,
    version_json text NOT NULL, state text NOT NULL CHECK(state IN ('prepared','published')),
    owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,plan_id,content_revision)
);
CREATE TABLE IF NOT EXISTS {schema}.plan_heads (
    workspace_id text NOT NULL, plan_id text NOT NULL,
    head_revision bigint NOT NULL CHECK(head_revision>0), head_json text NOT NULL,
    PRIMARY KEY(workspace_id,plan_id)
);
CREATE TABLE IF NOT EXISTS {schema}.plan_drafts (
    workspace_id text NOT NULL, draft_id text NOT NULL,
    revision bigint NOT NULL CHECK(revision>0), draft_json text NOT NULL,
    PRIMARY KEY(workspace_id,draft_id)
);
CREATE TABLE IF NOT EXISTS {schema}.plan_version_holds (
    workspace_id text NOT NULL, owner_key text NOT NULL, plan_id text NOT NULL,
    content_revision bigint NOT NULL CHECK(content_revision>0), content_digest text NOT NULL,
    expires_at bigint NOT NULL, confirmed_owner boolean NOT NULL,
    PRIMARY KEY(workspace_id,owner_key)
);
CREATE TABLE IF NOT EXISTS {schema}.plan_version_recovery (
    workspace_id text PRIMARY KEY, ready boolean NOT NULL
);
CREATE TABLE IF NOT EXISTS {schema}.source_price_overrides (
    workspace_id text NOT NULL, target_digest text NOT NULL, source_id text NOT NULL,
    revision bigint NOT NULL CHECK(revision>0), override_json text NOT NULL,
    override_digest text NOT NULL, owner_operation_id text NOT NULL,
    PRIMARY KEY(workspace_id,target_digest)
);
CREATE TABLE IF NOT EXISTS {schema}.source_price_effects (
    operation_id text PRIMARY KEY REFERENCES {schema}.control_effects(operation_id),
    workspace_id text NOT NULL, before_owner_operation_id text
);
CREATE INDEX IF NOT EXISTS plan_version_hold_references ON {schema}.plan_version_holds(workspace_id,plan_id,content_revision);
CREATE INDEX IF NOT EXISTS prepared_plan_versions ON {schema}.plan_versions(workspace_id,plan_id,content_revision) WHERE state='prepared';

CREATE INDEX IF NOT EXISTS prepared_plan_version_lookup ON {schema}.plan_versions(workspace_id,plan_id,content_revision) WHERE state='prepared';
