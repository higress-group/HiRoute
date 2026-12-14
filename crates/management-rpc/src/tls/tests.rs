#![cfg(unix)]

use super::*;
use rcgen::{Certificate, CertificateParams, KeyPair};
use rustls::pki_types::ServerName;
use std::sync::Mutex;
use tempfile::TempDir;
use tokio_rustls::{TlsAcceptor, TlsConnector};

struct Projection {
    directory: TempDir,
    events: Arc<Mutex<Vec<TlsEvent>>>,
}

impl Projection {
    fn new() -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn publish(&self, name: &str, certificate: &Certificate, key: &KeyPair) {
        let generation = self.directory.path().join(name);
        std::fs::create_dir(&generation).unwrap();
        std::fs::write(generation.join("tls.crt"), certificate.pem()).unwrap();
        std::fs::write(generation.join("tls.key"), key.serialize_pem()).unwrap();
        let next = self.directory.path().join("..data_next");
        std::os::unix::fs::symlink(name, &next).unwrap();
        std::fs::rename(next, self.directory.path().join("..data")).unwrap();
    }

    fn load(&self) -> Arc<ProjectedTls> {
        let events = Arc::clone(&self.events);
        ProjectedTls::load(
            self.directory.path(),
            Arc::new(move |event| {
                events.lock().unwrap().push(event);
            }),
        )
        .unwrap()
    }
}

fn certificate(serial: u64, lifetime_seconds: i64) -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::seconds(60);
    params.not_after = now + time::Duration::seconds(lifetime_seconds);
    params.serial_number = Some(serial.into());
    let key = KeyPair::generate().unwrap();
    (params.self_signed(&key).unwrap(), key)
}

fn client_config(certificates: &[&Certificate]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in certificates {
        roots.add(certificate.der().clone()).unwrap();
    }
    let mut config =
        rustls::ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Arc::new(config)
}

/// Exercise the production resolver and rustls acceptor over an in-memory
/// transport. Listener-dependent acceptance remains a separate host check.
async fn handshake(
    server: Arc<ServerConfig>,
    client: Arc<rustls::ClientConfig>,
) -> io::Result<String> {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let acceptor = TlsAcceptor::from(server);
    let connector = TlsConnector::from(client);
    let (server, client) = tokio::join!(
        acceptor.accept(server_io),
        connector.connect(ServerName::try_from("localhost").unwrap(), client_io)
    );
    let _server = server?;
    let client = client?;
    let certificates = client.get_ref().1.peer_certificates().unwrap();
    let (_, parsed) = X509Certificate::from_der(certificates[0].as_ref()).unwrap();
    assert_eq!(client.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    Ok(parsed.raw_serial_as_string())
}

#[tokio::test]
async fn projected_rotation_changes_fresh_handshake_without_process_restart() {
    let projection = Projection::new();
    let (first, first_key) = certificate(11, 300);
    let (second, second_key) = certificate(22, 300);
    projection.publish("generation1", &first, &first_key);
    let certificates = projection.load();
    let server = Arc::new(certificates.server_config().unwrap());
    let client = client_config(&[&first, &second]);
    let process = std::process::id();
    let first_serial = handshake(Arc::clone(&server), Arc::clone(&client))
        .await
        .unwrap();
    projection.publish("generation2", &second, &second_key);
    assert!(certificates.reload().unwrap());
    let second_serial = handshake(server, client).await.unwrap();
    assert_eq!(std::process::id(), process);
    assert_ne!(first_serial, second_serial);
    assert_eq!(second_serial, certificates.current_serial());
    assert!(!certificates.reload().unwrap());
    assert_eq!(projection.events.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn mismatched_projection_retains_valid_pair_and_alerts() {
    let projection = Projection::new();
    let (first, first_key) = certificate(33, 300);
    let (replacement, _) = certificate(44, 300);
    projection.publish("generation1", &first, &first_key);
    let certificates = projection.load();
    let original = certificates.current_serial();
    projection.publish("generation2", &replacement, &first_key);
    assert!(certificates.reload().is_err());
    assert_eq!(certificates.current_serial(), original);
    assert_eq!(
        handshake(
            Arc::new(certificates.server_config().unwrap()),
            client_config(&[&first])
        )
        .await
        .unwrap(),
        original
    );
    assert!(
        projection
            .events
            .lock()
            .unwrap()
            .contains(&TlsEvent::ReloadRejected)
    );
}

#[tokio::test]
async fn grpc_listener_requires_h2_alpn() {
    let projection = Projection::new();
    let (first, first_key) = certificate(40, 300);
    projection.publish("generation1", &first, &first_key);
    let certificates = projection.load();
    let mut client = (*client_config(&[&first])).clone();
    client.alpn_protocols.clear();
    assert!(
        handshake(
            Arc::new(certificates.server_config().unwrap()),
            Arc::new(client)
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn expired_retained_certificate_refuses_handshake_after_bad_rotation() {
    let projection = Projection::new();
    let (first, first_key) = certificate(55, 2);
    let (replacement, _) = certificate(66, 300);
    projection.publish("generation1", &first, &first_key);
    let certificates = projection.load();
    let server = Arc::new(certificates.server_config().unwrap());
    let client = client_config(&[&first]);
    handshake(Arc::clone(&server), Arc::clone(&client))
        .await
        .unwrap();
    projection.publish("generation2", &replacement, &first_key);
    assert!(certificates.reload().is_err());
    let expiry = certificates.generation.read().unwrap().expires;
    tokio::time::sleep_until(tokio::time::Instant::from_std(
        expiry + Duration::from_millis(20),
    ))
    .await;
    assert!(handshake(server, client).await.is_err());
    assert!(
        projection
            .events
            .lock()
            .unwrap()
            .contains(&TlsEvent::CertificateExpired)
    );
}

#[test]
fn invalid_initial_certificate_and_missing_projection_are_rejected() {
    let projection = Projection::new();
    let alerts = Arc::new(|_| {});
    assert!(ProjectedTls::load(projection.directory.path(), alerts.clone()).is_err());
    let (expired, expired_key) = certificate(77, -1);
    projection.publish("generation1", &expired, &expired_key);
    assert!(ProjectedTls::load(projection.directory.path(), alerts).is_err());
}

#[tokio::test]
async fn watcher_publishes_generation_and_stops_on_shutdown() {
    let projection = Projection::new();
    let (first, first_key) = certificate(88, 300);
    let (second, second_key) = certificate(99, 300);
    projection.publish("generation1", &first, &first_key);
    let certificates = projection.load();
    let original = certificates.current_serial();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let watcher = tokio::spawn(
        Arc::clone(&certificates).watch(Duration::from_millis(10), async {
            let _ = stopped.await;
        }),
    );
    projection.publish("generation2", &second, &second_key);
    tokio::time::timeout(Duration::from_secs(2), async {
        while certificates.current_serial() == original {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    watcher.await.unwrap().unwrap();
}
