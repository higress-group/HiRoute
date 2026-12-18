//! Request pagination shares the seeded native recovery fixture and signed scope.
use super::{common::Fixture, literal};
use hiroute_domain::*;
use hiroute_management_storage::observation_query::PgObservationStore;

fn row(
    fixture: &Fixture,
    workspace: &WorkspaceId,
    epoch: &str,
    request: &str,
    session: &str,
    time: i64,
    run: &str,
) {
    let summary = ObservedRequestSummary {
        session_id: session.into(),
        request_id: request.into(),
        started_at_ms: time,
        outcome: Some("accepted".into()),
        receipt_id: Some(format!("receipt-{request}")),
        run_id: None,
        parent_context_ref: None,
        native_turn_id: None,
        relation_conflicted: false,
        routing_context: ObservationRoutingContextV1::unavailable(),
        native_auxiliary: None,
        attempted_model_count: 1,
        within_request_fallback: Some(false),
        final_native_model: Some(format!("model-{request}")),
        between_turn_model_change: None,
        previous_native_turn_id: None,
        previous_turn_model: None,
        turn_final_native_model: None,
    };
    let valuation = ObservationValuationSummaryV2 {
        schema: "hiroute.observation-valuation/v2".into(),
        request_id: LogicalRequestId::parse(request).unwrap(),
        input_revision: 1,
        settled_revision: Some(1),
        pending: false,
        terminal_observed: true,
        facts_partial: false,
        unknown_attempt_count: Some(0),
        amounts: vec![],
    };
    let link = RunObservationLink {
        workspace_id: workspace.clone(),
        request_id: LogicalRequestId::parse(request).unwrap(),
        task_id: "request-task".into(),
        run_id: run.into(),
        producer_epoch: "request-producer".into(),
        source_event_id: format!("event-{request}"),
        plan_id: "request-plan".into(),
        plan_revision: "1".into(),
        publication_ref: "publication-request".into(),
        harness_id: "request-harness".into(),
        protocol_kind: "responses".into(),
        native_session_id: Some("native-request-session".into()),
        native_turn_id: Some(format!("turn-{request}")),
        parent_context_ref: None,
        continued_from_run_id: None,
    };
    let mut summary = serde_json::to_value(&summary).unwrap();
    summary["retained_sensitive_body"] = serde_json::json!("recovery-request-sensitive-sentinel");
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_request
         (workspace,control_epoch,request_id,session_id,turn_id,agent_id,started_at_ms,updated_at_ms,facts_completeness,summary,valuation)
         VALUES({w},{epoch},{request},{session},'request-turn','request-reader-agent',{time},{time},'complete',{summary},{valuation});
         INSERT INTO hiroute.observation_query_relation(workspace,control_epoch,request_id,body,scope_digest,run_id)
         VALUES({w},{epoch},{request},{link},'fixture-scope',{run});",
        w=literal(workspace.as_str()),epoch=literal(epoch),request=literal(request),session=literal(session),
        summary=literal(&summary.to_string()),valuation=literal(&serde_json::to_string(&valuation).unwrap()),
        link=literal(&serde_json::to_string(&link).unwrap()),run=literal(run),
    ));
}

