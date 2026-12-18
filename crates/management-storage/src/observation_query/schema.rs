use super::*;
/// Current projection schemas are management-owned. An unexpected prior shape
/// is preserved and rejected, never silently treated as an empty fresh store.
pub(super) async fn validate(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
) -> Result<(), PgError> {
    capture_storage::validate_schema(client, schema, false).await?;
    upstream_wire::validate_schema(client, schema, false).await?;
    managed_text::validate(client, schema, false).await?;
    capacity_import::validate_schema(client, schema, false).await?;
    analysis::recovery::validate_schema(client, schema, false).await?;
    validate_shape(client, schema, Some(2), true, true).await?;
    let installed: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=$1
               AND table_name='observation_query_request' AND column_name='content_capture_enabled'
               AND data_type='boolean' AND is_nullable='YES' AND column_default IS NULL)
             AND EXISTS(SELECT 1 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
               JOIN pg_namespace n ON n.oid=c.relnamespace
               WHERE n.nspname=$1 AND c.relname='observation_tier2_event'
                 AND t.tgname='observation_tier2_legacy_receipts_read_only' AND t.tgenabled IN ('O','A'))
             AND EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=$1
               AND table_name='observation_tier2_capture' AND column_name='input_anchor'
               AND data_type='jsonb' AND is_nullable='YES' AND column_default IS NULL)",
            &[&schema],
        )
        .await
        .map_err(PgError::database)?
        .try_get(0)
        .map_err(|_| PgError::Schema)?;
    if !installed {
        return Err(PgError::Schema);
    }
    Ok(())
}

/// T35 is additive to the complete admitted T95 layout. An absent T35
/// namespace can be installed; a partial/wrong-kind namespace is preserved.
pub(super) async fn before_install(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
) -> Result<(), PgError> {
    let tier2:bool=client.query_one("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname LIKE 'observation_tier2_%')",&[&schema]).await.map_err(PgError::database)?.get(0);
    let registrations: bool = client.query_one("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2::text[]::name[]))", &[&schema,&vec!["observation_tier2_grant","observation_tier2_binding","observation_tier2_revoked"]]).await.map_err(PgError::database)?.get(0);
    capture_storage::validate_schema(client, schema, true).await?;
    upstream_wire::validate_schema(client, schema, true).await?;
    managed_text::validate(client, schema, true).await?;
    capacity_import::validate_schema(client, schema, true).await?;
    analysis::recovery::validate_schema(client, schema, true).await?;
    let capacity_rejections: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
                           WHERE n.nspname=$1 AND c.relname='observation_tier2_capacity_rejection')",
            &[&schema],
        )
        .await
        .map_err(PgError::database)?
        .get(0);
    let tier2_version = if tier2 {
        let receipts: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
                 WHERE n.nspname=$1 AND c.relname IN ('observation_tier2_receipt',
                     'observation_tier2_receipt_stream','observation_tier2_receipt_compaction'))",
                &[&schema],
            )
            .await
            .map_err(PgError::database)?
            .get(0);
        Some(if receipts { 2 } else { 1 })
    } else {
        None
    };
    validate_shape(
        client,
        schema,
        tier2_version,
        registrations,
        capacity_rejections,
    )
    .await
}

