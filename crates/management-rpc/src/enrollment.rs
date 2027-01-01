//! Bounded node enrollment and certificate renewal on the management TLS listener.
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use hiroute_control_protocol::v1::{
    EnrollNodeRequest, NodeCertificate, RenewNodeRequest,
    node_enrollment_server::{NodeEnrollment, NodeEnrollmentServer},
};
use rcgen::{
    Certificate, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use rustls::{RootCertStore, pki_types::CertificateDer, server::WebPkiClientVerifier};
use sha2::{Digest, Sha256};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tonic::{Request, Response, Status};
use x509_parser::{
    certification_request::X509CertificationRequest,
    prelude::{FromDer, X509Certificate},
};
use zeroize::Zeroizing;

use crate::{AuthBoundary, auth::rpc_deadline};

const MAX_CSR_BYTES: usize = 16 * 1024;
const CERTIFICATE_SECONDS: i64 = 3600;
const ENROLLMENT_CONCURRENCY: usize = 8;

pub(crate) struct NodeIssuer {
    issuer: Certificate,
    key: KeyPair,
    root: CertificateDer<'static>,
    expires_at: i64,
}

pub(crate) struct EnrollmentAdmission {
    permits: Semaphore,
    window: Mutex<(Instant, u32)>,
}

impl EnrollmentAdmission {
    pub(crate) fn new() -> Self {
        Self {
            permits: Semaphore::new(ENROLLMENT_CONCURRENCY),
            window: Mutex::new((Instant::now(), 0)),
        }
    }

    fn charge(&self) -> Result<(), Status> {
        let mut window = self
            .window
            .lock()
            .map_err(|_| Status::unavailable("node registration unavailable"))?;
        if window.0.elapsed() >= Duration::from_secs(1) {
            *window = (Instant::now(), 0);
        }
        if window.1 >= 32 {
            return Err(Status::resource_exhausted(
                "node registration rate exceeded",
            ));
        }
        window.1 += 1;
        Ok(())
    }
}

pub(crate) struct PreparedCertificate {
    pub(crate) node_id: String,
    pub(crate) key_hash: [u8; 32],
    pub(crate) certificate_pem: String,
    expires_at_ms: u64,
}

impl PreparedCertificate {
    fn reply(self, workspace_id: String) -> NodeCertificate {
        NodeCertificate {
            node_id: self.node_id,
            workspace_id,
            certificate_pem: self.certificate_pem,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

impl NodeIssuer {
    pub(crate) fn new(certificate_pem: &[u8], key_pem: &[u8]) -> io::Result<Self> {
        if certificate_pem.len() > 64 * 1024 || key_pem.len() > 64 * 1024 {
            return Err(configuration());
        }
        let mut reader = certificate_pem;
        let roots = rustls_pemfile::certs(&mut reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| configuration())?;
        if roots.len() != 1 {
            return Err(configuration());
        }
        let root = roots.into_iter().next().ok_or_else(configuration)?;
        let (remaining, parsed) =
            X509Certificate::from_der(root.as_ref()).map_err(|_| configuration())?;
        let constraints = parsed
            .basic_constraints()
            .map_err(|_| configuration())?
            .ok_or_else(configuration)?;
        let usages = parsed
            .key_usage()
            .map_err(|_| configuration())?
            .ok_or_else(configuration)?;
        if !remaining.is_empty()
            || !constraints.value.ca
            || !usages.value.key_cert_sign()
            || !parsed.validity().is_valid()
        {
            return Err(configuration());
        }
        let expires_at = parsed.validity().not_after.timestamp();
        let key_pem = Zeroizing::new(
            std::str::from_utf8(key_pem)
                .map_err(|_| configuration())?
                .to_owned(),
        );
        let key = KeyPair::from_pem(&key_pem).map_err(|_| configuration())?;
        if key.public_key_der().as_slice() != parsed.public_key().raw {
            return Err(configuration());
        }
        let params = CertificateParams::from_ca_cert_der(&root).map_err(|_| configuration())?;
        let issuer = params.self_signed(&key).map_err(|_| configuration())?;
        Ok(Self {
            issuer,
            key,
            root,
            expires_at,
        })
    }

    pub(crate) fn verifier(
        &self,
    ) -> io::Result<Arc<dyn rustls::server::danger::ClientCertVerifier>> {
        let mut roots = RootCertStore::empty();
        roots.add(self.root.clone()).map_err(|_| configuration())?;
        WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .allow_unauthenticated()
        .build()
        .map(|v| v as Arc<dyn rustls::server::danger::ClientCertVerifier>)
        .map_err(|_| configuration())
    }

    pub(crate) fn issue(&self, csr_der: &[u8]) -> Result<PreparedCertificate, Status> {
        if csr_der.is_empty() || csr_der.len() > MAX_CSR_BYTES {
            return Err(invalid_csr());
        }
        let (remaining, parsed) =
            X509CertificationRequest::from_der(csr_der).map_err(|_| invalid_csr())?;
        if !remaining.is_empty() {
            return Err(invalid_csr());
        }
        parsed.verify_signature().map_err(|_| invalid_csr())?;
        let key_hash: [u8; 32] =
            Sha256::digest(parsed.certification_request_info.subject_pki.raw).into();
        let node_id = hex(&key_hash);
        let mut request = CertificateSigningRequestParams::from_der(&csr_der.into())
            .map_err(|_| invalid_csr())?;
        let now = time::OffsetDateTime::now_utc();
        let expiry = (now + time::Duration::seconds(CERTIFICATE_SECONDS))
            .unix_timestamp()
            .min(self.expires_at);
        if expiry <= now.unix_timestamp() + 60 {
            return Err(Status::unavailable("node certificate issuer is expiring"));
        }
        // The CA controls the full certificate profile. No subject or extension from
        // the request can create another identity or grant CA/server authority.
        let mut params = CertificateParams::default();
        params.not_before = now - time::Duration::seconds(30);
        params.not_after =
            time::OffsetDateTime::from_unix_timestamp(expiry).map_err(|_| invalid_csr())?;
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, format!("hiroute-node-{node_id}"));
        params.subject_alt_names = vec![SanType::URI(
            format!("urn:hiroute:node:{node_id}")
                .try_into()
                .map_err(|_| invalid_csr())?,
        )];
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let mut serial = [0u8; 20];
        rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut serial)
            .map_err(|_| Status::unavailable("node certificate randomness unavailable"))?;
        serial[0] &= 0x7f;
        params.serial_number = Some(serial.to_vec().into());
        request.params = params;
        let certificate = request
            .signed_by(&self.issuer, &self.key)
            .map_err(|_| Status::unavailable("node certificate signing unavailable"))?;
        Ok(PreparedCertificate {
            node_id,
            key_hash,
            certificate_pem: certificate.pem(),
            expires_at_ms: (expiry as u64) * 1000,
        })
    }
}

fn configuration() -> io::Error {
    io::Error::other("invalid node certificate authority")
}
fn invalid_csr() -> Status {
    Status::invalid_argument("invalid node certificate request")
}

pub(crate) fn certificate_identity(der: &[u8]) -> Result<(String, [u8; 32]), Status> {
    let (remaining, certificate) =
        X509Certificate::from_der(der).map_err(|_| invalid_certificate())?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    if !remaining.is_empty()
        || now < certificate.validity().not_before.timestamp()
        || now >= certificate.validity().not_after.timestamp()
        || certificate.is_ca()
    {
        return Err(invalid_certificate());
    }
    let eku = certificate
        .extended_key_usage()
        .map_err(|_| invalid_certificate())?
        .ok_or_else(invalid_certificate)?;
    let key_usage = certificate
        .key_usage()
        .map_err(|_| invalid_certificate())?
        .ok_or_else(invalid_certificate)?;
    if !eku.value.client_auth
        || eku.value.any
        || eku.value.server_auth
        || !key_usage.value.digital_signature()
        || key_usage.value.key_cert_sign()
    {
        return Err(invalid_certificate());
    }
    let key_hash: [u8; 32] = Sha256::digest(certificate.public_key().raw).into();
    let node_id = hex(&key_hash);
    let san = certificate
        .subject_alternative_name()
        .map_err(|_| invalid_certificate())?
        .ok_or_else(invalid_certificate)?;
    let expected = format!("urn:hiroute:node:{node_id}");
    if san.value.general_names.len() != 1
        || !matches!(&san.value.general_names[0], x509_parser::extensions::GeneralName::URI(uri) if *uri==expected)
    {
        return Err(invalid_certificate());
    }
    Ok((node_id, key_hash))
}

fn invalid_certificate() -> Status {
    Status::unauthenticated("invalid or expired node certificate")
}
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

pub(crate) fn service(auth: AuthBoundary) -> NodeEnrollmentServer<Enrollment> {
    NodeEnrollmentServer::new(Enrollment { auth })
        .max_decoding_message_size(64 * 1024)
        .max_encoding_message_size(64 * 1024)
}

pub(crate) struct Enrollment {
    auth: AuthBoundary,
}

#[tonic::async_trait]
impl NodeEnrollment for Enrollment {
    async fn enroll(
        &self,
        request: Request<EnrollNodeRequest>,
    ) -> Result<Response<NodeCertificate>, Status> {
        let deadline = rpc_deadline(&request, Duration::from_secs(10))?;
        self.auth.0.enrollment.charge()?;
        let result = timeout_at(deadline, async {
            let _permit = self
                .auth
                .0
                .enrollment
                .permits
                .acquire()
                .await
                .map_err(|_| Status::unavailable("node registration unavailable"))?;
            let mut input = request.into_inner();
            let token = Zeroizing::new(std::mem::take(&mut input.join_token));
            if !(16..=256).contains(&token.len())
                || !token.bytes().all(|v| v.is_ascii_graphic())
                || input.expected_workspace.len() > 128
            {
                return Err(Status::invalid_argument("invalid node registration"));
            }
            let certificate = self.auth.0.issuer.issue(&input.csr_der)?;
            let hash = Sha256::digest(token.as_bytes());
            let expected =
                (!input.expected_workspace.is_empty()).then_some(input.expected_workspace.as_str());
            let access = self
                .auth
                .0
                .pool
                .enroll_node(&hash, &certificate.key_hash, &certificate.node_id, expected)
                .await
                .map_err(|_| Status::unavailable("node registration unavailable"))?
                .ok_or_else(|| Status::permission_denied("node registration rejected"))?;
            Ok(Response::new(certificate.reply(access.workspace_id)))
        })
        .await
        .map_err(|_| Status::deadline_exceeded("node registration deadline elapsed"))?;
        if Instant::now() >= deadline {
            return Err(Status::deadline_exceeded(
                "node registration deadline elapsed",
            ));
        }
        result
    }

    async fn renew(
        &self,
        request: Request<RenewNodeRequest>,
    ) -> Result<Response<NodeCertificate>, Status> {
        let deadline = rpc_deadline(&request, Duration::from_secs(10))?;
        self.auth.0.enrollment.charge()?;
        let result = timeout_at(deadline, async {
            let _permit = self
                .auth
                .0
                .enrollment
                .permits
                .acquire()
                .await
                .map_err(|_| Status::unavailable("node registration unavailable"))?;
            let (identity, key_hash) = self.auth.authenticate(&request).await?;
            let certificate = self.auth.0.issuer.issue(&request.get_ref().csr_der)?;
            if certificate.key_hash != key_hash || certificate.node_id != identity.node_id {
                return Err(Status::permission_denied(
                    "renewal requires the current node key",
                ));
            }
            Ok(Response::new(certificate.reply(identity.workspace_id)))
        })
        .await
        .map_err(|_| Status::deadline_exceeded("node renewal deadline elapsed"))?;
        if Instant::now() >= deadline {
            return Err(Status::deadline_exceeded("node renewal deadline elapsed"));
        }
        result
    }
}

#[cfg(test)]
pub(crate) mod tests;
