#!/usr/bin/env python3
"""Evaluate redacted HiRoute deployment evidence without contacting any service."""

import argparse
from collections import Counter
from importlib.util import module_from_spec, spec_from_file_location
import json
import os
from pathlib import Path
import re
import sys
import time
from typing import NamedTuple

SCRIPTS = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
_spec = spec_from_file_location("enterprise_acceptance", SCRIPTS / "enterprise-acceptance.py")
smoke = module_from_spec(_spec)
_spec.loader.exec_module(smoke)

SCHEMA = "hiroute.enterprise-cluster-handoff"
DAY_MS = 86_400_000
DEMO_RUN_ID = "0" * 32
ROLES = ("management", "gateway")
REPLICAS = ("A", "B")
STEPS = ("first", "next")
BUCKETS = ("input", "output", "cache_read", "cache_write")
CHECKS = {
    "observation": ("running_artifacts", "ready_and_sync"),
    "real_upstream": ("stream_accounting", "forced_continuation", "ingress_withdrawal"),
    "controlled": ("restart_ack_replay",),
}
# A relationship to the inventory case, never a verdict on the full case.
CASE_EVIDENCE = {
    "T07": ("ready_and_sync",),
    "T10": ("ready_and_sync",),
    "T12": ("stream_accounting", "restart_ack_replay"),
    "T13": ("restart_ack_replay",),
    "T14": ("restart_ack_replay",),
    "T15": ("stream_accounting",),
    "T19": ("ready_and_sync",),
    "T25": ("forced_continuation",),
    "T31": ("stream_accounting",),
    "T32": ("forced_continuation",),
    "T38": ("ingress_withdrawal",),
    "T95": ("stream_accounting",),
}


class Pending(Exception):
    pass


class RequestProof(NamedTuple):
    started_ms: int
    terminal_ms: int
    settled_ms: int
    request_id: str
    provider_request: str


def check(condition, code):
    if not condition:
        raise smoke.Rejected(code)


def obj(value):
    check(isinstance(value, dict), "expected_object")
    return value


def need(row, key):
    value = obj(row).get(key)
    if value is None:
        raise Pending("missing_" + key)
    return value


def text_is(value, expected, code):
    check(value == expected, code)


def hex_value(value, length=64):
    check(isinstance(value, str) and re.fullmatch(rf"[0-9a-f]{{{length}}}", value) is not None,
          "invalid_hex")
    return value


def count(value, minimum=0):
    check(type(value) is int and minimum <= value < 2**64, "invalid_integer")
    return value


def field(row, key):
    return hex_value(need(row, key))


def number(row, key, minimum=0):
    return count(need(row, key), minimum)


def true_field(row, key, code):
    check(need(row, key) is True, code)


def items(value, maximum):
    check(isinstance(value, list) and len(value) <= maximum, "invalid_list")
    return value


def exact_keys(value, keys):
    row = obj(value)
    check(row.keys() <= set(keys), "unexpected_member")
    for key in keys:
        need(row, key)
    return row


def evidence(row):
    return field(row, "evidence_sha256")


def sample(row, window):
    evidence(row)
    at = number(row, "at_ms", 1)
    check(window[0] <= at <= window[1], "sample_outside_run_window")
    return at


def window_of(bundle, now):
    row = need(bundle, "window")
    start, end = (number(row, key, 1) for key in ("start_ms", "end_ms"))
    check(0 < end - start <= DAY_MS and end <= now, "invalid_run_window")
    if now - end > DAY_MS:
        raise Pending("run_window_expired")
    return start, end


def build_pins(bundle, candidate):
    pins = exact_keys(need(bundle, "build"), ROLES)
    evidence(bundle)
    for role in ROLES:
        pin = pins[role]
        text_is(hex_value(need(pin, "source_sha"), 40), candidate, "build_source_mismatch")
        evidence(pin)
        for key in ("image_digest", "executable_sha256", "features_sha256"):
            field(pin, key)
    check(all(pins["management"][key] != pins["gateway"][key]
              for key in ("image_digest", "executable_sha256")), "artifact_roles_not_distinct")
    return pins


