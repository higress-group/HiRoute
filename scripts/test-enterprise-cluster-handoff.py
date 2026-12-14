#!/usr/bin/env python3
"""Offline regression vectors. --demo prints a synthetic, non-deployment input."""

from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True
import enterprise_cluster_handoff as handoff

CANDIDATE = "a" * 40
RUN_ID = handoff.DEMO_RUN_ID
NOW = 1_800_000_000_000


def token(number):
    return f"{number:064x}"


def demo(now):
    base = now - 10_000

    def sample(offset, ref, **fields):
        return dict(at_ms=base + offset, evidence_sha256=token(ref), **fields)

    build = {
        role: dict(source_sha=CANDIDATE, image_digest=token(index), executable_sha256=token(index + 1),
                   features_sha256=token(index + 2), evidence_sha256=token(index + 3))
        for role, index in (("management", 10), ("gateway", 20))
    }

    def runtime(offset, ref, role, pod, process, claim=None):
        pin = build[role]
        return sample(offset, ref, pod=token(pod), process=token(process),
                      claim=token(claim) if claim else None, image_digest=pin["image_digest"],
                      executable_sha256=pin["executable_sha256"])

    scope = dict(workspace=token(61), control_epoch=token(62))
    observation = dict(scope, deployment=token(63), publication_revision=11, publication_digest=token(64),
                       bundle_revision=793, bundle_digest=token(65), management=runtime(10, 30, "management", 66, 67))
    pods = {}
    for label, idx in (("A", 100), ("B", 120)):
        pod = runtime(10, idx, "gateway", idx + 1, idx + 2, idx + 3)
        target = dict(pod=pod["pod"], process=pod["process"])
        pod.update(
            ready=sample(20, idx + 4, **target, schema_version="hiroute.gateway.ready/v2", http_status=200,
                         status="ready", executable_sha256=pod["executable_sha256"],
                         publication_revision=11, publication_digest=token(64)),
            redis=sample(21, idx + 5, **target, schema_version="hiroute.gateway.redis/v1",
                         http_status=200, status="healthy"),
            sync=sample(22, idx + 6, **scope, **target, confirmed_revision=793, confirmed_digest=token(65),
                        no_rejection=True),
            registration=sample(23, idx + 7, **scope, **target, claim=pod["claim"],
                                producer_epoch=token(idx + 8), stream=1),
        )
        pods[label] = pod
    observation["gateways"] = pods
    real = dict(scope, deployment=observation["deployment"], plan=token(151), binding=token(152))
    rates = {name: dict(state="known", micros_per_million_tokens=rate) for name, rate in
             (("input_uncached", 2_000_000), ("output", 3_000_000), ("cache_read", 1_000_000), ("cache_write", 0))}
    price = dict(scope, binding=real["binding"], generation=token(153), currency="USD",
                 unit="micros_per_million_tokens", pending_activation=False)
    real["price"] = dict(before=sample(15, 154, **price, rates=deepcopy(rates)),
                         after=sample(360, 155, **price, rates=deepcopy(rates)))

    def identity(index, producer):
        return dict(request_id=token(index + 1), event_id=token(index + 2),
                    producer_epoch=producer, stream=1, sequence=5)

    def checkpoint(offset, ref, pod, coord, accounting, through=5):
        return sample(offset, ref, **accounting, pod=pod["pod"], process=pod["process"], claim=pod["claim"],
                      producer_epoch=coord["producer_epoch"], stream=coord["stream"], through_sequence=through,
                      state="present", schema_version="hiroute.gateway.tier1-confirmed-prefix/v1", checksum_valid=True)

    def pg(offset, index, coord, accounting, **fields):
        return sample(offset, index, **accounting, **coord, attempt_id=token(index + 3),
                      fact_rows=1, fact_kind="request_finished", outcome="accepted", facts_completeness="complete",
                      attempts_started=1, billed_attempts=1, coverage="complete", currency="USD",
                      through_sequence=7, amount_micros=27, **fields)

    def streamed(start, index, label, session, via="direct"):
        pod = pods[label]
        coord = identity(index, pod["registration"]["producer_epoch"])
        persisted = pg(start + 40, index, coord, scope, started_ms=base + start + 1,
                       provider_request=token(index + 4), plan=real["plan"], binding=real["binding"],
                       session=session, publication_revision=11, publication_digest=token(64), input_tokens=10,
                       output_tokens=3, cache_read_tokens=2, cache_write_tokens=0, usage_source="provider_completion",
                       input_usage="includes_exclusive_cache", output_usage="includes_reasoning",
                       price_generation=price["generation"], rates=deepcopy(rates))
        return sample(start + 20, index + 5, pod=pod["pod"], process=pod["process"],
                      started_ms=base + start, via=via, http_status=200, protocol="responses_sse",
                      terminal_event="response.completed", response_status="completed", terminal_count=1,
                      client_posts=1, input_tokens=10, output_tokens=3, request_id=coord["request_id"],
                      session=session, pg=persisted, checkpoint=checkpoint(start + 30, index + 6, pod, coord, scope))

    def audit(offset, ref, source, start, end, posts, **fields):
        return sample(offset, ref, source=source, complete=True, from_ms=base + start, to_ms=base + end,
                      posts=posts, **fields)

    def arrival(request):
        return dict(at_ms=request["started_ms"] + 5, provider_request=request["pg"]["provider_request"])

    first, second = streamed(40, 200, "A", token(156)), streamed(100, 210, "B", token(156))
    real["requests"] = dict(first=first, next=second)
    real["upstream"] = audit(150, 157, "provider_audit", 30, 145, [arrival(first), arrival(second)])
    real["continuation"] = sample(110, 158, **scope, shared_plan_enabled=True,
                                  proof="latest_predecessor_exact_prefix", predecessor_request=first["request_id"],
                                  request_id=second["request_id"], pod=second["pod"], process=second["process"],
                                  diagnostic_reason="successful_prefix_reuse", cleaned_prefix_len=3,
                                  expected_prefix_len=3, predecessor_prefix=token(159), matched_prefix=token(159))

    entry = streamed(180, 220, "B", token(160), "multi_replica_ingress")
    route = token(161)
    real["ingress"] = dict(scope, kind="multi_replica_ingress", route=route, deployment=real["deployment"],
                           before=sample(160, 162, route=route, ready_targets=[pods["A"]["pod"], pods["B"]["pod"]]),
                           after=sample(170, 163, route=route, ready_targets=[pods["B"]["pod"]]),
                           request=entry, upstream=audit(240, 164, "provider_audit", 175, 230, [arrival(entry)]),
                           access=audit(240, 165, "ingress_and_backend_access", 170, 230,
                                        [dict(at_ms=base + 184, pod=pods["B"]["pod"],
                                              request_id=entry["request_id"])], route=route, frontend_posts=1))

    lab_scope = dict(workspace=token(171), control_epoch=token(172))
    old = runtime(12, 173, "gateway", 174, 175, 176)
    new = runtime(360, 177, "gateway", 178, 179, 176)
    original = identity(230, token(180))
    original_pg = pg(320, 231, original, lab_scope)
    replay_pg = {**original_pg, **sample(380, 232)}
    old_checkpoint = checkpoint(340, 181, old, original, lab_scope, through=0)
    old_checkpoint.update(state="verified_absent", schema_version=None, checksum_valid=None)
    controlled = dict(
        lab_scope, kind="isolated_ack_loss", deployment=token(182), before=old, after=new,
        management=runtime(11, 183, "management", 184, 185),
        wal_record=sample(300, 186, **lab_scope, **original, pod=old["pod"], process=old["process"],
                          claim=old["claim"]),
        fault=sample(330, 187, **lab_scope, **original, pod=old["pod"], process=old["process"],
                     kind="committed_response_dropped", committed_ms=base + 310),
        pg_before=original_pg, pg_after=replay_pg, checkpoint_before=old_checkpoint,
        checkpoint_after=checkpoint(370, 188, new, original, lab_scope),
        upstream=audit(400, 189, "controlled_upstream_receiver", 330, 390, []),
    )
    return dict(schema=handoff.SCHEMA + "-input/v1", purpose="fixture", source_sha=CANDIDATE, run_id=RUN_ID,
                window=dict(start_ms=base, end_ms=base + 800), evidence_sha256=token(195), build=build,
                observation=observation, real_upstream=real, controlled=controlled)


