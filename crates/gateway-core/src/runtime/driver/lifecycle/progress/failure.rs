use super::*;

pub(in super::super) enum AttemptProgressFailureOutcome {
    Continue,
    Completed(SessionReuse),
}

pub(in super::super) struct AttemptProgressFailureContext<
    'a,
    L,
    D,
    R: GatewayRequestFilterPort,
    A,
    W,
    X: AttemptTransport,
    E,
> {
    pub(in super::super) session: &'a mut dyn GatewaySession,
    pub(in super::super) request_filters: &'a mut GatewayFilterRequestOwner<R>,
    pub(in super::super) cancellation: &'a CancellationToken,
    pub(in super::super) request_id: RequestId,
    pub(in super::super) binding: &'a mut RequestExecutionBinding,
    pub(in super::super) request_configs: &'a ObservedConfigSnapshot<RequestConfigSnapshot>,
    pub(in super::super) driver: &'a mut LogicalRequestDriver,
    pub(in super::super) final_writer: &'a mut RequestFinalWriter,
    pub(in super::super) budget: &'a StreamBudget,
    pub(in super::super) route_binding: ResolvedTargetBindingId,
    pub(in super::super) deadline: Instant,
    pub(in super::super) logical: &'a mut Option<L>,
    pub(in super::super) decision_session: &'a mut D,
    pub(in super::super) generation: &'a mut AttemptGeneration,
    pub(in super::super) completed_attempts: &'a mut Vec<CompletedAttemptObservation>,
    pub(in super::super) leases: &'a RequestLeaseBook,
    pub(in super::super) selected: &'a SelectedGatewayAttempt,
    pub(in super::super) routing_facts: &'a RealtimeRoutingFacts,
    pub(in super::super) provider_state: &'a mut A,
    pub(in super::super) staged_readiness: &'a mut Option<W>,
    pub(in super::super) staged_provider_facts: &'a Option<ProviderClassificationFacts>,
    pub(in super::super) attempt_telemetry: Option<RequestTelemetry>,
    pub(in super::super) downstream_method: &'a Method,
    pub(in super::super) downstream_protocol: HttpProtocol,
    pub(in super::super) exchange: &'a mut AttemptExchange<X>,
    pub(in super::super) sse_handoff: &'a mut Option<PrecommitResponseState<E>>,
}

