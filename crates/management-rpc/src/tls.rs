//! TLS incoming transport with projected certificate rotation and node client authentication.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustls::ServerConfig;
use rustls::crypto::ring;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::TcpListener;
use x509_parser::prelude::{FromDer, X509Certificate};
use zeroize::Zeroizing;

mod incoming;
pub use incoming::TlsIncoming;

/// Bounded, credential-free events for the management process's diagnostic owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsEvent {
    Reloaded { serial: String },
    ReloadRejected,
    CertificateExpired,
    HandshakeRejected,
}

struct Generation {
    projection: PathBuf,
    key: Arc<CertifiedKey>,
    serial: String,
    not_before: u64,
    not_after: u64,
    expires: Instant,
}

/// Holds a complete certificate/key generation. Failed reloads preserve the last
/// valid pair. Handshakes independently reject that pair once its validity ends.
pub struct ProjectedTls {
    directory: PathBuf,
    generation: RwLock<Arc<Generation>>,
    reload_lock: Mutex<()>,
    expired_reported: AtomicBool,
    alerts: Arc<dyn Fn(TlsEvent) + Send + Sync>,
}

impl std::fmt::Debug for ProjectedTls {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProjectedTls")
            .finish_non_exhaustive()
    }
}

impl ProjectedTls {
    /// Load a regular file pair or one complete projected generation.
    /// Kubernetes atomically swaps that symlink when publishing a new generation.
    pub fn load(
        directory: impl AsRef<Path>,
        alerts: Arc<dyn Fn(TlsEvent) + Send + Sync>,
    ) -> io::Result<Arc<Self>> {
        let directory = std::fs::canonicalize(directory)?;
        let generation = read_generation(projection_target(&directory)?)?;
        let serial = generation.serial.clone();
        let result = Arc::new(Self {
            directory,
            generation: RwLock::new(Arc::new(generation)),
            reload_lock: Mutex::new(()),
            expired_reported: AtomicBool::new(false),
            alerts,
        });
        (result.alerts)(TlsEvent::Reloaded { serial });
        Ok(result)
    }

    pub fn current_serial(&self) -> String {
        self.generation.read().unwrap().serial.clone()
    }

    /// Validate the entire candidate before replacing the current generation.
    /// The boolean indicates whether a different certificate was installed.
    pub fn reload(&self) -> io::Result<bool> {
        let _reload = self.reload_lock.lock().unwrap();
        let candidate = match (|| {
            let target = projection_target(&self.directory)?;
            // A native pair may be replaced in place. A projected generation is immutable.
            if target != self.directory && self.generation.read().unwrap().projection == target {
                return Ok(None);
            }
            read_generation(target).map(Some)
        })() {
            Ok(Some(candidate)) => candidate,
            Ok(None) => return Ok(false),
            Err(error) => {
                (self.alerts)(TlsEvent::ReloadRejected);
                return Err(error);
            }
        };
        let mut generation = self.generation.write().unwrap();
        if generation.key.cert == candidate.key.cert {
            let mut candidate = candidate;
            // Reprojecting identical material cannot extend the monotonic expiry.
            candidate.expires = candidate.expires.min(generation.expires);
            *generation = Arc::new(candidate);
            return Ok(false);
        }
        let serial = candidate.serial.clone();
        *generation = Arc::new(candidate);
        self.expired_reported.store(false, Ordering::Release);
        drop(generation);
        (self.alerts)(TlsEvent::Reloaded { serial });
        Ok(true)
    }