def runtime(row, pin, window):
    at = sample(row, window)
    check(all(field(row, key) == pin[key] for key in ("image_digest", "executable_sha256")),
          "running_artifact_mismatch")
    return at


def process(row):
    return field(row, "pod"), field(row, "process")


def require_distinct(values, code="replica_identity_repeated"):
    check(len(set(values)) == len(values), code)


def observed_runtimes(row, pins, window):
    field(row, "deployment")
    field(row, "workspace")
    field(row, "control_epoch")
    manager = need(row, "management")
    runtime(manager, pins["management"], window)
    pods = exact_keys(need(row, "gateways"), REPLICAS)
    for pod in pods.values():
        runtime(pod, pins["gateway"], window)
        field(pod, "claim")
        process(pod)
    require_distinct([field(manager, "pod"), *(pods[key]["pod"] for key in REPLICAS)])
    for key in ("process", "claim"):
        require_distinct([pods[label][key] for label in REPLICAS])


def readiness(row, window):
    revision = number(row, "publication_revision", 1)
    digest = field(row, "publication_digest")
    bundle = (number(row, "bundle_revision", 1), field(row, "bundle_digest"))
    for pod in row["gateways"].values():
        ready, redis, sync = (need(pod, name) for name in ("ready", "redis", "sync"))
        for part in (ready, redis, sync):
            check(pod["at_ms"] <= sample(part, window), "probe_precedes_runtime_sample")
            check(process(part) == process(pod), "probe_process_mismatch")
        text_is(need(ready, "schema_version"), "hiroute.gateway.ready/v2", "ready_schema_mismatch")
        text_is(number(ready, "http_status"), 200, "gateway_not_ready")
        text_is(need(ready, "status"), "ready", "gateway_not_ready")
        if ready.get("executable_sha256") is not None:
            text_is(field(ready, "executable_sha256"), pod["executable_sha256"], "ready_executable_mismatch")
        check((number(ready, "publication_revision", 1), field(ready, "publication_digest"))
              == (revision, digest), "ready_publication_mismatch")
        text_is(need(redis, "schema_version"), "hiroute.gateway.redis/v1", "redis_schema_mismatch")
        text_is(number(redis, "http_status"), 200, "redis_not_healthy")
        text_is(need(redis, "status"), "healthy", "redis_not_healthy")
        same_scope(sync, row)
        check((number(sync, "confirmed_revision", 1), field(sync, "confirmed_digest"))
              == bundle, "sync_bundle_mismatch")
        true_field(sync, "no_rejection", "sync_rejected")


def same_scope(row, expected):
    check(all(field(row, key) == field(expected, key) for key in ("workspace", "control_epoch")),
          "accounting_scope_mismatch")


def same_deployment(row, observed):
    text_is(field(row, "deployment"), field(observed, "deployment"), "deployment_mismatch")
    same_scope(row, observed)


def coordinates(row):
    stream = number(row, "stream", 1)
    text_is(stream, 1, "expected_execution_stream")
    return (field(row, "request_id"), field(row, "event_id"), field(row, "producer_epoch"),
            stream, number(row, "sequence", 1))


def prefix(row, scope, pod, coord, window, *, allow_absence=False):
    at = sample(row, window)
    same_scope(row, scope)
    check(process(row) == process(pod) and field(row, "claim") == field(pod, "claim"),
          "checkpoint_owner_mismatch")
    check((field(row, "producer_epoch"), number(row, "stream", 1)) == coord[2:4],
          "checkpoint_stream_mismatch")
    through = number(row, "through_sequence")
    if allow_absence and need(row, "state") == "verified_absent":
        text_is(through, 0, "absent_checkpoint_nonzero")
        return at, through
    text_is(need(row, "state"), "present", "checkpoint_state_invalid")
    text_is(need(row, "schema_version"), "hiroute.gateway.tier1-confirmed-prefix/v1",
            "checkpoint_schema_mismatch")
    true_field(row, "checksum_valid", "checkpoint_checksum_invalid")
    check(through > 0, "checkpoint_prefix_zero")
    return at, through


