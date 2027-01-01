use super::*;
use rcgen::BasicConstraints;
use tonic::Code;

pub(crate) fn authority() -> (Certificate, KeyPair) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(1);
    params.not_after = now + time::Duration::days(7);
    let key = KeyPair::generate().unwrap();
    (params.self_signed(&key).unwrap(), key)
}

fn issuer() -> NodeIssuer {
    let (certificate, key) = authority();
    NodeIssuer::new(certificate.pem().as_bytes(), key.serialize_pem().as_bytes()).unwrap()
}

#[test]
fn client_request_cannot_choose_identity_subject_or_server_authority() {
    let (ca, key) = authority();
    let issuer = NodeIssuer::new(ca.pem().as_bytes(), key.serialize_pem().as_bytes()).unwrap();
    let node_key = KeyPair::generate().unwrap();
    let mut requested = CertificateParams::new(vec!["management.example.com".into()]).unwrap();
    requested
        .distinguished_name
        .push(DnType::CommonName, "administrator");
    requested.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    requested.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let csr = requested.serialize_request(&node_key).unwrap();
    let result = issuer.issue(csr.der()).unwrap();
    let der = rustls_pemfile::certs(&mut result.certificate_pem.as_bytes())
        .next()
        .unwrap()
        .unwrap();
    let (_, certificate) = X509Certificate::from_der(&der).unwrap();
    let (_, root) = X509Certificate::from_der(ca.der()).unwrap();
    certificate
        .verify_signature(Some(root.public_key()))
        .unwrap();
    assert!(certificate.subject().to_string().contains(&result.node_id));
    assert!(!certificate.subject().to_string().contains("administrator"));
    let (node_id, key_hash) = certificate_identity(&der).unwrap();
    assert_eq!(node_id, result.node_id);
    assert_eq!(key_hash, result.key_hash);
    assert_eq!(
        key_hash.as_slice(),
        Sha256::digest(node_key.public_key_der()).as_slice()
    );
    assert_eq!(
        result.expires_at_ms / 1000,
        certificate.validity().not_after.timestamp() as u64
    );
    assert!(
        certificate.validity().not_after.timestamp()
            - time::OffsetDateTime::now_utc().unix_timestamp()
            <= CERTIFICATE_SECONDS
    );
    let eku = certificate.extended_key_usage().unwrap().unwrap();
    assert!(eku.value.client_auth && !eku.value.server_auth && !eku.value.any);
    assert!(
        !certificate
            .key_usage()
            .unwrap()
            .unwrap()
            .value
            .key_cert_sign()
    );
    let repeat = issuer.issue(csr.der()).unwrap();
    assert_eq!(repeat.node_id, result.node_id);
    assert_ne!(
        repeat.certificate_pem, result.certificate_pem,
        "renewals use unique serials"
    );
}

#[test]
fn requests_reject_bad_signatures_trailing_bytes_and_oversized_input() {
    let issuer = issuer();
    let key = KeyPair::generate().unwrap();
    let request = CertificateParams::default()
        .serialize_request(&key)
        .unwrap();
    let mut damaged = request.der().as_ref().to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    let mut suffix = request.der().as_ref().to_vec();
    suffix.push(0);
    for input in [Vec::new(), damaged, suffix, vec![0; MAX_CSR_BYTES + 1]] {
        assert_eq!(
            issuer.issue(&input).err().unwrap().code(),
            Code::InvalidArgument
        );
    }
}

#[test]
fn authority_requires_valid_ca_certificate_matching_private_key_and_signing_usage() {
    let (ca, key) = authority();
    assert!(NodeIssuer::new(ca.pem().as_bytes(), key.serialize_pem().as_bytes()).is_ok());
    let wrong_key = KeyPair::generate().unwrap();
    assert!(NodeIssuer::new(ca.pem().as_bytes(), wrong_key.serialize_pem().as_bytes()).is_err());
    let not_ca = CertificateParams::default().self_signed(&key).unwrap();
    assert!(NodeIssuer::new(not_ca.pem().as_bytes(), key.serialize_pem().as_bytes()).is_err());
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let no_signing_usage = params.clone().self_signed(&key).unwrap();
    assert!(
        NodeIssuer::new(
            no_signing_usage.pem().as_bytes(),
            key.serialize_pem().as_bytes()
        )
        .is_err()
    );
    params.key_usages.push(KeyUsagePurpose::KeyCertSign);
    params.not_after = time::OffsetDateTime::now_utc() - time::Duration::seconds(1);
    params.not_before = params.not_after - time::Duration::days(1);
    let expired = params.self_signed(&key).unwrap();
    assert!(NodeIssuer::new(expired.pem().as_bytes(), key.serialize_pem().as_bytes()).is_err());
}

#[test]
fn every_rpc_rechecks_certificate_validity_role_and_node_uri() {
    let issuer = issuer();
    let key = KeyPair::generate().unwrap();
    let node_id = hex(&Sha256::digest(key.public_key_der()));
    let now = time::OffsetDateTime::now_utc();
    for case in ["expired", "server", "wrong-node", "ca"] {
        let mut params = CertificateParams::default();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + time::Duration::hours(1);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.subject_alt_names = vec![SanType::URI(
            format!("urn:hiroute:node:{node_id}").try_into().unwrap(),
        )];
        match case {
            "expired" => params.not_after = now - time::Duration::seconds(1),
            "server" => params
                .extended_key_usages
                .push(ExtendedKeyUsagePurpose::ServerAuth),
            "wrong-node" => {
                params.subject_alt_names =
                    vec![SanType::URI("urn:hiroute:node:other".try_into().unwrap())]
            }
            "ca" => params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained),
            _ => unreachable!(),
        }
        let certificate = params.signed_by(&key, &issuer.issuer, &issuer.key).unwrap();
        assert_eq!(
            certificate_identity(certificate.der()).unwrap_err().code(),
            Code::Unauthenticated,
            "{case}"
        );
    }
}

#[test]
fn registration_admission_has_bounded_rate_and_fresh_window() {
    let admission = EnrollmentAdmission::new();
    for _ in 0..32 {
        admission.charge().unwrap();
    }
    assert_eq!(
        admission.charge().unwrap_err().code(),
        Code::ResourceExhausted
    );
    admission.window.lock().unwrap().0 -= Duration::from_secs(2);
    admission.charge().unwrap();
    assert_eq!(
        admission.permits.available_permits(),
        ENROLLMENT_CONCURRENCY
    );
}
