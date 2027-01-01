//! Certificate-bound authorization. Every RPC observes the current node status.
use crate::{NodeIdentity, enrollment::NodeIssuer, identity::ProcessEpochValidation};
use hiroute_control_protocol::v1::InstanceIdentity;
use hiroute_management_storage::PgPool;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
use tonic::{Request, Status, metadata::MetadataMap};

#[derive(Clone, Copy)]
pub(crate) struct Arrival(Instant);

pub(crate) fn stamp_arrival<B>(mut req: http::Request<B>) -> http::Request<B> {
    req.extensions_mut().insert(Arrival(Instant::now()));
    req
}

#[derive(Clone)]
pub struct AuthBoundary(pub(crate) Arc<Config>);

pub(crate) struct Config {
    pub(crate) pool: PgPool,
    pub(crate) issuer: NodeIssuer,
    pub(crate) permits: Semaphore,
    pub(crate) enrollment: super::enrollment::EnrollmentAdmission,
}

impl AuthBoundary {
    pub fn new(pool: PgPool, node_ca_cert_pem: &[u8], node_ca_key_pem: &[u8]) -> io::Result<Self> {
        Ok(Self(Arc::new(Config {
            pool,
            issuer: NodeIssuer::new(node_ca_cert_pem, node_ca_key_pem)?,
            permits: Semaphore::new(32),
            enrollment: super::enrollment::EnrollmentAdmission::new(),
        })))
    }

    pub fn in_flight(&self) -> usize {
        32 - self.0.permits.available_permits()
    }

    pub(crate) async fn check<T>(
        &self,
        req: &Request<T>,
        claimed: Option<&InstanceIdentity>,
    ) -> Result<Arc<NodeIdentity>, Status> {
        let (identity, _) = self.authenticate(req).await?;
        if claimed.is_none_or(|instance| {
            !identity.matches_instance(instance, ProcessEpochValidation::Portable)
        }) {
            return Err(Status::permission_denied(
                "node identity does not match request",
            ));
        }
        Ok(Arc::new(identity))
    }

    pub(crate) async fn authenticate<T>(
        &self,
        req: &Request<T>,
    ) -> Result<(NodeIdentity, [u8; 32]), Status> {
        let deadline = rpc_deadline(req, Duration::from_secs(5))?;
        let certificate = peer_certificate(req)?;
        let (node_id, key_hash) = super::enrollment::certificate_identity(certificate.as_ref())?;
        let result = timeout_at(deadline, async {
            let _permit = self
                .0
                .permits
                .acquire()
                .await
                .map_err(|_| Status::unavailable("node authorization unavailable"))?;
            let access = self
                .0
                .pool
                .authorize_node(&node_id, &key_hash)
                .await
                .map_err(|_| Status::unavailable("node authorization unavailable"))?
                .ok_or_else(|| {
                    // Distinguish a retired identity from a single rejected business record.
                    let mut status =
                        Status::permission_denied("node revoked or workspace unavailable");
                    status
                        .metadata_mut()
                        .insert("hiroute-node-revoked", "1".parse().unwrap());
                    status
                })?;
            if access.workspace_id.is_empty() || access.generation == 0 {
                return Err(Status::permission_denied("node authorization invalid"));
            }
            Ok((
                NodeIdentity {
                    node_id,
                    workspace_id: access.workspace_id,
                    node_generation: access.generation,
                },
                key_hash,
            ))
        })
        .await
        .map_err(|_| rpc_timeout())?;
        if Instant::now() >= deadline {
            return Err(rpc_timeout());
        }
        // A request may wait for PG admission across the certificate's expiry.
        super::enrollment::certificate_identity(certificate.as_ref())?;
        result
    }
}

fn peer_certificate<T>(
    req: &Request<T>,
) -> Result<rustls::pki_types::CertificateDer<'static>, Status> {
    req.extensions()
        .get::<TlsConnectInfo<TcpConnectInfo>>()
        .and_then(|info| info.peer_certs())
        .and_then(|certificates| certificates.first().cloned())
        .ok_or_else(|| Status::unauthenticated("node client certificate required"))
}

pub(crate) fn rpc_deadline<T>(req: &Request<T>, configured: Duration) -> Result<Instant, Status> {
    let start = Instant::now();
    let mut budget = configured;
    if let Some(timeout) = inbound_timeout(req.metadata())? {
        let arrival = req
            .extensions()
            .get::<Arrival>()
            .ok_or_else(|| Status::internal("missing request arrival time"))?;
        budget = budget.min(timeout.saturating_sub(start.duration_since(arrival.0)));
    }
    start.checked_add(budget).ok_or_else(rpc_timeout)
}

fn rpc_timeout() -> Status {
    Status::deadline_exceeded("node authentication deadline elapsed")
}

fn inbound_timeout(metadata: &MetadataMap) -> Result<Option<Duration>, Status> {
    let invalid = || Status::invalid_argument("invalid grpc-timeout");
    let mut values = metadata.get_all("grpc-timeout").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let value = value.as_encoded_bytes();
    let (unit, digits) = value.split_last().ok_or_else(invalid)?;
    if values.next().is_some()
        || !(1..=8).contains(&digits.len())
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return Err(invalid());
    }
    let n: u64 = std::str::from_utf8(digits)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?;
    Ok(Some(match unit {
        b'H' => Duration::from_secs(n * 3600),
        b'M' => Duration::from_secs(n * 60),
        b'S' => Duration::from_secs(n),
        b'm' => Duration::from_millis(n),
        b'u' => Duration::from_micros(n),
        b'n' => Duration::from_nanos(n),
        _ => return Err(invalid()),
    }))
}

#[cfg(test)]
mod tests;
