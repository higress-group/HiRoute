use crate::fixture::*;
use hiroute_gateway_core::core::execution_plan::{ConfigScopeSnapshot, TransportTarget};
use hiroute_gateway_core::runtime::attempt::{
    AttemptError, AttemptTransport, AttemptTransportFactory, TransportPrecommitEvent,
};
use std::task::{Context, Poll};

#[derive(Clone, Copy)]
struct NoHeadersTransport;

impl AttemptTransportFactory for NoHeadersTransport {
    type Transport = Self;

    fn create_transport(&self, _: &ConfigScopeSnapshot) -> Self::Transport {
        *self
    }
}

#[async_trait]
impl AttemptTransport for NoHeadersTransport {
    async fn connect(
        &mut self,
        _: &TransportTarget,
        _: std::net::SocketAddr,
    ) -> Result<(), AttemptError> {
        Ok(())
    }

    async fn write_request_head(&mut self, _: &PreparedRequestHead) -> Result<(), AttemptError> {
        Ok(())
    }

    async fn write_request_body(&mut self, _: Bytes, _: bool) -> Result<(), AttemptError> {
        Ok(())
    }

    async fn finish_request_body(&mut self) -> Result<(), AttemptError> {
        Ok(())
    }

    fn poll_precommit(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<Result<Option<TransportPrecommitEvent>, AttemptError>> {
        Poll::Pending
    }

    async fn cancel_reset(&mut self) -> Result<(), AttemptError> {
        Ok(())
    }

    fn protocol(&self) -> HttpProtocol {
        HttpProtocol::Http1
    }
}

async fn run_expired_attempt(
    provider: PassthroughProvider,
    overall_budget: Duration,
) -> Result<
    (
        Result<SessionReuse, TransportError>,
        TestSelection,
        RecordingSession,
    ),
    TestError,
> {
    let plan = PlanRevision(8903);
    let binding = ResolvedTargetBindingId::new(plan, 1);
    let publications = install_publication(BootstrapPublicationBuilder::new(plan.0, 1903).route(
        "gateway.test",
        "/expired-attempt",
        1,
        plain_target("127.0.0.1:9".parse()?, 1905),
    )?)?;
    let selection = TestSelection::new([binding]).with_attempt_budget(Duration::from_millis(25));
    run_expired_attempt_with_selection(publications, selection, provider, overall_budget).await
}

async fn run_expired_attempt_with_selection(
    publications: Arc<PublicationInstaller>,
    selection: TestSelection,
    provider: PassthroughProvider,
    overall_budget: Duration,
) -> Result<
    (
        Result<SessionReuse, TransportError>,
        TestSelection,
        RecordingSession,
    ),
    TestError,
> {
    let gateway = GatewayCoreLifecycle::new(
        publications,
        selection.clone(),
        provider,
        TrackingFilters::default(),
        NoHeadersTransport,
        bounded_test_limits(overall_budget),
    )?;
    let mut session = RecordingSession::new(
        "gateway.test",
        "/expired-attempt",
        Bytes::from_static(b"prompt"),
        HttpProtocol::Http1,
    );
    let result = gateway.process(&mut session).await;
    Ok((result, selection, session))
}

#[tokio::test]
async fn expired_attempt_deadline_preserves_started_failure_before_headers() -> Result<(), TestError>
{
    let provider = PassthroughProvider::default();
    let finalized_attempts = Arc::clone(&provider.finalized_attempts);
    let (result, selection, session) =
        run_expired_attempt(provider, Duration::from_secs(2)).await?;
    result?;
    assert_eq!(
        session.response_head.as_ref().map(|head| head.status),
        Some(StatusCode::GATEWAY_TIMEOUT)
    );
    assert_eq!(session.response_body, b"upstream attempt deadline exceeded");
    assert_eq!(selection.published(), [Disposition::Terminate]);
    assert_eq!(selection.failures(), [AttemptFailureClass::AttemptDeadline]);
    let completed = selection.completed();
    assert_eq!(completed.len(), 1);
    assert_ne!(completed[0].attempt_id.0, 0);
    let failure = completed[0].failure.as_ref().expect("deadline failure");
    assert_eq!(failure.class, AttemptFailureClass::AttemptDeadline);
    assert_eq!(failure.termination_reason.as_str(), "attempt_deadline");
    assert_eq!(
        completed[0].transport.timeout,
        Some(AttemptTimeoutKind::AttemptDeadline)
    );
    assert!(completed[0].transport.upstream_ttfb.is_none());
    assert_eq!(completed[0].cleanup, AttemptCleanupOutcome::Completed);
    assert_eq!(finalized_attempts.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn expired_attempt_confirmation_authority_error_remains_fail_closed() -> Result<(), TestError>
{
    let provider = PassthroughProvider {
        failure_confirmation_error: Some(Arc::from("runtime_state_authority_failed")),
        ..PassthroughProvider::default()
    };
    let (result, selection, _) = run_expired_attempt(provider, Duration::from_secs(2)).await?;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("runtime_state_authority_failed")
    );
    assert!(selection.published().is_empty());
    assert!(selection.failures().is_empty());
    let completed = selection.completed();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0].failure.as_ref().unwrap().class,
        AttemptFailureClass::AttemptDeadline
    );
    assert_eq!(completed[0].disposition, Disposition::Terminate);
    assert_eq!(completed[0].cleanup, AttemptCleanupOutcome::Completed);
    Ok(())
}

