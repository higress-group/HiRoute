use std::{future::Future, io, sync::Arc, time::Duration};

use hiroute_control_protocol::v1::InstanceIdentity;
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use tonic::{Request, Status, metadata::MetadataMap};

use crate::{AllowedServiceAccount, KubeTokenReviewer, WorkloadIdentity, review::CacheKey};

mod flights;
use flights::Flights;

#[derive(Clone, Copy)]
pub(crate) struct Arrival(Instant);

// The unary decoder can spend part of grpc-timeout reading a large request body.
pub(crate) fn stamp_arrival<B>(mut req: http::Request<B>) -> http::Request<B> {
    req.extensions_mut().insert(Arrival(Instant::now()));
    req
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizedWorkload {
    pub workspace_id: String,
    pub binding_generation: u64,
}

/// Dynamic resolution of a Kubernetes ServiceAccount to an active Workspace and
/// monotonic binding generation. Unbound or archived workspaces must return
/// `Status::permission_denied`.
#[tonic::async_trait]
pub trait WorkloadAuthorizer: Send + Sync + 'static {
    async fn resolve_workload(
        &self,
        namespace: &str,
        service_account: &str,
    ) -> Result<AuthorizedWorkload, Status>;
}

enum AuthPolicy {
    Static(AllowedServiceAccount),
    Dynamic(Arc<dyn WorkloadAuthorizer>),
}

#[derive(Clone)]
pub struct AuthBoundary(Arc<Config>);

struct Config {
    reviewer: KubeTokenReviewer,
    policy: AuthPolicy,
    timeout: Duration,
    capacity: usize,
    permits: Semaphore,
    flights: Flights,
}

fn valid_account_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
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
            .any(|s| !valid_account_name(s))
        {
            return Err(io::Error::other(
                "invalid allowed Gateway namespace or service account",
            ));
        }
        Ok(Self(Arc::new(Config {
            reviewer,
            policy: AuthPolicy::Static(allowed),
            timeout,
            capacity: max_in_flight,
            permits: Semaphore::new(max_in_flight),
            flights: Flights::default(),
        })))
    }

    pub fn new_dynamic(
        reviewer: KubeTokenReviewer,
        authorizer: Arc<dyn WorkloadAuthorizer>,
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
        Ok(Self(Arc::new(Config {
            reviewer,
            policy: AuthPolicy::Dynamic(authorizer),
            timeout,
            capacity: max_in_flight,
            permits: Semaphore::new(max_in_flight),
            flights: Flights::default(),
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
    ) -> Result<Arc<WorkloadIdentity>, Status> {
        let token = bearer(req.metadata())?;
        let deadline = review_deadline(req, self.0.timeout)?;
        if Instant::now() >= deadline {
            return Err(review_timeout());
        }
        let (allowed, bound_workspace, binding_generation) = match &self.0.policy {
            AuthPolicy::Static(allowed) => (allowed.clone(), None, 0),
            AuthPolicy::Dynamic(authorizer) => {
                let claimed_instance =
                    claimed.ok_or_else(|| Status::unauthenticated("workload identity required"))?;
                if !valid_account_name(&claimed_instance.namespace)
                    || !valid_account_name(&claimed_instance.service_account)
                {
                    return Err(Status::permission_denied(
                        "Gateway service account rejected",
                    ));
                }
                let authorized = timeout_at(
                    deadline,
                    authorizer.resolve_workload(
                        &claimed_instance.namespace,
                        &claimed_instance.service_account,
                    ),
                )
                .await
                .map_err(|_| review_timeout())??;
                if Instant::now() >= deadline {
                    return Err(review_timeout());
                }
                if authorized.workspace_id.is_empty() || authorized.binding_generation == 0 {
                    return Err(Status::permission_denied(
                        "Gateway workload binding is invalid",
                    ));
                }
                (
                    AllowedServiceAccount {
                        namespace: claimed_instance.namespace.clone(),
                        service_account: claimed_instance.service_account.clone(),
                    },
                    Some(authorized.workspace_id),
                    authorized.binding_generation,
                )
            }
        };
        let reviewer = &self.0.reviewer;
        let key = reviewer.decision_key(token, &allowed, binding_generation, claimed)?;
        let review = reviewer.authenticate(
            token,
            &allowed,
            bound_workspace.as_deref(),
            binding_generation,
            claimed,
            key,
            deadline,
        );
        bounded_review(
            &self.0.permits,
            deadline,
            key.map(|key| (&self.0.flights, key)),
            |key| reviewer.cached_identity(key),
            review,
        )
        .await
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
    flight: Option<(&Flights, CacheKey)>,
    cached: impl Fn(&CacheKey) -> Option<T>,
    review: impl Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    let admitted = async {
        loop {
            if Instant::now() >= deadline {
                return Err(review_timeout());
            }
            if let Some((flights, key)) = flight {
                if let Some(identity) = cached(&key) {
                    return Ok(identity);
                }
                if let Some(waiter) = flights.subscribe(key) {
                    waiter.wait().await?;
                    continue;
                }
            }
            let permit = permits
                .acquire()
                .await
                .map_err(|_| Status::unavailable("TokenReview unavailable"))?;
            if Instant::now() >= deadline {
                return Err(review_timeout());
            }
            let Some((flights, key)) = flight else {
                return review.await;
            };
            // Another RPC may have won admission while we queued. Only
            // leaders own permits and entries, bounding both by capacity.
            match flights.start(key) {
                Ok(leader) => {
                    let result = review.await;
                    if let Err(error) = &result
                        && Instant::now() < deadline
                    {
                        leader.reject(error);
                    }
                    return result;
                }
                Err(waiter) => {
                    drop(permit);
                    waiter.wait().await?;
                }
            }
        }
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