    /// Poll the projected volume until shutdown. Invalid candidates emit an
    /// alert and leave the current valid generation available for handshakes.
    pub async fn watch(
        self: Arc<Self>,
        interval: Duration,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> io::Result<()> {
        if interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero TLS reload interval",
            ));
        }
        tokio::pin!(shutdown);
        let mut timer = tokio::time::interval(interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = &mut shutdown => return Ok(()),
                _ = timer.tick() => {
                    let certificates = Arc::clone(&self);
                    tokio::task::spawn_blocking(move || {
                        let _ = certificates.reload();
                    }).await.map_err(|_| io::Error::other("TLS reload task failed"))?;
                    // Emit expiry even when no new clients attempt a handshake.
                    let _ = self.usable_key();
                }
            }
        }
    }

    /// Construct a TLS-only stream accepted by tonic's `serve_with_incoming`.
    pub fn incoming(
        self: &Arc<Self>,
        listener: TcpListener,
        handshake_timeout: Duration,
        max_pending: usize,
    ) -> io::Result<TlsIncoming> {
        if handshake_timeout.is_zero() || max_pending == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid TLS handshake limits",
            ));
        }
        Ok(TlsIncoming::new(
            listener,
            self.server_config()?,
            handshake_timeout,
            max_pending,
            Arc::clone(&self.alerts),
        ))
    }

    pub(crate) fn incoming_with_client_verifier(
        self: &Arc<Self>,
        listener: TcpListener,
        handshake_timeout: Duration,
        max_pending: usize,
        verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
    ) -> io::Result<TlsIncoming> {
        if handshake_timeout.is_zero() || max_pending == 0 {
            return Err(invalid("invalid TLS handshake limits"));
        }
        Ok(TlsIncoming::new(
            listener,
            self.server_config_with_client_verifier(Some(verifier))?,
            handshake_timeout,
            max_pending,
            Arc::clone(&self.alerts),
        ))
    }

    fn server_config(self: &Arc<Self>) -> io::Result<ServerConfig> {
        self.server_config_with_client_verifier(None)
    }

    fn server_config_with_client_verifier(
        self: &Arc<Self>,
        verifier: Option<Arc<dyn rustls::server::danger::ClientCertVerifier>>,
    ) -> io::Result<ServerConfig> {
        let builder = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| invalid("unsupported TLS protocol configuration"))?;
        let builder = match verifier {
            Some(verifier) => builder.with_client_cert_verifier(verifier),
            None => builder.with_no_client_auth(),
        };
        let mut config =
            builder.with_cert_resolver(Arc::clone(self) as Arc<dyn ResolvesServerCert>);
        config.alpn_protocols = vec![b"h2".to_vec()];
        // Resumed handshakes can skip certificate resolution. Disable resumption
        // so every new connection observes both rotation and expiry checks.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        Ok(config)
    }

    fn usable_key(&self) -> Option<Arc<CertifiedKey>> {
        let generation = Arc::clone(&self.generation.read().unwrap());
        let now = unix_seconds().ok()?;
        if now < generation.not_before
            || now >= generation.not_after
            || Instant::now() >= generation.expires
        {
            if !self.expired_reported.swap(true, Ordering::AcqRel) {
                (self.alerts)(TlsEvent::CertificateExpired);
            }
            return None;
        }
        Some(Arc::clone(&generation.key))
    }
}

impl ResolvesServerCert for ProjectedTls {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if !hello
            .alpn()
            .is_some_and(|mut protocols| protocols.any(|protocol| protocol == b"h2"))
        {
            return None;
        }
        self.usable_key()
    }
}

fn projection_target(directory: &Path) -> io::Result<PathBuf> {
    // Resolve once. Reading each public file symlink separately can combine a
    // new certificate with an old private key during a projection update.
    let projection = directory.join("..data");
    if std::fs::symlink_metadata(&projection).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        for name in ["tls.crt", "tls.key"] {
            if !std::fs::symlink_metadata(directory.join(name))?.is_file() {
                return Err(invalid("expected a regular TLS file pair"));
            }
        }
        return Ok(directory.to_owned());
    }
    let target = std::fs::canonicalize(projection)?;
    if target.parent() != Some(directory) || !target.is_dir() {
        return Err(invalid(
            "TLS projection generation must be a child directory",
        ));
    }
    Ok(target)
}

fn read_generation(target: PathBuf) -> io::Result<Generation> {
    let certificate_pem = read_bounded(&target.join("tls.crt"), 1024 * 1024)?;
    let private_key_pem = read_bounded(&target.join("tls.key"), 64 * 1024)?;
    let certificates = rustls_pemfile::certs(&mut certificate_pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid("invalid TLS certificate PEM"))?;
    let leaf = certificates
        .first()
        .ok_or_else(|| invalid("missing TLS certificate"))?;
    let (remaining, parsed) = X509Certificate::from_der(leaf.as_ref())
        .map_err(|_| invalid("invalid TLS certificate DER"))?;
    if !remaining.is_empty() {
        return Err(invalid("invalid TLS certificate DER suffix"));
    }
    let not_before = u64::try_from(parsed.validity().not_before.timestamp())
        .map_err(|_| invalid("invalid TLS certificate validity"))?;
    let not_after = u64::try_from(parsed.validity().not_after.timestamp())
        .map_err(|_| invalid("invalid TLS certificate validity"))?;
    let now = unix_seconds()?;
    if now < not_before || now >= not_after {
        return Err(invalid("TLS certificate is outside its validity window"));
    }
    let serial = parsed.raw_serial_as_string();
    let key = rustls_pemfile::private_key(&mut private_key_pem.as_slice())
        .map_err(|_| invalid("invalid TLS private key PEM"))?
        .ok_or_else(|| invalid("missing TLS private key"))?;
    let certified = CertifiedKey::from_der(certificates, key, &ring::default_provider())
        .map_err(|_| invalid("invalid TLS certificate and private key pair"))?;
    certified
        .keys_match()
        .map_err(|_| invalid("TLS certificate and private key mismatch"))?;
    let remaining = (UNIX_EPOCH + Duration::from_secs(not_after))
        .duration_since(SystemTime::now())
        .map_err(|_| invalid("TLS certificate expired during reload"))?;
    let expires = Instant::now()
        .checked_add(remaining)
        .ok_or_else(|| invalid("TLS certificate expiry exceeds supported clock range"))?;
    Ok(Generation {
        projection: target,
        key: Arc::new(certified),
        serial,
        not_before,
        not_after,
        expires,
    })
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("TLS projection file exceeds size limit"));
    }
    Ok(bytes)
}

fn unix_seconds() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| invalid("system clock precedes the Unix epoch"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests;
