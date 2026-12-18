//! Component acceptance against a newly created, exclusively owned fixture.
//! T95 deletion and T33 Redis effects require their separate production integration.
#![cfg(unix)]

use hiroute_control_protocol::v1::DeletionCursor;
use hiroute_management_storage::compensation::{self, Deletion, Error, Job, Replica, Scope};
use std::path::PathBuf;
use tokio_postgres::{Client, NoTls, Transaction};

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error(transparent)]
    Component(#[from] Error),
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
    #[error("injected interruption after local deletion")]
    Interrupted,
}

fn replicas() -> Vec<Replica> {
    vec![
        Replica {
            pod_uid: "pod-a".into(),
            process_epoch: "process-a".into(),
        },
        Replica {
            pod_uid: "pod-b".into(),
            process_epoch: "process-b".into(),
        },
    ]
}

async fn connect() -> Client {
    let socket = PathBuf::from(std::env::var_os("T34_TEST_SOCKET").expect("owned fixture socket"));
    let root = PathBuf::from(std::env::var_os("T34_TEST_ROOT").expect("owned fixture root"));
    assert_eq!(
        std::fs::read_to_string(root.join(".t34-component-fixture"))
            .unwrap()
            .trim(),
        "hiroute.t34.compensation-component-fixture/v1"
    );
    assert!(socket.is_absolute() && root.is_absolute());
    let port: u16 = std::env::var("T34_TEST_PORT").unwrap().parse().unwrap();
    let (client, connection) = tokio_postgres::Config::new()
        .host_path(&socket)
        .port(port)
        .user("t34_fixture")
        .dbname("postgres")
        .application_name("hiroute-t34-component-fixture")
        .connect(NoTls)
        .await
        .unwrap();
    tokio::spawn(async move { connection.await.unwrap() });
    let data: String = client
        .query_one("SHOW data_directory", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        PathBuf::from(data).canonicalize().unwrap(),
        root.join("data").canonicalize().unwrap()
    );
    client
        .batch_execute("SET search_path=t34_component,pg_catalog")
        .await
        .unwrap();
    client
}

async fn erase_fixture(tx: &Transaction<'_>) -> Result<Vec<Replica>, TestError> {
    tx.execute("DELETE FROM fixture_content", &[]).await?;
    tx.execute("INSERT INTO fixture_tombstone SELECT workspace,control_epoch,session_id FROM fixture_target", &[]).await?;
    tx.execute("UPDATE fixture_effects SET calls=calls+1", &[])
        .await?;
    Ok(replicas())
}

async fn erased_then_interrupted(tx: &Transaction<'_>) -> Result<Vec<Replica>, TestError> {
    erase_fixture(tx).await?;
    Err(TestError::Interrupted)
}

async fn erase_new_epoch(tx: &Transaction<'_>) -> Result<Vec<Replica>, TestError> {
    tx.execute("DELETE FROM fixture_new_epoch_content", &[])
        .await?;
    tx.execute(
        "INSERT INTO fixture_new_epoch_tombstone VALUES('new epoch deleted')",
        &[],
    )
    .await?;
    Ok(replicas())
}

async fn no_compensation(client: &Client) {
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM deletion_compensation),
                (SELECT count(*) FROM deletion_compensation_replica),
                (SELECT count(*) FROM fixture_deleted)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (0, 0, 0)
    );
}

async fn must_not_erase(_: &Transaction<'_>) -> Result<Vec<Replica>, TestError> {
    panic!("exact replay or rejected scope invoked local erasure")
}

