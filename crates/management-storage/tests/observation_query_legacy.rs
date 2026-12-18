//! CLI DTO parity over the acknowledged Gateway prefix, with live fixture dates.
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::{PgConfig, PgPool, observation_query::PgObservationStore};
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
#[path = "support/observation_content.rs"]
mod observation_content;
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod recovery_fixture;
#[path = "support/restored_legacy_details.rs"]
mod restored_legacy_details;

#[derive(serde::Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: Version,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(serde::Deserialize)]
struct Version {
    workspace_id: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}

// The CLI uses the transaction clock. Move the fixture's observations together
// into its live window for both stores, retaining the original price evidence,
// delivery order and sequence holes. The original capture stays on disk.
fn align_observation_times(input: &mut [Captured]) {
    let latest = input
        .iter()
        .map(|item| {
            let event: Value = serde_json::from_slice(&item.body).unwrap();
            event["occurred_at_unix_nanos"].as_u64().unwrap()
        })
        .max()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let shift = u64::try_from(now.as_nanos())
        .unwrap()
        .saturating_sub(latest);
    for item in input {
        assert_eq!(Sha256::digest(&item.body)[..], item.digest);
        let mut event: Value = serde_json::from_slice(&item.body).unwrap();
        let timestamp = event["occurred_at_unix_nanos"].as_u64().unwrap();
        event["occurred_at_unix_nanos"] = (timestamp + shift).into();
        item.body = serde_json::to_vec(&event).unwrap();
        item.digest = Sha256::digest(&item.body).to_vec();
    }
}
fn config(role: &str) -> PgConfig {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert!(
        std::path::Path::new(manifest["root"].as_str().unwrap())
            .join(".hiroute-management-pg-fixture")
            .is_file()
    );
    serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}
