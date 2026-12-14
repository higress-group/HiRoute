CREATE TABLE IF NOT EXISTS observation_analysis_scope_clock (
 workspace text NOT NULL, control_epoch text NOT NULL,
 scope_sequence bigint NOT NULL CHECK(scope_sequence>0),
 PRIMARY KEY(workspace,control_epoch)
);
CREATE TABLE IF NOT EXISTS observation_analysis_scope (
 workspace text NOT NULL, control_epoch text NOT NULL, id text NOT NULL,
 body text NOT NULL, generation bigint NOT NULL CHECK(generation>=0),
 created_ms bigint NOT NULL, expires_ms bigint NOT NULL,
 numeric_revision numeric(20,0), price_id text,
 PRIMARY KEY(workspace,control_epoch,id),
 CHECK(expires_ms>created_ms), CHECK(numeric_revision>=0)
);
CREATE INDEX IF NOT EXISTS observation_analysis_scope_expiry
 ON observation_analysis_scope(workspace,control_epoch,expires_ms,id);
CREATE INDEX IF NOT EXISTS observation_analysis_scope_numeric_lease
 ON observation_analysis_scope(workspace,control_epoch,numeric_revision,expires_ms)
 WHERE numeric_revision IS NOT NULL;
CREATE TABLE IF NOT EXISTS observation_analysis_member (
 workspace text NOT NULL, control_epoch text NOT NULL, scope_id text NOT NULL,
 session_id text NOT NULL, anchor_id text NOT NULL, predecessor text, gap text,
 edge_versions text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,scope_id,session_id),
 FOREIGN KEY(workspace,control_epoch,scope_id)
 REFERENCES observation_analysis_scope(workspace,control_epoch,id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_analysis_member_anchor
 ON observation_analysis_member(workspace,control_epoch,scope_id,anchor_id,session_id);
CREATE TABLE IF NOT EXISTS observation_analysis_source (
 workspace text NOT NULL, control_epoch text NOT NULL, scope_id text NOT NULL,
 request_id text NOT NULL, session_id text NOT NULL, started_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,scope_id,request_id),
 FOREIGN KEY(workspace,control_epoch,scope_id)
 REFERENCES observation_analysis_scope(workspace,control_epoch,id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_analysis_price (
 workspace text NOT NULL, control_epoch text NOT NULL, id text NOT NULL,
 digest text NOT NULL, body text NOT NULL, evaluated_ms bigint NOT NULL,
 expires_ms bigint NOT NULL, bytes bigint NOT NULL CHECK(bytes>=0),
 PRIMARY KEY(workspace,control_epoch,id),
 UNIQUE(workspace,control_epoch,digest)
);
CREATE INDEX IF NOT EXISTS observation_analysis_price_expiry
 ON observation_analysis_price(workspace,control_epoch,expires_ms,id);
CREATE INDEX IF NOT EXISTS observation_analysis_scope_workspace_expiry
 ON observation_analysis_scope(workspace,expires_ms,control_epoch);
CREATE INDEX IF NOT EXISTS observation_analysis_price_workspace_expiry
 ON observation_analysis_price(workspace,expires_ms,control_epoch);
CREATE INDEX IF NOT EXISTS observation_analysis_scope_price_lease
 ON observation_analysis_scope(workspace,control_epoch,price_id,expires_ms)
 WHERE price_id IS NOT NULL;
