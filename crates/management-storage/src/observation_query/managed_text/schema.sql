CREATE TABLE IF NOT EXISTS observation_managed_text_scope (
 workspace text NOT NULL,control_epoch text NOT NULL,scope text NOT NULL,
 generation bigint NOT NULL DEFAULT 0 CHECK(generation>=0),deleted_through_ms bigint NOT NULL DEFAULT -1,
 PRIMARY KEY(workspace,control_epoch,scope)
);
CREATE TABLE IF NOT EXISTS observation_managed_text_ref (
 workspace text NOT NULL,control_epoch text NOT NULL,id text NOT NULL,scope text NOT NULL,
 input_digest text NOT NULL,created_ms bigint NOT NULL CHECK(created_ms>=0),deadline_ms bigint NOT NULL,
 state text NOT NULL CHECK(state IN ('pending','complete','deleted')),
 chunk_count bigint NOT NULL DEFAULT 0 CHECK(chunk_count>=0),
 PRIMARY KEY(workspace,control_epoch,id),
 UNIQUE(workspace,control_epoch,scope,input_digest),CHECK(deadline_ms>=created_ms),
 FOREIGN KEY(workspace,control_epoch,scope) REFERENCES observation_managed_text_scope(workspace,control_epoch,scope)
);
CREATE INDEX IF NOT EXISTS observation_managed_text_scope_time ON observation_managed_text_ref(workspace,control_epoch,scope,created_ms,id);
CREATE TABLE IF NOT EXISTS observation_managed_text_chunk (
 workspace text NOT NULL,control_epoch text NOT NULL,ref_id text NOT NULL,ordinal bigint NOT NULL CHECK(ordinal>=0),
 digest text NOT NULL,body bytea NOT NULL CHECK(octet_length(body)>0 AND octet_length(body)<=65536),
 PRIMARY KEY(workspace,control_epoch,ref_id,ordinal),
 FOREIGN KEY(workspace,control_epoch,ref_id) REFERENCES observation_managed_text_ref(workspace,control_epoch,id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_managed_text_delete_job (
 workspace text NOT NULL,control_epoch text NOT NULL,scope text NOT NULL,generation bigint NOT NULL CHECK(generation>0),
 through_ms bigint NOT NULL CHECK(through_ms>=0),hidden_count bigint NOT NULL CHECK(hidden_count>=0),native_gc_pending boolean NOT NULL,
 PRIMARY KEY(workspace,control_epoch,scope,generation),
 FOREIGN KEY(workspace,control_epoch,scope) REFERENCES observation_managed_text_scope(workspace,control_epoch,scope)
);
CREATE INDEX IF NOT EXISTS observation_managed_text_native_pending ON observation_managed_text_delete_job(workspace,control_epoch,scope,generation) WHERE native_gc_pending;
-- A stopped Local writer may have journaled a chunk before its file was durable.
-- Keep that unpublished intent separate from committed PG body chunks.
CREATE TABLE IF NOT EXISTS observation_managed_text_pending_chunk (
 workspace text NOT NULL,control_epoch text NOT NULL,ref_id text NOT NULL,ordinal bigint NOT NULL CHECK(ordinal>=0),
 digest text NOT NULL,expected_size bigint NOT NULL CHECK(expected_size>0 AND expected_size<=65536),
 provisional_body bytea CHECK(provisional_body IS NULL OR octet_length(provisional_body)<=65536),
 PRIMARY KEY(workspace,control_epoch,ref_id,ordinal),
 FOREIGN KEY(workspace,control_epoch,ref_id) REFERENCES observation_managed_text_ref(workspace,control_epoch,id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS observation_managed_text_progress (
 workspace text NOT NULL,control_epoch text NOT NULL,scope text NOT NULL,
 created_ms bigint NOT NULL CHECK(created_ms>=0),segment bigint NOT NULL CHECK(segment>=0),
 head bigint NOT NULL CHECK(head>=0),tail bigint NOT NULL CHECK(tail>=head),
 PRIMARY KEY(workspace,control_epoch,scope),
 FOREIGN KEY(workspace,control_epoch,scope) REFERENCES observation_managed_text_scope(workspace,control_epoch,scope)
);
CREATE TABLE IF NOT EXISTS observation_managed_text_progress_block (
 workspace text NOT NULL,control_epoch text NOT NULL,scope text NOT NULL,segment bigint NOT NULL CHECK(segment>=0),
 start_byte bigint NOT NULL CHECK(start_byte>=0),end_byte bigint NOT NULL,
 body bytea NOT NULL CHECK(octet_length(body)>0 AND octet_length(body)<=65536),digest text NOT NULL,
 order_seq bigint NOT NULL UNIQUE CHECK(order_seq>=0),CHECK(end_byte-start_byte=octet_length(body)),
 PRIMARY KEY(workspace,control_epoch,scope,segment,start_byte),
 FOREIGN KEY(workspace,control_epoch,scope) REFERENCES observation_managed_text_progress(workspace,control_epoch,scope) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_managed_text_progress_oldest ON observation_managed_text_progress_block(order_seq);
CREATE TABLE IF NOT EXISTS observation_managed_text_progress_clock (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),next_order_seq bigint NOT NULL CHECK(next_order_seq>=0)
);
INSERT INTO observation_managed_text_progress_clock(singleton,next_order_seq) VALUES(true,0) ON CONFLICT DO NOTHING;
