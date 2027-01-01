CREATE TABLE {schema}.gateway_sync_meta (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton), version integer NOT NULL CHECK(version=1)
);
INSERT INTO {schema}.gateway_sync_meta(singleton,version) VALUES(true,1);
CREATE TABLE {schema}.gateway_control_epochs (
 workspace_id text NOT NULL REFERENCES {schema}.workspace_revision_heads(workspace_id), control_epoch text NOT NULL,
 previous_control_epoch text, recovery_id text, recovery_ready boolean NOT NULL DEFAULT false,
 PRIMARY KEY(workspace_id,control_epoch),
 CHECK((previous_control_epoch IS NULL AND recovery_id IS NULL) OR (previous_control_epoch IS NOT NULL AND recovery_id IS NOT NULL))
);
CREATE TABLE {schema}.gateway_sync_workspaces (
 workspace_id text PRIMARY KEY REFERENCES {schema}.workspace_revision_heads(workspace_id),
 control_epoch text NOT NULL, protection_key_id text NOT NULL,
 material_revision bigint NOT NULL DEFAULT 0 CHECK(material_revision>=0),
 active_bundle_revision numeric(20,0), current_key_epoch numeric(20,0) NOT NULL DEFAULT 1 CHECK(current_key_epoch>0),
 previous_key_epoch numeric(20,0), previous_read_until_ms bigint,
 deletion_head numeric(20,0) NOT NULL DEFAULT 0, deletion_floor numeric(20,0) NOT NULL DEFAULT 0,
 -- An enable belongs to the epoch in which an operator authorized it.
 -- Restored workspaces transition to a new epoch and start with capture off.
 content_capture_epoch text,
 content_capture_revision bigint NOT NULL DEFAULT 0 CHECK(content_capture_revision>=0),
 upstream_capture_epoch text,
 upstream_capture_revision bigint NOT NULL DEFAULT 0 CHECK(upstream_capture_revision>=0),
 upstream_capture_request_kib integer NOT NULL DEFAULT {default_body_kib} CHECK(upstream_capture_request_kib BETWEEN {default_body_kib} AND {max_body_kib}),
 upstream_capture_response_kib integer NOT NULL DEFAULT {default_body_kib} CHECK(upstream_capture_response_kib BETWEEN {default_body_kib} AND {max_body_kib}),
 CHECK(deletion_floor>=0 AND deletion_head>=deletion_floor),
 FOREIGN KEY(workspace_id,control_epoch) REFERENCES {schema}.gateway_control_epochs(workspace_id,control_epoch)
);
CREATE TABLE {schema}.gateway_protected_materials (
 workspace_id text NOT NULL REFERENCES {schema}.gateway_sync_workspaces(workspace_id),
 material_id text NOT NULL, generation numeric(20,0) NOT NULL CHECK(generation>0), kind text NOT NULL,
 reference_json text NOT NULL, fingerprint text NOT NULL, nonce bytea NOT NULL CHECK(octet_length(nonce)=12),
 ciphertext bytea NOT NULL, valid_until_ms bigint, revoked boolean NOT NULL DEFAULT false,
 PRIMARY KEY(workspace_id,kind,material_id,generation)
);
CREATE TABLE {schema}.gateway_bundle_versions (
 workspace_id text NOT NULL, control_epoch text NOT NULL, bundle_revision numeric(20,0) NOT NULL CHECK(bundle_revision>0),
 publication_revision numeric(20,0) NOT NULL, publication_digest text NOT NULL,
 configuration_revision bigint NOT NULL CHECK(configuration_revision>=0), configuration_digest text NOT NULL, material_revision bigint NOT NULL,
 bundle_sha256 bytea NOT NULL CHECK(octet_length(bundle_sha256)=32),
 nonce bytea NOT NULL CHECK(octet_length(nonce)=12), ciphertext bytea NOT NULL,
 created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
 PRIMARY KEY(workspace_id,control_epoch,bundle_revision),
 FOREIGN KEY(workspace_id,control_epoch) REFERENCES {schema}.gateway_control_epochs(workspace_id,control_epoch),
 FOREIGN KEY(workspace_id,publication_revision) REFERENCES {schema}.gateway_publications(workspace_id,publication_revision)
);
CREATE TABLE {schema}.gateway_bundle_materials (
 workspace_id text NOT NULL, control_epoch text NOT NULL, bundle_revision numeric(20,0) NOT NULL,
 kind text NOT NULL, material_id text NOT NULL, generation numeric(20,0) NOT NULL,
 PRIMARY KEY(workspace_id,control_epoch,bundle_revision,kind,material_id,generation),
 FOREIGN KEY(workspace_id,control_epoch,bundle_revision) REFERENCES {schema}.gateway_bundle_versions(workspace_id,control_epoch,bundle_revision),
 FOREIGN KEY(workspace_id,kind,material_id,generation) REFERENCES {schema}.gateway_protected_materials(workspace_id,kind,material_id,generation)
);
CREATE TABLE {schema}.gateway_budget_periods (
 workspace_id text NOT NULL REFERENCES {schema}.gateway_sync_workspaces(workspace_id), budget_id text NOT NULL,
 control_epoch text NOT NULL,
 definition_digest text NOT NULL, budget_epoch numeric(20,0) NOT NULL CHECK(budget_epoch>0),
 period_id text NOT NULL, expires_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace_id,control_epoch,budget_id,budget_epoch,period_id),
 FOREIGN KEY(workspace_id,control_epoch) REFERENCES {schema}.gateway_control_epochs(workspace_id,control_epoch)
);
CREATE INDEX gateway_budget_read_periods ON {schema}.gateway_budget_periods(workspace_id,budget_id,budget_epoch DESC);
CREATE TABLE {schema}.gateway_native_routes (
 workspace_id text NOT NULL REFERENCES {schema}.gateway_sync_workspaces(workspace_id), source_id text NOT NULL,
 lineage_digest text NOT NULL, network_revision numeric(20,0) NOT NULL CHECK(network_revision>0),
 record_json text NOT NULL, record_digest text NOT NULL,
 PRIMARY KEY(workspace_id,source_id,lineage_digest,network_revision)
);
CREATE INDEX IF NOT EXISTS gateway_snapshot_price_sources ON {schema}.source_price_overrides(workspace_id,source_id);
CREATE TABLE {schema}.gateway_deletion_barriers (
 workspace_id text NOT NULL, control_epoch text NOT NULL, sequence numeric(20,0) NOT NULL CHECK(sequence>0),
 session_id text NOT NULL, session_generation numeric(20,0) NOT NULL CHECK(session_generation>0), operation_id text NOT NULL,
 PRIMARY KEY(workspace_id,control_epoch,sequence), UNIQUE(workspace_id,control_epoch,operation_id),
 FOREIGN KEY(workspace_id,control_epoch) REFERENCES {schema}.gateway_control_epochs(workspace_id,control_epoch)
);
CREATE INDEX gateway_deletion_session_generation ON {schema}.gateway_deletion_barriers(workspace_id,control_epoch,session_id,session_generation DESC);
CREATE TABLE {schema}.gateway_sync_sessions (
 workspace_id text NOT NULL, namespace text NOT NULL, service_account text NOT NULL, pod_name text NOT NULL,
 pod_uid text NOT NULL, process_epoch text NOT NULL, control_epoch text NOT NULL,
 offered_revision numeric(20,0), offered_sha256 bytea, confirmed_revision numeric(20,0), confirmed_sha256 bytea,
 delivered_through numeric(20,0) NOT NULL DEFAULT 0, cleared_through numeric(20,0) NOT NULL DEFAULT 0,
 reset_through numeric(20,0), superseded boolean NOT NULL DEFAULT false,
 last_contact_at_ms bigint NOT NULL, rejection integer NOT NULL DEFAULT 0,
 rejected_revision numeric(20,0),rejected_sha256 bytea,rejected_control_epoch text,
 PRIMARY KEY(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch),
 CHECK(cleared_through>=0 AND delivered_through>=cleared_through),
 FOREIGN KEY(workspace_id,control_epoch) REFERENCES {schema}.gateway_control_epochs(workspace_id,control_epoch)
);
CREATE INDEX gateway_sync_sessions_current ON {schema}.gateway_sync_sessions(workspace_id,namespace,service_account,pod_name) WHERE NOT superseded;
