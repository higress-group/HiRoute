//! Session pagination assertions within the explicitly seeded recovery component.
use super::{common::Fixture, literal};
use hiroute_domain::*;
use hiroute_management_storage::observation_query::PgObservationStore;

pub(super) fn assert_pages(
    fixture: &Fixture,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    workspace: &WorkspaceId,
    old: &str,
    current: &str,
) {
    let w = literal(workspace.as_str());
    let old = literal(old);
    let current = literal(current);
    let rows = |epoch: &str, request: &str, session: &str, timestamp: i64| {
        format!(
            "INSERT INTO hiroute.observation_query_legacy_session
             (workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,
              facts_completeness,content_completeness)
             VALUES({w},{epoch},'{session}','reader-agent','agent_supplied',{timestamp},{timestamp},'complete','complete')
             ON CONFLICT DO NOTHING;
             INSERT INTO hiroute.observation_query_request
             (workspace,control_epoch,request_id,session_id,turn_id,agent_id,started_at_ms,updated_at_ms,
              facts_completeness,content_completeness,summary)
             VALUES({w},{epoch},'{request}','{session}','turn','reader-agent',{timestamp},{timestamp},
                    'complete','complete','{{\"attempted_model_count\":1}}');"
        )
    };
    fixture.operator_sql(&rows(&old, "old-a", "session-a", 4000));
    fixture.operator_sql(&rows(&old, "old-b", "session-b", 4200));
    fixture.operator_sql(&rows(&current, "current-b", "session-b", 4500));
    let query = ObservationRequestQuery {
        from_ms: 3000,
        to_ms: 6000,
        limit: 1,
        agent_id: Some("reader-agent".into()),
        cursor: None,
        session_id: None,
        request_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    };
    let first = store.observed_sessions(reader, &query, 6000).unwrap();
    assert_eq!(first.sessions.len(), 1);
    assert_eq!(first.sessions[0].session_id, "session-b");
    assert_eq!(first.sessions[0].request_count, 2);
    let next = ObservationRequestQuery {
        cursor: Some(
            first
                .next_cursor
                .expect("checkpoint session on second page"),
        ),
        ..query.clone()
    };
    fixture.operator_sql(&rows(&current, "after-watermark", "late-session", 4300));
    let second = store.observed_sessions(reader, &next, 6000).unwrap();
    assert_eq!(second.sessions.len(), 1);
    assert_eq!(second.sessions[0].session_id, "session-a");
    assert!(second.next_cursor.is_none());

    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_session_tombstone
         (workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
         VALUES({w},{current},'session-a',true,false,6000,6000);
         UPDATE hiroute.observation_query_meta SET visibility=visibility+1
         WHERE workspace={w} AND control_epoch={current}"
    ));
    assert!(matches!(
        store.observed_sessions(reader, &next, 6000),
        Err(ObservationQueryError::StalePreview)
    ));
    let only_old = ObservationRequestQuery {
        session_id: Some("session-a".into()),
        ..query.clone()
    };
    let masked = store.observed_sessions(reader, &only_old, 6000).unwrap();
    assert_eq!(masked.sessions.len(), 1);
    assert_eq!(
        masked.sessions[0].content_completeness,
        ContentCompleteness::Deleted
    );
    fixture.operator_sql(&format!(
        "UPDATE hiroute.observation_query_session_tombstone SET content_only=false
         WHERE workspace={w} AND control_epoch={current} AND session_id='session-a';
         UPDATE hiroute.observation_query_meta SET visibility=visibility+1
         WHERE workspace={w} AND control_epoch={current}"
    ));
    assert!(
        store
            .observed_sessions(reader, &only_old, 6000)
            .unwrap()
            .sessions
            .is_empty()
    );
    fixture.operator_sql(&rows(&current, "old-b", "session-b", 4700));
    assert!(matches!(
        store.observed_sessions(reader, &query, 6000),
        Err(ObservationQueryError::Corrupt)
    ));
}