impl<S, P, F, T> GatewayCoreLifecycle<S, P, F, T>
where
    P: ProviderRuntimePort,
    S: SelectionPublicationPort<P::RouteRequestContext>,
    F: GatewayFilterManagerPort,
    T: AttemptTransportFactory,
{
    pub(in super::super) async fn finish_attempt_progress_failure(
        &self,
        context: AttemptProgressFailureContext<
            '_,
            P::LogicalRequest,
            S::Session,
            F::RequestFilters,
            P::AttemptState,
            P::Readiness,
            T::Transport,
            P::DecodedSseEvent,
        >,
        error: GatewayExecutionError,
    ) -> Result<AttemptProgressFailureOutcome, GatewayExecutionError> {
        let AttemptProgressFailureContext {
            session,
            request_filters,
            cancellation,
            request_id,
            binding,
            request_configs,
            driver,
            final_writer,
            budget,
            route_binding,
            deadline,
            logical,
            decision_session,
            generation,
            completed_attempts,
            leases,
            selected,
            routing_facts,
            provider_state,
            staged_readiness,
            staged_provider_facts,
            attempt_telemetry,
            downstream_method,
            downstream_protocol,
            exchange,
            sse_handoff,
        } = context;

        let mut error = error;
        let mut confirmed_failure = attempt_failure_facts(&error, exchange);
        let failure_deadline = deadline.min(selected.budget.deadline);
        let mut cleanup_deadline = None;
        let mut handoff_deadline = |operation_deadline: Instant| {
            if selected.attempt_id.0 != 0 {
                let now = Instant::now();
                if operation_deadline.saturating_duration_since(now) < self.limits.cleanup_timeout {
                    return *cleanup_deadline
                        .get_or_insert_with(|| now + self.limits.cleanup_timeout);
                }
            }
            operation_deadline
        };
        let confirmation_deadline = handoff_deadline(failure_deadline);
        'failure_handoff: {
            if let Some(failure) = confirmed_failure.as_mut() {
                if failure.provider.is_none() {
                    failure.provider = staged_provider_facts.clone();
                }
                let confirmation = await_session_operation(
                    cancellation,
                    confirmation_deadline,
                    attempt_telemetry.as_ref(),
                    async {
                        self.provider
                            .confirm_attempt_failure(
                                &mut *provider_state,
                                failure,
                                confirmation_deadline,
                                cancellation,
                            )
                            .await
                            .map_err(GatewayExecutionError::Provider)
                    },
                )
                .await;
                match confirmation {
                    Ok(Some(provider)) => {
                        if let Err(provider_error) = validate_provider_facts(&provider) {
                            error = provider_error;
                            break 'failure_handoff;
                        }
                        failure.provider = Some(provider);
                    }
                    Ok(None) => {}
                    Err(confirmation_error) => {
                        error = confirmation_error;
                        break 'failure_handoff;
                    }
                }
            }

            if let Some(disposition) = exchange.snapshot().published {
                let failure = confirmed_failure.clone();
                let continue_lease_cleanup = if disposition == Disposition::Continue {
                    leases
                        .lease_zero_for_continue()
                        .map(|_| ())
                        .map_err(GatewayExecutionError::Body)
                } else {
                    Ok(())
                };
                let exchange_cleanup = if exchange.snapshot().finalized {
                    Ok(())
                } else {
                    exchange.cancellation_token().cancel();
                    finish_attempt_bounded(&mut *exchange, self.limits.cleanup_timeout).await
                };
                let terminal_lease_cleanup = if disposition == Disposition::Continue {
                    Ok(())
                } else {
                    leases
                        .mark_terminal_and_release_ready()
                        .map(|_| ())
                        .map_err(GatewayExecutionError::Body)
                };
                let attempt_filter_cleanup = finish_attempt_filter_scope_bounded(
                    &mut request_filters.filters,
                    self.limits.cleanup_timeout,
                )
                .await;
                let accepted_filter_cleanup = finish_accepted_filter_scope_bounded(
                    &mut request_filters.filters,
                    self.limits.cleanup_timeout,
                )
                .await;
                let cleanup_result = combine_cleanup_results(
                    continue_lease_cleanup,
                    combine_cleanup_results(
                        exchange_cleanup,
                        combine_cleanup_results(
                            terminal_lease_cleanup,
                            combine_cleanup_results(
                                attempt_filter_cleanup,
                                accepted_filter_cleanup,
                            ),
                        ),
                    ),
                );
                let cleanup = if cleanup_result.is_ok() {
                    AttemptCleanupOutcome::Completed
                } else {
                    AttemptCleanupOutcome::Failed
                };
                let result = Err::<(), _>(error);
                let completion = attempt_completion_from_result(
                    disposition,
                    attempt_commit_facts(exchange, final_writer),
                    exchange.transport_facts(),
                    cleanup,
                    &result,
                );
                let confirmed_provider = failure.as_ref().and_then(|item| item.provider.as_ref());
                let final_provider = self
                    .provider
                    .finalize_attempt_facts(
                        &mut *provider_state,
                        staged_readiness.as_mut(),
                        staged_provider_facts.as_ref().or(confirmed_provider),
                        &completion,
                    )
                    .await
                    .ok()
                    .filter(|facts| validate_provider_facts(facts).is_ok())
                    .or_else(|| {
                        staged_provider_facts
                            .clone()
                            .or_else(|| confirmed_provider.cloned())
                    });
                record_completed_attempt(
                    decision_session,
                    completed_attempts,
                    selected,
                    routing_facts,
                    final_provider,
                    failure,
                    completion,
                );
                driver.complete();
                return result
                    .map(|()| AttemptProgressFailureOutcome::Completed(SessionReuse::Close));
            }
            if let Some(failure) = confirmed_failure.clone() {
                let publication = async {
                    let disposition = decision_session
                        .decide_failure(selected, &failure)
                        .map_err(GatewayExecutionError::Selection)?;
                    if disposition == Disposition::Accept {
                        return Err(GatewayExecutionError::InvalidFailureDisposition);
                    }
                    exchange.submit_disposition_candidate(disposition)?;
                    driver.disposition_pending()?;
                    // Failure publication belongs to the bounded cleanup handoff
                    // once the request/attempt deadline has elapsed.
                    let publication_deadline = handoff_deadline(deadline);
                    let gate = await_attempt_operation(
                        session,
                        cancellation,
                        publication_deadline,
                        attempt_telemetry.as_ref(),
                        exchange.wait_writer_gate(publication_deadline),
                    )
                    .await?;
                    let permit = match gate {
                        WriterGate::ReadyToPublishNonAccept { permit, .. } => permit,
                        _ => return Err(GatewayExecutionError::InvalidFailureDisposition),
                    };
                    let published = exchange.publish_disposition(disposition, permit)?;
                    Ok((disposition, published))
                }
                .await;
                let (disposition, published) = match publication {
                    Ok(published) => published,
                    Err(handoff_error) => {
                        error = handoff_error;
                        break 'failure_handoff;
                    }
                };
                let _ = decision_session.observe_published(&published);
                if let Some(handoff) = sse_handoff.take() {
                    handoff.publish_non_accept();
                }
                if disposition == Disposition::Continue {
                    let lease_cleanup = leases
                        .lease_zero_for_continue()
                        .map(|_| ())
                        .map_err(GatewayExecutionError::Body);
                    let exchange_cleanup =
                        finish_attempt_bounded(&mut *exchange, self.limits.cleanup_timeout).await;
                    let filter_cleanup = finish_attempt_filter_scope_bounded(
                        &mut request_filters.filters,
                        self.limits.cleanup_timeout,
                    )
                    .await;
                    let cleanup_result = combine_cleanup_results(
                        lease_cleanup,
                        combine_cleanup_results(exchange_cleanup, filter_cleanup),
                    );
                    let cleanup = if cleanup_result.is_ok() {
                        AttemptCleanupOutcome::Completed
                    } else {
                        AttemptCleanupOutcome::Failed
                    };
                    let commits = attempt_commit_facts(exchange, final_writer);
                    let transport = exchange.transport_facts();
                    let completion = attempt_completion_from_result(
                        disposition,
                        commits,
                        transport,
                        cleanup,
                        &cleanup_result,
                    );
                    let final_provider = self
                        .provider
                        .finalize_attempt_facts(
                            &mut *provider_state,
                            staged_readiness.as_mut(),
                            staged_provider_facts.as_ref().or(failure.provider.as_ref()),
                            &completion,
                        )
                        .await
                        .ok()
                        .filter(|facts| validate_provider_facts(facts).is_ok())
                        .or_else(|| {
                            staged_provider_facts
                                .clone()
                                .or_else(|| failure.provider.clone())
                        });
                    record_completed_attempt(
                        decision_session,
                        completed_attempts,
                        selected,
                        routing_facts,
                        final_provider,
                        Some(failure),
                        completion,
                    );
                    if let Err(error) = cleanup_result {
                        driver.complete();
                        return Err(error);
                    }
                    driver.continue_after_attempt()?;
                    *generation = AttemptGeneration(generation.0.wrapping_add(1));
                    return Ok(AttemptProgressFailureOutcome::Continue);
                }

                let mut terminal_leases_released = false;
                let mut terminal_result: Result<SessionReuse, GatewayExecutionError> = async {
                    self.provider
                        .release_terminal_request(
                            logical
                                .take()
                                .expect("failure termination consumes logical owner once"),
                            &published,
                        )
                        .map_err(GatewayExecutionError::ProviderTerminalRelease)?;
                    let _release_ready = leases.mark_terminal_and_release_ready()?;
                    terminal_leases_released = true;
                    finish_attempt_bounded(&mut *exchange, self.limits.cleanup_timeout).await?;
                    // Accounting handoff may finish after request expiry, but the
                    // client response remains bound to the original request deadline.
                    let timed_out = failure.class == AttemptFailureClass::AttemptDeadline;
                    emit_local_response(
                        session,
                        &mut *final_writer,
                        &self.filter_executors,
                        &mut *driver,
                        &mut *binding,
                        request_configs,
                        &mut request_filters.filters,
                        LocalReply {
                            status: if timed_out {
                                StatusCode::GATEWAY_TIMEOUT
                            } else {
                                StatusCode::BAD_GATEWAY
                            },
                            headers: HeaderMap::new(),
                            body: if timed_out {
                                Bytes::from_static(b"upstream attempt deadline exceeded")
                            } else {
                                Bytes::from_static(b"upstream attempt failed")
                            },
                            provenance: SemanticProvenance::NonSemantic,
                        },
                        budget,
                        request_id,
                        Some(route_binding),
                        Some(selected.attempt_id),
                        Some(selected.generation),
                        deadline,
                        cancellation,
                        attempt_telemetry.clone(),
                        downstream_method,
                        downstream_protocol,
                        SessionReuse::Reusable,
                    )
                    .await
                }
                .await;
                let exchange_cleanup = if exchange.snapshot().finalized {
                    Ok(())
                } else {
                    finish_attempt_bounded(&mut *exchange, self.limits.cleanup_timeout).await
                };
                let lease_cleanup = if terminal_leases_released {
                    Ok(())
                } else {
                    leases
                        .mark_terminal_and_release_ready()
                        .map(|_| ())
                        .map_err(GatewayExecutionError::Body)
                };
                let attempt_filter_cleanup = finish_attempt_filter_scope_bounded(
                    &mut request_filters.filters,
                    self.limits.cleanup_timeout,
                )
                .await;
                let accepted_filter_cleanup = finish_accepted_filter_scope_bounded(
                    &mut request_filters.filters,
                    self.limits.cleanup_timeout,
                )
                .await;
                let cleanup_result = combine_cleanup_results(
                    exchange_cleanup,
                    combine_cleanup_results(
                        lease_cleanup,
                        combine_cleanup_results(attempt_filter_cleanup, accepted_filter_cleanup),
                    ),
                );
                let cleanup = if cleanup_result.is_ok() {
                    AttemptCleanupOutcome::Completed
                } else {
                    AttemptCleanupOutcome::Failed
                };
                if terminal_result.is_ok()
                    && let Err(error) = cleanup_result
                {
                    terminal_result = Err(error);
                }
                let completion = attempt_completion_from_result(
                    disposition,
                    attempt_commit_facts(exchange, final_writer),
                    exchange.transport_facts(),
                    cleanup,
                    &terminal_result,
                );
                let final_provider = self
                    .provider
                    .finalize_attempt_facts(
                        &mut *provider_state,
                        staged_readiness.as_mut(),
                        staged_provider_facts.as_ref().or(failure.provider.as_ref()),
                        &completion,
                    )
                    .await
                    .ok()
                    .filter(|facts| validate_provider_facts(facts).is_ok())
                    .or_else(|| {
                        staged_provider_facts
                            .clone()
                            .or_else(|| failure.provider.clone())
                    });
                record_completed_attempt(
                    decision_session,
                    completed_attempts,
                    selected,
                    routing_facts,
                    final_provider,
                    Some(failure),
                    completion,
                );
                driver.complete();
                return terminal_result.map(AttemptProgressFailureOutcome::Completed);
            }
        }
        let records_started_completion = selected.attempt_id.0 != 0
            && (confirmed_failure.is_some()
                || (exchange.snapshot().semantic_upstream_calls != 0
                    && matches!(&error, GatewayExecutionError::Provider(_))));
        let result = Err::<(), _>(error);
        let exchange_cleanup =
            abort_attempt_bounded(&mut *exchange, &mut *driver, self.limits.cleanup_timeout).await;
        let filter_cleanup = finish_attempt_filter_scope_bounded(
            &mut request_filters.filters,
            self.limits.cleanup_timeout,
        )
        .await;
        let cleanup_result = combine_cleanup_results(exchange_cleanup, filter_cleanup);
        if records_started_completion {
            let cleanup = if cleanup_result.is_ok() {
                AttemptCleanupOutcome::Completed
            } else {
                AttemptCleanupOutcome::Failed
            };
            // A failed handoff retains any already-published disposition.
            // Otherwise Terminate records the fail-closed outcome.
            let mut completion = attempt_completion_from_result(
                exchange
                    .snapshot()
                    .published
                    .unwrap_or(Disposition::Terminate),
                attempt_commit_facts(exchange, final_writer),
                exchange.transport_facts(),
                cleanup,
                &result,
            );
            if completion.termination_reason == AttemptTerminationReason::ProviderEncoderFailure {
                completion.termination_reason = AttemptTerminationReason::AttemptFailure;
            }
            let confirmed_provider = confirmed_failure
                .as_ref()
                .and_then(|item| item.provider.as_ref());
            let final_provider = self
                .provider
                .finalize_attempt_facts(
                    &mut *provider_state,
                    staged_readiness.as_mut(),
                    staged_provider_facts.as_ref().or(confirmed_provider),
                    &completion,
                )
                .await
                .ok()
                .filter(|facts| validate_provider_facts(facts).is_ok())
                .or_else(|| {
                    staged_provider_facts
                        .clone()
                        .or_else(|| confirmed_provider.cloned())
                });
            record_completed_attempt(
                decision_session,
                completed_attempts,
                selected,
                routing_facts,
                final_provider,
                confirmed_failure,
                completion,
            );
        }
        cleanup_result?;
        result.map(|()| AttemptProgressFailureOutcome::Completed(SessionReuse::Close))
    }
}