class HandoffTests(unittest.TestCase):
    def setUp(self):
        self.bundle = demo(NOW)

    def report(self):
        return handoff.evaluate(self.bundle, CANDIDATE, RUN_ID, NOW, token(1))

    def change(self, path, value):
        row = self.bundle
        for key in path[:-1]:
            row = row[key]
        row[path[-1]] = value

    def test_fixture_checks_match_without_a_deployment_verdict(self):
        report = self.report()
        self.assertEqual(report["verdict"], "fixture_only", report["checks"])
        self.assertEqual(len(report["inventory"]["cases"]), 43)
        self.assertEqual({case["status"] for case in report["inventory"]["cases"]}, {"not_evaluated"})
        self.assertEqual({check["status"] for suite in report["checks"].values() for check in suite.values()},
                         {"matched"})

    def test_observation_only_is_pending(self):
        del self.bundle["real_upstream"]
        del self.bundle["controlled"]
        report = self.report()
        self.assertEqual(report["verdict"], "pending")
        self.assertEqual(report["checks"]["observation"]["ready_and_sync"]["status"], "matched")
        self.assertEqual(report["checks"]["real_upstream"]["stream_accounting"]["reason"], "missing_real_upstream")
        self.assertEqual(report["checks"]["controlled"]["restart_ack_replay"]["reason"], "missing_controlled")

    def test_demo_run_cannot_be_relabelled_as_deployment(self):
        self.bundle["purpose"] = "deployment"
        report = self.report()
        self.assertEqual((report["verdict"], report["reason"]), ("rejected", "demo_run_cannot_qualify"))

    def test_no_launch_digest_still_uses_measured_running_binary(self):
        del self.bundle["observation"]["gateways"]["A"]["ready"]["executable_sha256"]
        self.assertEqual(self.report()["checks"]["observation"]["ready_and_sync"]["status"], "matched")

    def test_candidate_run_and_freshness(self):
        cases = [
            (("source_sha",), "b" * 40, "candidate_mismatch"),
            (("run_id",), "2" * 32, "run_id_mismatch"),
            (("window", "end_ms"), NOW + 1, "invalid_run_window"),
        ]
        for path, value, reason in cases:
            with self.subTest(reason=reason):
                self.bundle = demo(NOW)
                self.change(path, value)
                self.assertEqual(self.report()["reason"], reason)
        self.bundle = demo(NOW - 2 * handoff.DAY_MS)
        self.assertEqual(self.report()["reason"], "run_window_expired")

    def test_evidence_failures(self):
        obs = ("observation", "gateways")
        other = ("real_upstream",)
        first = other + ("requests", "first")
        lab = ("controlled",)
        cases = [
            (obs + ("B", "pod"), token(101), "running_artifacts", "replica_identity_repeated"),
            (obs + ("B", "claim"), token(103), "running_artifacts", "replica_identity_repeated"),
            (obs + ("B", "image_digest"), token(10), "running_artifacts", "running_artifact_mismatch"),
            (obs + ("B", "executable_sha256"), token(11), "running_artifacts", "running_artifact_mismatch"),
            (obs + ("A", "ready", "executable_sha256"), token(11), "ready_and_sync", "ready_executable_mismatch"),
            (obs + ("A", "sync", "process"), token(122), "ready_and_sync", "probe_process_mismatch"),
            (obs + ("A", "redis", "status"), "degraded", "ready_and_sync", "redis_not_healthy"),
            (obs + ("B", "sync", "confirmed_revision"), 11, "ready_and_sync", "sync_bundle_mismatch"),
            (obs + ("B", "registration", "producer_epoch"), token(108), "stream_accounting", "replica_identity_repeated"),
            (other + ("deployment",), token(182), "stream_accounting", "deployment_mismatch"),
            (other + ("requests", "first"), None, "stream_accounting", "missing_first"),
            (first + ("started_ms",), NOW - 20_000, "stream_accounting", "request_outside_run_window"),
            (first + ("process",), token(122), "stream_accounting", "request_process_mismatch"),
            (first + ("terminal_event",), "response.incomplete", "stream_accounting", "stream_terminal_mismatch"),
            (first + ("pg", "request_id"), token(211), "stream_accounting", "request_id_mismatch"),
            (first + ("pg", "started_ms"), NOW - 20_000, "stream_accounting", "persisted_request_outside_client_window"),
            (first + ("pg", "amount_micros"), None, "stream_accounting", "missing_amount_micros"),
            (first + ("pg", "amount_micros"), 0, "stream_accounting", "pg_cost_mismatch"),
            (first + ("pg", "amount_micros"), True, "stream_accounting", "invalid_integer"),
            (first + ("pg", "price_generation"), token(199), "stream_accounting", "pinned_quote_mismatch"),
            (first + ("checkpoint", "producer_epoch"), token(128), "stream_accounting", "checkpoint_stream_mismatch"),
            (first + ("checkpoint", "through_sequence"), 4, "stream_accounting", "request_ack_does_not_cover_fact"),
            (first + ("checkpoint", "at_ms"), NOW - 20_000, "stream_accounting", "sample_outside_run_window"),
            (first + ("checkpoint", "state"), "verified_absent", "stream_accounting", "checkpoint_state_invalid"),
            (other + ("upstream", "source"), "gateway_attempts", "stream_accounting", "independent_counter_source_required"),
            (other + ("continuation", "matched_prefix"), token(1), "forced_continuation", "continuation_prefix_mismatch"),
            (other + ("continuation", "proof"), "same_session", "forced_continuation", "continuation_unproven"),
            (other + ("continuation", "cleaned_prefix_len"), 2, "forced_continuation",
             "continuation_prefix_length_mismatch"),
            (other + ("ingress", "kind"), "pod_forward", "ingress_withdrawal", "single_pod_entry"),
            (other + ("ingress", "after", "ready_targets"), [token(101), token(121)],
             "ingress_withdrawal", "ingress_target_set_mismatch"),
            (other + ("ingress", "access", "frontend_posts"), 2, "ingress_withdrawal", "ingress_duplicate_or_missing_post"),
            (other + ("ingress", "access", "posts", 0, "pod"), token(101),
             "ingress_withdrawal", "post_did_not_reach_surviving_replica"),
            (lab + ("fault",), None, "restart_ack_replay", "missing_fault"),
            (lab + ("control_epoch",), token(62), "restart_ack_replay", "fault_deployment_not_isolated"),
            (lab + ("fault", "kind"), "restart_only", "restart_ack_replay", "ack_loss_unproven"),
            (lab + ("after", "process"), token(175), "restart_ack_replay", "restart_process_or_volume_mismatch"),
            (lab + ("pg_after", "amount_micros"), 54, "restart_ack_replay", "replay_billing_mismatch"),
            (lab + ("pg_after", "event_id"), token(1), "restart_ack_replay", "replay_pg_identity_mismatch"),
            (lab + ("checkpoint_after", "through_sequence"), 4, "restart_ack_replay", "replay_ack_not_advanced"),
            (lab + ("upstream", "posts"), [{}], "restart_ack_replay", "replay_generated_provider_post"),
        ]
        for path, value, name, reason in cases:
            with self.subTest(reason=reason, path=path):
                self.bundle = demo(NOW)
                self.change(path, value)
                report = self.report()
                check = next(suite[name] for suite in report["checks"].values() if name in suite)
                self.assertEqual(check["reason"], reason, report["checks"])
                self.assertIn(report["verdict"], ("pending", "rejected"))

    def test_duplicate_provider_post_including_same_provider_id_rejected(self):
        ledger = self.bundle["real_upstream"]["upstream"]
        ledger["posts"].append(deepcopy(ledger["posts"][0]))
        report = self.report()
        self.assertEqual(report["checks"]["real_upstream"]["stream_accounting"]["reason"],
                         "provider_post_count_or_identity_mismatch")

    def test_unknown_effective_rate_is_pending(self):
        price = self.bundle["real_upstream"]["price"]
        unknown = {"state": "unknown"}
        for quote in price.values():
            quote["rates"]["output"] = unknown
        for request in self.bundle["real_upstream"]["requests"].values():
            request["pg"]["rates"]["output"] = unknown
        check = self.report()["checks"]["real_upstream"]["stream_accounting"]
        self.assertEqual(check, {"status": "pending", "reason": "effective_price_unknown"})

    def test_cli_redacts_input_and_fixture_has_separate_exit(self):
        with tempfile.TemporaryDirectory() as temp:
            evidence = Path(temp) / "input.json"
            output = Path(temp) / "report.json"
            bundle = demo(time.time_ns() // 1_000_000)
            bundle["unexpected_private_data"] = "never-export-this-marker"
            evidence.write_text(json.dumps(bundle))
            argv = [sys.executable, str(handoff.SCRIPTS / "enterprise_cluster_handoff.py"),
                    "--candidate", CANDIDATE, "--run-id", RUN_ID,
                    "--evidence", str(evidence), "--output", str(output)]
            result = subprocess.run(argv, capture_output=True, text=True, timeout=15, check=False)
            self.assertEqual(result.returncode, 3, result.stderr)
            original = output.read_text()
            self.assertEqual(json.loads(original)["verdict"], "fixture_only")
            self.assertNotIn(bundle["unexpected_private_data"], original + result.stdout + result.stderr)
            self.assertNotIn(bundle["observation"]["gateways"]["A"]["pod"], original)
            result = subprocess.run(argv, capture_output=True, text=True, timeout=15, check=False)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(output.read_text(), original)
            evidence.write_text('{"schema":"never-export-duplicate","schema":"twice"}')
            result = subprocess.run(argv[:-2], capture_output=True, text=True, timeout=15, check=False)
            self.assertEqual(result.returncode, 1)
            self.assertNotIn("never-export-duplicate", result.stdout + result.stderr)


if __name__ == "__main__":
    if sys.argv[1:] == ["--demo"]:
        print(json.dumps(demo(time.time_ns() // 1_000_000), indent=2))
    else:
        unittest.main()