def pg_fact(row, scope, window):
    at = sample(row, window)
    same_scope(row, scope)
    coord = coordinates(row)
    text_is(number(row, "fact_rows"), 1, "pg_fact_count_mismatch")
    text_is(need(row, "fact_kind"), "request_finished", "pg_terminal_fact_mismatch")
    text_is(need(row, "outcome"), "accepted", "pg_terminal_outcome_mismatch")
    text_is(need(row, "facts_completeness"), "complete", "pg_facts_incomplete")
    text_is(number(row, "attempts_started"), 1, "gateway_attempt_count_mismatch")
    text_is(number(row, "billed_attempts"), 1, "pg_billed_attempt_count_mismatch")
    field(row, "attempt_id")
    text_is(need(row, "coverage"), "complete", "pg_cost_incomplete")
    currency = need(row, "currency")
    check(isinstance(currency, str) and re.fullmatch(r"[A-Z]{3}", currency), "currency_invalid")
    through = number(row, "through_sequence", 1)
    check(coord[-1] <= through, "pg_prefix_below_fact")
    return at, coord, through, currency, number(row, "amount_micros")


def quote_pair(row, real, window):
    before, after = (need(row, key) for key in ("before", "after"))
    times = sample(before, window), sample(after, window)
    for price in (before, after):
        text_is(field(price, "binding"), field(real, "binding"), "price_binding_mismatch")
        same_scope(price, real)
        text_is(need(price, "unit"), "micros_per_million_tokens", "price_unit_mismatch")
        check(need(price, "pending_activation") is False, "price_activation_pending")
        field(price, "generation")
    keys = ("generation", "rates", "currency")
    check(all(need(before, key) == need(after, key) for key in keys), "price_changed_during_run")
    rates = need(before, "rates")
    for key in ("input_uncached", "output", "cache_read", "cache_write"):
        rate = need(rates, key)
        state = need(rate, "state")
        check(state in ("known", "unknown"), "invalid_price_state")
        if state == "known":
            number(rate, "micros_per_million_tokens")
    return times, before


def foreground(row, pod, window, via):
    end = sample(row, window)
    start = number(row, "started_ms", 1)
    check(window[0] <= start < end, "request_outside_run_window")
    check(process(row) == process(pod), "request_process_mismatch")
    text_is(need(row, "via"), via, "request_path_mismatch")
    text_is(number(row, "http_status"), 200, "model_request_failed")
    text_is(need(row, "protocol"), "responses_sse", "stream_protocol_mismatch")
    text_is(need(row, "terminal_event"), "response.completed", "stream_terminal_mismatch")
    text_is(need(row, "response_status"), "completed", "stream_terminal_mismatch")
    text_is(number(row, "terminal_count"), 1, "stream_terminal_count_mismatch")
    text_is(number(row, "client_posts"), 1, "client_post_count_mismatch")
    return start, end


