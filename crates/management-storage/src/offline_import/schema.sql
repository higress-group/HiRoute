-- An explicitly offline target only. Runtime roles never create these tables.
CREATE TABLE IF NOT EXISTS {schema}.offline_import_job (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
 source_id text NOT NULL UNIQUE, cutoff_ms bigint NOT NULL CHECK(cutoff_ms>=0),
 manifest_json text NOT NULL, protection_key_id text NOT NULL,
 state text NOT NULL CHECK(state IN ('staging','staged','mapped','ready')),
 created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_unit (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 unit text NOT NULL, item_count bigint NOT NULL CHECK(item_count>=0), digest text NOT NULL,
 PRIMARY KEY(source_id,unit)
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_item (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 unit text NOT NULL, ordinal bigint NOT NULL CHECK(ordinal>=0),
 digest text NOT NULL, nonce bytea NOT NULL CHECK(octet_length(nonce)=12), ciphertext bytea NOT NULL,
 PRIMARY KEY(source_id,unit,ordinal)
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_mapping (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 unit text NOT NULL, target_table text NOT NULL, mapped_count bigint NOT NULL,
 projection_columns text NOT NULL DEFAULT '[]', projection_digest text,
 PRIMARY KEY(source_id,unit)
);
-- Historical local spending stays an immutable opening account, never a new charge.
CREATE TABLE IF NOT EXISTS {schema}.offline_import_grant_recovery (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 grant_id text NOT NULL, body text NOT NULL,
 PRIMARY KEY(source_id,grant_id)
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_budget_opening (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 workspace_id text NOT NULL,budget_id text NOT NULL,body text NOT NULL,
 PRIMARY KEY(source_id,workspace_id,budget_id)
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_fact_stream (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 identity text NOT NULL, UNIQUE(source_id,identity)
);
-- One source account may receive one execution opening, even across Redis aliases.
CREATE TABLE IF NOT EXISTS {schema}.offline_import_budget_receipt (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),
 workspace_id text NOT NULL,budget_id text NOT NULL,
 grant_id text NOT NULL UNIQUE, body text NOT NULL,
 verified boolean NOT NULL DEFAULT false,
 PRIMARY KEY(source_id,workspace_id,budget_id)
);

ALTER TABLE {schema}.offline_import_mapping ADD COLUMN IF NOT EXISTS projection_columns text NOT NULL DEFAULT '[]';
ALTER TABLE {schema}.offline_import_mapping ADD COLUMN IF NOT EXISTS projection_digest text;
-- Local binary bodies have no Gateway bundle lease. Their separate historical
-- proof is checked with the retained observation authority by the query owner.
CREATE TABLE IF NOT EXISTS {schema}.offline_import_binary (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,content_id text NOT NULL,
 digest text NOT NULL,sha256 text NOT NULL,body bytea NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,content_id),
 FOREIGN KEY(workspace,control_epoch,request_id,content_id)
 REFERENCES {schema}.observation_query_content(workspace,control_epoch,request_id,content_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_legacy_value (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 currency text NOT NULL,known_micros bigint CHECK(known_micros>=0),
 PRIMARY KEY(workspace,control_epoch,request_id),
 FOREIGN KEY(workspace,control_epoch,request_id)
 REFERENCES {schema}.observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_native_binding (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),workspace_id text NOT NULL,
 control_epoch text NOT NULL,source_key text NOT NULL,source_digest text NOT NULL,route_digest text NOT NULL,
 PRIMARY KEY(source_id,workspace_id,source_key)
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_terminal_recovery (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),operation_id text NOT NULL,
 workspace_id text NOT NULL,control_epoch text NOT NULL,generation bigint NOT NULL CHECK(generation>=0),journal_digest text NOT NULL,
 PRIMARY KEY(source_id,operation_id)
);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_credential_binding (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),workspace_id text NOT NULL,
 control_epoch text NOT NULL,credential_id text NOT NULL,generation numeric(20,0) NOT NULL CHECK(generation>0),
 reference_json text NOT NULL,source_fingerprint text NOT NULL,target_fingerprint text NOT NULL,
 PRIMARY KEY(workspace_id,credential_id,generation)
);
-- Serving projections retain exact legacy ownership, never synthetic requests.
CREATE TABLE IF NOT EXISTS {schema}.observation_query_legacy_rollup_contribution (
 workspace text NOT NULL,control_epoch text NOT NULL,session_id text NOT NULL,
 plan_id text NOT NULL,day bigint NOT NULL,currency text NOT NULL,billing_unit text NOT NULL,body text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,session_id,plan_id,day,currency,billing_unit)
);
CREATE INDEX IF NOT EXISTS observation_query_legacy_rollup_bucket_members
 ON {schema}.observation_query_legacy_rollup_contribution(workspace,control_epoch,plan_id,day,currency,billing_unit);
CREATE TABLE IF NOT EXISTS {schema}.observation_query_legacy_rollup_bucket (
 workspace text NOT NULL,control_epoch text NOT NULL,plan_id text NOT NULL,
 day bigint NOT NULL,currency text NOT NULL,billing_unit text NOT NULL,body text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,plan_id,day,currency,billing_unit)
);
ALTER TABLE {schema}.offline_import_legacy_value ADD COLUMN IF NOT EXISTS plan_id text;
ALTER TABLE {schema}.offline_import_legacy_value ADD COLUMN IF NOT EXISTS day bigint;
ALTER TABLE {schema}.offline_import_legacy_value ADD COLUMN IF NOT EXISTS billing_unit text;
ALTER TABLE {schema}.offline_import_legacy_value ADD COLUMN IF NOT EXISTS body text;

CREATE INDEX IF NOT EXISTS observation_query_legacy_rollup_scope
 ON {schema}.observation_query_legacy_rollup_bucket(workspace,control_epoch,day,plan_id);
CREATE TABLE IF NOT EXISTS {schema}.offline_import_control_recovery (
 source_id text NOT NULL REFERENCES {schema}.offline_import_job(source_id),operation_id text NOT NULL,
 workspace_id text NOT NULL,control_epoch text NOT NULL,
 source_generation bigint NOT NULL CHECK(source_generation>=0),target_generation bigint NOT NULL,
 before_digest text NOT NULL,after_digest text NOT NULL,control_revision bigint NOT NULL,
 CHECK(target_generation=source_generation+1),PRIMARY KEY(source_id,operation_id)
);
-- Imported valuation work contains only the original frozen estimation inputs.
-- Its immutable input is migration-owned; the normal maintenance consumer owns
-- pending acknowledgement and immutable result publication, not T14 charges.
CREATE TABLE IF NOT EXISTS {schema}.observation_query_valuation_work (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 source_id text NOT NULL,input_revision numeric(20,0) NOT NULL CHECK(input_revision>0),
 input_digest text NOT NULL,source_started_ms bigint NOT NULL CHECK(source_started_ms>=0),
 body text NOT NULL,digest text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES {schema}.observation_query_request ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS {schema}.observation_query_valuation_pending (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES {schema}.observation_query_valuation_work ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS {schema}.observation_query_valuation_result (
 workspace text NOT NULL,control_epoch text NOT NULL,request_id text NOT NULL,
 input_revision numeric(20,0) NOT NULL,input_digest text NOT NULL,digest text NOT NULL,body text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,input_revision),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES {schema}.observation_query_valuation_work ON DELETE CASCADE
);
