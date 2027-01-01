use super::*;
use hiroute_domain::*;
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    visibility: i64,
    watermark: i64,
    last_at: i64,
    last_id: String,
}
impl PgObservationStore {
    pub(super) fn sessions(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationRequestQuery,
        now: i64,
    ) -> Result<ObservationSessionPageV2, Error> {
        reader.check(now, false, false)?;
        self.check_workspace(reader.workspace())?;
        if q.from_ms < 0 || q.from_ms >= q.to_ms || q.limit == 0 || q.limit > 200 {
            return Err(Error::InvalidQuery);
        }
        let reader = reader.clone();
        let q = q.clone();
        let epoch = self.epoch.clone();
        let authority = self.authority.clone();
        self.bridge
            .run(read_deadline(&reader), move |pool| async move {
                let mut db = pool.get_fast().await.map_err(storage)?;
                let tx = db
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(storage)?;
                let (page, visibility) =
                    session_page(&tx, &reader, &q, now, &epoch, &authority).await?;
                tx.commit().await.map_err(storage)?;
                check_visibility(&db, reader.workspace().as_str(), &epoch, visibility).await?;
                reader.check(now, false, false)?;
                Ok(page)
            })
    }
}

async fn session_page(
    tx: &tokio_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    q: &ObservationRequestQuery,
    now: i64,
    epoch: &str,
    authority: &hiroute_observation::DigestAuthority,
) -> Result<(ObservationSessionPageV2, i64), Error> {
    let workspace = reader.workspace().as_str();
    let visibility = visibility(tx, workspace, epoch).await?;
    let mut normalized = q.clone();
    normalized.cursor = None;
    let binding = CanonicalDigest::of(&("pg-sessions/v1", reader.binding()?, &epoch, &normalized))
        .map_err(storage)?
        .to_string();
    let cursor = if let Some(value) = &q.cursor {
        let cursor: Cursor = decode_cursor(authority, value)?;
        if cursor.binding != binding || cursor.visibility != visibility {
            return Err(Error::StalePreview);
        }
        cursor
    } else {
        let watermark = request_watermark(tx, workspace, epoch).await?;
        Cursor {
            binding,
            visibility,
            watermark,
            last_at: i64::MAX,
            last_id: String::new(),
        }
    };
    let runs = reader
        .allowed_runs()
        .map(|v| v.iter().cloned().collect::<Vec<_>>());
    let from = q.from_ms.max(
        now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1),
    );
    let cte = native_turns::scoped_cte("$3", "$4", Some("$5"), "$12");
    let request_state = content_state::read_sql("r", "$17");
    let sql = cte
        + &format!(
            include_str!("sessions/page.sql"),
            request_state = request_state,
            session_state = content_state::SESSION_SQL,
        );
    let rows = tx
        .query(
            &sql,
            &[
                &workspace,
                &epoch,
                &from,
                &q.to_ms,
                &cursor.watermark,
                &q.session_id,
                &q.request_id,
                &q.agent_id,
                &q.plan_id,
                &q.native_model,
                &q.outcome,
                &runs,
                &q.only_model_switch,
                &cursor.last_at,
                &cursor.last_id,
                &(i64::from(q.limit) + 1),
                &now,
            ],
        )
        .await
        .map_err(storage)?;
    let more = rows.len() > usize::from(q.limit);
    let mut sessions = Vec::new();
    for row in rows.into_iter().take(usize::from(q.limit)) {
        reader.check(now, false, false)?;
        sessions.push(ObservationSessionSummaryV2 {
            session_id: row.try_get("session_id").map_err(storage)?,
            agent_id: row.try_get("agent").map_err(storage)?,
            executor: row.try_get("executor").map_err(storage)?,
            first_request_at_ms: row.try_get("first_at").map_err(storage)?,
            last_request_at_ms: row.try_get("last_at").map_err(storage)?,
            request_count: u64::try_from(row.try_get::<_, i64>("requests").map_err(storage)?)
                .map_err(storage)?,
            fallback_request_count: u64::try_from(
                row.try_get::<_, i64>("fallback").map_err(storage)?,
            )
            .map_err(storage)?,
            unknown_model_request_count: u64::try_from(
                row.try_get::<_, i64>("unknown_model").map_err(storage)?,
            )
            .map_err(storage)?,
            content_completeness: decode(&format!(
                "\"{}\"",
                row.try_get::<_, String>("content").map_err(storage)?
            ))?,
            correlation_kind: decode(&format!(
                "\"{}\"",
                row.try_get::<_, String>("correlation").map_err(storage)?
            ))?,
        });
    }
    let next_cursor = if more {
        let last = sessions.last().ok_or(Error::Corrupt)?;
        Some(encode_cursor(
            authority,
            &Cursor {
                last_at: last.last_request_at_ms,
                last_id: last.session_id.clone(),
                ..cursor
            },
        )?)
    } else {
        None
    };
    Ok((
        ObservationSessionPageV2 {
            sessions,
            next_cursor,
        },
        visibility,
    ))
}
