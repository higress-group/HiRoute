-- Diagnostic wire bodies share observation deletion, retention and byte accounting.
CREATE TABLE IF NOT EXISTS observation_upstream_wire (
 workspace text NOT NULL, control_epoch text NOT NULL, request_id text NOT NULL,
 attempt_ordinal bigint NOT NULL CHECK(attempt_ordinal BETWEEN 0 AND 4294967295),
 capture_id text NOT NULL, digest text NOT NULL, source_bundle bytea NOT NULL,
 body bytea NOT NULL CHECK(octet_length(body)<=3145728), expires_at_ms bigint NOT NULL,
 PRIMARY KEY(workspace,control_epoch,request_id,attempt_ordinal),
 UNIQUE(workspace,control_epoch,capture_id),
 FOREIGN KEY(workspace,control_epoch,request_id) REFERENCES observation_query_request(workspace,control_epoch,request_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_upstream_wire_expiry ON observation_upstream_wire(workspace,control_epoch,expires_at_ms);
DROP TRIGGER IF EXISTS observation_upstream_wire_bytes ON observation_upstream_wire;
CREATE TRIGGER observation_upstream_wire_bytes AFTER INSERT OR DELETE ON observation_upstream_wire FOR EACH ROW EXECUTE FUNCTION observation_tier2_account_bytes();
