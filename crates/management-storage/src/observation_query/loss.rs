use super::{Error, PgObservationStore};
use crate::tier1::loss::{LossSnapshot, StorageLossError};
use hiroute_domain::{
    Tier1LossAlertV1, Tier1LossCursorV1, Tier1LossDeclarationV1, Tier1LossDetailCursorV1,
    Tier1LossPageV1, Tier1LossQueryV1, Tier1LossStreamDetailV1, Tier1LossStreamV1, WorkspaceId,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

const REGISTRATIONS_PER_PAGE: usize = 50;
const PAGE_TARGET_BYTES: usize = 256 * 1024;
// Local Control permits 10 MiB. Reserve room for its envelope and cursor.
const PAGE_MAX_BYTES: usize = 9 * 1024 * 1024;
const CURSOR_RESERVE_BYTES: usize = 4096;

impl PgObservationStore {
    pub(super) fn loss_page(
        &self,
        workspace: &WorkspaceId,
        query: &Tier1LossQueryV1,
    ) -> Result<Tier1LossPageV1, Error> {
        let workspace = workspace.clone();
        let epoch = self.epoch.clone();
        let cursor = query.after.clone();
        let after = match &cursor {
            Some(cursor) if cursor.control_epoch != epoch => return Err(Error::StalePreview),
            Some(cursor) if cursor.registration_id <= 0 => return Err(Error::InvalidQuery),
            Some(cursor) if cursor.detail.is_some() => Some(cursor.registration_id - 1),
            Some(cursor) => Some(cursor.registration_id),
            None => None,
        };
        self.bridge.run(None, move |pool| async move {
            let snapshots = pool
                .tier1_loss_alerts(
                    workspace.as_str(),
                    &epoch,
                    after,
                    REGISTRATIONS_PER_PAGE as i64 + 1,
                )
                .await
                .map_err(|error| match error {
                    StorageLossError::Storage(_) => Error::Unavailable,
                    _ => Error::Corrupt,
                })?;
            page(workspace, epoch, snapshots, cursor.as_ref())
        })
    }
}

fn page(
    workspace: WorkspaceId,
    control_epoch: String,
    snapshots: Vec<LossSnapshot>,
    cursor: Option<&Tier1LossCursorV1>,
) -> Result<Tier1LossPageV1, Error> {
    let mut output = Tier1LossPageV1 {
        workspace,
        control_epoch,
        streams: Vec::new(),
        next: None,
    };
    let mut bytes_used = json_size(&output)? + CURSOR_RESERVE_BYTES;
    if cursor.is_some_and(|c| c.detail.is_some())
        && snapshots.first().map(|s| s.registration_id) != cursor.map(|c| c.registration_id)
    {
        return Err(Error::StalePreview);
    }
    let mut completed = cursor.map_or(0, |c| c.registration_id);
    for (cohort_index, cohort) in snapshots.iter().enumerate() {
        if cohort_index == REGISTRATIONS_PER_PAGE {
            output.next = Some(Tier1LossCursorV1 {
                control_epoch: output.control_epoch.clone(),
                registration_id: completed,
                detail: None,
            });
            break;
        }
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(&cohort.scope, &cohort.streams))
                    .map_err(|_| Error::Corrupt)?
            )
        );
        let resume = cursor
            .filter(|_| cohort_index == 0)
            .and_then(|c| c.detail.as_ref());
        if resume.is_some_and(|detail| {
            detail.projection_sha256 != fingerprint || detail.stream_index >= cohort.streams.len()
        }) {
            return Err(Error::StalePreview);
        }
        let first_stream = resume.map_or(0, |detail| detail.stream_index);
        for (index, stream) in cohort.streams.iter().enumerate().skip(first_stream) {
            let start = resume.filter(|detail| detail.stream_index == index);
            let declaration_offset = start.map_or(0, |detail| detail.declaration_offset);
            let range_offset = start.map_or(0, |detail| detail.range_offset);
            let ranges = stream
                .alerts
                .iter()
                .find_map(|alert| match alert {
                    Tier1LossAlertV1::Exact { ranges, .. } => Some(ranges.as_slice()),
                    Tier1LossAlertV1::PossibleTail => None,
                })
                .unwrap_or(&[]);
            if declaration_offset > stream.declarations.len() || range_offset > ranges.len() {
                return Err(Error::InvalidQuery);
            }
            let next_cursor = |declaration_offset, range_offset| Tier1LossCursorV1 {
                control_epoch: output.control_epoch.clone(),
                registration_id: cohort.registration_id,
                detail: Some(Tier1LossDetailCursorV1 {
                    projection_sha256: fingerprint.clone(),
                    stream_index: index,
                    declaration_offset,
                    range_offset,
                }),
            };
            let mut fragment = Tier1LossStreamV1 {
                claim_uid: cohort.scope.claim_uid.clone(),
                identity: stream.identity.clone(),
                through_sequence: stream.through_sequence,
                declarations: Vec::new(),
                alerts: stream
                    .alerts
                    .iter()
                    .map(|alert| match alert {
                        Tier1LossAlertV1::PossibleTail => Tier1LossAlertV1::PossibleTail,
                        Tier1LossAlertV1::Exact { count, .. } => Tier1LossAlertV1::Exact {
                            ranges: Vec::new(),
                            count: *count,
                        },
                    })
                    .collect(),
                detail: Some(Tier1LossStreamDetailV1 {
                    declaration_offset,
                    declarations_total: stream.declarations.len(),
                    range_offset,
                    ranges_total: ranges.len(),
                }),
            };
            let base = json_size(&fragment)? + 1;
            if bytes_used + base > PAGE_TARGET_BYTES && !output.streams.is_empty() {
                output.next = Some(next_cursor(declaration_offset, range_offset));
                return Ok(output);
            }
            if bytes_used + base > PAGE_MAX_BYTES {
                return Err(Error::ScopeTooLarge);
            }
            let mut available = PAGE_TARGET_BYTES.saturating_sub(bytes_used + base);
            let hard_available = PAGE_MAX_BYTES - bytes_used - base;
            let mut added = 0;
            let mut used = 0;
            for declaration in stream.declarations.iter().skip(declaration_offset) {
                let item = Tier1LossDeclarationV1 {
                    event_id: declaration.event_id.clone(),
                    first_sequence: declaration.first_sequence,
                    last_sequence: declaration.last_sequence,
                    reason: declaration.reason.clone(),
                    envelope_sha256: declaration.envelope_sha256.clone(),
                };
                let size = json_size(&item)? + 1;
                if !fits(
                    size,
                    &mut available,
                    hard_available,
                    output.streams.is_empty() && added == 0,
                )? {
                    break;
                }
                fragment.declarations.push(item);
                added += 1;
                used += size;
            }
            let declaration_end = declaration_offset + fragment.declarations.len();
            let mut range_end = range_offset;
            if declaration_end == stream.declarations.len() {
                for &range in ranges.iter().skip(range_offset) {
                    let size = json_size(&range)? + 1;
                    if !fits(
                        size,
                        &mut available,
                        hard_available,
                        output.streams.is_empty() && added == 0,
                    )? {
                        break;
                    }
                    if let Some(Tier1LossAlertV1::Exact { ranges, .. }) = fragment
                        .alerts
                        .iter_mut()
                        .find(|alert| matches!(alert, Tier1LossAlertV1::Exact { .. }))
                    {
                        ranges.push(range);
                    }
                    range_end += 1;
                    added += 1;
                    used += size;
                }
            }
            let partial = declaration_end < stream.declarations.len() || range_end < ranges.len();
            if partial && added == 0 {
                output.next = Some(next_cursor(declaration_offset, range_offset));
                return Ok(output);
            }
            if !partial && declaration_offset == 0 && range_offset == 0 {
                fragment.detail = None;
            }
            bytes_used += base + used;
            output.streams.push(fragment);
            if partial {
                output.next = Some(next_cursor(declaration_end, range_end));
                return Ok(output);
            }
        }
        completed = cohort.registration_id;
    }
    Ok(output)
}

fn json_size(value: &impl Serialize) -> Result<usize, Error> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|_| Error::Corrupt)
}

fn fits(
    size: usize,
    available: &mut usize,
    hard_available: usize,
    alone: bool,
) -> Result<bool, Error> {
    if size <= *available {
        *available -= size;
        return Ok(true);
    }
    if alone {
        if size > hard_available {
            return Err(Error::ScopeTooLarge);
        }
        *available = 0;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
