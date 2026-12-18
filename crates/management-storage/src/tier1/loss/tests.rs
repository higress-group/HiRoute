use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use deadpool_postgres::{Manager, Pool};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::{PgError, PgPool};

const CAPTURE: &str = include_str!("../../../tests/fixtures/tier1-loss/mixed-before-report.jsonl");

#[tokio::test]
async fn loss_commit_checks_batch_limits_before_pool_access() {
    let pool = PgPool {
        pool: Pool::builder(Manager::new(
            tokio_postgres::Config::new(),
            tokio_postgres::NoTls,
        ))
        .build()
        .unwrap(),
        config: Arc::new(
            serde_json::from_value(json!({
                "host": "localhost", "port": 5432, "database": "unused", "username": "unused",
                "schema": "unused", "password_file": "unused", "ca_file": "unused"
            }))
            .unwrap(),
        ),
        backup_admission: Arc::default(),
    };
    pool.close();

    let originals: Vec<Value> = serde_json::from_str(CAPTURE.lines().next().unwrap()).unwrap();
    let mut registration = serde_json::to_vec(&originals[0]).unwrap();
    let scope = EvidenceScope {
        workspace: "workspace".into(),
        control_epoch: "epoch".into(),
        claim_uid: "pvc".into(),
        identities: registration_identities(&registration).unwrap().into(),
    };
    registration.resize(PgPool::MAX_TIER1_LOSS_REGISTRATION_BYTES, b' ');
    let mut declarations = vec![vec![]; PgPool::MAX_TIER1_LOSS_DECLARATIONS];
    assert!(matches!(
        pool.commit_tier1_loss(&scope, &registration, &declarations)
            .await,
        Err(StorageLossError::Storage(PgError::Connection))
    ));

    declarations.push(vec![]);
    assert!(matches!(
        pool.commit_tier1_loss(&scope, &registration, &declarations)
            .await,
        Err(StorageLossError::Evidence(LossError::Declaration))
    ));

    declarations.pop();
    registration.push(b' ');
    assert!(matches!(
        pool.commit_tier1_loss(&scope, &registration, &declarations)
            .await,
        Err(StorageLossError::Evidence(LossError::Registration))
    ));
}

struct Fixture {
    receiver: LossReceiver,
    id: Identity,
    row: Value,
    heartbeat: Value,
}

impl Fixture {
    fn new() -> Self {
        let mut lines = CAPTURE.lines();
        let registrations: Vec<Value> = serde_json::from_str(lines.next().unwrap()).unwrap();
        let mut receiver = LossReceiver::default();
        receiver
            .register(&serde_json::to_vec(&registrations[0]).unwrap())
            .unwrap();
        let row = lines
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .find(|r| r["gap"] == true)
            .unwrap();
        let id = serde_json::from_value(row["identity"].clone()).unwrap();
        let raw = STANDARD
            .decode(row["envelope_base64"].as_str().unwrap())
            .unwrap();
        Self {
            receiver,
            id,
            row,
            heartbeat: serde_json::from_slice(&raw).unwrap(),
        }
    }

    fn declare(
        &mut self,
        event: &str,
        first: u64,
        last: u64,
        reason: &str,
    ) -> Result<bool, LossError> {
        self.heartbeat["loss_watermark"] = json!({
            "first_sequence":first, "last_sequence":last, "reason":reason
        });
        self.heartbeat["event_id"] = json!(event);
        self.heartbeat["sequence"] = json!(last);
        self.row["event_id"] = json!(event);
        self.row["sequence"] = json!(last);
        self.submit()
    }

    fn submit(&mut self) -> Result<bool, LossError> {
        let raw = serde_json::to_vec(&self.heartbeat).unwrap();
        self.row["envelope_sha256"] = json!(format!("{:x}", Sha256::digest(&raw)));
        self.row["envelope_base64"] = json!(STANDARD.encode(raw));
        self.receiver
            .declare(&serde_json::to_vec(&self.row).unwrap())
    }

    fn recover(&mut self, sequence: u64, event: &str) -> Result<bool, LossError> {
        self.receiver
            .observe_durable(&self.id, sequence, event, &"ab".repeat(32))
    }

    fn alerts(&self) -> Vec<Alert> {
        self.receiver.projection(&self.id).unwrap().alerts
    }
}

#[test]
fn queue_and_failed_sink_declarations_overlap_and_recovery_retracts_exact_alert() {
    let mut f = Fixture::new();
    assert_eq!(f.declare("queue", 2, 4, "queue_events_exceeded"), Ok(true));
    assert_eq!(f.declare("wal", 4, 4, "sink_failed"), Ok(true));
    assert_eq!(
        f.alerts(),
        vec![
            Alert::PossibleTail,
            Alert::Exact {
                ranges: vec![(2, 4)],
                count: 3
            }
        ]
    );
    for n in 2..=4 {
        f.recover(n, &format!("event-{n}")).unwrap();
    }
    let p = f.receiver.projection(&f.id).unwrap();
    assert_eq!(p.alerts, vec![Alert::PossibleTail]);
    assert_eq!(p.declarations.len(), 2);
    assert_eq!(p.declarations[0].reason, "queue_events_exceeded");
    assert_eq!(p.declarations[1].reason, "sink_failed");
    assert_eq!(
        p.declarations[1].envelope,
        STANDARD
            .decode(f.row["envelope_base64"].as_str().unwrap())
            .unwrap()
    );
}

