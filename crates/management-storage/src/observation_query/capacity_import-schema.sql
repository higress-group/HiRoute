-- Destination-only continuation of an already logically retired Local request.
-- Source files and encrypted import archives remain outside this consumer.
CREATE TABLE IF NOT EXISTS observation_query_capacity_request (
 source_id text NOT NULL,workspace text NOT NULL,control_epoch text NOT NULL,
 request_id text NOT NULL,session_id text NOT NULL,source_step bigint NOT NULL CHECK(source_step>=0),
 deleted_at_ms bigint NOT NULL CHECK(deleted_at_ms>=0),target_step bigint NOT NULL DEFAULT 0 CHECK(target_step>=0),
 completed boolean NOT NULL DEFAULT false,
 PRIMARY KEY(source_id,workspace,control_epoch,request_id)
);
CREATE INDEX IF NOT EXISTS observation_query_capacity_request_pending
 ON observation_query_capacity_request(workspace,control_epoch,source_id,request_id) WHERE NOT completed;
CREATE TABLE IF NOT EXISTS observation_query_capacity_blob (
 source_id text NOT NULL,workspace text NOT NULL,control_epoch text NOT NULL,digest text NOT NULL,
 completed boolean NOT NULL DEFAULT false,
 PRIMARY KEY(source_id,workspace,control_epoch,digest)
);
CREATE INDEX IF NOT EXISTS observation_query_capacity_blob_pending
 ON observation_query_capacity_blob(workspace,control_epoch,source_id,digest) WHERE NOT completed;
CREATE INDEX IF NOT EXISTS observation_query_content_import_blob
 ON observation_query_content(workspace,control_epoch,(page::jsonb->>'original_digest'),request_id,content_id);
