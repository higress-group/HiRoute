use super::*;

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL fixture"]
async fn retired_digest_without_record_does_not_recover_a_declared_loss() {
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config: crate::PgConfig = serde_json::from_slice(
        &std::fs::read(manifest["configs"]["migrate"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let pool = PgPool::open(config).await.unwrap();
    pool.bootstrap("hiroute_runtime").await.unwrap();
    pool.install_tier1_schema().await.unwrap();
    pool.install_observation_query_schema().await.unwrap();
    let capture = include_str!("../../../../tests/fixtures/tier1-loss/mixed-before-report.jsonl");
    let mut lines = capture.lines();
    let registrations: Vec<serde_json::Value> =
        serde_json::from_str(lines.next().unwrap()).unwrap();
    let registration = serde_json::to_vec(&registrations[0]).unwrap();
    let identities = wal::registration(&registration).unwrap().to_vec();
    let scope = EvidenceScope {
        workspace: "retired-loss-proof".into(),
        control_epoch: "retired-proof-epoch".into(),
        claim_uid: "retired-proof-pvc".into(),
        identities,
    };
    let gap = lines
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|row| row["gap"] == true)
        .unwrap();
    let gap = serde_json::to_vec(&gap).unwrap();
    pool.commit_tier1_loss(&scope, &registration, &[gap])
        .await
        .unwrap();
    let before = pool
        .tier1_loss_alerts(&scope.workspace, &scope.control_epoch, None, 51)
        .await
        .unwrap();
    let identity = scope
        .identities
        .iter()
        .find(|identity| identity.channel == "run_relation")
        .unwrap();
    let db = pool.get().await.unwrap();
    let row = db.query_one(
        "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream) VALUES($1,$2,$3,$4) RETURNING id",
        &[&scope.workspace, &scope.control_epoch, &identity.producer_epoch,
          &stream_number(&identity.channel).unwrap()],
    ).await.unwrap();
    let stream_id: i64 = row.get(0);
    db.execute(
        "INSERT INTO tier1_event(stream_id,sequence,event_id,request_id,record,retired_digest) VALUES($1,2,'retired-unverified','retired-request',''::bytea,$2)",
        &[&stream_id, &vec![0x5a_u8; 32]],
    ).await.unwrap();
    let after = pool
        .tier1_loss_alerts(&scope.workspace, &scope.control_epoch, None, 51)
        .await
        .unwrap();
    let exact = |snapshot: &LossSnapshot| {
        snapshot
            .streams
            .iter()
            .find(|stream| stream.identity.channel == "run_relation")
            .unwrap()
            .alerts
            .clone()
    };
    assert_eq!(exact(&after[0]), exact(&before[0]));
    assert!(exact(&after[0]).contains(&Alert::Exact {
        ranges: vec![(2, 4)],
        count: 3
    }));
}
