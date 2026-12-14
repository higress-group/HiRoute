-- Raw recovery vectors only. These rows do not invoke the product's validators.
INSERT INTO hiroute.workspace_revision_heads VALUES ('drill-workspace', 42), ('enterprise/t17-rollback', 30);
INSERT INTO hiroute.dependency_revisions VALUES ('drill-workspace', 'source/drill-source', 7);
INSERT INTO hiroute.operations (
    operation_id,workspace_id,principal,operation_kind,idempotency_key,request_digest,
    accepted_change_digest,expected_revisions_json,schema_version,plan_json,state,
    generation,steps_json,finalization_pending,created_at,updated_at
) VALUES (
    'drill-operation','drill-workspace','drill-admin','recovery-vector','drill-key',
    'request-digest','change-digest','{}',1,'{}','failed',3,'[]',false,
    '2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'
);
INSERT INTO hiroute.workspace_state (
    workspace_id,desired_json,target_revision,desired_digest,owner_operation_id,updated_at
) VALUES ('drill-workspace','{"sources":["drill-source"]}',42,'config-digest',
          'drill-operation','2026-01-01T00:00:00Z');
INSERT INTO hiroute.control_effects VALUES (
    'drill-operation','drill-workspace','{"revision":40}','before-digest',NULL,
    40,41,'after-digest','{"revision":41}',true,true
);
INSERT INTO hiroute.compute_management_sources (
    workspace_id,source_id,revision,lineage_digest,source_json,source_digest,owner_operation_id
) VALUES ('drill-workspace','drill-source',7,'lineage-digest','{"enabled":true}',
          'source-digest','drill-operation');
INSERT INTO hiroute.plan_versions VALUES (
    'drill-workspace','drill-plan',4,'plan-digest','{"version":4}',
    'published','drill-operation'
);
INSERT INTO hiroute.plan_heads VALUES ('drill-workspace','drill-plan',4,'{"revision":4}');
INSERT INTO hiroute.gateway_publications (
    workspace_id,publication_revision,digest,publication_bytes,expected_active_revision,created_at
) VALUES
    ('drill-workspace',8,'publication-eight',decode('0808','hex'),NULL,'2026-01-01T00:00:00Z'),
    ('drill-workspace',9,'publication-nine',decode('0909','hex'),8,'2026-01-01T00:00:00Z');
INSERT INTO hiroute.publication_heads VALUES (
    'drill-workspace',9,8,NULL,'2026-01-01T00:00:00Z'
);
INSERT INTO hiroute.tier1_stream (
    workspace,control_epoch,producer_epoch,stream,through_sequence
) VALUES
    ('drill-workspace','control-2','producer-3',1,2),
    ('drill-workspace','control-2','producer-3',2,1),
    ('drill-workspace','control-2','producer-3',3,1);
-- Bytes deliberately carry no claim to be a valid protobuf report.
INSERT INTO hiroute.tier1_event (stream_id,sequence,event_id,request_id,record)
SELECT id,1,'event-' || stream,'request-1',decode('000102ff','hex')
FROM hiroute.tier1_stream;
INSERT INTO hiroute.tier1_event (stream_id,sequence,event_id,request_id,record)
SELECT id,2,'event-1-2','request-2',decode('030405','hex')
FROM hiroute.tier1_stream WHERE stream=1;

-- These missing integration domains are named and isolated as demo fixtures.
-- Their restoration proves byte/count preservation only. T12/T16/T19 own the
-- corresponding production contracts and admission semantics.
CREATE SCHEMA t17_demo;
CREATE TABLE t17_demo.instance_versions (
    instance_id text PRIMARY KEY, registry_version bigint NOT NULL,
    control_epoch text NOT NULL, generation bigint NOT NULL
);
CREATE TABLE t17_demo.billing_entries (
    event_id text PRIMARY KEY, accounting_version bigint NOT NULL,
    amount_micros bigint NOT NULL, currency text NOT NULL,
    price_version bigint NOT NULL
);
CREATE TABLE t17_demo.body_versions (
    body_id text PRIMARY KEY, body_version bigint NOT NULL, body bytea NOT NULL
);
CREATE TABLE t17_demo.tombstone_versions (
    identity text PRIMARY KEY, tombstone_version bigint NOT NULL,
    accounting_version bigint NOT NULL, removed_at timestamptz NOT NULL
);
INSERT INTO t17_demo.instance_versions VALUES ('instance-1',5,'control-2',3);
INSERT INTO t17_demo.billing_entries VALUES
    ('event-1',6,1250000,'USD',11), ('event-2',6,-250000,'USD',11);
INSERT INTO t17_demo.body_versions VALUES ('body-1',2,decode('000affe4b8ad','hex'));
INSERT INTO t17_demo.tombstone_versions VALUES ('request-retired',12,6,'2026-01-01T00:00:00Z');
