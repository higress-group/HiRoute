CREATE TABLE IF NOT EXISTS {schema}.enterprise_workspaces (
    workspace_id text PRIMARY KEY,
    display_name text NOT NULL,
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived')),
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL
);

CREATE TABLE IF NOT EXISTS {schema}.enterprise_workspace_workloads (
    namespace text NOT NULL,
    service_account text NOT NULL,
    workspace_id text NOT NULL REFERENCES {schema}.enterprise_workspaces(workspace_id),
    binding_generation bigint NOT NULL DEFAULT 1 CHECK (binding_generation > 0),
    active boolean NOT NULL DEFAULT true,
    updated_at_ms bigint NOT NULL,
    PRIMARY KEY (namespace, service_account, binding_generation)
);

CREATE UNIQUE INDEX IF NOT EXISTS enterprise_workspace_workloads_active_sa
    ON {schema}.enterprise_workspace_workloads(namespace, service_account)
    WHERE active;

CREATE INDEX IF NOT EXISTS enterprise_workspace_workloads_workspace
    ON {schema}.enterprise_workspace_workloads(workspace_id)
    WHERE active;