pub(super) fn assert_pages(
    fixture: &Fixture,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    workspace: &WorkspaceId,
    old: &str,
    current: &str,
) {
    row(
        fixture,
        workspace,
        old,
        "request-page-a",
        "request-session-a",
        8000,
        "run-visible",
    );
    row(
        fixture,
        workspace,
        old,
        "request-page-b",
        "request-session-b",
        8500,
        "run-visible",
    );
    row(
        fixture,
        workspace,
        current,
        "request-page-c",
        "request-session-b",
        9000,
        "run-visible",
    );
    let query = ObservationRequestQuery {
        from_ms: 7000,
        to_ms: 10000,
        limit: 1,
        agent_id: Some("request-reader-agent".into()),
        session_id: None,
        request_id: None,
        cursor: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    };
    let first = store.list_observed_requests(reader, &query, 12000).unwrap();
    assert_eq!(first.requests[0].request_id, "request-page-c");
    let second_query = ObservationRequestQuery {
        cursor: first.next_cursor.clone(),
        ..query.clone()
    };
    row(
        fixture,
        workspace,
        current,
        "request-page-late-current",
        "late-request-session",
        8700,
        "run-visible",
    );
    row(
        fixture,
        workspace,
        old,
        "request-page-late-old",
        "late-request-session",
        8200,
        "run-visible",
    );
    let second = store
        .list_observed_requests(reader, &second_query, 12000)
        .unwrap();
    assert_eq!(second.requests[0].request_id, "request-page-b");
    let third = store
        .list_observed_requests(
            reader,
            &ObservationRequestQuery {
                cursor: second.next_cursor,
                ..query.clone()
            },
            12000,
        )
        .unwrap();
    assert_eq!(third.requests[0].request_id, "request-page-a");
    assert!(
        third.next_cursor.is_none(),
        "inserts in either epoch stay above the captured watermark"
    );

    let timeline_query = ObservationRequestQuery {
        session_id: Some("request-session-b".into()),
        ..query.clone()
    };
    let timeline = store
        .observed_timeline(reader, &timeline_query, 12000)
        .unwrap();
    assert_eq!(timeline.requests[0].request_id, "request-page-b");
    let next = store
        .observed_timeline(
            reader,
            &ObservationRequestQuery {
                cursor: timeline.next_cursor,
                ..timeline_query.clone()
            },
            12000,
        )
        .unwrap();
    assert_eq!(next.requests[0].request_id, "request-page-c");
    assert!(next.next_cursor.is_none());
    assert!(matches!(
        store.observed_timeline(
            reader,
            &ObservationRequestQuery {
                cursor: first.next_cursor.clone(),
                ..timeline_query.clone()
            },
            12000
        ),
        Err(ObservationQueryError::StalePreview)
    ));
    assert!(
        store
            .list_observed_requests(
                reader,
                &ObservationRequestQuery {
                    only_model_switch: true,
                    ..timeline_query.clone()
                },
                12000
            )
            .unwrap()
            .requests
            .is_empty(),
        "a new epoch cannot prove a native-turn neighbor"
    );

    let scoped = ObservationReaderContext::run_scoped(
        workspace.clone(),
        "scoped-request-reader".into(),
        1,
        9_000_000,
        ["run-visible".into()].into(),
        false,
        false,
    )
    .unwrap();
    row(
        fixture,
        workspace,
        current,
        "request-page-hidden",
        "private-session",
        9500,
        "run-hidden",
    );
    let visible = store
        .list_observed_requests(
            &scoped,
            &ObservationRequestQuery {
                limit: 200,
                ..query.clone()
            },
            12000,
        )
        .unwrap();
    assert!(
        !visible
            .requests
            .iter()
            .any(|request| request.request_id == "request-page-hidden")
    );
    assert!(
        visible
            .requests
            .iter()
            .all(|request| request.run_id.as_deref() == Some("run-visible"))
    );
    assert!(matches!(
        store.list_observed_requests(&scoped, &second_query, 12000),
        Err(ObservationQueryError::StalePreview)
    ));

    fixture.operator_sql(&format!("UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={} AND control_epoch={}",literal(workspace.as_str()),literal(old)));
    assert!(matches!(
        store.list_observed_requests(reader, &second_query, 12000),
        Err(ObservationQueryError::StalePreview)
    ));
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
         VALUES({w},{current},'request-session-a',true,false,12000,12000);
         UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={w} AND control_epoch={current};",
        w=literal(workspace.as_str()),current=literal(current),
    ));
    let only_old = ObservationRequestQuery {
        session_id: Some("request-session-a".into()),
        ..query.clone()
    };
    let safe = store
        .list_observed_requests(reader, &only_old, 12000)
        .unwrap();
    assert_eq!(safe.requests.len(), 1);
    assert!(
        !serde_json::to_string(&safe)
            .unwrap()
            .contains("recovery-request-sensitive-sentinel")
    );
    fixture.operator_sql(&format!(
        "UPDATE hiroute.observation_query_session_tombstone SET content_only=false WHERE workspace={w} AND control_epoch={current} AND session_id='request-session-a';
         UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={w} AND control_epoch={current};",
        w=literal(workspace.as_str()),current=literal(current),
    ));
    assert!(
        store
            .list_observed_requests(reader, &only_old, 12000)
            .unwrap()
            .requests
            .is_empty()
    );
    row(
        fixture,
        workspace,
        old,
        "request-page-integrity",
        "integrity-session",
        9800,
        "run-visible",
    );
    fixture.operator_sql(&format!(
        "UPDATE hiroute.observation_query_relation SET body=jsonb_set(body::jsonb,'{{workspace_id}}','\"foreign-workspace\"')::text WHERE workspace={} AND control_epoch={} AND request_id='request-page-integrity'",
        literal(workspace.as_str()),literal(old),
    ));
    assert!(matches!(
        store.list_observed_requests(
            reader,
            &ObservationRequestQuery {
                request_id: Some("request-page-integrity".into()),
                ..query.clone()
            },
            12000
        ),
        Err(ObservationQueryError::Corrupt)
    ));
    row(
        fixture,
        workspace,
        current,
        "request-page-b",
        "request-session-b",
        9900,
        "run-visible",
    );
    assert!(matches!(
        store.list_observed_requests(reader, &query, 12000),
        Err(ObservationQueryError::Corrupt)
    ));
}
