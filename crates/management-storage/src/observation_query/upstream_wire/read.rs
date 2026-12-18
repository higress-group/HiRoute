//! Owner-visible pages of independently retained upstream evidence.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use hiroute_domain::{LogicalRequestId, ObservationReaderContext};

const PAGE_BYTES: usize = 2 * MAX_BODY_BYTES;
static READERS: Semaphore = Semaphore::const_new(4);

#[derive(Debug, Serialize)]
pub struct UpstreamWireCaptureRecord<T = serde_json::Value> {
    pub capture_id: String,
    pub attempt_ordinal: u32,
    pub payload: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct UpstreamWireCapturePage<T = serde_json::Value> {
    pub attempts: Vec<UpstreamWireCaptureRecord<T>>,
    pub next_after_attempt: Option<u32>,
}

impl<T> UpstreamWireCapturePage<T> {
    fn map<U>(
        self,
        convert: impl Fn(T) -> Result<U, Error>,
    ) -> Result<UpstreamWireCapturePage<U>, Error> {
        Ok(UpstreamWireCapturePage {
            attempts: self
                .attempts
                .into_iter()
                .map(|record| {
                    Ok(UpstreamWireCaptureRecord {
                        capture_id: record.capture_id,
                        attempt_ordinal: record.attempt_ordinal,
                        expires_at_ms: record.expires_at_ms,
                        payload: convert(record.payload)?,
                    })
                })
                .collect::<Result<_, Error>>()?,
            next_after_attempt: self.next_after_attempt,
        })
    }
}

#[derive(Serialize)]
struct CompactBody {
    bytes_base64: String,
    observed_bytes: String,
    complete: bool,
    truncated: bool,
}

impl From<Body> for CompactBody {
    fn from(body: Body) -> Self {
        Self {
            bytes_base64: STANDARD.encode(body.bytes),
            observed_bytes: body.observed_bytes.to_string(),
            complete: body.complete,
            truncated: body.truncated,
        }
    }
}

#[derive(Serialize)]
struct CompactCapture {
    schema_version: String,
    request_id: String,
    attempt_ordinal: u32,
    upstream_protocol: String,
    profile_digest: String,
    streaming: bool,
    request: CompactBody,
    response: CompactBody,
    #[serde(skip_serializing_if = "ResponseStatus::is_missing")]
    response_status: ResponseStatus,
}

impl From<Capture> for CompactCapture {
    fn from(capture: Capture) -> Self {
        Self {
            schema_version: capture.schema_version,
            request_id: capture.request_id,
            attempt_ordinal: capture.attempt_ordinal,
            upstream_protocol: capture.upstream_protocol,
            profile_digest: capture.profile_digest,
            streaming: capture.streaming,
            request: capture.request.into(),
            response: capture.response.into(),
            response_status: capture.response_status,
        }
    }
}

impl PgObservationStore {
    pub fn upstream_wire_captures(
        &self,
        reader: &ObservationReaderContext,
        request_id: &LogicalRequestId,
        after_attempt: Option<u32>,
        limit: u16,
        now_ms: i64,
    ) -> Result<UpstreamWireCapturePage, Error> {
        self.read_wire_page(reader, request_id, after_attempt, limit, now_ms, |page| {
            page.map(|capture| serde_json::to_value(capture).map_err(|_| Error::Corrupt))
        })
    }

    /// Serialize body arrays directly for older Consoles, avoiding one JSON Value
    /// allocation per byte. New Consoles request compact byte strings instead.
    pub fn upstream_wire_captures_json(
        &self,
        reader: &ObservationReaderContext,
        request_id: &LogicalRequestId,
        after_attempt: Option<u32>,
        limit: u16,
        now_ms: i64,
        compact: bool,
    ) -> Result<Vec<u8>, Error> {
        self.read_wire_page(
            reader,
            request_id,
            after_attempt,
            limit,
            now_ms,
            move |page| {
                if compact {
                    let page = page.map(|capture| Ok(CompactCapture::from(capture)))?;
                    serde_json::to_vec(&page)
                } else {
                    serde_json::to_vec(&page)
                }
                .map_err(|_| Error::Corrupt)
            },
        )
    }

