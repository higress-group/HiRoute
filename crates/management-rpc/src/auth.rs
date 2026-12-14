use std::{future::Future, io, sync::Arc, time::Duration};

use hiroute_control_protocol::v1::InstanceIdentity;
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tonic::{Request, Status, metadata::MetadataMap};

use crate::{AllowedServiceAccount, KubeTokenReviewer, WorkloadIdentity};

#[derive(Clone, Copy)]
pub(crate) struct Arrival(Instant);

// The unary decoder can spend part of grpc-timeout reading a large request body.
pub(crate) fn stamp_arrival<B>(mut req: http::Request<B>) -> http::Request<B> {
    req.extensions_mut().insert(Arrival(Instant::now()));
    req
}

#[derive(Clone)]
pub struct AuthBoundary(Arc<Config>);

struct Config {
    reviewer: KubeTokenReviewer,
    allowed: AllowedServiceAccount,
    timeout: Duration,
    capacity: usize,
    permits: Semaphore,
}

impl AuthBoundary {
    pub fn new(
        reviewer: KubeTokenReviewer,
        allowed: AllowedServiceAccount,
        timeout: Duration,
        max_in_flight: usize,
    ) -> io::Result<Self> {
        if timeout.is_zero()
            || Instant::now().checked_add(timeout).is_none()
            || !(1..=Semaphore::MAX_PERMITS).contains(&max_in_flight)
        {
            return Err(io::Error::other(
                "invalid TokenReview timeout or concurrency",
            ));
        }
        if [&allowed.namespace, &allowed.service_account]
            .into_iter()
            .any(|s| {
                s.is_empty()
                    || !s.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.')
                    })
            })
        {
            return Err(io::Error::other(
                "invalid allowed Gateway namespace or service account",
            ));
        }
        Ok(Self(Arc::new(Config {
            reviewer,
            allowed,
            timeout,
            capacity: max_in_flight,
            permits: Semaphore::new(max_in_flight),
        })))
    }

    /// Number of calls currently holding a TokenReview permit (including credential I/O).
    pub fn in_flight(&self) -> usize {
        self.0.capacity - self.0.permits.available_permits()
    }

    pub(crate) async fn check<T>(
        &self,
        req: &Request<T>,
        claimed: Option<&InstanceIdentity>,
    ) -> Result<WorkloadIdentity, Status> {
        let token = bearer(req.metadata())?;
        let deadline = review_deadline(req, self.0.timeout)?;
        let review = self
            .0
            .reviewer
            .authenticate(token, &self.0.allowed, claimed);
        bounded_review(&self.0.permits, deadline, review).await
    }
}

pub(crate) fn review_deadline<T>(
    req: &Request<T>,
    configured: Duration,
) -> Result<Instant, Status> {
    let start = Instant::now();
    let mut budget = configured;
    if let Some(timeout) = inbound_timeout(req.metadata())? {
        let arrival = req
            .extensions()
            .get::<Arrival>()
            .ok_or_else(|| Status::internal("missing request arrival time"))?;
        budget = budget.min(timeout.saturating_sub(start.duration_since(arrival.0)));
    }
    start.checked_add(budget).ok_or_else(review_timeout)
}

// Admission, credential I/O and HTTPS share one deadline. Dropping this call on an
// h2 reset drops the HTTP future and releases the permit without a background waiter.
async fn bounded_review<T>(
    permits: &Semaphore,
    deadline: Instant,
    review: impl Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    let admitted = async {
        let _permit = permits
            .acquire()
            .await
            .map_err(|_| Status::unavailable("TokenReview unavailable"))?;
        if Instant::now() >= deadline {
            return Err(review_timeout());
        }
        review.await
    };
    let result = timeout_at(deadline, admitted)
        .await
        .map_err(|_| review_timeout())?;
    // Tokio can poll the inner future first when both the timer and I/O are ready.
    if Instant::now() >= deadline {
        return Err(review_timeout());
    }
    result
}

fn review_timeout() -> Status {
    Status::deadline_exceeded("workload authentication deadline elapsed")
}

fn bearer(metadata: &MetadataMap) -> Result<&str, Status> {
    let invalid = || Status::unauthenticated("one Bearer credential is required");
    let mut values = metadata.get_all("authorization").iter();
    let value = values
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid)?;
    let (scheme, token) = value.split_once(' ').ok_or_else(invalid)?;
    if values.next().is_some()
        || !scheme.eq_ignore_ascii_case("bearer")
        || token.is_empty()
        || !token.bytes().all(|b| b.is_ascii_graphic() && b != b',')
    {
        return Err(invalid());
    }
    Ok(token)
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
