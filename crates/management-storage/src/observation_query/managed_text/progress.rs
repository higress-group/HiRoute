//! Durable progress windows over the admitted T95 PostgreSQL store. Capture
//! timestamps, privacy generations and byte cursors retain the Local contract.
use super::*;

type ReadResult<T> = std::result::Result<T, ManagedTextProgressReadError>;
const RUN_BYTES: i64 = 1024 * 1024;
const GLOBAL_BYTES: i64 = 64 * 1024 * 1024;
const GLOBAL_BLOCKS: i64 = 4096;
const READ_BLOCKS: usize = 512;

#[derive(Clone, Copy)]
struct Header {
    created_ms: i64,
    segment: u64,
    head: u64,
    tail: u64,
}
struct Block {
    workspace: String,
    epoch: String,
    scope: String,
    segment: u64,
    start: u64,
    end: u64,
    bytes: Vec<u8>,
    hash: String,
}
enum Snapshot {
    Read(ManagedTextProgressRead),
    Evicted(ManagedTextProgressRecovery),
    Gap(ManagedTextProgressRecovery),
}

impl PgObservationStore {
    pub fn managed_text_progress_write_batch(
        &self,
        target: &ManagedTextProgressTarget,
        text: &str,
        reset_segment: bool,
        now_ms: i64,
    ) -> Result<ManagedTextProgressWriteOutcome> {
        let (key, deadline) = checked_target(target, now_ms)?;
        if text.len() > PROGRESS_BATCH_BYTES {
            return Err(ManagedTextError::Invalid);
        }
        if now_ms >= deadline {
            return Ok(ManagedTextProgressWriteOutcome::Hidden);
        }
        if text.is_empty() && !reset_segment {
            return Ok(ManagedTextProgressWriteOutcome::Noop);
        }
        let target = target.clone();
        let text = text.to_owned();
        let epoch = self.epoch.clone();
        self.text_run(move |pool| async move {
            let mut db = pool.get().await.map_err(failed)?;
            let tx = db.transaction().await.map_err(failed)?;
            progress_lock(&tx).await?;
            let (generation, cutoff) = lock(&tx, &target.scope, &epoch, &key).await?;
            if target.created_at_ms <= cutoff {
                return Ok(ManagedTextProgressWriteOutcome::Hidden);
            }
            let workspace = target.scope.workspace_id.as_str();
            let existing = header(&tx, workspace, &epoch, &key).await?;
            if existing.is_some_and(|h| h.created_ms != target.created_at_ms) {
                return Err(ManagedTextError::Conflict);
            }
            let mut h = match (existing, reset_segment) {
                (Some(previous), true) => {
                    tx.execute("DELETE FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3", &[&workspace,&epoch,&key]).await.map_err(failed)?;
                    Header { created_ms: previous.created_ms, segment: previous.segment.checked_add(1).filter(|v|*v<=i64::MAX as u64).ok_or(ManagedTextError::Invalid)?, head:0, tail:0 }
                }
                (Some(previous), false) => previous,
                (None, reset) => Header {created_ms:target.created_at_ms,segment:u64::from(reset),head:0,tail:0},
            };
            validate_header(h)?;
            tx.execute("INSERT INTO observation_managed_text_progress(workspace,control_epoch,scope,created_ms,segment,head,tail) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace,control_epoch,scope) DO UPDATE SET created_ms=excluded.created_ms,segment=excluded.segment,head=excluded.head,tail=excluded.tail",&[&workspace,&epoch,&key,&h.created_ms,&signed(h.segment)?,&signed(h.head)?,&signed(h.tail)?]).await.map_err(failed)?;
            if !text.is_empty() {
                append(&tx, workspace, &epoch, &key, &mut h, &text).await?;
                trim_scope(&tx,workspace,&epoch,&key).await?;
                trim_global(&tx,false).await?;
                trim_global(&tx,true).await?;
                h=header(&tx,workspace,&epoch,&key).await?.ok_or(ManagedTextError::Storage)?;
            }
            tx.commit().await.map_err(failed)?;
            Ok(ManagedTextProgressWriteOutcome::Committed {visibility_generation:generation,segment:h.segment,head:h.head,end:h.tail})
        })
    }

    pub fn managed_text_progress_read(
        &self,
        target: &ManagedTextProgressTarget,
        cursor: Option<ManagedTextProgressCursor>,
        max_bytes: usize,
    ) -> ReadResult<ManagedTextProgressRead> {
        self.progress_read_at(target, cursor, max_bytes, system_now()?, None)
    }