#[tokio::test]
async fn expired_attempt_confirmation_retains_cleanup_timeout_bound() -> Result<(), TestError> {
    let provider = PassthroughProvider {
        failure_confirmation_delay: Some(Duration::from_secs(5)),
        ..PassthroughProvider::default()
    };
    let started = Instant::now();
    let (result, selection, _) = run_expired_attempt(provider, Duration::from_secs(2)).await?;
    assert!(result.unwrap_err().to_string().contains("deadline"));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(selection.published().is_empty());
    assert_eq!(selection.completed().len(), 1);
    Ok(())
}

#[tokio::test]
async fn expired_request_and_attempt_deadline_preserves_started_failure() -> Result<(), TestError> {
    let provider = PassthroughProvider {
        failure_confirmation_delay: Some(Duration::from_millis(30)),
        ..PassthroughProvider::default()
    };
    let finalized_attempts = Arc::clone(&provider.finalized_attempts);
    let (result, selection, session) =
        run_expired_attempt(provider, Duration::from_millis(20)).await?;
    assert!(result.unwrap_err().to_string().contains("deadline"));
    assert!(session.response_head.is_none());
    assert!(session.response_body.is_empty());
    assert_eq!(finalized_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(selection.published(), [Disposition::Terminate]);
    let completed = selection.completed();
    assert_eq!(completed.len(), 1);
    assert_ne!(completed[0].attempt_id.0, 0);
    let failure = completed[0].failure.as_ref().expect("deadline failure");
    assert_eq!(failure.class, AttemptFailureClass::AttemptDeadline);
    assert_eq!(failure.termination_reason.as_str(), "attempt_deadline");
    assert_eq!(
        completed[0].transport.timeout,
        Some(AttemptTimeoutKind::AttemptDeadline)
    );
    assert_eq!(completed[0].cleanup, AttemptCleanupOutcome::Completed);
    Ok(())
}

#[tokio::test]
async fn failed_handoff_after_confirmation_preserves_confirmed_provider_facts()
-> Result<(), TestError> {
    let plan = PlanRevision(8904);
    let binding = ResolvedTargetBindingId::new(plan, 1);
    let publications = install_publication(BootstrapPublicationBuilder::new(plan.0, 1904).route(
        "gateway.test",
        "/expired-attempt",
        1,
        plain_target("127.0.0.1:9".parse()?, 1906),
    )?)?;
    let selection = TestSelection::new([binding])
        .with_attempt_budget(Duration::from_millis(25))
        .with_decide_failure_error("synthetic failure publication error");
    let provider = PassthroughProvider {
        failure_confirmation_provider: Some(ProviderClassificationFacts {
            error_class: Some(ObservationLabel::new("upstream_timeout").unwrap()),
            ..ProviderClassificationFacts::default()
        }),
        ..PassthroughProvider::default()
    };
    let (result, selection, _) = run_expired_attempt_with_selection(
        publications,
        selection,
        provider,
        Duration::from_secs(2),
    )
    .await?;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("synthetic failure publication error")
    );
    let completed = selection.completed();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0]
            .provider
            .as_ref()
            .and_then(|facts| facts.error_class.as_ref())
            .map(ObservationLabel::as_str),
        Some("upstream_timeout")
    );
    Ok(())
}
