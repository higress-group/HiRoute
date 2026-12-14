use super::*;
use hiroute_observation::valuation::ReportedAttemptUsage;

fn source() -> Source {
    Source {
        request_id: "request-numeric".into(),
        session_id: "session-numeric".into(),
        turn_id: "turn-numeric".into(),
        started_at_ms: 1000,
        finished_at_ms: Some(2000),
        outcome: Some("succeeded".into()),
        receipt_id: Some("receipt-numeric".into()),
        plan_id: None,
        agent_id: "agent-numeric".into(),
        traffic: "normal".into(),
        accepted_ordinal: Some(2),
        native_model: Some("model-final".into()),
    }
}

fn valuation() -> ObservationValuationSummaryV2 {
    ObservationValuationSummaryV2 {
        schema: "hiroute.observation.valuation-summary/v2".into(),
        request_id: LogicalRequestId::parse("request-numeric").unwrap(),
        input_revision: 7,
        settled_revision: Some(7),
        pending: false,
        terminal_observed: true,
        facts_partial: false,
        unknown_attempt_count: Some(0),
        amounts: vec![ObservationValuationAmountV2 {
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
            known_sum_micros: Some(0),
            coverage: ObservationMetricCoverageV2::Complete,
            missing_attempt_count: 0,
        }],
    }
}

fn billed(ordinal: u32, model: &str) -> BilledAttempt {
    BilledAttempt {
        attempt_id: format!("attempt-{ordinal}"),
        model: model.into(),
        ordinal,
        bundle_revision: 1,
        publication_revision: "1".into(),
        usage: ReportedAttemptUsage {
            input: Some(u64::MAX),
            output: None,
            cache_read: Some(0),
            cache_write: None,
            reasoning: Some(9),
        },
        valuation: None,
        pricing: None,
    }
}

fn metadata() -> Vec<ExecutionFactEnvelopeV1> {
    // Reuse an exact retained candidate shape for its profile/reasoning fields.
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../observation/tests/fixtures/released-v0.3.1-route-pagination.json"
    ))
    .unwrap();
    let mut candidate: ExecutionFactEnvelopeV1 =
        serde_json::from_value(fixture["events"][1]["envelope"].clone()).unwrap();
    candidate.correlation.request_id = LogicalRequestId::parse("request-numeric").unwrap();
    candidate.correlation.conversation_id = SessionId::parse("session-numeric").unwrap();
    candidate.correlation.turn_id = TurnId::parse("turn-numeric").unwrap();
    let ExecutionFactV1::CandidateDecision(ref detail) = candidate.fact else {
        unreachable!()
    };
    let mut start = candidate.clone();
    start.sequence += 1;
    start.attempt_id = Some(AttemptId::parse("attempt-2").unwrap());
    start.fact = ExecutionFactV1::AttemptStarted {
        ordinal: 2,
        candidate_id: detail.candidate_id.clone(),
        stable_binding_id: detail.stable_binding_id.clone(),
        profile_digest: detail.profile_digest.clone(),
        credential_ref: "private-credential-reference".into(),
        key_id: "private-key-identity".into(),
        provider_name: detail.provider_id.clone(),
        request_model: "model-final".into(),
        upstream_protocol: detail.upstream_protocol,
        model_configuration_id: detail.model_configuration_id.clone(),
        adapter_revision: detail.adapter_revision.clone(),
        start_reason: "initial_candidate".into(),
        previous_attempt_id: None,
    };
    vec![candidate, start]
}

#[test]
fn missing_valuation_stays_pending_and_partial() {
    let row = project(source(), None, vec![], vec![], None).unwrap();
    assert!(row.pending && row.partial && !row.terminal);
    assert!(row.recorded.is_empty());
}

#[test]
fn projection_preserves_zero_unknown_usage_and_u64_without_revaluation() {
    let mut source = source();
    source.native_model = None;
    let row = project(
        source,
        Some(valuation()),
        vec![billed(2, "model-final"), billed(1, "model-retry")],
        vec![],
        None,
    )
    .unwrap();
    assert!(row.terminal && !row.pending && !row.partial);
    assert_eq!(row.model.native_model.as_deref(), Some("model-final"));
    assert_eq!(row.recorded[0].known_sum_micros, Some(0));
    assert_eq!(
        row.recorded[0].coverage,
        ObservationMetricCoverageV2::Complete
    );
    assert_eq!(
        row.attempts.iter().map(|a| a.ordinal).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(row.attempts[0].usage.input, Some(u64::MAX));
    assert_eq!(row.attempts[0].usage.output, None);
    assert_eq!(row.attempts[0].usage.read, Some(0));
    assert!(row.attempts[0].pricing.is_none());
    let encoded = serde_json::to_string(&row).unwrap();
    let decoded: AnalysisNumericRow = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.attempts[0].usage, row.attempts[0].usage);
    assert!(!encoded.contains("anchor_id"));
    assert!(
        !encoded.contains("source_epoch"),
        "source coordinates must come from scoped SQL, never a cached numeric payload"
    );
}

