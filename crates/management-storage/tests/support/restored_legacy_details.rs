//! Current CLI DTOs over an explicitly seeded operator recovery lineage.
//! This extends original acknowledged Gateway input; it is not a restore drill.
use super::recovery_fixture::Fixture;
use hiroute_domain::*;
use hiroute_management_storage::{PgPool, observation_query::PgObservationStore};
use hiroute_observation::DigestAuthority;
use std::sync::Arc;

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub(super) async fn assert_reads(
    original: &PgObservationStore,
    workspace: &WorkspaceId,
    old: &str,
    session: &SessionId,
    authority: &DigestAuthority,
    now: i64,
) {
    let fixture = Fixture::load_native();
    let migration = PgPool::open(fixture.config("migrate")).await.unwrap();
    migration
        .bootstrap_control_repository("hiroute_runtime")
        .await
        .unwrap();
    migration
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    let expected = original
        .get_session(workspace, session, ContentMode::MessagesAndTools)
        .unwrap();
    let receipts = expected
        .turns
        .iter()
        .flat_map(|turn| &turn.receipt_ids)
        .cloned()
        .collect::<Vec<_>>();
    assert!(!receipts.is_empty());
    let current = format!("{old}-restored-cli");
    let w = literal(workspace.as_str());
    let old_sql = literal(old);
    let current_sql = literal(&current);
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.workspace_revision_heads(workspace_id,revision) VALUES({w},0) ON CONFLICT DO NOTHING;
         INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready) VALUES({w},{old_sql},true);
         INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready)
         VALUES({w},{current_sql},{old_sql},{current_sql},true);
         INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id)
         VALUES({w},{current_sql},'legacy-cli-component') ON CONFLICT(workspace_id) DO UPDATE SET control_epoch=excluded.control_epoch;
         CREATE TABLE IF NOT EXISTS hiroute.observation_recovery_lineage(
          workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL,
          checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL,
          read_epochs text[] NOT NULL,PRIMARY KEY(workspace,control_epoch));
         REVOKE ALL ON hiroute.observation_recovery_lineage FROM PUBLIC,hiroute_runtime;
         GRANT SELECT ON hiroute.observation_recovery_lineage TO hiroute_runtime;
         INSERT INTO hiroute.observation_recovery_lineage VALUES({w},{current_sql},{current_sql},{old_sql},repeat('b',64),ARRAY[{old_sql},{current_sql}]);"
    ));
    let mut recovered = PgObservationStore::open(
        fixture.config("runtime"),
        current.clone(),
        Arc::new(authority.clone()),
    )
    .unwrap();
    recovered.bind_recovery_reads(workspace).unwrap();
    assert_eq!(
        recovered
            .get_session(workspace, session, ContentMode::MessagesAndTools)
            .unwrap(),
        expected
    );
    for receipt in &receipts {
        assert_eq!(
            recovered.get_receipt(workspace, receipt).unwrap(),
            original.get_receipt(workspace, receipt).unwrap()
        );
    }
    let list = SessionListQueryV1 {
        include_unlinked: true,
        ..Default::default()
    };
    assert_eq!(
        recovered.list_sessions(workspace, &list).unwrap(),
        original.list_sessions(workspace, &list).unwrap()
    );
    let search = SessionListQueryV1 {
        query: Some("needle".into()),
        ..list.clone()
    };
    assert!(
        recovered
            .list_sessions(workspace, &search)
            .unwrap()
            .sessions
            .iter()
            .any(|item| item.session_id == *session)
    );
    let reader = ObservationReaderContext::local_user(
        workspace.clone(),
        "restored-routing-turns".into(),
        1,
        now + 60_000,
        true,
        true,
    )
    .unwrap();
    let timeline = RoutingTimelineQueryV1 {
        session_id: session.to_string(),
        after_watermark: None,
        limit: 200,
        include_presentation: true,
        include_decision_failure: true,
    };
    let before = original
        .observed_routing_timeline(&reader, &timeline, now)
        .unwrap();
    let restored = recovered
        .observed_routing_timeline(&reader, &timeline, now)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&restored.turns).unwrap(),
        serde_json::to_value(&before.turns).unwrap()
    );
    assert!(!restored.turns.is_empty());
    fixture.operator_sql(&format!("UPDATE hiroute.observation_query_meta SET revision=revision+1 WHERE workspace={w} AND control_epoch={old_sql}"));
    let continuation = RoutingTimelineQueryV1 {
        after_watermark: Some(restored.watermark),
        ..timeline.clone()
    };
    let refreshed = recovered
        .observed_routing_timeline(&reader, &continuation, now)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&refreshed.turns).unwrap(),
        serde_json::to_value(&before.turns).unwrap()
    );
    fixture.operator_sql(&format!("UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={w} AND control_epoch={old_sql}"));
    let stale = RoutingTimelineQueryV1 {
        after_watermark: Some(refreshed.watermark),
        ..timeline
    };
    assert!(matches!(
        recovered.observed_routing_timeline(&reader, &stale, now),
        Err(ObservationQueryError::StalePreview)
    ));
    let reopened_request = "current-cli-continuation";
    let sid = literal(session.as_str());
    let inserted = |request: &str, session: &str| {
        format!(
        "INSERT INTO hiroute.observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness)
         VALUES({w},{current_sql},{session},'','agent_supplied',{at},{at},'complete','unknown') ON CONFLICT DO NOTHING;
         INSERT INTO hiroute.observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,started_at_ms,updated_at_ms,facts_completeness,content_completeness,summary)
         VALUES({w},{current_sql},{request},{session},'current-turn',{at},{at},'complete','unknown','{{}}');",
        at=now+10,
    )
    };
    fixture.operator_sql(&inserted(&literal(reopened_request), &sid));
    let continued = recovered
        .get_session(workspace, session, ContentMode::None)
        .unwrap();
    assert_eq!(
        continued.summary.request_count,
        expected.summary.request_count + 1
    );
    assert!(continued.turns.iter().any(|turn| {
        turn.request_ids
            .iter()
            .any(|id| id.as_str() == reopened_request)
    }));
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
         VALUES({w},{current_sql},{sid},true,false,{now},{now});"
    ));
    let masked = recovered
        .get_session(workspace, session, ContentMode::MessagesAndTools)
        .unwrap();
    assert_eq!(
        masked.summary.content_completeness,
        ContentCompleteness::Deleted
    );
    assert!(masked.turns.iter().all(|turn| turn.messages.is_empty()));
    assert!(
        !recovered
            .list_sessions(workspace, &search)
            .unwrap()
            .sessions
            .iter()
            .any(|item| item.session_id == *session)
    );
    for receipt in &receipts {
        assert!(matches!(
            recovered.get_receipt(workspace, receipt),
            Err(ObservationQueryError::NotFound)
        ));
    }
    fixture.operator_sql(&format!("UPDATE hiroute.observation_query_session_tombstone SET content_only=false WHERE workspace={w} AND control_epoch={current_sql} AND session_id={sid}"));
    let masked = recovered
        .get_session(workspace, session, ContentMode::None)
        .unwrap();
    assert_eq!(masked.summary.request_count, 1);
    assert_eq!(masked.turns[0].request_ids[0].as_str(), reopened_request);
    let duplicate = original
        .get_receipt(workspace, &receipts[0])
        .unwrap()
        .request_id;
    fixture.operator_sql(&inserted(
        &literal(duplicate.as_str()),
        "'conflicting-other-session'",
    ));
    assert!(matches!(
        recovered.get_session(workspace, session, ContentMode::None),
        Err(ObservationQueryError::Corrupt)
    ));
    assert!(matches!(
        recovered.get_receipt(workspace, &receipts[0]),
        Err(ObservationQueryError::Corrupt)
    ));
    assert!(matches!(
        recovered.get_session(
            &WorkspaceId::parse("foreign-cli-workspace").unwrap(),
            session,
            ContentMode::None
        ),
        Err(ObservationQueryError::Unauthorized)
    ));
    // This helper leaves the original epoch's rows unchanged for the local oracle.
    drop(recovered);
    fixture.evidence(
        "restored-legacy-cli-details.json",
        &serde_json::json!({
            "scope":"Gateway prefix with shifted observation times plus seeded recovery lineage",
            "old_epoch":old,"current_epoch":current,"session":session,
            "original_turns_receipts_and_messages_preserved":true,"current_turn_merged":true,
            "current_content_and_full_fences_checked":true,"ambiguous_request_refused":true,
            "production_archive_restore_claimed":false,
        }),
    );
}