#[test]
#[ignore = "requires isolated owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_default_cli_session_and_receipt_reads_match_local_acknowledged_prefix() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let migrate = PgPool::open(config("migrate")).await.unwrap();
        migrate.bootstrap("hiroute_runtime").await.unwrap();
        migrate.install_tier1_schema().await.unwrap();
        migrate.install_observation_query_schema().await.unwrap();
        let pool = PgPool::open(config("runtime")).await.unwrap();
        let epoch = format!(
            "legacy-cli-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut captured: Vec<Captured> = serde_json::from_slice(
            &std::fs::read(std::env::var("HIROUTE_WAL_CAPTURE").unwrap()).unwrap(),
        )
        .unwrap();
        align_observation_times(&mut captured);
        let records = captured
            .into_iter()
            .map(|r| UsageRecord {
                producer_epoch: r.epoch,
                sequence: r.sequence,
                event_id: r.id,
                request_id: r.request,
                stream: UsageStream::ExecutionFact as i32,
                bundle_version: Some(BundleVersion {
                    workspace_id: r.version.workspace_id,
                    control_epoch: epoch.clone(),
                    bundle_revision: r.version.bundle_revision,
                    bundle_sha256: r.version.bundle_sha256,
                }),
                envelope_schema: r.schema,
                envelope_sha256: r.digest,
                envelope: r.body,
            })
            .collect::<Vec<_>>();
        let committed = pool
            .commit_tier1_batch(
                WorkspaceId::DEFAULT,
                &epoch,
                &ReportUsageBatchRequest {
                    instance: None,
                    control_epoch: epoch.clone(),
                    batch_id: "legacy-default-cli".into(),
                    records: records.clone(),
                },
            )
            .await
            .unwrap();
        let temporary = tempfile::tempdir().unwrap();
        let authority = DigestAuthority::new([61; 32]);
        let local = LocalObservationStore::open(temporary.path().join("oracle"), authority.clone())
            .unwrap();
        let mut visible = 0;
        let mut now = 0;
        let mut first_fact = None;
        for record in &records {
            if !committed.committed.iter().any(|w| {
                w.producer_epoch == record.producer_epoch
                    && w.stream == record.stream
                    && record.sequence <= w.through_sequence
            }) {
                continue;
            }
            let fact = project_execution_payload(&record.envelope).unwrap();
            now = now.max(fact.occurred_at_ms().unwrap());
            if first_fact.is_none() {
                first_fact = Some(fact.clone());
            }
            let outcome = local.ingest_fact(&fact, &[]).unwrap();
            assert!(
                matches!(outcome, IngestOutcome::Ack(_)),
                "oracle rejects {:?}",
                outcome
            );
            visible += 1;
        }
        assert_eq!(visible, 48);
        let workspace = WorkspaceId::default();
        let pg = PgObservationStore::open(
            config("runtime"),
            epoch.clone(),
            Arc::new(authority.clone()),
        )
        .unwrap();
        let query = SessionListQueryV1 {
            include_unlinked: true,
            ..Default::default()
        };
        // The fixture has no capture loss. SQLite's historical missing-terminal
        // heuristic is outside the PG contract; the other fields still match.
        let local_sessions = |query: &SessionListQueryV1| {
            let mut page = local.list_sessions(&workspace, query).unwrap();
            for session in &mut page.sessions {
                session.content_completeness =
                    missing_capture_is_unknown(session.content_completeness);
            }
            page
        };
        let local_session = |session: &SessionId, mode| {
            let mut detail = local.get_session(&workspace, session, mode).unwrap();
            detail.summary.content_completeness =
                missing_capture_is_unknown(detail.summary.content_completeness);
            detail
        };
        let expected = local_sessions(&query);
        let actual = pg.list_sessions(&workspace, &query).unwrap();
        assert!(!expected.sessions.is_empty());
        assert_eq!(actual, expected);
        for filter in [
            ModelSwitchFilter::Any,
            ModelSwitchFilter::Only,
            ModelSwitchFilter::Exclude,
        ] {
            let filtered = SessionListQueryV1 {
                model_switch: filter,
                ..query.clone()
            };
            assert_eq!(
                pg.list_sessions(&workspace, &filtered).unwrap(),
                local_sessions(&filtered)
            );
        }
        assert_eq!(
            pg.list_sessions(&workspace, &SessionListQueryV1::default())
                .unwrap(),
            local_sessions(&SessionListQueryV1::default())
        );
        let mut receipt_ids = Vec::new();
        for session in &expected.sessions {
            for mode in [
                ContentMode::None,
                ContentMode::Messages,
                ContentMode::MessagesAndTools,
            ] {
                assert_eq!(
                    pg.get_session(&workspace, &session.session_id, mode)
                        .unwrap(),
                    local_session(&session.session_id, mode)
                );
            }
            let detail = pg
                .get_session(&workspace, &session.session_id, ContentMode::None)
                .unwrap();
            for id in detail.turns.iter().flat_map(|t| &t.receipt_ids) {
                assert_eq!(
                    pg.get_receipt(&workspace, id).unwrap(),
                    local.get_receipt(&workspace, id).unwrap()
                );
                receipt_ids.push(id.clone());
            }
        }
        assert_eq!(receipt_ids.len(), 3);
        let fact = first_fact.unwrap();
        let content_session = &fact.correlation.conversation_id;
        let body = format!("{}NeEdLe 甲İ乙", "x".repeat(64 * 1024 - 3));
        let content_at = now + 10;
        let root = observation_content::ingest_local(&local, &authority, &fact, &body, content_at);
        pool.put_observation_text(
            &workspace,
            &epoch,
            &fact.correlation.request_id,
            "content-example",
            "message-example",
            ConversationContentDirectionV2::RequestInput,
            &body,
            content_at + hiroute_observation::managed_text::RETENTION_MS,
            &authority,
        )
        .await
        .unwrap();
        pool.put_observation_catalog_entry(
            &workspace,
            &epoch,
            &ObservationCatalogEntryV2 {
                request_id: fact.correlation.request_id.clone(),
                content_id: "content-example".into(),
                message_occurrence_id: "message-example".into(),
                message_ordinal: 0,
                part_ordinal: 0,
                role: "user".into(),
                kind: "text".into(),
                direction: "request_input".into(),
                fork_id: "fork-request".into(),
                media_type: "text/plain".into(),
                byte_count: body.len() as u64,
                state: "complete".into(),
                downstream_delivery: None,
                attempt_id: None,
                capture: None,
            },
        )
        .await
        .unwrap();
        pool.put_observation_transcript_root(
            &workspace,
            &epoch,
            &ObservationTranscriptRootV2 {
                transcript_root: root,
                request_id: fact.correlation.request_id.clone(),
                fork_id: "fork-request".into(),
                direction: "request_input".into(),
                state: "finish".into(),
            },
            None,
            content_at,
        )
        .await
        .unwrap();
        let authentic = local
            .get_session(&workspace, content_session, ContentMode::MessagesAndTools)
            .unwrap();
        let message = authentic
            .turns
            .iter()
            .flat_map(|turn| &turn.messages)
            .next()
            .unwrap();
        assert_eq!(message.bytes, body.as_bytes());
        assert_eq!(
            pg.get_session(&workspace, content_session, ContentMode::MessagesAndTools)
                .unwrap_err(),
            ObservationQueryError::Unavailable,
            "a text blob plus catalog cannot invent the missing legacy message metadata"
        );
        let mut metadata = message.clone();
        metadata.bytes.clear();
        pool.put_observation_legacy_message_metadata(&workspace, &epoch, &metadata)
            .await
            .unwrap();
        for mode in [
            ContentMode::None,
            ContentMode::Messages,
            ContentMode::MessagesAndTools,
        ] {
            assert_eq!(
                pg.get_session(&workspace, content_session, mode).unwrap(),
                local_session(content_session, mode)
            );
        }
        restored_legacy_details::assert_reads(
            &pg,
            &workspace,
            &epoch,
            content_session,
            &authority,
            content_at,
        )
        .await;
        let searched = SessionListQueryV1 {
            query: Some("needle".into()),
            include_unlinked: true,
            ..Default::default()
        };
        assert_eq!(
            pg.list_sessions(&workspace, &searched).unwrap(),
            local_sessions(&searched),
            "the needle spans a PG body-block boundary"
        );

        let missing = SessionId::parse("absent-legacy-session").unwrap();
        assert_eq!(
            pg.get_session(&workspace, &missing, ContentMode::None)
                .unwrap_err(),
            ObservationQueryError::NotFound
        );
        let foreign = WorkspaceId::parse("foreign-legacy-workspace").unwrap();
        assert!(
            pg.list_sessions(&foreign, &query)
                .unwrap()
                .sessions
                .is_empty()
        );
        assert_eq!(
            pg.get_receipt(&foreign, &receipt_ids[0]).unwrap_err(),
            ObservationQueryError::NotFound
        );
        let bad = SessionListQueryV1 {
            from_ms: Some(2),
            to_ms: Some(1),
            ..query.clone()
        };
        assert_eq!(
            pg.list_sessions(&workspace, &bad).unwrap_err(),
            ObservationQueryError::InvalidQuery
        );
        now = content_at;
        let session = content_session;
        let principal = ObservationPrincipalV1::local_user(workspace.clone());
        let spec = SessionDeletionSpecV1 {
            workspace_id: workspace.clone(),
            session_id: session.clone(),
            data_class: DeletionDataClass::ContentOnly,
            delete_rollups: false,
        };
        let local_preview = local
            .preview_session_deletion_v2(&principal, &spec, now + 1)
            .unwrap();
        local
            .apply_session_deletion_v2(
                &principal,
                &local_preview,
                &local_preview.change_digest,
                now + 2,
            )
            .unwrap();
        let pg_preview = pg
            .preview_session_deletion_v2(&principal, &spec, now + 1)
            .unwrap();
        pg.apply_session_deletion_v2(&principal, &pg_preview, &pg_preview.change_digest, now + 2)
            .unwrap();
        assert_eq!(
            pg.get_session(&workspace, session, ContentMode::None)
                .unwrap(),
            local
                .get_session(&workspace, session, ContentMode::None)
                .unwrap()
        );
        for id in &receipt_ids {
            assert_eq!(
                pg.get_receipt(&workspace, id).is_ok(),
                local.get_receipt(&workspace, id).is_ok()
            );
        }
        let spec = SessionDeletionSpecV1 {
            data_class: DeletionDataClass::FactsAndContent,
            ..spec
        };
        let local_preview = local
            .preview_session_deletion_v2(&principal, &spec, now + 3)
            .unwrap();
        local
            .apply_session_deletion_v2(
                &principal,
                &local_preview,
                &local_preview.change_digest,
                now + 4,
            )
            .unwrap();
        let pg_preview = pg
            .preview_session_deletion_v2(&principal, &spec, now + 3)
            .unwrap();
        pg.apply_session_deletion_v2(&principal, &pg_preview, &pg_preview.change_digest, now + 4)
            .unwrap();
        assert_eq!(
            pg.list_sessions(&workspace, &query).unwrap(),
            local_sessions(&query)
        );
        assert_eq!(
            pg.get_session(&workspace, session, ContentMode::None)
                .unwrap(),
            local
                .get_session(&workspace, session, ContentMode::None)
                .unwrap()
        );
        drop(pg);
        let reopened = PgObservationStore::open(
            config("runtime"),
            epoch,
            Arc::new(DigestAuthority::new([61; 32])),
        )
        .unwrap();
        assert_eq!(
            reopened.list_sessions(&workspace, &query).unwrap(),
            local_sessions(&query)
        );
    });
}

fn missing_capture_is_unknown(state: ContentCompleteness) -> ContentCompleteness {
    match state {
        ContentCompleteness::Partial => ContentCompleteness::Unknown,
        state => state,
    }
}