    fn progress_read_at(
        &self,
        target: &ManagedTextProgressTarget,
        cursor: Option<ManagedTextProgressCursor>,
        max_bytes: usize,
        now_ms: i64,
        privacy_override: Option<i64>,
    ) -> ReadResult<ManagedTextProgressRead> {
        if max_bytes == 0
            || max_bytes > PROGRESS_READ_MAX_BYTES
            || privacy_override.is_some_and(|now| now < now_ms)
        {
            return Err(ManagedTextProgressReadError::InvalidCursor);
        }
        let (key, deadline) =
            checked_target(target, now_ms).map_err(|_| ManagedTextProgressReadError::Storage)?;
        let target = target.clone();
        let epoch = self.epoch.clone();
        self.text_run(move |pool| async move {
            Ok(progress_snapshot(
                pool,
                &target,
                &epoch,
                &key,
                deadline,
                cursor,
                max_bytes,
                now_ms,
                privacy_override,
            )
            .await)
        })
        .map_err(|_| ManagedTextProgressReadError::Storage)?
    }

    pub fn managed_text_progress_gc(&self, now_ms: i64, limit: usize) -> Result<usize> {
        if now_ms < 0 || limit == 0 || limit > 200 {
            return Err(ManagedTextError::Invalid);
        }
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            progress_lock(&tx).await?;
            let rows=tx.query("SELECT b.workspace,b.control_epoch,b.scope,b.segment,b.start_byte,b.end_byte,b.body,b.digest FROM observation_managed_text_progress_block b JOIN observation_managed_text_progress p USING(workspace,control_epoch,scope) JOIN observation_managed_text_scope s USING(workspace,control_epoch,scope) WHERE b.control_epoch=$1 AND (p.created_ms<=$2::bigint-$3::bigint OR p.created_ms<=s.deleted_through_ms) ORDER BY b.order_seq LIMIT $4",&[&epoch,&now_ms,&RETENTION_MS,&(limit as i64)]).await.map_err(failed)?;
            for row in &rows{delete_block(&tx,&block(row)?).await?;}
            tx.commit().await.map_err(failed)?;Ok(rows.len())
        })
    }
}

