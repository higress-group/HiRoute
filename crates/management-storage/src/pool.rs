use crate::{PgConfig, PgError};
use deadpool_postgres::{Manager, ManagerConfig, Pool, PoolError, RecyclingMethod, Runtime};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_postgres_rustls::MakeRustlsConnect;

pub type PgSession = deadpool_postgres::Client;

#[derive(Clone)]
pub struct PgPool {
    pub(crate) pool: Pool,
    pub(crate) config: Arc<PgConfig>,
    pub(crate) backup_admission: Arc<AtomicBool>,
}

#[derive(Debug, serde::Serialize)]
pub struct ServerIdentity {
    pub username: String,
    pub database: String,
    pub schema: String,
    pub server_version_num: i32,
    pub tls_version: String,
    pub backend_pid: i32,
}

impl PgPool {
    pub async fn open(config: PgConfig) -> Result<Self, PgError> {
        config.validate()?;
        let (password, ca) = config.material().await?;
        let certificates = rustls_pemfile::certs(&mut ca.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| PgError::Tls)?;
        if certificates.is_empty() {
            return Err(PgError::Tls);
        }
        let mut roots = rustls::RootCertStore::empty();
        for certificate in certificates {
            roots.add(certificate).map_err(|_| PgError::Tls)?;
        }
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| PgError::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let mut connection = tokio_postgres::Config::new();
        connection.host(&config.host).port(config.port).dbname(&config.database)
            .user(&config.username).password(password.as_slice())
            .ssl_mode(tokio_postgres::config::SslMode::Require)
            .connect_timeout(Duration::from_millis(config.connect_timeout_ms))
            .application_name("hiroute-management")
            .options(format!("-c search_path=pg_catalog,{} -c statement_timeout={} -c idle_in_transaction_session_timeout={}",
                config.schema, config.statement_timeout_ms, config.statement_timeout_ms));
        let manager = Manager::from_config(
            connection,
            MakeRustlsConnect::new(tls),
            ManagerConfig {
                recycling_method: RecyclingMethod::Verified,
            },
        );
        let pool = Pool::builder(manager)
            .max_size(config.pool_max_size)
            .wait_timeout(Some(Duration::from_millis(config.acquire_timeout_ms)))
            .create_timeout(Some(Duration::from_millis(config.connect_timeout_ms)))
            .recycle_timeout(Some(Duration::from_millis(config.connect_timeout_ms)))
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(|_| PgError::Configuration)?;
        let result = Self {
            pool,
            config: Arc::new(config),
            backup_admission: Arc::new(AtomicBool::new(false)),
        };
        result.identity().await?;
        Ok(result)
    }

    pub async fn get(&self) -> Result<PgSession, PgError> {
        let session = self.raw_get().await?;
        if self.backup_admission.load(Ordering::Acquire) {
            crate::backup_gate::require_open(&session, &self.config.schema).await?;
        }
        Ok(session)
    }

    pub(crate) async fn raw_get(&self) -> Result<PgSession, PgError> {
        // One deadline covers waiting, recycling and connection establishment,
        // rather than allowing each pool phase to consume the full wait budget.
        tokio::time::timeout(
            Duration::from_millis(self.config.acquire_timeout_ms),
            self.pool.get(),
        )
        .await
        .map_err(|_| PgError::AcquireTimeout)?
        .map_err(|error| match error {
            PoolError::Timeout(_) => PgError::AcquireTimeout,
            PoolError::Backend(error) if error.code().is_none() => PgError::Connection,
            PoolError::Backend(error) => PgError::database(error),
            _ => PgError::Connection,
        })
    }

    pub fn status(&self) -> deadpool_postgres::Status {
        self.pool.status()
    }
    pub fn close(&self) {
        self.pool.close();
    }

    pub(crate) async fn identity(&self) -> Result<ServerIdentity, PgError> {
        let connection = self.get().await?;
        let row = connection.query_one("SELECT current_user::text,current_database()::text,current_setting('server_version_num')::int,pg_backend_pid(),ssl,version FROM pg_stat_ssl WHERE pid=pg_backend_pid()", &[])
            .await.map_err(PgError::database)?;
        let version: i32 = row.get(2);
        // T91 qualifies PostgreSQL 16 with the current 16.16 patch minimum.
        if !(160016..170000).contains(&version) {
            return Err(PgError::UnsupportedServer);
        }
        if !row.get::<_, bool>(4) {
            return Err(PgError::Tls);
        }
        Ok(ServerIdentity {
            username: row.get(0),
            database: row.get(1),
            schema: self.config.schema.clone(),
            server_version_num: version,
            tls_version: row.get(5),
            backend_pid: row.get(3),
        })
    }

    /// Runtime readiness rejects owner/admin roles and schema creation rights.
    pub async fn probe(&self) -> Result<ServerIdentity, PgError> {
        let identity = self.identity().await?;
        self.require_import_cutover().await?;
        self.runtime_schema().await?;
        Ok(identity)
    }

    pub(crate) async fn check_runtime_role(
        &self,
        connection: &deadpool_postgres::Transaction<'_>,
    ) -> Result<(), PgError> {
        let row = connection.query_one("SELECT rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls,has_database_privilege(current_database(),'CREATE'),has_database_privilege(current_database(),'TEMP'),has_schema_privilege($1,'CREATE'),has_schema_privilege($1,'USAGE'),has_schema_privilege('public','CREATE'),EXISTS(SELECT 1 FROM pg_auth_members WHERE member=(SELECT oid FROM pg_roles WHERE rolname=current_user)) FROM pg_roles WHERE rolname=current_user", &[&self.config.schema])
            .await.map_err(PgError::database)?;
        if row.get::<_, bool>(0)
            || row.get::<_, bool>(1)
            || row.get::<_, bool>(2)
            || row.get::<_, bool>(3)
            || !row.get::<_, bool>(4)
            || row.get::<_, bool>(5)
            || row.get::<_, bool>(6)
        {
            return Err(PgError::Permission);
        }
        Ok(())
    }
}