def request_accounting(row, pod, observed, real, quote, window, via):
    start, end = foreground(row, pod, window, via)
    pg = need(row, "pg")
    pg_at, coord, pg_through, currency, amount = pg_fact(pg, real, window)
    for key, expected in (("plan", real["plan"]), ("binding", real["binding"]),
                          ("session", field(row, "session")),
                          ("publication_digest", observed["publication_digest"]),
                          ("producer_epoch", field(need(pod, "registration"), "producer_epoch"))):
        text_is(field(pg, key), expected, "request_receipt_identity_mismatch")
    text_is(number(pg, "publication_revision", 1), observed["publication_revision"],
            "request_receipt_publication_mismatch")
    text_is(field(row, "request_id"), coord[0], "request_id_mismatch")
    check(start <= number(pg, "started_ms", 1) <= end, "persisted_request_outside_client_window")
    ack_at, through = prefix(need(row, "checkpoint"), real, pod, coord, window)
    check(end <= ack_at <= pg_at, "request_ack_order_mismatch")
    check(coord[-1] <= through <= pg_through, "request_ack_does_not_cover_fact")
    usage = {key + "_tokens": number(pg, key + "_tokens") for key in BUCKETS}
    text_is(need(pg, "usage_source"), "provider_completion", "pg_usage_source_mismatch")
    text_is(need(pg, "input_usage"), "includes_exclusive_cache", "unsupported_input_usage")
    text_is(need(pg, "output_usage"), "includes_reasoning", "unsupported_output_usage")
    check(field(pg, "price_generation") == quote["generation"] and need(pg, "rates") == quote["rates"],
          "pinned_quote_mismatch")
    for key in ("input_tokens", "output_tokens"):
        text_is(number(row, key), usage[key], "stream_usage_mismatch")
    text_is(currency, need(quote, "currency"), "currency_mismatch")
    try:
        expected = smoke.amount(quote, usage)
    except smoke.Rejected as error:
        if str(error) == "price_bucket_unknown":
            raise Pending("effective_price_unknown") from None
        raise
    text_is(amount, expected, "pg_cost_mismatch")
    return RequestProof(start, end, pg_at, coord[0], field(pg, "provider_request"))


def ledger(row, window, source, scope_start, scope_end):
    at = sample(row, window)
    text_is(need(row, "source"), source, "independent_counter_source_required")
    true_field(row, "complete", "counter_coverage_incomplete")
    check(window[0] <= number(row, "from_ms", 1) <= scope_start <= scope_end
          <= number(row, "to_ms", 1) <= at, "counter_window_mismatch")
    return items(need(row, "posts"), 256)


def provider_posts(upstream, window, proofs, pg_refs):
    posts = ledger(upstream, window, "provider_audit", min(p.started_ms for p in proofs),
                   max(p.settled_ms for p in proofs))
    check(evidence(upstream) not in pg_refs,
          "counter_must_be_independent")
    check(Counter(field(post, "provider_request") for post in posts)
          == Counter(p.provider_request for p in proofs), "provider_post_count_or_identity_mismatch")
    by_provider = {p.provider_request: p for p in proofs}
    for post in posts:
        match = by_provider[post["provider_request"]]
        check(match.started_ms <= number(post, "at_ms", 1) <= match.terminal_ms,
              "provider_post_outside_request")


def direct_requests(real, observed, window):
    same_deployment(real, observed)
    field(real, "plan")
    field(real, "binding")
    by = exact_keys(need(real, "requests"), STEPS)
    pods = observed["gateways"]
    registrations = [need(pods[key], "registration") for key in REPLICAS]
    require_distinct([field(row, "producer_epoch") for row in registrations])
    for label, registration in zip(REPLICAS, registrations):
        pod = pods[label]
        check(process(registration) == process(pod)
              and field(registration, "claim") == field(pod, "claim"),
              "registered_producer_owner_mismatch")
        same_scope(registration, observed)
        text_is(number(registration, "stream", 1), 1, "expected_execution_stream")
    quote_times, quote = quote_pair(need(real, "price"), real, window)
    proofs = {}
    for step, label, registration in zip(STEPS, REPLICAS, registrations):
        pod = pods[label]
        proofs[step] = request_accounting(by[step], pod, observed, real, quote, window, "direct")
        check(max(sample(registration, window), *(pod[key]["at_ms"] for key in ("ready", "redis", "sync")))
              <= proofs[step].started_ms, "request_precedes_replica_validation")
    first, second = (proofs[step] for step in STEPS)
    check(first.terminal_ms <= second.started_ms, "request_order_mismatch")
    check(quote_times[0] <= first.started_ms and max(first.settled_ms, second.settled_ms) <= quote_times[1],
          "price_samples_do_not_bracket_requests")
    require_distinct([first.request_id, second.request_id], "logical_request_reused")
    require_distinct([first.provider_request, second.provider_request], "provider_request_reused")
    provider_posts(need(real, "upstream"), window, (first, second),
                   {evidence(row["pg"]) for row in by.values()})
    return proofs, quote_times, quote


