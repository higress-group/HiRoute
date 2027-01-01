use hiroute_management_storage::PgConfig;
use serde_json::{Value, json};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::process::{Child, Command};
use tokio_postgres::{Client, NoTls};

pub const MIGRATION_LOCK: i64 = 0x4869526f757465;
pub const BARRIER_LOCK: i64 = 0x743136626172;

pub struct Fixture {
    root: PathBuf,
    manifest: Value,
    configs: tempfile::TempDir,
}

impl Fixture {
    pub fn load() -> Self {
        let path = std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST")
            .expect("set an exclusive owned PG fixture manifest");
        let manifest: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(manifest["backend"], "native");
        assert_eq!(manifest["provisioned"], true);
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-management-pg-fixture"))
                .unwrap()
                .trim(),
            "hiroute-management-pg-fixture-1"
        );
        Self {
            configs: tempfile::tempdir_in(&root).unwrap(),
            root,
            manifest,
        }
    }

    pub async fn operator(&self) -> Client {
        let mut config = tokio_postgres::Config::new();
        config
            .host_path(self.manifest["socket_dir"].as_str().unwrap())
            .port(self.manifest["port"].as_u64().unwrap().try_into().unwrap())
            .user("hiroute_operator")
            .dbname(self.manifest["database"].as_str().unwrap())
            .application_name("hiroute-t16-acceptance-operator");
        let (client, connection) = config.connect(NoTls).await.unwrap();
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
    }

    pub fn config(&self, role: &str, schema: &str) -> PathBuf {
        let mut value: Value = serde_json::from_slice(
            &std::fs::read(self.manifest["configs"][role].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        value["schema"] = json!(schema);
        value["pool_max_size"] = json!(1);
        value["statement_timeout_ms"] = json!(15000);
        let path = self.configs.path().join(format!("{role}-{schema}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        path
    }

    pub fn pg_config(&self, role: &str, schema: &str) -> PgConfig {
        serde_json::from_slice(&std::fs::read(self.config(role, schema)).unwrap()).unwrap()
    }

    pub fn command(&self, schema: &str, args: &[&str], role: &str) -> Child {
        Command::new(env!("CARGO_BIN_EXE_hiroute-management-db"))
            .arg("--config")
            .arg(self.config(role, schema))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    pub fn bootstrap(&self, schema: &str) -> Child {
        self.command(
            schema,
            &["bootstrap-control", "--runtime-role", "hiroute_runtime"],
            "migrate",
        )
    }

    pub fn evidence(&self, value: Value) {
        let root = std::env::var_os("HIROUTE_PG_EVIDENCE")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.join("evidence"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("migration-process-receipt.json"),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }
}

pub async fn output(child: Child, success: bool) -> Value {
    let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("migration command exceeded its bounded deadline")
        .unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "unexpected command status"
    );
    let bytes = if success {
        &output.stdout
    } else {
        &output.stderr
    };
    serde_json::from_slice(bytes).expect("command must return closed JSON diagnostics")
}

pub async fn lock_state(operator: &Client) -> (Vec<i32>, Vec<i32>) {
    let rows = operator
        .query(
            "SELECT pid,granted FROM pg_locks WHERE locktype='advisory' \
             AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) \
             AND classid::bigint=$1 AND objid::bigint=$2 AND objsubid=1",
            &[&(MIGRATION_LOCK >> 32), &(MIGRATION_LOCK & 0xffff_ffff)],
        )
        .await
        .unwrap();
    let mut holders = Vec::new();
    let mut waiters = Vec::new();
    for row in rows {
        if row.get::<_, bool>(1) {
            holders.push(row.get(0));
        } else {
            waiters.push(row.get(0));
        }
    }
    (holders, waiters)
}

pub async fn wait_for_lock(operator: &Client, holders: usize, waiters: usize) -> Vec<i32> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (actual_holders, actual_waiters) = lock_state(operator).await;
        assert!(actual_holders.len() <= 1, "multiple migration lock holders");
        if actual_holders.len() == holders && actual_waiters.len() == waiters {
            return actual_holders;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "lock state deadline"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_for_barrier(operator: &Client) -> i32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(row) = operator
            .query_opt(
                "SELECT pid FROM pg_locks WHERE locktype='advisory' AND NOT granted \
                 AND classid::bigint=$1 AND objid::bigint=$2 AND objsubid=1",
                &[&(BARRIER_LOCK >> 32), &(BARRIER_LOCK & 0xffff_ffff)],
            )
            .await
            .unwrap()
        {
            return row.get(0);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "DDL barrier deadline"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