    fn read_wire_page<T: Send + 'static>(
        &self,
        reader: &ObservationReaderContext,
        request_id: &LogicalRequestId,
        after_attempt: Option<u32>,
        limit: u16,
        now_ms: i64,
        render: impl FnOnce(UpstreamWireCapturePage<Capture>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        reader.check(now_ms, true, false)?;
        if limit == 0 || limit > 4 {
            return Err(Error::InvalidQuery);
        }
        let r = reader.clone();
        let request = request_id.clone();
        let current = self.epoch.clone();
        let bound = self.read_workspace.clone();
        let started = Instant::now();
        self.bridge.run(read_deadline(&r), move |pool| async move {
            let permit = READERS.try_acquire().map_err(|_| Error::ReaderBusy)?;
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true).start().await.map_err(storage)?;
            let target = recovery::target(&tx, bound.as_ref(), &r, &current, &request, true).await?;
            let epoch = &target.epoch;
            queries::authorize(&tx, &r, epoch, request.as_str(), now_ms).await?;
            let visible = visibility(&tx, r.workspace().as_str(), epoch).await?;
            let rows = tx.query(
                "SELECT c.capture_id,c.attempt_ordinal,c.body,c.digest,
                        LEAST(c.expires_at_ms,r.started_at_ms+COALESCE(u.retention_days,7)::bigint*86400000)
                 FROM observation_upstream_wire c JOIN observation_query_request r
                   USING(workspace,control_epoch,request_id)
                 LEFT JOIN observation_tier2_usage u USING(workspace,control_epoch)
                 WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=$3
                   AND c.attempt_ordinal>$4 AND c.expires_at_ms>$5
                   AND r.started_at_ms>GREATEST($5::bigint-COALESCE(u.retention_days,7)::bigint*86400000,u.expired_before_ms)
                   AND NOT EXISTS(SELECT 1 FROM observation_query_tombstone
                     WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)
                 ORDER BY c.attempt_ordinal LIMIT $6",
                &[&r.workspace().as_str(),&epoch,&request.as_str(),&after_attempt.map_or(-1,i64::from),
                  &now_ms,&(i64::from(limit)+1)],
            ).await.map_err(storage)?;
            tx.commit().await.map_err(storage)?;
            drop(db);
            let (value, expires) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let mut attempts = Vec::new();
                let mut remaining = PAGE_BYTES;
                let mut more = false;
                let mut expires = i64::MAX;
                for row in rows {
                    if attempts.len() == usize::from(limit) {
                        more = true;
                        break;
                    }
                    let body: &[u8] = row.get(2);
                    let attempt_ordinal = u32::try_from(row.get::<_, i64>(1)).map_err(storage)?;
                    let payload = codec::read_capture(body, row.get(3), request.as_str(), attempt_ordinal)?;
                    let bytes = payload.request.bytes.len() + payload.response.bytes.len();
                    if bytes > remaining {
                        more = true;
                        break;
                    }
                    remaining -= bytes;
                    let expires_at_ms: i64 = row.get(4);
                    expires = expires.min(expires_at_ms);
                    attempts.push(UpstreamWireCaptureRecord {
                        capture_id: row.get(0), attempt_ordinal, payload, expires_at_ms: Some(expires_at_ms),
                    });
                }
                let next_after_attempt = if more { attempts.last().map(|record| record.attempt_ordinal) } else { None };
                Ok::<_, Error>((render(UpstreamWireCapturePage { attempts, next_after_attempt })?, expires))
            }).await.map_err(storage)??;
            let db = pool.get().await.map_err(storage)?;
            check_visibility(&db, r.workspace().as_str(), epoch, visible).await?;
            recovery::check(&db, r.workspace(), &current, &target).await?;
            let finished_ms = now_ms.saturating_add(started.elapsed().as_millis().min(i64::MAX as u128) as i64);
            if expires <= finished_ms {
                return Err(Error::StalePreview);
            }
            r.check(finished_ms, true, false)?;
            Ok(value)
        })
    }
}
