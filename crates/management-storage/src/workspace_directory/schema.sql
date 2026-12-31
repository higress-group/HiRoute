CREATE TABLE IF NOT EXISTS {schema}.enterprise_workspaces (
    workspace_id text PRIMARY KEY,
    display_name text NOT NULL,
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived')),
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL
);

CREATE TABLE IF NOT EXISTS {schema}.enterprise_node_join_grants (
    grant_id text PRIMARY KEY,
    workspace_id text NOT NULL REFERENCES {schema}.enterprise_workspaces(workspace_id),
    token_hash bytea NOT NULL UNIQUE CHECK (octet_length(token_hash)=32),
    created_at_ms bigint NOT NULL,
    expires_at_ms bigint NOT NULL CHECK (expires_at_ms>created_at_ms),
    max_nodes integer NOT NULL CHECK (max_nodes BETWEEN 1 AND 1000),
    used_nodes integer NOT NULL DEFAULT 0 CHECK (used_nodes BETWEEN 0 AND max_nodes),
    revoked boolean NOT NULL DEFAULT false,
    UNIQUE (workspace_id, grant_id)
);
CREATE INDEX IF NOT EXISTS enterprise_node_join_grants_workspace
    ON {schema}.enterprise_node_join_grants(workspace_id, created_at_ms, grant_id);

CREATE TABLE IF NOT EXISTS {schema}.enterprise_gateway_nodes (
    node_id text PRIMARY KEY CHECK (node_id ~ '^[0-9a-f]{64}$'),
    workspace_id text NOT NULL REFERENCES {schema}.enterprise_workspaces(workspace_id),
    grant_id text NOT NULL,
    key_hash bytea NOT NULL UNIQUE CHECK (octet_length(key_hash)=32),
    generation bigint NOT NULL DEFAULT 1 CHECK (generation>0),
    created_at_ms bigint NOT NULL,
    revoked boolean NOT NULL DEFAULT false,
    FOREIGN KEY(workspace_id,grant_id) REFERENCES {schema}.enterprise_node_join_grants(workspace_id,grant_id)
);
CREATE INDEX IF NOT EXISTS enterprise_gateway_nodes_workspace
    ON {schema}.enterprise_gateway_nodes(workspace_id, created_at_ms, node_id);
