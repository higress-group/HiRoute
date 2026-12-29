//! Explicit real-server qualification; this never contacts an ambient database.
use hiroute_management_storage::{PgConfig, PgError, PgPool};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt;

struct Fixture {
    root: PathBuf,
    manifest: Value,
}
impl Fixture {
    fn load() -> Self {
        let path = std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST")
            .expect("set an isolated owned PG fixture manifest");
        let manifest: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-management-pg-fixture"))
                .unwrap()
                .trim(),
            "hiroute-management-pg-fixture-1"
        );
        assert_eq!(manifest["backend"], "native");
        Self { root, manifest }
    }
    fn config(&self, role: &str) -> PgConfig {
        serde_json::from_slice(
            &std::fs::read(self.manifest["configs"][role].as_str().unwrap()).unwrap(),
        )
        .unwrap()
    }
    async fn control(&self, command: &str) {
        let output = tokio::process::Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/management-pg-fixture.py"),
            )
            .arg("--root")
            .arg(&self.root)
            .arg(command)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "owned PG fixture control failed");
    }
    async fn sql(&self, statement: &str) {
        use tokio::io::AsyncWriteExt;
        let mut command = tokio::process::Command::new(
            Path::new(self.manifest["bin_dir"].as_str().unwrap()).join("psql"),
        );
        command
            .args([
                "-X",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                self.manifest["socket_dir"].as_str().unwrap(),
                "-p",
                &self.manifest["port"].to_string(),
                "-U",
                "hiroute_operator",
                "-d",
                "hiroute_enterprise",
                "-At",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("PG") {
                command.env_remove(name);
            }
        }
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(statement.as_bytes())
            .await
            .unwrap();
        assert!(
            child.wait().await.unwrap().success(),
            "owned operator statement failed"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
async fn real_postgres_tls_roles_pool_timeouts_and_reconnect() {
    let fixture = Fixture::load();
    fixture.control("start").await;
    let migration = PgPool::open(fixture.config("migrate")).await.unwrap();
    assert_eq!(
        migration
            .bootstrap("hiroute_runtime")
            .await
            .unwrap()
            .version,
        1
    );
    assert_eq!(
        migration
            .bootstrap("hiroute_runtime")
            .await
            .unwrap()
            .version,
        1
    );
    let config = fixture.config("runtime");
    let pool = PgPool::open(config.clone()).await.unwrap();
    let identity = pool.probe().await.unwrap();
    assert_eq!(identity.username, "hiroute_runtime");
    assert_eq!(identity.database, "hiroute_enterprise");
    assert_eq!(identity.server_version_num, 160016);
    assert!(matches!(
        identity.tls_version.as_str(),
        "TLSv1.2" | "TLSv1.3"
    ));
    #[cfg(unix)]
    {
        use std::os::unix::{fs::PermissionsExt, fs::symlink};
        let mounted = tempfile::tempdir().unwrap();
        let before = std::fs::metadata(&config.password_file)
            .unwrap()
            .permissions()
            .mode();
        symlink(&config.password_file, mounted.path().join("password")).unwrap();
        symlink(&config.ca_file, mounted.path().join("ca.pem")).unwrap();
        let mut projected = config.clone();
        projected.password_file = mounted.path().join("password");
        projected.ca_file = mounted.path().join("ca.pem");
        PgPool::open(projected)
            .await
            .unwrap()
            .probe()
            .await
            .unwrap();
        assert_eq!(
            std::fs::metadata(&config.password_file)
                .unwrap()
                .permissions()
                .mode(),
            before,
            "borrowed Secret admission must not chmod or adopt it"
        );
    }

    assert_eq!(
        pool.bootstrap("hiroute_runtime").await.unwrap_err(),
        PgError::Configuration
    );
    assert_eq!(
        pool.bootstrap("other_runtime").await.unwrap_err(),
        PgError::Permission
    );
    assert_eq!(migration.probe().await.unwrap_err(), PgError::Permission);
    let admin = migration.get().await.unwrap();
    admin.batch_execute("CREATE TABLE IF NOT EXISTS hiroute.t91_probe(id bigserial PRIMARY KEY,value text NOT NULL)").await.unwrap();
    let client = pool.get().await.unwrap();
    let row = client
        .query_one(
            "INSERT INTO hiroute.t91_probe(value) VALUES('before-restart') RETURNING id",
            &[],
        )
        .await
        .unwrap();
    let id: i64 = row.get(0);
    client
        .execute(
            "UPDATE hiroute.t91_probe SET value='committed' WHERE id=$1",
            &[&id],
        )
        .await
        .unwrap();
    for query in [
        "CREATE TABLE hiroute.t91_forbidden(id int)",
        "ALTER TABLE hiroute.t91_probe ADD COLUMN forbidden int",
        "DROP TABLE hiroute.t91_probe",
        "CREATE SCHEMA t91_forbidden",
        "CREATE DATABASE t91_forbidden",
        "CREATE ROLE t91_forbidden",
        "CREATE TEMP TABLE t91_forbidden(id int)",
        "UPDATE hiroute.management_bootstrap SET version=2",
        "SET ROLE hiroute_migrate",
    ] {
        let error = client.batch_execute(query).await.unwrap_err();
        assert_eq!(
            error.code().unwrap().code(),
            "42501",
            "runtime privilege gate failed"
        );
    }
    let mut short = config.clone();
    short.pool_max_size = 1;
    short.acquire_timeout_ms = 80;
    let bounded = PgPool::open(short).await.unwrap();
    let held = bounded.get().await.unwrap();
    let pid: i32 = held
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let prior = bounded.metrics();
    assert_eq!((prior.max_size, prior.available, prior.failures), (1, 0, 0));
    let started = Instant::now();
    // Poll the waiter first so the sample is independent of scheduler timing.
    let (result, ()) = tokio::join!(biased; bounded.get(), async {
        let pending = bounded.metrics();
        assert_eq!((pending.waiting, pending.completed), (1, prior.completed));
    });
    assert!(matches!(result, Err(PgError::AcquireTimeout)));
    let acquire_elapsed = started.elapsed();
    assert!(
        acquire_elapsed >= Duration::from_millis(60) && acquire_elapsed < Duration::from_secs(1)
    );
    let metrics = bounded.metrics();
    assert_eq!(
        (metrics.size, metrics.available, metrics.waiting),
        (1, 0, 0)
    );
    assert_eq!(metrics.completed, prior.completed + 1);
    assert_eq!((metrics.failures, metrics.timeouts), (1, 1));
    let failure = metrics.last_failure.unwrap();
    assert!(matches!(failure.phase, "wait" | "deadline"));
    assert_eq!(failure.error, PgError::AcquireTimeout);
    assert!(failure.elapsed_us >= 60_000);
    assert!(metrics.max_elapsed_us >= failure.elapsed_us);
    assert_eq!(metrics.elapsed_us - prior.elapsed_us, failure.elapsed_us);
    drop(held);
    let next = bounded.get().await.unwrap();
    assert_eq!(
        next.query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        pid
    );
    drop(next);
    assert_eq!(bounded.metrics().failures, 1);
    assert_eq!(bounded.metrics().available, 1);
    let mut query_bound = config.clone();
    query_bound.statement_timeout_ms = 150;
    let queries = PgPool::open(query_bound).await.unwrap();
    let querying = queries.get().await.unwrap();
    let started = Instant::now();
    let error = querying.query("SELECT pg_sleep(5)", &[]).await.unwrap_err();
    let query_elapsed = started.elapsed();
    assert_eq!(error.code().unwrap().code(), "57014");
    assert!(query_elapsed < Duration::from_secs(1));
    assert_eq!(
        querying
            .query_one("SELECT 42", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        42
    );
    let mut wrong = config.clone();
    wrong.username = "hiroute_missing".into();
    assert!(matches!(
        PgPool::open(wrong).await,
        Err(PgError::Authentication)
    ));
    let mut wrong = config.clone();
    wrong.ca_file = fixture.root.join("tls/wrong-ca.pem");
    assert!(
        PgPool::open(wrong).await.is_err(),
        "wrong CA must not connect"
    );
    let mut wrong = config.clone();
    wrong.host = "127.0.0.1".into();
    assert!(
        PgPool::open(wrong).await.is_err(),
        "wrong certificate hostname must not connect"
    );
    let mut missing = config.clone();
    missing.password_file = fixture.root.join("secrets/absent.password");
    assert!(matches!(PgPool::open(missing).await, Err(PgError::Secret)));
    let password = std::fs::read_to_string(&config.password_file).unwrap();
    let mut plaintext = tokio_postgres::Config::new();
    plaintext
        .host(&config.host)
        .port(config.port)
        .user(&config.username)
        .dbname(&config.database)
        .password(password.trim())
        .ssl_mode(tokio_postgres::config::SslMode::Disable);
    assert!(
        plaintext.connect(tokio_postgres::NoTls).await.is_err(),
        "server forbids plaintext authentication"
    );
    let blackhole = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = blackhole.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = blackhole.accept().await.unwrap();
        let mut ssl_request = [0; 8];
        socket.read_exact(&mut ssl_request).await.unwrap();
        let mut one = [0; 1];
        tokio::time::timeout(Duration::from_secs(2), socket.read(&mut one))
            .await
            .unwrap()
            .unwrap()
    });
    let mut stalled = config.clone();
    stalled.port = port;
    stalled.connect_timeout_ms = 80;
    stalled.acquire_timeout_ms = 500;
    let started = Instant::now();
    assert!(matches!(
        PgPool::open(stalled).await,
        Err(PgError::AcquireTimeout)
    ));
    let connect_elapsed = started.elapsed();
    assert!(connect_elapsed < Duration::from_secs(1));
    assert_eq!(
        server.await.unwrap(),
        0,
        "cancelled TLS setup must close the socket"
    );
    fixture
        .sql("GRANT hiroute_migrate TO hiroute_runtime")
        .await;
    assert_eq!(pool.probe().await.unwrap_err(), PgError::Permission);
    fixture
        .sql("REVOKE hiroute_migrate FROM hiroute_runtime")
        .await;
    pool.probe().await.unwrap();
    fixture
        .sql("UPDATE hiroute.management_bootstrap SET version=2")
        .await;
    assert_eq!(pool.probe().await.unwrap_err(), PgError::Schema);
    assert_eq!(
        migration.bootstrap("hiroute_runtime").await.unwrap_err(),
        PgError::Schema
    );
    fixture
        .sql("UPDATE hiroute.management_bootstrap SET version=1")
        .await;
    fixture.sql("ALTER TABLE hiroute.management_bootstrap DROP CONSTRAINT management_bootstrap_version_check; ALTER TABLE hiroute.management_bootstrap ALTER COLUMN version TYPE text USING version::text").await;
    assert_eq!(
        pool.probe().await.unwrap_err(),
        PgError::Schema,
        "a malformed existing schema must reject readiness rather than panic while decoding"
    );
    assert!(migration.bootstrap("hiroute_runtime").await.is_err());
    fixture.sql("ALTER TABLE hiroute.management_bootstrap ALTER COLUMN version TYPE integer USING version::integer; ALTER TABLE hiroute.management_bootstrap ADD CONSTRAINT management_bootstrap_version_check CHECK(version > 0)").await;
    pool.probe().await.unwrap();

    let old_pid = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get::<_, i32>(0);
    drop(admin);
    drop(querying);
    drop(client);
    fixture.control("restart").await;
    let restored = pool.get().await.unwrap();
    let row = restored
        .query_one(
            "SELECT pg_backend_pid(),value FROM hiroute.t91_probe WHERE id=$1",
            &[&id],
        )
        .await
        .unwrap();
    assert_ne!(row.get::<_, i32>(0), old_pid);
    assert_eq!(row.get::<_, String>(1), "committed");
    restored
        .execute("DELETE FROM hiroute.t91_probe WHERE id=$1", &[&id])
        .await
        .unwrap();
    pool.probe().await.unwrap();
    let evidence = std::env::var_os("HIROUTE_PG_EVIDENCE")
        .map(PathBuf::from)
        .unwrap_or_else(|| fixture.root.join("evidence"));
    std::fs::create_dir_all(&evidence).unwrap();
    std::fs::write(evidence.join("postgres-receipt.json"),serde_json::to_vec_pretty(&json!({"identity":identity,"acquire_elapsed_ms":acquire_elapsed.as_millis(),"connect_elapsed_ms":connect_elapsed.as_millis(),"query_elapsed_ms":query_elapsed.as_millis(),"old_backend_pid":old_pid,"new_backend_pid":row.get::<_,i32>(0),"assertions":["TLS host+CA validated and plaintext denied","migration bootstrap idempotent","runtime DML allowed; schema/database/role/TEMP/marker writes denied","bounded pool acquisition with one physical connection","stalled TLS connection cancels socket","server statement timeout cancels query without poisoning reuse","wrong identity, CA, hostname and missing secret rejected","privileged role membership and wrong bootstrap version reject readiness","same pool reconnects after real PG restart and sees committed data"],"verdict":"pass"})).unwrap()).unwrap();
}