async fn counts(client: &Client) -> (i64, i64, i32) {
    let row = client.query_one("SELECT (SELECT count(*) FROM fixture_content), (SELECT count(*) FROM fixture_tombstone),
                (SELECT calls FROM fixture_effects)", &[]).await.unwrap();
    (row.get(0), row.get(1), row.get(2))
}

fn cursor(epoch: &str, sequence: i64) -> DeletionCursor {
    DeletionCursor {
        control_epoch: epoch.into(),
        sequence: u64::try_from(sequence).unwrap(),
    }
}

async fn only_job(tx: &Transaction<'_>, active: Scope<'_>) -> Job {
    let mut jobs = compensation::pending_shared(tx, active, 0, 100)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    jobs.remove(0)
}

#[tokio::test]
#[ignore = "requires run-component.py and a new isolated PostgreSQL 16.16 fixture"]
async fn transaction_replay_epoch_and_replica_obligations() {
    let input =
        std::fs::read(std::env::var_os("T34_VECTOR_INPUT").expect("vectors.py input output"))
            .unwrap();
    let deletion: Deletion = serde_json::from_slice(&input).unwrap();
    let active = Scope {
        workspace: deletion.spec.workspace_id.as_str(),
        control_epoch: &deletion.scope.control_epoch,
    };
    let mut client = connect().await;
    client
        .batch_execute("CREATE SCHEMA t34_component; SET search_path=t34_component,pg_catalog")
        .await
        .unwrap();
    client.batch_execute(compensation::SCHEMA).await.unwrap();
    client
        .batch_execute(include_str!("compensation/local-fixture.sql"))
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO fixture_target VALUES($1,$2,$3)",
            &[
                &active.workspace,
                &active.control_epoch,
                &deletion.spec.session_id.as_str(),
            ],
        )
        .await
        .unwrap();

    // An application interruption must undo both local effects and compensation.
    assert!(
        compensation::apply(&mut client, active, &deletion, erased_then_interrupted)
            .await
            .is_err()
    );
    assert_eq!(counts(&client).await, (1, 0, 0));
    no_compensation(&client).await;
    let tx = client.transaction().await.unwrap();
    assert!(
        compensation::progress(&tx, active, &deletion.scope.operation_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        compensation::pending_shared(&tx, active, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );
    tx.rollback().await.unwrap();

    // A deferred COMMIT failure must reject local success and revert every effect.
    client.batch_execute("CREATE FUNCTION fixture_reject_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             RAISE EXCEPTION USING ERRCODE='40001', MESSAGE='T34 component deferred commit rejection';
         END;
         $$;
         CREATE CONSTRAINT TRIGGER fixture_reject_commit AFTER INSERT ON fixture_tombstone
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fixture_reject_commit()").await.unwrap();
    let tx = client.transaction().await.unwrap();
    erase_fixture(&tx).await.unwrap();
    let error = tx.commit().await.unwrap_err();
    assert_eq!(
        error.code(),
        Some(&tokio_postgres::error::SqlState::T_R_SERIALIZATION_FAILURE)
    );
    assert!(matches!(
        compensation::apply(&mut client, active, &deletion, erase_fixture).await,
        Err(TestError::Component(Error::RetryTransaction))
    ));
    assert_eq!(counts(&client).await, (1, 0, 0));
    no_compensation(&client).await;
    client
        .batch_execute("DROP TRIGGER fixture_reject_commit ON fixture_tombstone")
        .await
        .unwrap();

    let recorded = compensation::apply(&mut client, active, &deletion, erase_fixture)
        .await
        .unwrap();
    assert!(!recorded.replayed);
    assert!(recorded.sequence > 0 && recorded.session_generation > 0);
    let tx = client.transaction().await.unwrap();
    let job = only_job(&tx, active).await;
    assert_eq!(job.operation_id, deletion.scope.operation_id);
    assert_eq!(job.sequence, recorded.sequence);
    assert_eq!(job.session_generation, recorded.session_generation);
    tx.commit().await.unwrap();
    assert_eq!(counts(&client).await, (0, 1, 1));
    let identity = client
        .query_one(
            "SELECT d.body,d.top_xid,d.xmin::text,t.xmin::text,c.xmin::text
         FROM fixture_deleted d CROSS JOIN fixture_tombstone t
         JOIN deletion_compensation c USING(workspace,control_epoch,session_id)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(identity.get::<_, String>(0), "synthetic body");
    let top_xid: u64 = identity.get::<_, String>(1).parse().unwrap();
    assert_eq!(
        (top_xid % (1u64 << 32)).to_string(),
        identity.get::<_, String>(2)
    );
    assert_eq!(identity.get::<_, String>(2), identity.get::<_, String>(3));
    assert_eq!(identity.get::<_, String>(3), identity.get::<_, String>(4));
    drop(client);

    // A fresh management connection retries exactly without replaying deletion.
    let mut client = connect().await;
    let replay = compensation::apply(&mut client, active, &deletion, must_not_erase)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(
        (replay.sequence, replay.session_generation),
        (recorded.sequence, recorded.session_generation)
    );
    let tx = client.transaction().await.unwrap();
    let progress = compensation::progress(&tx, active, &job.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(progress.barrier_generation, None);
    assert_eq!(progress.replicas_pending, 2);
    tx.commit().await.unwrap();
    assert_eq!(counts(&client).await, (0, 1, 1));

    let mut changed = deletion.clone();
    changed.through_ms += 1;
    assert!(
        compensation::apply(&mut client, active, &changed, must_not_erase)
            .await
            .is_err()
    );

    // A same-ID operation in a new epoch owns separate work and obligations.
    let new_epoch = Scope {
        workspace: active.workspace,
        control_epoch: "new-control-epoch",
    };
    let mut new_deletion = deletion.clone();
    new_deletion.scope.control_epoch = new_epoch.control_epoch.into();
    compensation::apply(&mut client, new_epoch, &new_deletion, erase_new_epoch)
        .await
        .unwrap();
    let tx = client.transaction().await.unwrap();
    let new_job = only_job(&tx, new_epoch).await;
    // A verified mirror ACK can arrive while the independent Redis job is pending.
    compensation::acknowledge(
        &tx,
        new_epoch,
        &new_job,
        &replicas()[1],
        &cursor(new_epoch.control_epoch, new_job.sequence),
    )
    .await
    .unwrap();
    let early = compensation::progress(&tx, new_epoch, &new_job.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(early.replicas_pending, 1);
    assert_eq!(early.barrier_generation, None);
    compensation::confirm_shared(&tx, new_epoch, &new_job, &"d".repeat(64))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for (serving, supplied_job, supplied_cursor) in [
        (new_epoch, &job, cursor(active.control_epoch, job.sequence)),
        (
            new_epoch,
            &new_job,
            cursor(active.control_epoch, new_job.sequence),
        ),
        (
            active,
            &new_job,
            cursor(new_epoch.control_epoch, new_job.sequence),
        ),
    ] {
        assert!(
            compensation::apply(&mut client, new_epoch, &deletion, must_not_erase)
                .await
                .is_err()
        );
        let tx = client.transaction().await.unwrap();
        assert!(
            compensation::confirm_shared(&tx, serving, supplied_job, &job.operation_id)
                .await
                .is_err()
        );
        assert!(
            compensation::acknowledge(&tx, serving, supplied_job, &replicas()[0], &supplied_cursor)
                .await
                .is_err()
        );
        tx.commit().await.unwrap();
    }
    let tx = client.transaction().await.unwrap();
    let unchanged = compensation::progress(&tx, new_epoch, &job.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.barrier_generation, Some("d".repeat(64)));
    assert_eq!(unchanged.replicas_pending, 1);
    assert_eq!(only_job(&tx, active).await, job);
    tx.rollback().await.unwrap();
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM fixture_new_epoch_tombstone", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        1
    );

    // An observed T33 generation may originate from an earlier idempotent delete.
    let tx = client.transaction().await.unwrap();
    let generation = "c".repeat(64);
    compensation::confirm_shared(&tx, active, &job, &generation)
        .await
        .unwrap();
    compensation::confirm_shared(&tx, active, &job, &generation)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let tx = client.transaction().await.unwrap();
    assert!(
        compensation::pending_shared(&tx, active, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let progress = compensation::progress(&tx, active, &job.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        progress.barrier_generation.as_deref(),
        Some(generation.as_str())
    );
    assert_eq!(progress.replicas_pending, 2);
    tx.rollback().await.unwrap();

    // Process identity and the deletion cursor jointly bind every replica ACK.
    let a = replicas().remove(0);
    let b = replicas().remove(1);
    for (replica, ack_cursor) in [
        (
            Replica {
                pod_uid: b.pod_uid.clone(),
                process_epoch: "old-process".into(),
            },
            cursor(active.control_epoch, job.sequence),
        ),
        (b.clone(), cursor("old-control-epoch", job.sequence)),
        (b.clone(), cursor(active.control_epoch, job.sequence - 1)),
        (
            Replica {
                pod_uid: "unregistered".into(),
                process_epoch: "unknown".into(),
            },
            cursor(active.control_epoch, job.sequence),
        ),
    ] {
        let tx = client.transaction().await.unwrap();
        assert!(
            compensation::acknowledge(&tx, active, &job, &replica, &ack_cursor)
                .await
                .is_err()
        );
        tx.rollback().await.unwrap();
    }
    let tx = client.transaction().await.unwrap();
    compensation::acknowledge(
        &tx,
        active,
        &job,
        &a,
        &cursor(active.control_epoch, job.sequence),
    )
    .await
    .unwrap();
    compensation::acknowledge(
        &tx,
        active,
        &job,
        &a,
        &cursor(active.control_epoch, job.sequence),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    // Requery after another connection opens. No heartbeat/timeout can clear B.
    let mut observer = connect().await;
    let tx = observer.transaction().await.unwrap();
    assert_eq!(
        compensation::progress(&tx, active, &job.operation_id)
            .await
            .unwrap()
            .unwrap()
            .replicas_pending,
        1
    );
    tx.rollback().await.unwrap();
    let tx = client.transaction().await.unwrap();
    compensation::acknowledge(
        &tx,
        active,
        &job,
        &b,
        &cursor(active.control_epoch, job.sequence),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let tx = observer.transaction().await.unwrap();
    assert_eq!(
        compensation::progress(&tx, active, &job.operation_id)
            .await
            .unwrap()
            .unwrap()
            .replicas_pending,
        0
    );
    tx.rollback().await.unwrap();
    assert_eq!(counts(&client).await, (0, 1, 1));

    // Two new submissions race for one operation and invoke erasure once.
    let mut concurrent = deletion.clone();
    concurrent.scope.operation_id = "e".repeat(64);
    concurrent.through_ms += 1;
    client
        .execute(
            "INSERT INTO fixture_content VALUES('concurrent synthetic body')",
            &[],
        )
        .await
        .unwrap();
    let mut left = connect().await;
    let mut right = connect().await;
    let (first, second) = tokio::join!(
        compensation::apply(&mut left, active, &concurrent, erase_fixture),
        compensation::apply(&mut right, active, &concurrent, erase_fixture),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first.sequence, second.sequence);
    assert_eq!(first.sequence, job.sequence + 1);
    assert_eq!(first.session_generation, second.session_generation);
    assert_eq!(first.session_generation, job.session_generation + 1);
    assert_ne!(first.replayed, second.replayed);
    assert_eq!(counts(&client).await, (0, 2, 2));
    let tx = client.transaction().await.unwrap();
    let race = compensation::progress(&tx, active, &concurrent.scope.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(race.replicas_pending, 2);
    assert_eq!(race.barrier_generation, None);
    assert_eq!(only_job(&tx, active).await.sequence, first.sequence);
    tx.rollback().await.unwrap();
}
