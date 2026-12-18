//! A lease can expire before sending, but cannot interrupt an admitted stream.
use super::*;
use hiroute_gateway::ports::{CredentialAuthorizationCapability, CredentialError};
use hiroute_gateway::ports::{RequestSendError as AttemptError, RequestSendGuard};
use hiroute_gateway::server::remote::bundle::ClockSample;
use http::{HeaderMap, HeaderName, HeaderValue};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Deadline {
    expires_at_ms: u64,
    monotonic: Instant,
}
impl Deadline {
    fn at(now: ClockSample, expires_at_ms: u64) -> Result<Self, PortError> {
        let remaining = expires_at_ms
            .checked_sub(now.unix_ms)
            .filter(|remaining| *remaining > 0)
            .ok_or(PortError::Rejected)?;
        Ok(Self {
            expires_at_ms,
            monotonic: now
                .monotonic
                .checked_add(Duration::from_millis(remaining))
                .ok_or(PortError::Rejected)?,
        })
    }
    fn check_at(&self, now: ClockSample) -> Result<(), AttemptError> {
        if now.unix_ms >= self.expires_at_ms || now.monotonic >= self.monotonic {
            Err(AttemptError::SendGuardRejected)
        } else {
            Ok(())
        }
    }
}
impl RequestSendGuard for Deadline {
    fn check(&self) -> Result<(), AttemptError> {
        self.check_at(SystemBundleClock.sample())
    }
}

struct Authorization {
    header: HeaderName,
    value: HeaderValue,
    deadline: Arc<Deadline>,
}
impl CredentialAuthorizationCapability for Authorization {
    fn apply_authorization(&self, headers: &mut HeaderMap) -> Result<(), CredentialError> {
        self.deadline
            .check()
            .map_err(|_| CredentialError::InvalidLease)?;
        headers.insert(self.header.clone(), self.value.clone());
        Ok(())
    }
}

pub(super) fn build(
    selector: &str,
    material: ProtectedCredentialMaterial,
    header: &str,
    bearer: bool,
    cap: (u64, Instant),
) -> Result<CredentialLease, PortError> {
    let expiry = material
        .valid_until_ms
        .map_or(cap.0, |expiry| expiry.min(cap.0));
    let mut deadline = Deadline::at(SystemBundleClock.sample(), expiry)?;
    deadline.monotonic = deadline.monotonic.min(cap.1);
    deadline.check().map_err(|_| PortError::Rejected)?;
    let deadline = Arc::new(deadline);
    let header = HeaderName::from_bytes(header.as_bytes()).map_err(|_| PortError::Rejected)?;
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    if bearer {
        bytes.extend_from_slice(b"Bearer ");
    }
    bytes.extend_from_slice(material.secret.expose());
    let mut value = HeaderValue::from_bytes(&bytes).map_err(|_| PortError::Rejected)?;
    value.set_sensitive(true);
    let capability = Arc::new(Authorization {
        header: header.clone(),
        value,
        deadline: deadline.clone(),
    });
    CredentialLease::from_capability_with_authorization_header(
        selector,
        material.reference.credential_id(),
        material.reference.generation(),
        capability,
        Some(header),
    )
    .map(|lease| lease.with_send_guard(deadline))
    .map_err(|_| PortError::Rejected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material(expiry: Option<u64>) -> ProtectedCredentialMaterial {
        ProtectedCredentialMaterial {
            reference: CredentialRefV1::new(
                "probe-secret",
                "workspace-probe",
                "hirouted",
                "http-header",
                [],
                2,
            )
            .unwrap(),
            fingerprint: CanonicalDigest::of_bytes(b"synthetic"),
            valid_until_ms: expiry,
            secret: ProtectedSecret::new(b"synthetic-probe-credential".to_vec()).unwrap(),
        }
    }

    #[test]
    fn protected_header_keeps_exact_generation_sensitive_and_guarded() {
        let now = SystemBundleClock.sample();
        let cap = (
            now.unix_ms + 60_000,
            now.monotonic + Duration::from_secs(60),
        );
        let lease = build("probe-secret", material(None), "x-api-key", false, cap).unwrap();
        assert_eq!((lease.key_id(), lease.generation()), ("probe-secret", 2));
        let mut headers = HeaderMap::new();
        lease.apply_authorization(&mut headers).unwrap();
        assert!(headers["x-api-key"].is_sensitive());
        assert_eq!(headers["x-api-key"], "synthetic-probe-credential");
        assert!(lease.send_guard().unwrap().check().is_ok());
        assert!(
            build(
                "probe-secret",
                material(Some(now.unix_ms)),
                "x-api-key",
                false,
                cap
            )
            .is_err()
        );
        assert!(
            build(
                "probe-secret",
                material(None),
                "x-api-key",
                false,
                (now.unix_ms, cap.1)
            )
            .is_err()
        );
        assert!(
            build(
                "probe-secret",
                material(None),
                "x-api-key",
                false,
                (cap.0, now.monotonic)
            )
            .is_err()
        );
    }

    #[test]
    fn deadline_blocks_expiry_and_wall_clock_rollback_without_io() {
        let now = ClockSample {
            unix_ms: 1_000,
            monotonic: Instant::now(),
        };
        let guard = Deadline::at(now, 1_100).unwrap();
        assert!(guard.check_at(now).is_ok());
        assert!(
            guard
                .check_at(ClockSample {
                    unix_ms: 1_100,
                    monotonic: now.monotonic
                })
                .is_err()
        );
        assert!(
            guard
                .check_at(ClockSample {
                    unix_ms: 900,
                    monotonic: now.monotonic + Duration::from_millis(100)
                })
                .is_err()
        );
        assert!(Deadline::at(now, 1_000).is_err());
        assert!(Deadline::at(now, 999).is_err());
    }
}
