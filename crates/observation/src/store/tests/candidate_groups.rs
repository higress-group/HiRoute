use hiroute_domain::{
    ExclusionReasonCodeV1, ExecutionFactEnvelopeV1, ExecutionFactV1, FactsCompleteness,
    ObservationQueryPort, ReceiptId, RequestOutcome,
};
use tempfile::tempdir;

use crate::{WriterCycleOutcome, receipt};

use super::support::*;

fn grouped_request(fixture: &Fixture) -> Vec<ExecutionFactEnvelopeV1> {
    let mut facts = request_facts(fixture, "attempt-grouped", finished("attempt-grouped"), 100);
    let mut duplicate = facts[1].clone();
    if let ExecutionFactV1::CandidateDecision(candidate) = &mut duplicate.fact {
        candidate.group_id = "group-secondary".into();
        candidate.declared_order = 2;
        candidate.eligible = false;
        candidate.exclusion_reason = Some(ExclusionReasonCodeV1::DuplicateCandidate);
        candidate.reasoning_profile_id = None;
        candidate.effective_cost_micros = None;
    }
    facts.insert(2, duplicate);
    for (index, fact) in facts.iter_mut().enumerate() {
        fact.sequence = index as u64 + 1;
        fact.event_id = hiroute_domain::EventId::parse(format!("group-event-{index}")).unwrap();
    }
    facts
}

#[test]
fn candidate_evaluated_in_two_groups_keeps_complete_receipt_and_replays() {
    let fixture = Fixture::new("grouped-candidate");
    let facts = grouped_request(&fixture);
    for end in 1..=facts.len() {
        receipt::validate_projected_facts(&facts[..end]).unwrap();
    }
    let expected = receipt::build_projected_receipt(&facts, FactsCompleteness::Complete).unwrap();
    assert_eq!(expected.outcome, RequestOutcome::Accepted);
    assert_eq!(expected.ordered_facts.len(), facts.len());
    let directory = tempdir().unwrap();
    {
        let store = open_store(directory.path());
        let writer = writer(&store);
        let channel = fact_channel(&fixture, 512 * 1024);
        for fact in &facts {
            assert!(matches!(
                offer_fact(&writer, &channel, fact.clone()),
                WriterCycleOutcome::Ack(_)
            ));
        }
        assert!(matches!(
            offer_fact(&writer, &channel, facts.last().unwrap().clone()),
            WriterCycleOutcome::Ack(_)
        ));
        let id = ReceiptId::parse(fixture.request.as_str()).unwrap();
        assert_eq!(
            store.get_receipt(&fixture.workspace, &id).unwrap(),
            expected
        );
    }
    let id = ReceiptId::parse(fixture.request.as_str()).unwrap();
    assert_eq!(
        open_store(directory.path())
            .get_receipt(&fixture.workspace, &id)
            .unwrap(),
        expected
    );
}

#[test]
fn candidate_group_repeats_and_cross_group_target_conflicts_stay_invalid() {
    let fixture = Fixture::new("conflicting-candidate");
    for conflict in [
        "group",
        "binding",
        "profile",
        "provider",
        "model",
        "protocol",
        "configuration",
        "adapter",
        "ingress",
        "path",
        "endpoint",
        "entitlement",
        "connector",
        "connector_revision",
        "capability",
        "capability_revision",
        "serializer",
        "decoder",
    ] {
        let mut facts = grouped_request(&fixture);
        let ExecutionFactV1::CandidateDecision(candidate) = &mut facts[2].fact else {
            unreachable!()
        };
        match conflict {
            "group" => candidate.group_id = "group-primary".into(),
            "binding" => candidate.stable_binding_id = "other-binding".into(),
            "profile" => {
                candidate.profile_digest =
                    hiroute_domain::CanonicalDigest::of_bytes(b"other-profile").into()
            }
            "provider" => candidate.provider_id = "other-provider".into(),
            "model" => candidate.native_model = "other-model".into(),
            "protocol" => {
                candidate.upstream_protocol = hiroute_domain::IngressProtocolV1::ChatCompletions
            }
            "configuration" => candidate.model_configuration_id = "other-configuration".into(),
            "adapter" => candidate.adapter_revision = "other-adapter".into(),
            "ingress" => candidate.ingress_protocol = hiroute_domain::IngressProtocolV1::Messages,
            "path" => candidate.path_id = "other-path".into(),
            "endpoint" => candidate.endpoint_id = "other-endpoint".into(),
            "entitlement" => candidate.entitlement_id = "other-entitlement".into(),
            "connector" => candidate.connector_id = "other-connector".into(),
            "connector_revision" => candidate.connector_revision = "other-connector-rev".into(),
            "capability" => candidate.capability_id = "other-capability".into(),
            "capability_revision" => candidate.capability_revision = "other-capability-rev".into(),
            "serializer" => candidate.serializer_revision = "other-serializer".into(),
            "decoder" => candidate.decoder_revision = "other-decoder".into(),
            _ => unreachable!(),
        }
        assert!(
            receipt::validate_projected_facts(&facts[..3]).is_err(),
            "{conflict}"
        );
        assert!(
            receipt::build_projected_receipt(&facts, FactsCompleteness::Complete).is_err(),
            "{conflict}"
        );
    }
}

#[test]
fn grouped_candidate_does_not_hide_a_mismatched_attempt_target() {
    let fixture = Fixture::new("mismatched-grouped-attempt");
    let mut facts = grouped_request(&fixture);
    let attempt = facts
        .iter_mut()
        .find(|fact| matches!(fact.fact, ExecutionFactV1::AttemptStarted { .. }))
        .unwrap();
    let ExecutionFactV1::AttemptStarted { request_model, .. } = &mut attempt.fact else {
        unreachable!()
    };
    *request_model = "other-model".into();
    assert!(receipt::validate_projected_facts(&facts).is_err());
    assert!(receipt::build_projected_receipt(&facts, FactsCompleteness::Complete).is_err());
}