def continuation(real, proofs, window):
    trace = need(real, "continuation")
    requests = real["requests"]
    first, second = requests["first"], requests["next"]
    same_scope(trace, real)
    next_proof = proofs["next"]
    check(next_proof.started_ms <= sample(trace, window) <= next_proof.terminal_ms,
          "continuation_time_mismatch")
    true_field(trace, "shared_plan_enabled", "shared_plan_not_enabled")
    text_is(need(trace, "proof"), "latest_predecessor_exact_prefix", "continuation_unproven")
    text_is(need(trace, "diagnostic_reason"), "successful_prefix_reuse", "continuation_unproven")
    text_is(number(trace, "cleaned_prefix_len", 1), number(trace, "expected_prefix_len", 1),
            "continuation_prefix_length_mismatch")
    check(field(trace, "predecessor_request") == proofs["first"].request_id
          and field(trace, "request_id") == next_proof.request_id
          and process(trace) == process(second), "continuation_request_identity_mismatch")
    check(field(first, "session") == field(second, "session"), "continuation_session_mismatch")
    check(field(trace, "predecessor_prefix") == field(trace, "matched_prefix"),
          "continuation_prefix_mismatch")


def ingress(real, observed, proofs, quote_times, quote, window):
    row = need(real, "ingress")
    same_deployment(row, observed)
    text_is(need(row, "kind"), "multi_replica_ingress", "single_pod_entry")
    route = field(row, "route")
    before, after = (need(row, key) for key in ("before", "after"))
    a, b = (field(observed["gateways"][key], "pod") for key in REPLICAS)
    times = []
    for phase, expected in ((before, {a, b}), (after, {b})):
        times.append(sample(phase, window))
        text_is(field(phase, "route"), route, "ingress_route_mismatch")
        targets = items(need(phase, "ready_targets"), 2)
        check(len(targets) == len(expected) and {hex_value(pod) for pod in targets} == expected,
              "ingress_target_set_mismatch")
    request = need(row, "request")
    proof = request_accounting(request, observed["gateways"]["B"], observed, real, quote,
                               window, "multi_replica_ingress")
    start, end, pg_at, request_id, provider_id = proof
    check(max(p.settled_ms for p in proofs.values()) <= times[0] < times[1] <= start,
          "ingress_removal_not_observed_before_post")
    check(pg_at <= quote_times[1], "price_samples_do_not_bracket_requests")
    require_distinct([request_id, *(p.request_id for p in proofs.values())], "logical_request_reused")
    require_distinct([provider_id, *(p.provider_request for p in proofs.values())], "provider_request_reused")
    upstream = need(row, "upstream")
    provider_posts(upstream, window, (proof,), {evidence(request["pg"])})
    access = need(row, "access")
    text_is(field(access, "route"), route, "ingress_route_mismatch")
    check(evidence(access) != evidence(upstream), "counter_must_be_independent")
    posts = ledger(access, window, "ingress_and_backend_access", times[1], pg_at)
    check(number(access, "frontend_posts") == len(posts) == 1, "ingress_duplicate_or_missing_post")
    post = posts[0]
    check(field(post, "pod") == b and field(post, "request_id") == request_id,
          "post_did_not_reach_surviving_replica")
    check(start <= number(post, "at_ms", 1) <= end, "ingress_post_outside_request")