async fn progress_lock(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute("SET LOCAL synchronous_commit=on")
        .await
        .map_err(failed)?;
    tx.query_one("SELECT next_order_seq FROM observation_managed_text_progress_clock WHERE singleton FOR UPDATE",&[]).await.map_err(failed)?;
    Ok(())
}
fn checked_target(target: &ManagedTextProgressTarget, now_ms: i64) -> Result<(String, i64)> {
    if now_ms < 0 || target.created_at_ms < 0 || target.created_at_ms > now_ms {
        return Err(ManagedTextError::Invalid);
    }
    Ok((
        scope_key(&target.scope)?,
        target
            .created_at_ms
            .checked_add(RETENTION_MS)
            .ok_or(ManagedTextError::Invalid)?,
    ))
}
fn validate_header(h: Header) -> Result<()> {
    if h.created_ms < 0
        || h.head > h.tail
        || h.tail > i64::MAX as u64
        || h.segment > i64::MAX as u64
    {
        return Err(ManagedTextError::Storage);
    }
    Ok(())
}
async fn header(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    key: &str,
) -> Result<Option<Header>> {
    tx.query_opt("SELECT created_ms,segment,head,tail FROM observation_managed_text_progress WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&workspace,&epoch,&key]).await.map_err(failed)?.map(|row|{
        let h=Header{created_ms:row.get(0),segment:unsigned(row.get(1))?,head:unsigned(row.get(2))?,tail:unsigned(row.get(3))?};validate_header(h)?;Ok(h)
    }).transpose()
}
fn validate_block(start: u64, end: u64, bytes: &[u8], hash: &str) -> Result<()> {
    if bytes.is_empty()
        || bytes.len() > PROGRESS_BATCH_BYTES
        || end.checked_sub(start) != Some(bytes.len() as u64)
        || std::str::from_utf8(bytes).is_err()
        || digest(bytes) != hash
    {
        return Err(ManagedTextError::Storage);
    }
    Ok(())
}
fn prefix_boundary(text: &str, limit: usize) -> usize {
    let mut end = text.len().min(limit);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1
    }
    end
}
async fn allocate_order(tx: &Transaction<'_>) -> Result<i64> {
    let current: i64 = tx
        .query_one(
            "SELECT next_order_seq FROM observation_managed_text_progress_clock WHERE singleton",
            &[],
        )
        .await
        .map_err(failed)?
        .get(0);
    let next = current
        .checked_add(1)
        .filter(|v| *v >= 0)
        .ok_or(ManagedTextError::Storage)?;
    let changed=tx.execute("UPDATE observation_managed_text_progress_clock SET next_order_seq=$2 WHERE singleton AND next_order_seq=$1",&[&current,&next]).await.map_err(failed)?;
    if changed != 1 {
        return Err(ManagedTextError::Storage);
    }
    Ok(current)
}
async fn append(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    key: &str,
    h: &mut Header,
    text: &str,
) -> Result<()> {
    let mut remaining = text;
    let previous=tx.query_opt("SELECT start_byte,end_byte,body,digest FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND segment=$4 ORDER BY start_byte DESC LIMIT 1",&[&workspace,&epoch,&key,&signed(h.segment)?]).await.map_err(failed)?;
    if let Some(row) = previous {
        let start = unsigned(row.get(0))?;
        let end = unsigned(row.get(1))?;
        let mut bytes: Vec<u8> = row.get(2);
        let hash: String = row.get(3);
        validate_block(start, end, &bytes, &hash)?;
        if end != h.tail {
            return Err(ManagedTextError::Storage);
        }
        let take = prefix_boundary(remaining, PROGRESS_BATCH_BYTES.saturating_sub(bytes.len()));
        if take > 0 {
            bytes.extend_from_slice(&remaining.as_bytes()[..take]);
            h.tail = h
                .tail
                .checked_add(take as u64)
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or(ManagedTextError::Invalid)?;
            tx.execute("UPDATE observation_managed_text_progress_block SET end_byte=$6,body=$7,digest=$8 WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND segment=$4 AND start_byte=$5",&[&workspace,&epoch,&key,&signed(h.segment)?,&signed(start)?,&signed(h.tail)?,&bytes,&digest(&bytes)]).await.map_err(failed)?;
            remaining = &remaining[take..];
        }
    } else if h.head != h.tail {
        return Err(ManagedTextError::Storage);
    }
    while !remaining.is_empty() {
        let take = prefix_boundary(remaining, PROGRESS_BATCH_BYTES);
        if take == 0 {
            return Err(ManagedTextError::Invalid);
        }
        let bytes = &remaining.as_bytes()[..take];
        let start = h.tail;
        h.tail = start
            .checked_add(take as u64)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or(ManagedTextError::Invalid)?;
        let order = allocate_order(tx).await?;
        tx.execute("INSERT INTO observation_managed_text_progress_block(workspace,control_epoch,scope,segment,start_byte,end_byte,body,digest,order_seq) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",&[&workspace,&epoch,&key,&signed(h.segment)?,&signed(start)?,&signed(h.tail)?,&bytes,&digest(bytes),&order]).await.map_err(failed)?;
        remaining = &remaining[take..];
    }
    tx.execute("UPDATE observation_managed_text_progress SET tail=$4 WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&workspace,&epoch,&key,&signed(h.tail)?]).await.map_err(failed)?;
    Ok(())
}
fn block(row: &tokio_postgres::Row) -> Result<Block> {
    Ok(Block {
        workspace: row.get(0),
        epoch: row.get(1),
        scope: row.get(2),
        segment: unsigned(row.get(3))?,
        start: unsigned(row.get(4))?,
        end: unsigned(row.get(5))?,
        bytes: row.get(6),
        hash: row.get(7),
    })
}
async fn oldest(tx: &Transaction<'_>, scope: Option<(&str, &str, &str)>) -> Result<Option<Block>> {
    let row=match scope{
        Some((ws,epoch,key))=>tx.query_opt("SELECT workspace,control_epoch,scope,segment,start_byte,end_byte,body,digest FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 ORDER BY start_byte LIMIT 1",&[&ws,&epoch,&key]).await,
        None=>tx.query_opt("SELECT workspace,control_epoch,scope,segment,start_byte,end_byte,body,digest FROM observation_managed_text_progress_block ORDER BY order_seq LIMIT 1",&[]).await,
    }.map_err(failed)?;
    row.as_ref().map(block).transpose()
}
async fn trim_scope(tx: &Transaction<'_>, workspace: &str, epoch: &str, key: &str) -> Result<()> {
    loop {
        let total:i64=tx.query_one("SELECT coalesce(sum(octet_length(body)),0)::bigint FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&workspace,&epoch,&key]).await.map_err(failed)?.get(0);
        if total <= RUN_BYTES {
            return Ok(());
        }
        trim_block(
            tx,
            &oldest(tx, Some((workspace, epoch, key)))
                .await?
                .ok_or(ManagedTextError::Storage)?,
            (total - RUN_BYTES) as u64,
        )
        .await?;
    }
}
async fn trim_global(tx: &Transaction<'_>, by_count: bool) -> Result<()> {
    loop {
        let sql = if by_count {
            "SELECT count(*) FROM observation_managed_text_progress_block"
        } else {
            "SELECT coalesce(sum(octet_length(body)),0)::bigint FROM observation_managed_text_progress_block"
        };
        let total: i64 = tx.query_one(sql, &[]).await.map_err(failed)?.get(0);
        let limit = if by_count {
            GLOBAL_BLOCKS
        } else {
            GLOBAL_BYTES
        };
        if total <= limit {
            return Ok(());
        }
        let b = oldest(tx, None).await?.ok_or(ManagedTextError::Storage)?;
        if by_count {
            delete_block(tx, &b).await?;
        } else {
            trim_block(tx, &b, (total - limit) as u64).await?;
        }
    }
}
async fn trim_block(tx: &Transaction<'_>, b: &Block, remove: u64) -> Result<()> {
    validate_block(b.start, b.end, &b.bytes, &b.hash)?;
    let h = header(tx, &b.workspace, &b.epoch, &b.scope)
        .await?
        .ok_or(ManagedTextError::Storage)?;
    if h.segment != b.segment || h.head != b.start {
        return Err(ManagedTextError::Storage);
    }
    if remove >= b.bytes.len() as u64 {
        return delete_block(tx, b).await;
    }
    let text = std::str::from_utf8(&b.bytes).map_err(failed)?;
    let mut cut = usize::try_from(remove).map_err(failed)?;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1
    }
    if cut == text.len() {
        return delete_block(tx, b).await;
    }
    let start = b
        .start
        .checked_add(cut as u64)
        .ok_or(ManagedTextError::Storage)?;
    let bytes = &b.bytes[cut..];
    tx.execute("UPDATE observation_managed_text_progress_block SET start_byte=$6,body=$7,digest=$8 WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND segment=$4 AND start_byte=$5",&[&b.workspace,&b.epoch,&b.scope,&signed(b.segment)?,&signed(b.start)?,&signed(start)?,&bytes,&digest(bytes)]).await.map_err(failed)?;
    tx.execute("UPDATE observation_managed_text_progress SET head=$4 WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&b.workspace,&b.epoch,&b.scope,&signed(start)?]).await.map_err(failed)?;
    Ok(())
}
async fn delete_block(tx: &Transaction<'_>, b: &Block) -> Result<()> {
    validate_block(b.start, b.end, &b.bytes, &b.hash)?;
    let h = header(tx, &b.workspace, &b.epoch, &b.scope)
        .await?
        .ok_or(ManagedTextError::Storage)?;
    if h.segment != b.segment || h.head != b.start || b.end > h.tail {
        return Err(ManagedTextError::Storage);
    }
    let changed=tx.execute("DELETE FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND segment=$4 AND start_byte=$5 AND end_byte=$6",&[&b.workspace,&b.epoch,&b.scope,&signed(b.segment)?,&signed(b.start)?,&signed(b.end)?]).await.map_err(failed)?;
    if changed != 1 {
        return Err(ManagedTextError::Storage);
    }
    tx.execute("UPDATE observation_managed_text_progress SET head=$4 WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&b.workspace,&b.epoch,&b.scope,&signed(b.end)?]).await.map_err(failed)?;
    Ok(())
}

fn system_now() -> ReadResult<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|t| i64::try_from(t.as_millis()).ok())
        .ok_or(ManagedTextProgressReadError::Storage)
}
fn recovery(generation: u64, h: Header) -> ManagedTextProgressRecovery {
    ManagedTextProgressRecovery {
        visibility_generation: generation,
        segment: h.segment,
        position: h.head,
    }
}
fn hidden(created: i64, deadline: i64, cutoff: i64, now: i64) -> Option<ManagedTextProgressRead> {
    if now >= deadline {
        Some(ManagedTextProgressRead::Expired)
    } else if created <= cutoff {
        Some(ManagedTextProgressRead::Deleted)
    } else {
        None
    }
}
async fn privacy(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    key: &str,
) -> Result<(u64, i64)> {
    tx.query_opt("SELECT generation,deleted_through_ms FROM observation_managed_text_scope WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&workspace,&epoch,&key]).await.map_err(failed)?.map(|r|Ok((unsigned(r.get(0))?,r.get(1)))).unwrap_or(Ok((0,-1)))
}
#[allow(clippy::too_many_arguments)]
async fn progress_snapshot(
    pool: PgPool,
    target: &ManagedTextProgressTarget,
    epoch: &str,
    key: &str,
    deadline: i64,
    cursor: Option<ManagedTextProgressCursor>,
    max_bytes: usize,
    now: i64,
    privacy_override: Option<i64>,
) -> ReadResult<ManagedTextProgressRead> {
    let mut db = pool
        .get()
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    let tx = db
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    let workspace = target.scope.workspace_id.as_str();
    let (generation, cutoff) = privacy(&tx, workspace, epoch, key)
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    if let Some(state) = hidden(target.created_at_ms, deadline, cutoff, now) {
        return if cursor.is_some() {
            Err(ManagedTextProgressReadError::Stale)
        } else {
            Ok(state)
        };
    }
    if cursor.is_some_and(|c| c.visibility_generation != generation) {
        return Err(ManagedTextProgressReadError::Stale);
    }
    let snapshot = match header(&tx, workspace, epoch, key)
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?
    {
        None => {
            if cursor.is_some_and(|c| c.segment != 0 || c.position != 0) {
                return Err(ManagedTextProgressReadError::InvalidCursor);
            }
            Snapshot::Read(ManagedTextProgressRead::Missing {
                visibility_generation: generation,
            })
        }
        Some(h) => {
            if h.created_ms != target.created_at_ms {
                return Err(ManagedTextProgressReadError::Storage);
            }
            if cursor.is_some_and(|c| {
                c.segment > h.segment || (c.segment == h.segment && c.position > h.tail)
            }) {
                return Err(ManagedTextProgressReadError::InvalidCursor);
            }
            match cursor {
                Some(c) if c.segment < h.segment => Snapshot::Gap(recovery(generation, h)),
                Some(c) if c.position < h.head => Snapshot::Evicted(recovery(generation, h)),
                _ => Snapshot::Read(ManagedTextProgressRead::Available(
                    read_page(
                        &tx,
                        workspace,
                        epoch,
                        key,
                        h,
                        generation,
                        cursor.map_or(h.head, |c| c.position),
                        max_bytes,
                    )
                    .await?,
                )),
            }
        }
    };
    tx.commit()
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    let fresh_tx = db
        .transaction()
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    let (fresh_generation, fresh_cutoff) = privacy(&fresh_tx, workspace, epoch, key)
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    let privacy_now = privacy_override.map_or_else(system_now, Ok)?;
    let result = finish_snapshot(
        target,
        cursor,
        snapshot,
        generation,
        fresh_generation,
        deadline,
        fresh_cutoff,
        privacy_now,
    );
    fresh_tx
        .commit()
        .await
        .map_err(|_| ManagedTextProgressReadError::Storage)?;
    result
}
#[allow(clippy::too_many_arguments)]
fn finish_snapshot(
    target: &ManagedTextProgressTarget,
    cursor: Option<ManagedTextProgressCursor>,
    mut snapshot: Snapshot,
    generation: u64,
    fresh_generation: u64,
    deadline: i64,
    cutoff: i64,
    now: i64,
) -> ReadResult<ManagedTextProgressRead> {
    if let Some(state) = hidden(target.created_at_ms, deadline, cutoff, now) {
        return if cursor.is_some() {
            Err(ManagedTextProgressReadError::Stale)
        } else {
            Ok(state)
        };
    }
    if cursor.is_some() && fresh_generation != generation {
        return Err(ManagedTextProgressReadError::Stale);
    }
    if fresh_generation != generation {
        match &mut snapshot {
            Snapshot::Read(ManagedTextProgressRead::Missing {
                visibility_generation,
            }) => *visibility_generation = fresh_generation,
            Snapshot::Read(ManagedTextProgressRead::Available(page)) => {
                page.visibility_generation = fresh_generation
            }
            _ => return Err(ManagedTextProgressReadError::Storage),
        }
    }
    match snapshot {
        Snapshot::Read(read) => Ok(read),
        Snapshot::Evicted(r) => Err(ManagedTextProgressReadError::Evicted(r)),
        Snapshot::Gap(r) => Err(ManagedTextProgressReadError::Gap(r)),
    }
}
#[allow(clippy::too_many_arguments)]
async fn read_page(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    key: &str,
    h: Header,
    generation: u64,
    position: u64,
    max_bytes: usize,
) -> ReadResult<ManagedTextProgressPage> {
    if position == h.tail {
        return Ok(ManagedTextProgressPage {
            visibility_generation: generation,
            segment: h.segment,
            window_start: h.head,
            window_end: h.tail,
            text: String::new(),
            next_position: position,
            has_more: false,
            truncated: h.head > 0,
        });
    }
    // Bound fetched body bytes to the requested page plus one maximum block;
    // the window calculation avoids fetching up to 512 full 64-KiB bodies.
    let rows=tx.query("WITH blocks AS (SELECT start_byte,end_byte,body,digest,sum(end_byte-GREATEST(start_byte,$5)) OVER(ORDER BY start_byte) AS bytes_through FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND segment=$4 AND end_byte>$5) SELECT start_byte,end_byte,body,digest FROM blocks WHERE bytes_through-(end_byte-GREATEST(start_byte,$5))<=$6::bigint ORDER BY start_byte LIMIT 513",&[&workspace,&epoch,&key,&signed(h.segment).map_err(|_|ManagedTextProgressReadError::Storage)?,&signed(position).map_err(|_|ManagedTextProgressReadError::InvalidCursor)?,&(max_bytes as i64)]).await.map_err(|_|ManagedTextProgressReadError::Storage)?;
    let mut available = Vec::with_capacity(max_bytes + 4);
    let mut expected = None;
    let mut observed = position;
    let mut continuation = false;
    for (index, row) in rows.iter().enumerate() {
        let start = unsigned(row.get(0)).map_err(|_| ManagedTextProgressReadError::Storage)?;
        let end = unsigned(row.get(1)).map_err(|_| ManagedTextProgressReadError::Storage)?;
        if index >= READ_BLOCKS {
            if Some(start) != expected || start >= end || end > h.tail {
                return Err(ManagedTextProgressReadError::Storage);
            }
            continuation = true;
            break;
        }
        let bytes: Vec<u8> = row.get(2);
        let hash: String = row.get(3);
        validate_block(start, end, &bytes, &hash)
            .map_err(|_| ManagedTextProgressReadError::Storage)?;
        let text =
            std::str::from_utf8(&bytes).map_err(|_| ManagedTextProgressReadError::Storage)?;
        let from = if expected.is_none() {
            if !(start <= position && position < end) {
                return Err(ManagedTextProgressReadError::Storage);
            }
            let from = usize::try_from(position - start)
                .map_err(|_| ManagedTextProgressReadError::Storage)?;
            if !text.is_char_boundary(from) {
                return Err(ManagedTextProgressReadError::InvalidCursor);
            }
            from
        } else {
            if Some(start) != expected {
                return Err(ManagedTextProgressReadError::Storage);
            }
            0
        };
        available.extend_from_slice(&bytes[from..]);
        observed = end;
        expected = Some(end);
        if available.len() > max_bytes || observed == h.tail {
            continuation = true;
            break;
        }
    }
    if available.is_empty() || observed > h.tail || (!continuation && observed < h.tail) {
        return Err(ManagedTextProgressReadError::Storage);
    }
    let text =
        std::str::from_utf8(&available).map_err(|_| ManagedTextProgressReadError::Storage)?;
    let take = prefix_boundary(text, max_bytes);
    if take == 0 {
        return Err(ManagedTextProgressReadError::PageTooSmall);
    }
    let next = position
        .checked_add(take as u64)
        .ok_or(ManagedTextProgressReadError::Storage)?;
    Ok(ManagedTextProgressPage {
        visibility_generation: generation,
        segment: h.segment,
        window_start: h.head,
        window_end: h.tail,
        text: text[..take].into(),
        next_position: next,
        has_more: next < h.tail,
        truncated: h.head > 0,
    })
}

#[cfg(test)]
#[path = "progress_tests.rs"]
mod tests;