#[test]
fn priced_attempt_roundtrip_retains_exact_identity_and_usage_semantics() {
    let source_digest = CanonicalDigest::of_bytes(b"priced-source-identity");
    let mut quote = FrozenPriceQuoteV1 {
        generation_ref: None,
        exact_target: PriceTargetV1 {
            workspace_id: WorkspaceId::default(),
            source_id: "priced-source".into(),
            source_identity_digest: source_digest.clone(),
            model_identity: PriceModelIdentityV1::LocalModel("priced-local-model".into()),
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
        },
        actual_source_ref: "priced-source".into(),
        actual_offer_ref: Some("private-offer-reference".into()),
        reference_model_offer_ref: None,
        valuation_kind: PriceValuationKindV1::UsageEstimate,
        currency: "USD".into(),
        unit: PriceUnitV1::MicrosPerMillionTokens,
        rates: TokenRatesV1 {
            input_uncached: TokenRateV1::known(871_234_567),
            output: TokenRateV1::known(2_000_000),
            cache_read: TokenRateV1::known(100_000),
            cache_write: TokenRateV1::known(1_500_000),
        },
        origin: PriceOriginV1::Manual,
        applied_override_refs: vec![],
        selected_rule_refs: vec![],
        attempt_execution_at: 1,
        applied_schedule: None,
        billing_context: PriceBillingContextV1::StandardTokens,
        unknown_reasons: vec![],
        quote_digest: CanonicalDigest::of_bytes(b"pending"),
    };
    quote.quote_digest = quote.computed_digest().unwrap();
    let semantics = UsageSemanticsV1 {
        frame_kind: UsageFrameKindV1::Delta,
        input: InputUsageMeaningV1::UncachedOnly,
        output: OutputUsageMeaningV1::ReasoningSeparatelyAtOutputRate,
        cache_buckets_exclusive: true,
    };
    let pricing = ExecutionPricingEvidenceV1 {
        usage_semantics: semantics,
        schema_version: EXECUTION_PRICING_SCHEMA_V1.into(),
        request_generation: None,
        captured_at_ms: 1000,
        attempt_execution_at_ms: 1000,
        quote: Some(quote),
        reference_quote: None,
        unknown_reason: None,
    };
    pricing.validate().unwrap();
    let mut attempt = billed(2, "model-final");
    attempt.pricing = Some(pricing);
    let row = project(source(), Some(valuation()), vec![attempt], metadata(), None).unwrap();
    let encoded = serde_json::to_string(&row).unwrap();
    let decoded: AnalysisNumericRow = serde_json::from_str(&encoded).unwrap();
    let retained = decoded.attempts[0].pricing.as_ref().unwrap();
    assert_eq!(retained.semantics, semantics);
    assert_eq!(decoded.attempts[0].usage, row.attempts[0].usage);
    assert_eq!(
        serde_json::to_value(retained).unwrap(),
        serde_json::json!({
            "source_id": "priced-source",
            "source_digest": source_digest.to_string(),
            "model_id": "priced-local-model",
            "standard_tokens": true,
            "semantics": semantics,
        })
    );
    for private in [
        "rates",
        "micros_per_million_tokens",
        "quote_digest",
        "871234567",
        "private-offer-reference",
        "private-credential-reference",
        "private-key-identity",
    ] {
        assert!(!encoded.contains(private), "retained {private}");
    }
}

#[test]
fn accepted_profile_joins_reasoning_without_retaining_credentials() {
    let facts = metadata();
    let row = project(
        source(),
        Some(valuation()),
        vec![billed(2, "model-final")],
        facts,
        None,
    )
    .unwrap();
    assert_eq!(row.model.native_model.as_deref(), Some("model-final"));
    assert_eq!(
        row.model.model_configuration_id.as_deref(),
        Some("model.openai.gpt-5.5")
    );
    assert_eq!(row.model.reasoning_profile_id.as_deref(), Some("low"));
    assert!(!row.credential_relay);
    let json = serde_json::to_string(&row).unwrap();
    assert!(!json.contains("private-credential-reference"));
    assert!(!json.contains("private-key-identity"));
    assert!(!json.contains("quote_digest"));
}

