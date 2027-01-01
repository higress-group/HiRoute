//! Execution-host acceptance. This target requires loopback listening.
#![cfg(unix)]

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use hiroute_management_rpc::{ProjectedTls, TlsEvent};
use rcgen::{Certificate, CertificateParams, KeyPair};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use x509_parser::prelude::{FromDer, X509Certificate};

fn certificate(serial: u64, lifetime: i64) -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::seconds(60);
    params.not_after = now + time::Duration::seconds(lifetime);
    params.serial_number = Some(serial.into());
    let key = KeyPair::generate().unwrap();
    (params.self_signed(&key).unwrap(), key)
}

fn publish(directory: &Path, name: &str, certificate: &Certificate, key: &KeyPair) {
    let generation = directory.join(name);
    std::fs::create_dir(&generation).unwrap();
    std::fs::write(generation.join("tls.crt"), certificate.pem()).unwrap();
    std::fs::write(generation.join("tls.key"), key.serialize_pem()).unwrap();
    let next = directory.join("..data_next");
    std::os::unix::fs::symlink(name, &next).unwrap();
    std::fs::rename(next, directory.join("..data")).unwrap();
}

fn connector(certificates: &[&Certificate]) -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in certificates {
        roots.add(certificate.der().clone()).unwrap();
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    TlsConnector::from(Arc::new(config))
}

async fn connect(address: SocketAddr, connector: &TlsConnector) -> io::Result<String> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let connection = TcpStream::connect(address).await?;
        let mut connection = connector
            .connect(ServerName::try_from("localhost").unwrap(), connection)
            .await?;
        let mut marker = [0; 8];
        connection.read_exact(&mut marker).await?;
        assert_eq!(&marker, b"accepted");
        let (_, parsed) = X509Certificate::from_der(
            connection.get_ref().1.peer_certificates().unwrap()[0].as_ref(),
        )
        .unwrap();
        Ok(parsed.raw_serial_as_string())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "client TLS timeout"))?
}

async fn wait_for(condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn projected_listener_rotation_mismatch_expiry_and_stalled_handshake() {
    let directory = tempfile::tempdir().unwrap();
    let (first, first_key) = certificate(111, 300);
    let (second, second_key) = certificate(222, 4);
    let (invalid, _) = certificate(333, 300);
    publish(directory.path(), "generation1", &first, &first_key);
    let events = Arc::new(Mutex::new(Vec::new()));
    let observer = Arc::clone(&events);
    let certificates = ProjectedTls::load(
        directory.path(),
        Arc::new(move |event| observer.lock().unwrap().push(event)),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut incoming = certificates
        .incoming(listener, Duration::from_secs(1), 2)
        .unwrap();
    let server = tokio::spawn(async move {
        while let Some(connection) = incoming.next().await {
            let _ = connection.unwrap().write_all(b"accepted").await;
        }
    });
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let watcher = tokio::spawn(
        Arc::clone(&certificates).watch(Duration::from_millis(10), async {
            let _ = stopped.await;
        }),
    );
    let process = std::process::id();
    let mut stalled = TcpStream::connect(address).await.unwrap();
    let client = connector(&[&first, &second]);
    let first_serial = tokio::time::timeout(Duration::from_millis(800), connect(address, &client))
        .await
        .unwrap()
        .unwrap();
    publish(directory.path(), "generation2", &second, &second_key);
    wait_for(|| certificates.current_serial() != first_serial).await;
    let second_serial = connect(address, &client).await.unwrap();
    assert_ne!(first_serial, second_serial);
    assert_eq!(std::process::id(), process);

    publish(directory.path(), "generation3", &invalid, &second_key);
    wait_for(|| events.lock().unwrap().contains(&TlsEvent::ReloadRejected)).await;
    assert_eq!(connect(address, &client).await.unwrap(), second_serial);
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), stalled.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&TlsEvent::HandshakeRejected)
    );
    assert_eq!(connect(address, &client).await.unwrap(), second_serial);
    println!(
        "receipt tls-listener pid={process} first_serial={first_serial} rotated_serial={second_serial} mismatch=retained-and-alerted idle_handshake=released subsequent_handshake=success"
    );

    let (_, parsed) = X509Certificate::from_der(second.der().as_ref()).unwrap();
    let expires = parsed.validity().not_after.timestamp();
    while time::OffsetDateTime::now_utc().unix_timestamp() <= expires {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(connect(address, &client).await.is_err());
    wait_for(|| {
        events
            .lock()
            .unwrap()
            .contains(&TlsEvent::CertificateExpired)
    })
    .await;
    println!(
        "receipt tls-listener pid={process} retained_certificate_expired=true handshake=rejected expiry_alert=true"
    );
    stop.send(()).unwrap();
    watcher.await.unwrap().unwrap();
    server.abort();
    let _ = server.await;
}