def replay(row, observed, pins, window):
    text_is(need(row, "kind"), "isolated_ack_loss", "controlled_fault_required")
    check(field(row, "deployment") != field(observed, "deployment")
          and field(row, "control_epoch") != field(observed, "control_epoch"),
          "fault_deployment_not_isolated")
    management, old, new = (need(row, key) for key in ("management", "before", "after"))
    management_at = runtime(management, pins["management"], window)
    old_at, new_at = (runtime(pod, pins["gateway"], window) for pod in (old, new))
    process(old)
    process(new)
    check(old["process"] != new["process"] and field(old, "claim") == field(new, "claim"),
          "restart_process_or_volume_mismatch")
    wal = need(row, "wal_record")
    wal_at = sample(wal, window)
    same_scope(wal, row)
    check(process(wal) == process(old) and field(wal, "claim") == old["claim"],
          "original_wal_owner_mismatch")
    coord = coordinates(wal)
    loss = need(row, "fault")
    same_scope(loss, row)
    text_is(need(loss, "kind"), "committed_response_dropped", "ack_loss_unproven")
    check(process(loss) == process(old) and coordinates(loss) == coord, "fault_record_mismatch")
    lost_at = sample(loss, window)
    committed = number(loss, "committed_ms", 1)
    check(max(wal_at, management_at) <= committed <= lost_at, "commit_before_ack_loss_unproven")

    pg_rows = [pg_fact(need(row, key), row, window) for key in ("pg_before", "pg_after")]
    (pg_before, original, _, currency, amount), (pg_after, replayed, pg_through, currency_after, amount_after) = pg_rows
    check(original == coord == replayed, "replay_pg_identity_mismatch")
    check(field(row["pg_before"], "attempt_id") == field(row["pg_after"], "attempt_id")
          and amount > 0 and (currency, amount) == (currency_after, amount_after),
          "replay_billing_mismatch")
    before_at, before = prefix(need(row, "checkpoint_before"), row, old, coord, window, allow_absence=True)
    after_at, after = prefix(need(row, "checkpoint_after"), row, new, coord, window)
    check(old_at <= wal_at <= committed <= pg_before <= lost_at <= before_at < new_at <= after_at <= pg_after,
          "restart_fault_order_mismatch")
    check(before < coord[-1] <= after <= pg_through, "replay_ack_not_advanced")
    upstream = need(row, "upstream")
    check(evidence(upstream) not in {evidence(loss), evidence(row["pg_before"]), evidence(row["pg_after"])},
          "counter_must_be_independent")
    check(not ledger(upstream, window, "controlled_upstream_receiver", lost_at, pg_after),
          "replay_generated_provider_post")


def inventory():
    plan_path = SCRIPTS / "enterprise-acceptance-plan.json"
    spec, digest = read_input(plan_path)
    check(spec.get("schema") == "hiroute.enterprise-acceptance-plan/v1"
          and spec.get("not_a_pass_receipt") is True
          and spec.get("smoke_entry") == "scripts/enterprise-acceptance.py", "inventory_invalid")
    cases = [need(case, "id") for case in items(need(spec, "cases"), 43)]
    check(len(cases) == len(set(cases)) == 43 and set(CASE_EVIDENCE) <= set(cases)
          and all(isinstance(case, str) and re.fullmatch(r"T[0-9]{2}", case) for case in cases),
          "inventory_invalid")
    return {
        "sha256": digest,
        "cases": [{"id": case, "status": "not_evaluated",
                   "related_checks": list(CASE_EVIDENCE.get(case, ()))} for case in cases],
    }


