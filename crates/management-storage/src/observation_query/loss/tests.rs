use super::*;
use crate::tier1::loss::{Declaration, EvidenceScope, Identity, StreamSnapshot};

fn snapshot(count: usize, reason_bytes: usize) -> LossSnapshot {
    let identity = Identity {
        channel: "run_relation".into(),
        producer_id: "gateway-run".into(),
        producer_epoch: "producer-a".into(),
        stream_id: "run-stream".into(),
    };
    LossSnapshot {
        registration_id: 7,
        scope: EvidenceScope {
            workspace: "workspace-1".into(),
            control_epoch: "epoch-a".into(),
            claim_uid: "pvc-1".into(),
            identities: vec![identity.clone()],
        },
        registration: Vec::new(),
        declaration_records: Vec::new(),
        streams: vec![StreamSnapshot {
            identity,
            through_sequence: Some(0),
            declarations: (0..count)
                .map(|n| Declaration {
                    event_id: format!("gap-{n}"),
                    first_sequence: n as u64 * 2 + 1,
                    last_sequence: n as u64 * 2 + 1,
                    reason: "r".repeat(reason_bytes),
                    envelope_sha256: "ab".repeat(32),
                    envelope: Vec::new(),
                })
                .collect(),
            alerts: vec![
                Tier1LossAlertV1::PossibleTail,
                Tier1LossAlertV1::Exact {
                    ranges: (0..count)
                        .map(|n| (n as u64 * 2 + 1, n as u64 * 2 + 1))
                        .collect(),
                    count: count as u64,
                },
            ],
        }],
    }
}

fn render(
    snapshot: LossSnapshot,
    after: Option<&Tier1LossCursorV1>,
) -> Result<Tier1LossPageV1, Error> {
    page(
        WorkspaceId::parse("workspace-1").unwrap(),
        "epoch-a".into(),
        vec![snapshot],
        after,
    )
}

#[test]
fn small_projection_and_legacy_registration_cursor_keep_their_shape() {
    let result = render(snapshot(1, 8), None).unwrap();
    let value = serde_json::to_value(&result).unwrap();
    assert!(value["streams"][0].get("detail").is_none());
    assert!(value.get("next").is_none());
    let cursor: Tier1LossCursorV1 =
        serde_json::from_str(r#"{"control_epoch":"epoch-a","registration_id":7}"#).unwrap();
    assert!(cursor.detail.is_none());
    assert!(
        serde_json::to_value(&cursor)
            .unwrap()
            .get("detail")
            .is_none()
    );
}

#[test]
fn all_declared_details_and_union_ranges_survive_bounded_continuation() {
    let count = 3000;
    let mut after = None;
    let mut events = Vec::new();
    let mut ranges = Vec::new();
    let mut pages = 0;
    loop {
        let result = render(snapshot(count, 96), after.as_ref()).unwrap();
        assert!(json_size(&result).unwrap() < PAGE_TARGET_BYTES);
        assert!(!result.streams.is_empty());
        for stream in &result.streams {
            let detail = stream.detail.as_ref().unwrap();
            assert_eq!(detail.declaration_offset, events.len());
            assert_eq!(detail.range_offset, ranges.len());
            assert_eq!(detail.declarations_total, count);
            assert_eq!(detail.ranges_total, count);
            events.extend(stream.declarations.iter().map(|d| d.event_id.clone()));
            for alert in &stream.alerts {
                if let Tier1LossAlertV1::Exact {
                    ranges: fragment,
                    count: full_count,
                } = alert
                {
                    assert_eq!(*full_count, count as u64);
                    ranges.extend(fragment.iter().copied());
                }
            }
        }
        pages += 1;
        after = result.next;
        if after.is_none() {
            break;
        }
        assert!(pages < 100);
    }
    assert!(pages > 1);
    assert_eq!(
        events,
        (0..count).map(|n| format!("gap-{n}")).collect::<Vec<_>>()
    );
    assert_eq!(
        ranges,
        (0..count)
            .map(|n| (n as u64 * 2 + 1, n as u64 * 2 + 1))
            .collect::<Vec<_>>()
    );
}

#[test]
fn projection_larger_than_local_control_frame_still_has_a_bounded_first_page() {
    let cohort = snapshot(20000, 512);
    assert!(json_size(&cohort.streams).unwrap() > 10 * 1024 * 1024);
    let result = render(cohort, None).unwrap();
    assert!(json_size(&result).unwrap() < PAGE_TARGET_BYTES);
    assert!(result.next.unwrap().detail.is_some());
}

#[test]
fn changed_projection_or_missing_registration_invalidates_detail_cursor() {
    let result = render(snapshot(3000, 96), None).unwrap();
    let cursor = result.next.unwrap();
    let mut changed = snapshot(3000, 96);
    changed.streams[0].through_sequence = Some(1);
    assert_eq!(render(changed, Some(&cursor)), Err(Error::StalePreview));
    let mut changed = snapshot(3000, 96);
    changed.registration_id += 1;
    assert_eq!(render(changed, Some(&cursor)), Err(Error::StalePreview));
    let mut changed = snapshot(3000, 96);
    changed.scope.workspace = "other-workspace".into();
    assert_eq!(render(changed, Some(&cursor)), Err(Error::StalePreview));
}

#[test]
fn a_large_indivisible_declaration_can_use_the_transport_budget_alone() {
    let result = render(snapshot(1, PAGE_TARGET_BYTES * 2), None).unwrap();
    assert_eq!(result.streams[0].declarations.len(), 1);
    assert!(json_size(&result).unwrap() > PAGE_TARGET_BYTES);
    assert!(json_size(&result).unwrap() < PAGE_MAX_BYTES);
    assert!(result.next.is_some());
    let last = render(snapshot(1, PAGE_TARGET_BYTES * 2), result.next.as_ref()).unwrap();
    assert!(last.streams[0].declarations.is_empty());
    assert!(last.next.is_none());
    assert_eq!(
        render(snapshot(1, PAGE_MAX_BYTES), None),
        Err(Error::ScopeTooLarge)
    );
}