async fn validate_shape(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
    tier2_version: Option<i32>,
    with_registrations: bool,
    with_capacity_rejections: bool,
) -> Result<(), PgError> {
    let tables: &[(&str, &[&str])] = &[
        ("observation_query_version", &["singleton", "version"]),
        (
            "observation_query_authority",
            &["workspace", "control_epoch", "fingerprint"],
        ),
        (
            "observation_query_delete_job",
            &["workspace", "control_epoch", "change_digest", "outcome"],
        ),
        (
            "observation_query_execution_delivery",
            &[
                "position",
                "workspace",
                "control_epoch",
                "producer_epoch",
                "sequence",
                "stream_id",
                "event_id",
                "digest",
            ],
        ),
        (
            "observation_query_legacy_session",
            &[
                "workspace",
                "control_epoch",
                "session_id",
                "agent_id",
                "correlation",
                "started_at_ms",
                "updated_at_ms",
                "facts_completeness",
                "content_completeness",
                "tombstone_reason",
            ],
        ),
        (
            "observation_query_turn_member",
            &["workspace", "control_epoch", "request_id", "state"],
        ),
        (
            "observation_query_transcript",
            &[
                "workspace",
                "control_epoch",
                "request_id",
                "transcript_root",
                "root",
                "parent_root",
                "occurred_at_ms",
            ],
        ),
        (
            "observation_query_meta",
            &[
                "workspace",
                "control_epoch",
                "revision",
                "visibility",
                "quality_revision",
                "relation_revision",
                "numeric_revision",
            ],
        ),
        (
            "observation_query_request",
            &[
                "workspace",
                "control_epoch",
                "request_id",
                "session_id",
                "turn_id",
                "receipt_id",
                "receipt",
                "facts_completeness",
                "content_completeness",
                "started_at_ms",
                "updated_at_ms",
                "plan_id",
                "plan_revision",
                "finished_at_ms",
                "accepted_ordinal",
                "summary",
                "valuation",
                "billing",
                "quality",
                "timeline_facts",
                "traffic_kind",
                "correlation",
                "session_scope",
            ],
        ),
        (
            "observation_query_fact",
            &[
                "id",
                "workspace",
                "control_epoch",
                "request_id",
                "stream_id",
                "sequence",
                "safe_fact",
            ],
        ),
        (
            "observation_query_relation",
            &[
                "workspace",
                "control_epoch",
                "request_id",
                "body",
                "scope_digest",
                "run_id",
                "conflicted",
            ],
        ),
        (
            "observation_query_content",
            &[
                "workspace",
                "control_epoch",
                "request_id",
                "content_id",
                "page",
                "catalog",
                "legacy_message",
                "id",
                "expires_at_ms",
            ],
        ),
        (
            "observation_query_content_chunk",
            &[
                "workspace",
                "control_epoch",
                "request_id",
                "content_id",
                "ordinal",
                "start_byte",
                "body",
                "search_start",
                "folded",
                "offsets",
                "grams",
            ],
        ),
        (
            "observation_query_tombstone",
            &[
                "workspace",
                "control_epoch",
                "request_id",
                "session_id",
                "content_only",
                "delete_rollups",
                "deleted_at_ms",
            ],
        ),
        (
            "observation_query_session_tombstone",
            &[
                "workspace",
                "control_epoch",
                "session_id",
                "content_only",
                "delete_rollups",
                "deleted_at_ms",
                "through_ms",
            ],
        ),
        (
            "observation_query_content_tombstone",
            &["workspace", "control_epoch", "request_id", "content_id"],
        ),
        (
            "observation_query_archive",
            &[
                "id",
                "workspace",
                "control_epoch",
                "session_id",
                "day",
                "plan_id",
                "aggregate",
            ],
        ),
        (
            "observation_query_quality_owner",
            &[
                "workspace",
                "control_epoch",
                "segment_id",
                "first_request_id",
                "first_turn_ordinal",
                "execution_witness",
                "session_id",
                "plan_id",
            ],
        ),
        (
            "observation_query_quality_member",
            &["workspace", "control_epoch", "segment_id", "request_id"],
        ),
        (
            "observation_query_attempt_model",
            &["workspace", "control_epoch", "request_id", "model"],
        ),
    ];
    let tables = tables
        .iter()
        .chain(analysis::TABLES.iter())
        .chain(tier2::TABLES.iter().filter(|(name, _)| {
            tier2_version.is_some()
                && (tier2_version == Some(2)
                    || !matches!(
                        *name,
                        "observation_tier2_receipt"
                            | "observation_tier2_receipt_stream"
                            | "observation_tier2_receipt_compaction"
                    ))
                && (with_capacity_rejections || *name != "observation_tier2_capacity_rejection")
                && (with_registrations
                    || !matches!(
                        *name,
                        "observation_tier2_grant"
                            | "observation_tier2_binding"
                            | "observation_tier2_revoked"
                    ))
        }));
    let names = tables.clone().map(|(name, _)| *name).collect::<Vec<_>>();
    let count: i64 = client.query_one(
        "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2::text[]::name[]) AND c.relkind='r'",
        &[&schema, &names],
    ).await.map_err(PgError::database)?.get(0);
    if count != names.len() as i64 {
        return Err(PgError::Schema);
    }
    let columns = client
        .query(
            "SELECT table_name,column_name FROM information_schema.columns WHERE table_schema=$1",
            &[&schema],
        )
        .await
        .map_err(PgError::database)?;
    let found = columns
        .into_iter()
        .map(|r| {
            Ok((
                r.try_get::<_, String>(0).map_err(|_| PgError::Schema)?,
                r.try_get::<_, String>(1).map_err(|_| PgError::Schema)?,
            ))
        })
        .collect::<Result<std::collections::BTreeSet<_>, PgError>>()?;
    for &(table, columns) in tables {
        for column in columns {
            if !found.contains(&(table.into(), (*column).into())) {
                return Err(PgError::Schema);
            }
        }
    }
    let row = client
        .query_one(
            "SELECT version FROM observation_query_version WHERE singleton=true",
            &[],
        )
        .await
        .map_err(PgError::database)?;
    if row.try_get::<_, i32>(0).map_err(|_| PgError::Schema)? != 1 {
        return Err(PgError::Schema);
    }
    if let Some(expected_version) = tier2_version {
        let version: i32 = client
            .query_one(
                "SELECT version FROM observation_tier2_version WHERE singleton=true",
                &[],
            )
            .await
            .map_err(PgError::database)?
            .try_get(0)
            .map_err(|_| PgError::Schema)?;
        if version != expected_version {
            return Err(PgError::Schema);
        }
    }
    Ok(())
}