def evaluate(bundle, candidate, run_id, now, input_hash):
    report = {"schema": SCHEMA + "-report/v1", "verdict": "rejected", "source_sha": candidate, "run_id": run_id,
              "input_sha256": input_hash, "purpose": None, "inventory": None,
              "checks": {lane: {name: {"status": "pending", "reason": "prerequisite_missing"}
                                for name in names} for lane, names in CHECKS.items()}}
    try:
        report["inventory"] = inventory()
        text_is(need(bundle, "schema"), SCHEMA + "-input/v1", "input_schema_mismatch")
        text_is(hex_value(need(bundle, "source_sha"), 40), candidate, "candidate_mismatch")
        text_is(hex_value(need(bundle, "run_id"), 32), run_id, "run_id_mismatch")
        purpose = need(bundle, "purpose")
        check(purpose in ("deployment", "fixture"), "invalid_purpose")
        check(purpose == "fixture" or run_id != DEMO_RUN_ID, "demo_run_cannot_qualify")
        report["purpose"] = purpose
        window = window_of(bundle, now)
        pins = build_pins(bundle, candidate)
    except Pending as error:
        report.update(verdict="pending", reason=str(error))
        return report
    except smoke.Rejected as error:
        report["reason"] = str(error)
        return report

    def assess(lane, name, operation):
        result = report["checks"][lane][name]
        try:
            value = operation()
        except Pending as error:
            result["reason"] = str(error)
        except smoke.Rejected as error:
            result.update(status="rejected", reason=str(error))
        else:
            result.update(status="matched", reason=None)
            return True, value
        return False, None

    observed = bundle.get("observation")
    real = bundle.get("real_upstream")
    runtime_ok, _ = assess("observation", "running_artifacts",
                           lambda: observed_runtimes(need(bundle, "observation"), pins, window))
    assess("controlled", "restart_ack_replay",
           lambda: replay(need(bundle, "controlled"), need(bundle, "observation"), pins, window))
    if runtime_ok:
        ready_ok, _ = assess("observation", "ready_and_sync", lambda: readiness(observed, window))
        if ready_ok:
            requests_ok, joined = assess("real_upstream", "stream_accounting",
                                          lambda: direct_requests(need(bundle, "real_upstream"), observed, window))
            if requests_ok:
                proofs, quote_times, quote = joined
                assess("real_upstream", "forced_continuation", lambda: continuation(real, proofs, window))
                assess("real_upstream", "ingress_withdrawal",
                       lambda: ingress(real, observed, proofs, quote_times, quote, window))

    statuses = {result["status"] for group in report["checks"].values() for result in group.values()}
    if "rejected" in statuses:
        report["verdict"] = "rejected"
    elif "pending" in statuses:
        report["verdict"] = "pending"
    else:
        report["verdict"] = "handoff_evidence_matched" if purpose == "deployment" else "fixture_only"
    return report


def read_input(path):
    with path.open("rb") as stream:
        raw = stream.read(smoke.LIMIT + 1)
    check(len(raw) <= smoke.LIMIT, "input_too_large")
    return json.loads(raw, object_pairs_hook=smoke.unique_object), smoke.sha(raw)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, help="independently selected final Git SHA")
    parser.add_argument("--run-id", required=True, help="preassigned 32 lowercase hex digits")
    parser.add_argument("--evidence", required=True, type=Path, help="private redacted input JSON")
    parser.add_argument("--output", type=Path, help="new private report file, otherwise stdout")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        candidate = hex_value(args.candidate, 40)
        run_id = hex_value(args.run_id, 32)
        bundle, input_hash = read_input(args.evidence)
        report = evaluate(bundle, candidate, run_id, time.time_ns() // 1_000_000, input_hash)
    except (OSError, ValueError, TypeError, KeyError, RecursionError, smoke.Rejected, Pending):
        report = {"schema": SCHEMA + "-report/v1", "verdict": "rejected",
                  "reason": "invalid_or_unavailable_input"}
    try:
        if args.output is None:
            print(json.dumps(report, ensure_ascii=False, indent=2))
        else:
            smoke.save(args.output.parent, args.output.name, report)
    except OSError:
        print("report_output_unavailable", file=sys.stderr)
        return 1
    return {"handoff_evidence_matched": 0, "fixture_only": 3, "pending": 2, "rejected": 1}[report["verdict"]]


if __name__ == "__main__":
    sys.exit(main())
