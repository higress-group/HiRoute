CREATE TABLE {schema}.provider_secret_meta (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
 version integer NOT NULL CHECK(version=1)
);
INSERT INTO {schema}.provider_secret_meta(singleton,version) VALUES(true,1);
-- Current/absence authority is distinct from immutable snapshot material.
CREATE TABLE {schema}.provider_secret_heads (
 workspace_id text NOT NULL, credential_id text NOT NULL,
 generation numeric(20,0) NOT NULL CHECK(generation>0),
 reference_json text NOT NULL, active boolean NOT NULL,
 owner_operation_id text NOT NULL,
 PRIMARY KEY(workspace_id,credential_id),
 FOREIGN KEY(workspace_id) REFERENCES {schema}.workspace_revision_heads(workspace_id)
);
CREATE TABLE {schema}.provider_secret_effects (
 workspace_id text NOT NULL, operation_id text NOT NULL, credential_id text NOT NULL,
 mutation_json text NOT NULL, reference_json text NOT NULL, fingerprint text NOT NULL,
 nonce bytea NOT NULL CHECK(octet_length(nonce)=12), ciphertext bytea NOT NULL,
 activated boolean NOT NULL DEFAULT false, compensated boolean NOT NULL DEFAULT false,
 PRIMARY KEY(workspace_id,operation_id,credential_id),
 FOREIGN KEY(operation_id) REFERENCES {schema}.operations(operation_id)
);
