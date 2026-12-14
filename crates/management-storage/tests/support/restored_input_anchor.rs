//! Catalog behavior on a seeded closed control epoch. The Tier 2 receiver
//! publication path is exercised independently in the snapshot fixture.
use super::*;

pub(super) fn verify(
    fixture: &common::Fixture,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    workspace: &WorkspaceId,
    old: &str,
    current: &str,
) {
    let w = literal(workspace.as_str());
    let old_epoch = literal(old);
    let current_epoch = literal(current);
    let source = "request-checkpoint";
    let target = "request-checkpoint-continuation";
    fixture.operator_sql(&format!(
        "{}; {};
         UPDATE hiroute.observation_query_request SET session_scope='conversation',correlation='agent_supplied'
           WHERE workspace={w} AND request_id IN ('{source}','{target}');
         INSERT INTO hiroute.observation_tier2_capture
           (workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,
            begin_sequence,metadata,bundle,state,expires_at_ms,input_anchor)
         SELECT workspace,control_epoch,request_id,'request_input','fork-checkpoint','producer','epoch','stream',1,
            '[null,null,null,null,null,null]',decode('','hex'),'finish',8000000,'\"occurrence-checkpoint\"'::jsonb
         FROM hiroute.observation_query_request WHERE workspace={w} AND request_id IN ('{source}','{target}');
         INSERT INTO hiroute.observation_tier2_part(workspace,control_epoch,request_id,content_id,metadata,published,expires_at_ms)
         VALUES({w},{old_epoch},'{source}','content-checkpoint',
           '{{\"direction\":\"request_input\",\"message_role\":\"user\",\"message_instance_id\":\"occurrence-checkpoint\",
             \"fork_id\":\"fork-checkpoint\",\"message_ordinal\":0,\"capture\":{{\"input_anchor_id\":\"occurrence-checkpoint\",\"context_only\":false}}}}',true,8000000);
         INSERT INTO hiroute.observation_query_transcript(workspace,control_epoch,request_id,transcript_root,root,occurred_at_ms)
         SELECT workspace,control_epoch,request_id,'root-anchor-continuation',
           '{{\"request_id\":\"{target}\",\"transcript_root\":\"root-anchor-continuation\",\"fork_id\":\"fork-checkpoint\",
             \"direction\":\"request_input\",\"state\":\"finish\"}}',1000
         FROM hiroute.observation_query_request WHERE workspace={w} AND request_id='{target}';",
        request_row(workspace, old, target),
        request_row(workspace, current, target),
    ));
    let query = ObservationCatalogQueryV2 {
        request_id: LogicalRequestId::parse(target).unwrap(),
        cursor: None,
        limit: 1,
        include_input_selection: false,
        include_semantic_metadata: true,
    };
    assert!(matches!(
        store.observed_catalog(reader, &query, 2000),
        Err(ObservationQueryError::Corrupt)
    ));
    fixture.operator_sql(&format!(
        "DELETE FROM hiroute.observation_query_transcript WHERE workspace={w} AND control_epoch={current_epoch} AND request_id='{target}';
         DELETE FROM hiroute.observation_query_request WHERE workspace={w} AND control_epoch={current_epoch} AND request_id='{target}'"
    ));
    let page = || store.observed_catalog(reader, &query, 2000).unwrap();
    assert_eq!(
        page().input_anchor.unwrap().source_request_id.as_str(),
        source
    );
    fixture.operator_sql(&request_row(workspace, current, source));
    assert!(page().input_anchor.is_none());
    fixture.operator_sql(&format!(
        "DELETE FROM hiroute.observation_query_request WHERE workspace={w} AND control_epoch={current_epoch} AND request_id='{source}';
         INSERT INTO hiroute.observation_query_tombstone
             (workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms)
         VALUES ({w},{current_epoch},'{source}','session-restored',true,false,2000)"
    ));
    let deleted = page();
    assert!(deleted.input_anchor.is_none() && deleted.roots_partial);
    fixture.operator_sql(&format!(
        "DELETE FROM hiroute.observation_query_tombstone WHERE workspace={w} AND control_epoch={current_epoch} AND request_id='{source}';
         DELETE FROM hiroute.observation_query_transcript WHERE workspace={w} AND request_id='{target}';
         DELETE FROM hiroute.observation_query_request WHERE workspace={w} AND request_id='{target}';
         DELETE FROM hiroute.observation_tier2_part WHERE workspace={w} AND control_epoch={old_epoch} AND request_id='{source}';
         DELETE FROM hiroute.observation_tier2_capture WHERE workspace={w} AND control_epoch={old_epoch} AND request_id='{source}';
         UPDATE hiroute.observation_query_request SET session_scope='request_scoped',correlation='unproven'
         WHERE workspace={w} AND control_epoch={old_epoch} AND request_id='{source}'"
    ));
}