#[test]
fn full_u64_range_uses_only_observed_coordinates_including_max() {
    let mut f = Fixture::new();
    f.declare("wide", 1, u64::MAX, "compacted").unwrap();
    assert_eq!(
        f.alerts()[1],
        Alert::Exact {
            ranges: vec![(1, u64::MAX)],
            count: u64::MAX
        }
    );
    f.declare("adjacent", u64::MAX, u64::MAX, "sink_failed")
        .unwrap();
    f.recover(u64::MAX, "last").unwrap();
    f.recover(1, "first").unwrap();
    assert_eq!(
        f.alerts()[1],
        Alert::Exact {
            ranges: vec![(2, u64::MAX - 1)],
            count: u64::MAX - 2
        }
    );
}

#[test]
fn conflicting_ids_coordinates_or_bytes_leave_existing_evidence_intact() {
    let mut f = Fixture::new();
    assert_eq!(f.declare("gap", 2, 4, "sink_failed"), Ok(true));
    f.heartbeat["producer"]["revision"] = json!("different-bytes");
    assert_eq!(f.submit(), Err(LossError::Conflict));
    assert_eq!(f.recover(3, "gap"), Err(LossError::Conflict));
    assert_eq!(f.recover(3, "real"), Ok(true));
    assert_eq!(f.recover(3, "other"), Err(LossError::Conflict));
    assert_eq!(f.recover(4, "real"), Err(LossError::Conflict));
    assert_eq!(
        f.receiver
            .observe_durable(&f.id, 3, "real", &"cd".repeat(32)),
        Err(LossError::Conflict)
    );
    assert_eq!(
        f.declare("real", 4, 4, "sink_failed"),
        Err(LossError::Conflict)
    );
    assert_eq!(
        f.alerts()[1],
        Alert::Exact {
            ranges: vec![(2, 2), (4, 4)],
            count: 2
        }
    );
    assert_eq!(f.recover(4, "recovered"), Ok(true));
}

#[test]
fn malformed_relabelled_or_attributed_heartbeat_never_creates_exact_loss() {
    for field in [
        "request_id",
        "bundle_version",
        "gap",
        "sequence",
        "event_id",
        "envelope_schema",
        "envelope_sha256",
        "envelope_base64",
    ] {
        let mut f = Fixture::new();
        f.row[field] = match field {
            "gap" => json!(false),
            "sequence" => json!(3),
            _ => json!("bad"),
        };
        assert!(
            f.receiver
                .declare(&serde_json::to_vec(&f.row).unwrap())
                .is_err(),
            "{field}"
        );
        assert_eq!(f.alerts(), vec![Alert::PossibleTail]);
    }
    for (field, value) in [
        ("producer_epoch", "other"),
        ("stream_id", "other"),
        ("producer_id", "other"),
    ] {
        let mut f = Fixture::new();
        f.heartbeat["producer"][field] = json!(value);
        assert_eq!(f.submit(), Err(LossError::Declaration));
    }
    let mut f = Fixture::new();
    assert_eq!(
        f.declare("gap", 0, 4, "queue_bytes_exceeded"),
        Err(LossError::Declaration)
    );
    assert_eq!(
        f.declare("gap", 5, 4, "sink_failed"),
        Err(LossError::Declaration)
    );
    assert_eq!(f.declare("gap", 2, 4, " "), Err(LossError::Declaration));
    f.heartbeat["completeness_delta"] = json!("complete");
    assert_eq!(
        f.declare("gap", 2, 4, "sink_failed"),
        Err(LossError::Declaration)
    );
    assert_eq!(f.alerts(), vec![Alert::PossibleTail]);
}

#[test]
fn registration_is_atomic_and_only_matching_registered_streams_can_declare() {
    let regs: Vec<Value> = serde_json::from_str(CAPTURE.lines().next().unwrap()).unwrap();
    let mut f = Fixture::new();
    let mut foreign: Identity = f.id.clone();
    foreign.producer_epoch = "unregistered".into();
    f.row["identity"]["producer_epoch"] = json!(foreign.producer_epoch);
    f.heartbeat["producer"]["producer_epoch"] = json!(foreign.producer_epoch);
    assert_eq!(f.submit(), Err(LossError::Unregistered));
    assert_eq!(
        f.receiver
            .observe_durable(&foreign, 1, "evt", &"ef".repeat(32)),
        Err(LossError::Unregistered)
    );
    let mut changed = regs[1].clone();
    changed["identities"][1] = regs[0]["identities"][1].clone();
    assert_eq!(
        f.receiver.register(&serde_json::to_vec(&changed).unwrap()),
        Err(LossError::Conflict)
    );
    changed["identities"][2] = changed["identities"][1].clone();
    assert_eq!(
        f.receiver.register(&serde_json::to_vec(&changed).unwrap()),
        Err(LossError::Registration)
    );
    let absent = serde_json::from_value(regs[1]["identities"][0].clone()).unwrap();
    assert!(matches!(
        f.receiver.projection(&absent),
        Err(LossError::Unregistered)
    ));
    let mut reversed = regs[0].clone();
    reversed["identities"].as_array_mut().unwrap().reverse();
    f.receiver
        .register(&serde_json::to_vec(&reversed).unwrap())
        .unwrap();
}