#[test]
fn candidate_reasoning_requires_the_exact_execution_profile() {
    let mut facts = metadata();
    if let ExecutionFactV1::CandidateDecision(candidate) = &mut facts[0].fact {
        candidate.profile_digest = ObservedProfileDigestV1::parse("unknown").unwrap();
    }
    let row = project(
        source(),
        Some(valuation()),
        vec![billed(2, "model-final")],
        facts,
        None,
    )
    .unwrap();
    assert!(row.model.reasoning_profile_id.is_none());
}

#[test]
fn absent_billing_keeps_a_started_attempt_with_unknown_usage() {
    let row = project(source(), Some(valuation()), vec![], metadata(), None).unwrap();
    assert!(row.partial);
    assert_eq!(row.attempts.len(), 1);
    assert_eq!(row.attempts[0].usage, RawUsage::default());
    assert!(row.attempts[0].pricing.is_none());
    assert_eq!(
        row.model.model_configuration_id.as_deref(),
        Some("model.openai.gpt-5.5")
    );
}

#[test]
fn corrupt_payload_ownership_and_duplicate_ordinals_are_rejected() {
    let mut value = valuation();
    value.request_id = LogicalRequestId::parse("another-request").unwrap();
    assert!(matches!(
        project(source(), Some(value), vec![], vec![], None),
        Err(Error::Corrupt)
    ));
    let mut facts = metadata();
    facts[0].correlation.conversation_id = SessionId::parse("another-session").unwrap();
    assert!(matches!(
        project(source(), Some(valuation()), vec![], facts, None),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        project(
            source(),
            Some(valuation()),
            vec![billed(2, "model-final"), billed(2, "model-final")],
            vec![],
            None
        ),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        project(
            source(),
            Some(valuation()),
            vec![billed(2, "wrong-model")],
            metadata(),
            None
        ),
        Err(Error::Corrupt)
    ));
}

#[test]
fn invalid_complete_amounts_and_duplicate_currency_kind_are_rejected() {
    let mut value = valuation();
    value.amounts[0].known_sum_micros = None;
    assert!(matches!(
        project(source(), Some(value), vec![], vec![], None),
        Err(Error::Corrupt)
    ));
    let mut value = valuation();
    value.amounts.push(value.amounts[0].clone());
    assert!(matches!(
        project(source(), Some(value), vec![], vec![], None),
        Err(Error::Corrupt)
    ));
}

#[test]
fn admitted_turn_revision_and_conflict_state_survive_roundtrip() {
    let turn = ProjectedTurnMember {
        agent_turn_id: "admitted-turn".into(),
        ordinal: 3,
        producer_epoch: "producer-epoch".into(),
        partial: true,
        membership_conflict: true,
        branch_id: Some("branch".into()),
        segment_id: Some("segment".into()),
        first_request_id: Some("request-numeric".into()),
        last_request_id: Some("another-request".into()),
        membership_revision: 12,
        admission_digest: Some(CanonicalDigest::of_bytes(b"admission").to_string()),
    };
    let row = project(source(), Some(valuation()), vec![], vec![], Some(turn)).unwrap();
    let decoded: AnalysisNumericRow =
        serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
    let turn = decoded.turn.unwrap();
    assert!(turn.partial && turn.membership_conflict);
    assert_eq!(turn.membership_revision, 12);
    assert_eq!(turn.producer_epoch, "producer-epoch");
}

#[test]
fn credential_relay_requires_adjacent_ordinals_same_model_and_different_credentials() {
    for (ordinal, model, credential, expected) in [
        (1, "model-final", "other-credential", true),
        (0, "model-final", "other-credential", false),
        (1, "different-model", "other-credential", false),
        (1, "model-final", "private-credential-reference", false),
    ] {
        let mut facts = metadata();
        let mut previous = facts[1].clone();
        previous.sequence += 1;
        previous.attempt_id = Some(AttemptId::parse("another-attempt").unwrap());
        if let ExecutionFactV1::AttemptStarted {
            ordinal: at,
            request_model,
            credential_ref,
            ..
        } = &mut previous.fact
        {
            *at = ordinal;
            *request_model = model.into();
            *credential_ref = credential.into();
        }
        facts.push(previous);
        let row = project(source(), Some(valuation()), vec![], facts, None).unwrap();
        assert_eq!(
            row.credential_relay, expected,
            "ordinal {ordinal}, model {model}, credential {credential}"
        );
    }
}
