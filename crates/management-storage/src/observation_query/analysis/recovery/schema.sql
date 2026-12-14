-- The scope remains in the serving epoch; the nullable source coordinate keeps
-- already retained single-epoch source rows unchanged and unambiguous.
ALTER TABLE observation_analysis_source ADD COLUMN IF NOT EXISTS source_epoch text;
CREATE INDEX IF NOT EXISTS observation_analysis_source_epoch
 ON observation_analysis_source(workspace,control_epoch,scope_id,source_epoch,request_id);
CREATE TABLE IF NOT EXISTS observation_analysis_epoch_member (
 workspace text NOT NULL, control_epoch text NOT NULL, scope_id text NOT NULL,
 source_epoch text NOT NULL, session_id text NOT NULL, anchor_id text NOT NULL,
 predecessor text, gap text, edge_versions text NOT NULL,
 PRIMARY KEY(workspace,control_epoch,scope_id,source_epoch,session_id),
 FOREIGN KEY(workspace,control_epoch,scope_id)
 REFERENCES observation_analysis_scope(workspace,control_epoch,id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS observation_analysis_epoch_member_anchor
 ON observation_analysis_epoch_member(workspace,control_epoch,scope_id,anchor_id,source_epoch,session_id);
