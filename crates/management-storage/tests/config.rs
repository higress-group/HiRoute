use hiroute_management_storage::{PgConfig, PgError};
use serde_json::json;

fn config() -> PgConfig {
    serde_json::from_value(json!({"host":"localhost","port":5432,"database":"hiroute_enterprise","username":"hiroute_runtime","schema":"hiroute","password_file":"/mounted/password","ca_file":"/mounted/ca.pem"})).unwrap()
}

#[test]
fn configuration_admits_only_explicit_tls_tcp_identity_and_positive_budgets() {
    let good = config();
    assert!(good.validate().is_ok());
    for host in [
        "postgres://user:password@localhost",
        "host name",
        "/tmp",
        "localhost?sslmode=disable",
    ] {
        let mut bad = good.clone();
        bad.host = host.into();
        assert_eq!(bad.validate(), Err(PgError::Configuration));
    }
    for schema in [
        "public",
        "pg_catalog",
        "pg_custom",
        "hiroute;DROP SCHEMA public",
        "has-space",
    ] {
        let mut bad = good.clone();
        bad.schema = schema.into();
        assert_eq!(bad.validate(), Err(PgError::Configuration));
    }
    let mut bad = good.clone();
    bad.pool_max_size = 0;
    assert_eq!(bad.validate(), Err(PgError::Configuration));
    let mut bad = good.clone();
    bad.acquire_timeout_ms = 0;
    assert_eq!(bad.validate(), Err(PgError::Configuration));
    let mut bad = good.clone();
    bad.connect_timeout_ms = 0;
    assert_eq!(bad.validate(), Err(PgError::Configuration));
    let mut bad = good.clone();
    bad.password_file = "relative/password".into();
    assert_eq!(bad.validate(), Err(PgError::Configuration));
    let mut bad = good;
    bad.port = 0;
    assert_eq!(bad.validate(), Err(PgError::Configuration));
}

#[test]
fn config_debug_and_closed_errors_never_print_connection_inputs() {
    let config = config();
    let debug = format!("{config:?}");
    for value in ["localhost", "hiroute_runtime", "mounted", "password"] {
        assert!(!debug.contains(value));
    }
    let json = json!({"host":"localhost","port":5432,"database":"hiroute_enterprise","username":"hiroute_runtime","schema":"hiroute","password_file":"/mounted/password","ca_file":"/mounted/ca.pem","dsn":"postgres://secret"});
    assert!(serde_json::from_value::<PgConfig>(json).is_err());
    assert_eq!(
        serde_json::to_value(PgError::Authentication).unwrap(),
        json!("authentication")
    );
}
