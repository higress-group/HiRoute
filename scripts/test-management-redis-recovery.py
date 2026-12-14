#!/usr/bin/env python3
"""Offline operator guards plus opt-in native Redis recovery script regressions.

Native fixture facts are synthetic; this suite cannot establish T18 product
completion or replace real source/checkpoint/withdrawal and owner receipts.
"""

import importlib.util
import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from copy import deepcopy
from pathlib import Path
from unittest.mock import Mock, patch

from management_pg_recovery import redis_lineage as lineage
from management_pg_recovery import redis_owner as owner
from management_pg_recovery.redis_ledger import (
    address,
    digest,
    fields,
    namespace_prefixes,
    normalized,
    remap,
    validate,
)
from management_pg_recovery.redis_transport import RedisClient
from management_pg_recovery.transition import digest as plan_digest

ROOT = Path(__file__).resolve().parents[1]
MODULE = ROOT / "scripts/management_pg_recovery"
BASE = "synthetic:quota:" + "a" * 64
TARGET = "synthetic:quota:" + "b" * 64
POLICY = "sha256:" + "c" * 64
GRANT = {"digest": "sha256:" + "d" * 64, "opening_micros": 1000}


def node(key, values):
    return {
        "key": key,
        "type": "hash",
        "pttl": -1,
        "hash": [
            [str(k).encode().hex(), str(v).encode().hex()] for k, v in values.items()
        ],
    }


def assets():
    # Policy maximum can be 5000; only the explicit issuer opening is 1000.
    account = node(
        BASE,
        {
            "policy": POLICY,
            "grant_digest": GRANT["digest"],
            "opening_micros": "1000",
            "available": "770",
            "occupied": "200",
            "spent": "30",
        },
    )
    unknown = node(
        BASE + ":reservation:" + "1" * 64,
        {
            "policy": POLICY,
            "amount": "150",
            "state": "unknown",
            "request_id": "actual-identity",
            "settlement": "missing-usage",
        },
    )
    reserved = node(
        BASE + ":reservation:" + "2" * 64,
        {
            "policy": POLICY,
            "amount": "50",
            "state": "reserved",
            "lease_until_ms": "1800000000000",
        },
    )
    settled = node(
        BASE + ":reservation:" + "3" * 64,
        {
            "policy": POLICY,
            "amount": "30",
            "state": "settled",
            "charged_micros": "30",
            "settlement": "usage",
        },
    )
    sent = node(
        BASE + ":reservation:" + "4" * 64,
        {"policy": POLICY, "amount": "0", "state": "sent", "request_id": "free-sent"},
    )
    index = {
        "key": BASE + ":reservations",
        "type": "set",
        "pttl": -1,
        "set": [n["key"].encode().hex() for n in (unknown, reserved, settled, sent)],
    }
    pending = {
        "key": BASE + ":pending",
        "type": "zset",
        "pttl": -1,
        "zset": [[reserved["key"].encode().hex(), b"1800000000000".hex()]],
    }
    return normalized([account, unknown, reserved, settled, sent, index, pending])


def change(nodes, key, **values):
    selected = next(n for n in nodes if n["key"] == key)
    selected.update(node(key, dict(fields(selected), **values)))


class LedgerTests(unittest.TestCase):
    def test_conservation_uses_original_opening_and_preserves_unknown(self):
        nodes = validate(assets(), BASE, POLICY, GRANT)
        moved = remap(nodes, BASE, TARGET)
        self.assertEqual(validate(moved, TARGET, POLICY, GRANT), moved)
        self.assertEqual(
            fields(next(n for n in moved if n["key"] == TARGET))["spent"], "30"
        )
        self.assertIn(
            "unknown", [fields(n).get("state") for n in moved if n["type"] == "hash"]
        )
        with self.assertRaisesRegex(RuntimeError, "not_conserved"):
            validate(nodes, BASE, POLICY, dict(GRANT, opening_micros=5000))

    def test_negative_available_reconciliation_and_exact_large_charge(self):
        nodes = assets()
        change(nodes, BASE, available="-100", spent="900", reconciliation_required="1")
        change(
            nodes,
            BASE + ":reservation:" + "1" * 64,
            known_charge_micros="18446744073709551615",
        )
        copied = remap(validate(nodes, BASE, POLICY, GRANT), BASE, TARGET)
        self.assertEqual(
            fields(next(n for n in copied if n["key"] == TARGET))["available"], "-100"
        )
        self.assertIn(
            "18446744073709551615",
            str([fields(n) for n in copied if n["type"] == "hash"]),
        )

    def test_zero_amount_unknown_orphan_is_not_ignored(self):
        nodes = assets()
        nodes.append(
            node(
                BASE + ":reservation:" + "5" * 64,
                {"policy": POLICY, "amount": "0", "state": "unknown"},
            )
        )
        with self.assertRaisesRegex(RuntimeError, "index_closure"):
            validate(nodes, BASE, POLICY, GRANT)

    def test_ttl_policy_pending_and_occupancy_fail_closed(self):
        for mutation, error in [
            (lambda n: n[0].update(pttl=2000), "TTL"),
            (lambda n: change(n, BASE, policy="wrong"), "authority"),
            (lambda n: change(n, BASE, occupied="201", available="769"), "occupied"),
            (
                lambda n: next(x for x in n if x["type"] == "zset")["zset"].clear(),
                "pending",
            ),
        ]:
            with self.subTest(error=error):
                nodes = assets()
                mutation(nodes)
                with self.assertRaisesRegex(RuntimeError, error):
                    validate(nodes, BASE, POLICY, GRANT)

    def test_binary_fields_and_source_epoch_addresses(self):
        nodes = assets()
        next(n for n in nodes if n["key"] == BASE)["hash"].append(
            [b"opaque".hex(), b"\x00\xff".hex()]
        )
        moved = remap(nodes, BASE, TARGET)
        self.assertIn(
            [b"opaque".hex(), b"\x00\xff".hex()],
            next(n for n in moved if n["key"] == TARGET)["hash"],
        )
        self.assertNotEqual(address("w", "e1", "b", "p"), address("w", "e2", "b", "p"))
        self.assertNotEqual(
            namespace_prefixes("x:", "w", "e1"), namespace_prefixes("x:", "w", "e2")
        )

    def test_plan_digest_uses_existing_coordinator_encoding(self):
        plan = {"workspace": "恢复"}
        self.assertNotEqual(plan_digest(plan), digest(plan))
        self.assertEqual(
            owner.checked_plan({"plan": plan, "plan_sha256": plan_digest(plan)}), plan
        )
        with self.assertRaisesRegex(RuntimeError, "digest_mismatch"):
            owner.checked_plan({"plan": plan, "plan_sha256": digest(plan)})


class FakeRedis:
    prefix = "synthetic:"

    def __init__(self):
        self.config = {"username": "owner"}
        self.calls = []
        self.saved = {}
        self.effect = "restored"
        self.corrupt = False

    def command(self, *args):
        return ["1700000000", "0"] if args[0] == "TIME" else "owner"

    def scan(self, prefix):
        return []

    def snapshot(self, base):
        return self.saved.get(base, [])

    def public_binding(self):
        return {"prefix": self.prefix}

    def eval(self, name, payload):
        self.calls.append(payload)
        if payload.get("verify_only"):
            return {"outcome": "verified", "binding": payload["binding"]}
        if self.effect == "restored":
            base = next(
                n["key"]
                for n in payload["nodes"]
                if len(n["key"].rsplit(":", 1)[-1]) == 64
                and ":reservation:" not in n["key"]
            )
            self.saved[base] = [] if self.corrupt else payload["nodes"]
        return {"outcome": self.effect, "binding": payload["binding"]}


class OwnerTests(unittest.TestCase):
    def setUp(self):
        self.plan = {
            "workspace": "w",
            "old_epoch": "old",
            "next_epoch": "next",
            "recovery_id": "r",
            "checkpoint_inventory_sha256": "checkpoint",
            "epoch_inputs": {"x": "恢复"},
        }
        self.prepared = {"plan": self.plan, "plan_sha256": plan_digest(self.plan)}
        self.witness = {
            "budget": {
                "definition": {"budget_id": "b", "maximum": 5000},
                "period_id": "p",
                "expires_at_unix_ms": 1800000000000,
            }
        }
        self.source = {
            "state_sha256": "latest",
            "accounts": [
                {
                    "witness": self.witness,
                    "base": BASE,
                    "nodes": assets(),
                    "policy": POLICY,
                    "financial_origin": GRANT,
                }
            ],
        }
        self.redis = FakeRedis()

    def run_owner(self, periods=None, capture=None):
        with (
            patch.object(owner, "target_guard"),
            patch.object(
                owner, "capture", side_effect=capture or [self.source, self.source]
            ),
            patch.object(owner, "periods", return_value=periods or [self.witness]),
        ):
            return owner.rebuild(
                None,
                None,
                self.redis,
                self.redis,
                self.prepared,
                {"state_sha256": "latest"},
                {},
            )

    def test_latest_withdrawn_assets_and_plan_bound_receipt(self):
        result = self.run_owner()
        self.assertTrue(result["complete"])
        self.assertEqual(result["plan_sha256"], plan_digest(self.plan))
        account = next(iter(self.redis.saved.values()))
        self.assertEqual(
            fields(
                next(
                    n
                    for n in account
                    if ":reservation:" not in n["key"] and n["type"] == "hash"
                )
            )["spent"],
            "30",
        )
        self.assertTrue(self.redis.calls[0]["verify_only"])

    def test_later_policy_mismatch_has_no_redis_writes(self):
        self.source["accounts"].append(
            dict(self.source["accounts"][0], witness={"wrong": True})
        )
        with self.assertRaisesRegex(RuntimeError, "policy_or_period"):
            self.run_owner(periods=[self.witness, self.witness])
        self.assertTrue(all(c.get("verify_only") for c in self.redis.calls))

    def test_unconfirmed_or_corrupt_readback_cannot_issue_receipt(self):
        for effect, corrupt, error in [
            ("unavailable", False, "unconfirmed"),
            ("restored", True, "readback_mismatch"),
        ]:
            with self.subTest(effect=effect, corrupt=corrupt):
                self.redis = FakeRedis()
                self.redis.effect = effect
                self.redis.corrupt = corrupt
                with self.assertRaisesRegex(RuntimeError, error):
                    self.run_owner()

    def test_source_drift_after_effect_has_no_receipt(self):
        with self.assertRaisesRegex(RuntimeError, "source_changed"):
            self.run_owner(
                capture=[self.source, dict(self.source, state_sha256="drift")]
            )

    def test_prior_checkpoint_cannot_roll_back_latest_spend(self):
        self.source["state_sha256"] = "new-spend"
        with self.assertRaisesRegex(RuntimeError, "source_changed"):
            self.run_owner()
        self.assertFalse(self.redis.calls)

    def test_ready_or_changed_target_stops_before_effect(self):
        for error in ("target_not_never_ready", "prepared_target_inventory_changed"):
            with (
                patch.object(owner, "target_guard", side_effect=RuntimeError(error)),
                self.assertRaisesRegex(RuntimeError, error),
            ):
                owner.rebuild(None, None, None, self.redis, self.prepared, {}, {})
        self.assertFalse(self.redis.calls)

    def test_two_periods_archive_old_unknown_without_new_credit(self):
        old = deepcopy(self.source["accounts"][0])
        old["witness"]["budget"].update(
            period_id="p1", budget_epoch=1, expires_at_unix_ms=1600000000000
        )
        old["witness"]["budget"]["definition"]["maximum"] = 2500
        old["witness"]["definition_owner_operation_id"] = "original-old-policy-owner"
        self.source["accounts"][0]["witness"]["budget"].update(
            period_id="p2", budget_epoch=2
        )
        self.source["historical_accounts"] = [old]
        result = self.run_owner()
        self.assertEqual(len(result["actual_accounts"]), 2)
        current, historical = result["actual_accounts"]
        self.assertFalse(current["historical_financial_archive"])
        self.assertTrue(historical["historical_financial_archive"])
        self.assertIn("recovery:financial:", historical["target_base"])
        self.assertEqual(historical["original_expires_at_unix_ms"], 1600000000000)
        for item in (current, historical):
            state = self.redis.saved[item["target_base"]]
            self.assertEqual(
                fields(next(n for n in state if n["key"] == item["target_base"]))[
                    "spent"
                ],
                "30",
            )
            self.assertIn(
                "unknown",
                [fields(n).get("state") for n in state if n["type"] == "hash"],
            )
        self.assertEqual(
            len([k for k in self.redis.saved if k.startswith("synthetic:quota:")]), 1
        )


class LineageTests(unittest.TestCase):
    def setUp(self):
        self.grant = {
            "redis_target": "rediss://original:1234/0",
            "redis_prefix": "original:",
            "control_epoch": "e1",
            "budget_id": "b",
            "period_id": "p",
        }
        self.origin = {
            "endpoint": self.grant["redis_target"],
            "prefix": self.grant["redis_prefix"],
        }
        self.destination = {"endpoint": "rediss://current:1234/0", "prefix": "current:"}
        self.base1 = "original:quota:" + address("w", "e1", "b", "p")
        self.base2 = "current:quota:" + address("w", "e2", "b", "p")
        self.redis = FakeRedis()
        self.redis.config["endpoint"] = self.destination["endpoint"]
        self.redis.prefix = self.destination["prefix"]
        self.marker = "current:recovery:actual-marker"
        self.redis.command = Mock(
            side_effect=lambda *args: {
                "TYPE": "string",
                "PTTL": -1,
                "GET": "actual-binding",
            }[args[0]]
        )
        self.mapping = {
            "source": self.origin,
            "target": self.destination,
            "source_base": self.base1,
            "target_base": self.base2,
            "grant_digest": GRANT["digest"],
            "policy": POLICY,
            "marker": self.marker,
            "binding": "actual-binding",
            "evidence_sha256": "raw-file-sha",
        }

    def test_changed_endpoint_prefix_requires_prior_mapping_and_actual_marker(self):
        with self.assertRaisesRegex(RuntimeError, "mapping_unproven"):
            lineage.prove_address(
                self.redis, "w", self.grant, GRANT["digest"], POLICY, self.base2, []
            )
        self.assertEqual(
            lineage.prove_address(
                self.redis,
                "w",
                self.grant,
                GRANT["digest"],
                POLICY,
                self.base2,
                [self.mapping],
            ),
            ["raw-file-sha"],
        )
        self.redis.command = Mock(return_value="missing")
        with self.assertRaisesRegex(RuntimeError, "marker_missing"):
            lineage.prove_address(
                self.redis,
                "w",
                self.grant,
                GRANT["digest"],
                POLICY,
                self.base2,
                [self.mapping],
            )

    def test_multiple_hops_and_historical_archive_keep_original_authority(self):
        third = {"endpoint": "rediss://third:1234/0", "prefix": "third:"}
        base3 = owner.archive_base("third:", "w", "e3", "b", "p")
        hop = dict(
            self.mapping,
            source=self.destination,
            target=third,
            source_base=self.base2,
            target_base=base3,
            evidence_sha256="second-raw-file-sha",
        )
        self.redis.config["endpoint"] = third["endpoint"]
        self.redis.prefix = third["prefix"]
        self.assertEqual(
            lineage.prove_address(
                self.redis,
                "w",
                self.grant,
                GRANT["digest"],
                POLICY,
                base3,
                [hop, self.mapping],
            ),
            ["raw-file-sha", "second-raw-file-sha"],
        )
        for bad in (
            dict(hop, grant_digest="other"),
            dict(hop, policy="other"),
            dict(hop, source_base="wrong"),
        ):
            with self.assertRaisesRegex(RuntimeError, "mapping_unproven"):
                lineage.prove_address(
                    self.redis,
                    "w",
                    self.grant,
                    GRANT["digest"],
                    POLICY,
                    base3,
                    [self.mapping, bad],
                )

    def test_original_receipt_bytes_are_pinned_by_actual_ready_record(self):
        import hashlib

        plan = {"workspace": "w", "next_epoch": "e2"}
        account = {
            "source_base": self.base1,
            "target_base": self.base2,
            "financial_origin_grant_digest": GRANT["digest"],
            "policy_digest": POLICY,
            "recovery_marker": self.marker,
            "recovery_binding": "actual-binding",
        }
        receipt = {
            "owner": "redis_namespace_rebuilt",
            "complete": True,
            "workspace": "w",
            "recovery_id": "r",
            "next_epoch": "e2",
            "plan_sha256": plan_digest(plan),
            "source_redis": self.origin,
            "target_redis": self.destination,
            "actual_accounts": [account],
        }
        raw = json.dumps(receipt, indent=2).encode()
        saved = {
            "receipt": plan,
            "readiness": {
                "plan_sha256": plan_digest(plan),
                "redis_namespace_rebuilt": {
                    "evidence_sha256": hashlib.sha256(raw).hexdigest()
                },
            },
        }
        with patch.object(lineage, "entry", return_value=saved):
            mappings = lineage.previous_mappings(None, "w", [raw])
            self.assertEqual(mappings[0]["target_base"], self.base2)
            with self.assertRaisesRegex(RuntimeError, "not_ready_bound"):
                lineage.previous_mappings(None, "w", [json.dumps(receipt).encode()])
            saved["readiness"] = None
            with self.assertRaisesRegex(RuntimeError, "not_ready_bound"):
                lineage.previous_mappings(None, "w", [raw])


class GuardTests(unittest.TestCase):
    def setUp(self):
        self.cut = {
            "system_identifier": "system",
            "database_oid": "42",
            "database": "db",
        }
        self.db = Mock(schema="control", workspace="w")
        self.db.require_drained.return_value = self.cut
        self.plan = {
            "schema": "control",
            "workspace": "w",
            "target": self.cut,
            "source": self.cut,
            "old_epoch": "old",
            "next_epoch": "next",
            "recovery_id": "r",
            "prepared_target_sha256": "inventory",
            "isolated_watermarks": [],
            "backup_source": self.cut,
            "archive_sha256": "archive",
            "manifest_sha256": "manifest",
            "checkpoint_inventory_sha256": "checkpoint",
        }

    def test_actual_target_readiness_journal_and_inventory(self):
        saved = {"receipt": self.plan, "readiness": None}
        state = {"epoch": "next", "recovery_id": "r", "ready": False}
        with (
            patch.object(owner, "entry", return_value=saved),
            patch.object(owner, "workspace_state", return_value=state),
            patch.object(owner, "prepared_target_digest", return_value="inventory"),
        ):
            owner.target_guard(self.db, self.plan)
            saved["readiness"] = {"previously": "ready"}
            with self.assertRaisesRegex(RuntimeError, "never_ready"):
                owner.target_guard(self.db, self.plan)
            saved["readiness"] = None
            state["ready"] = True
            with self.assertRaisesRegex(RuntimeError, "gate_changed"):
                owner.target_guard(self.db, self.plan)
            state["ready"] = False
            with (
                patch.object(owner, "prepared_target_digest", return_value="changed"),
                self.assertRaisesRegex(RuntimeError, "inventory_changed"),
            ):
                owner.target_guard(self.db, self.plan)

    def test_actual_withdrawn_capture_requires_bound_drain_and_source_journal(self):
        prepared = {"plan": self.plan, "plan_sha256": plan_digest(self.plan)}
        drain = {
            "owner": "old_writers_and_responses_drained",
            "complete": True,
            "plan_sha256": plan_digest(self.plan),
            "old_epoch": "old",
            "workspace": "w",
            "next_epoch": "next",
            "database_cut": self.cut,
            "isolated_watermarks_sha256": plan_digest([]),
        }
        keys = (
            "recovery_id",
            "workspace",
            "schema",
            "old_epoch",
            "source",
            "target",
            "backup_source",
            "manifest_sha256",
            "archive_sha256",
        )
        saved = {
            "binding": {key: self.plan[key] for key in keys},
            "receipt": {"next_epoch": "next", "isolated_watermarks": []},
        }
        with (
            patch.object(
                owner,
                "source_scope",
                return_value=(self.cut, {"ready": False}, ["old"]),
            ),
            patch.object(owner, "entry", return_value=saved),
            patch.object(owner, "watermarks", return_value=[]),
        ):
            for key, value in [
                ("workspace", "wrong"),
                ("next_epoch", "wrong"),
                ("database_cut", dict(self.cut, database_oid="wrong")),
                ("isolated_watermarks_sha256", "wrong"),
            ]:
                with (
                    self.subTest(key=key),
                    self.assertRaisesRegex(RuntimeError, "drain_receipt_required"),
                ):
                    owner.capture(
                        self.db,
                        None,
                        "w",
                        "old",
                        phase="withdrawn",
                        prepared=prepared,
                        drain_receipt=dict(drain, **{key: value}),
                    )
            saved["receipt"]["next_epoch"] = "wrong"
            with self.assertRaisesRegex(RuntimeError, "fence_binding"):
                owner.capture(
                    self.db,
                    None,
                    "w",
                    "old",
                    phase="withdrawn",
                    prepared=prepared,
                    drain_receipt=drain,
                )

    def test_capture_checks_original_claim_and_policy_coordinates(self):
        definition = {"budget_id": "b", "maximum": 5000}
        budget = {
            "definition": definition,
            "budget_epoch": 7,
            "period_id": "p",
            "expires_at_unix_ms": 1800000000000,
        }
        witness = {
            "budget": budget,
            "definition_digest": "sha256:" + digest(definition),
            "definition_owner_operation_id": "completed-apply",
        }
        grant = {
            "grant_id": "original-issuer-grant",
            "workspace_id": "w",
            "control_epoch": "old",
            "budget_id": "b",
            "definition_digest": witness["definition_digest"],
            "definition_owner_operation_id": "completed-apply",
            "period_id": "p",
            "budget_epoch": 7,
            "expires_at_unix_ms": 1800000000000,
            "opening_micros": 1000,
            "redis_target": "rediss://fixture:1234",
            "redis_prefix": "synthetic:",
        }
        for mutation, claimed, error in [
            ({}, True, None),
            ({}, False, "claim_missing"),
            ({"period_id": "different"}, True, "coordinates_mismatch"),
            ({"definition_digest": "wrong"}, True, "coordinates_mismatch"),
            ({"opening_micros": 5000}, True, "not_conserved"),
        ]:
            with self.subTest(mutation=mutation, claimed=claimed):
                original = dict(grant, **mutation)
                gd = "sha256:" + digest(original)
                actual_base = "synthetic:quota:" + address("w", "old", "b", "p")
                nodes = assets()
                for n in nodes:
                    if n["type"] == "hash" and fields(n).get("policy"):
                        change(nodes, n["key"], policy="sha256:" + digest(budget))
                change(nodes, BASE, grant_digest=gd)
                redis = FakeRedis()
                redis.config["endpoint"] = grant["redis_target"]
                redis.saved[actual_base] = remap(nodes, BASE, actual_base)
                state = {"ready": True, "epoch": "old"}
                with (
                    patch.object(
                        owner, "source_scope", return_value=(self.cut, state, ["old"])
                    ),
                    patch.object(owner, "workspace_state", return_value=state),
                    patch.object(owner, "periods", return_value=[witness]),
                    patch.object(owner, "historical_periods", return_value=[]),
                    patch.object(
                        owner,
                        "rows",
                        side_effect=[
                            [{"freeze_id": "actual-freeze"}],
                            [
                                {
                                    "grant_json": json.dumps(original),
                                    "grant_digest": gd,
                                    "claimed": claimed,
                                }
                            ],
                        ],
                    ),
                ):
                    if error:
                        with self.assertRaisesRegex(RuntimeError, error):
                            owner.capture(
                                self.db, redis, "w", "old", phase="checkpoint"
                            )
                    else:
                        captured = owner.capture(
                            self.db, redis, "w", "old", phase="checkpoint"
                        )
                        self.assertEqual(
                            captured["accounts"][0]["financial_origin"][
                                "opening_micros"
                            ],
                            1000,
                        )
                        self.assertEqual(captured["freeze_id"], "actual-freeze")


class TransportTests(unittest.TestCase):
    def test_password_never_in_argv_and_commands_have_private_timing_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            password = root / "password"
            password.write_text("private-password")
            password.chmod(0o600)
            binary = root / "redis-cli"
            binary.write_bytes(b"pinned-test-binary")
            import hashlib

            config = {
                "endpoint": "rediss://localhost:1234",
                "prefix": "synthetic:",
                "username": "owner",
                "password_file": str(password),
                "ca_file": str(root / "ca"),
                "redis_cli": str(binary),
                "redis_cli_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
            }
            client = RedisClient(config, root / "commands")
            with patch(
                "management_pg_recovery.redis_transport.subprocess.run",
                return_value=subprocess.CompletedProcess([], 0, b'"PONG"', b""),
            ) as run:
                self.assertEqual(client.command("PING"), "PONG")
                self.assertNotIn("private-password", str(run.call_args.args))
                self.assertEqual(
                    run.call_args.kwargs["env"]["REDISCLI_AUTH"], "private-password"
                )
            receipt = json.loads((root / "commands/000001.json").read_text())
            self.assertGreaterEqual(receipt["finished_at_ns"], receipt["started_at_ns"])
            self.assertEqual(receipt["command"], ["PING"])
            self.assertNotIn("private-password", json.dumps(receipt))
            self.assertEqual(
                (root / "commands/000001.json").stat().st_mode & 0o777, 0o600
            )
            with (
                patch(
                    "management_pg_recovery.redis_transport.subprocess.run",
                    side_effect=subprocess.TimeoutExpired(["redis-cli"], 1),
                ),
                self.assertRaisesRegex(RuntimeError, "outcome_unavailable"),
            ):
                client.command("PING")
            self.assertIsNone(
                json.loads((root / "commands/000002.json").read_text())["returncode"]
            )


class NativePeriodSelectionTests(unittest.TestCase):
    def test_native_pg_latest_period_and_old_definition_history(self):
        pg_bin = os.environ.get("HIROUTE_TEST_PG_BIN_DIR")
        if not pg_bin:
            self.skipTest(
                "set HIROUTE_TEST_PG_BIN_DIR for new isolated PG query fixture"
            )
        from management_pg_recovery.isolated import new_cluster

        owned = None
        try:
            with (
                tempfile.TemporaryDirectory(
                    prefix="redis-period-selection-", dir="/tmp"
                ) as run,
                new_cluster(Path(pg_bin), Path(run)) as cluster,
            ):
                owned = cluster.root
                query = lambda sql: cluster.query("postgres", sql)
                db = Mock(schema="control")
                db.query.side_effect = query
                definition = {
                    "budget_id": "b",
                    "revision": 2,
                    "display_name": "current",
                    "policy": {
                        "currency": "USD",
                        "amount_micros": 5000,
                        "renewal": None,
                    },
                }
                gd = "sha256:" + digest(definition)
                query(
                    "CREATE SCHEMA control; "
                    "CREATE TABLE control.operations(workspace_id text,operation_id text,state text,finalization_pending boolean); "
                    "CREATE TABLE control.key_budget_definitions(workspace_id text,budget_id text,definition_json text,definition_digest text,owner_operation_id text); "
                    "CREATE TABLE control.gateway_budget_periods(workspace_id text,control_epoch text,budget_id text,definition_digest text,budget_epoch numeric,period_id text,expires_at_ms bigint); "
                    "INSERT INTO control.operations VALUES('w','new-owner','succeeded',false); "
                    "INSERT INTO control.key_budget_definitions VALUES('w','b',"
                    + owner.literal(json.dumps(definition))
                    + ","
                    + owner.literal(gd)
                    + ",'new-owner'); "
                    "INSERT INTO control.gateway_budget_periods VALUES('w','e1','b','sha256:old-policy',1,'p1',1),('w','e1','b',"
                    + owner.literal(gd)
                    + ",2,'p2',1800000000000)"
                )
                current = owner.periods(db, "w", "e1")
                self.assertEqual([w["budget"]["period_id"] for w in current], ["p2"])
                history = owner.historical_periods(db, "w", "e1")
                self.assertEqual([p["period_id"] for p in history], ["p1"])
                self.assertEqual(history[0]["definition_digest"], "sha256:old-policy")
                query("DELETE FROM control.key_budget_definitions")
                self.assertEqual(owner.periods(db, "w", "e1"), [])
                self.assertEqual(
                    [p["period_id"] for p in owner.historical_periods(db, "w", "e1")],
                    ["p1", "p2"],
                )
        finally:
            if owned is not None:
                self.assertFalse(
                    (owned / "data/postmaster.pid").exists(), "owned PG still running"
                )
                shutil.rmtree(owned)


class NativeAdapter(RedisClient):
    """Production scripts/snapshot logic over the suite-owned Unix socket only."""

    def __init__(self, wire, prefix="synthetic:"):
        self.wire = wire
        self.prefix = prefix
        self.config = {
            "endpoint": "synthetic-socket-only",
            "prefix": prefix,
            "username": "default",
            "redis_cli_sha256": "0" * 64,
        }

    def command(self, *args, payload=None):
        return self.wire.command(
            *args, *([] if payload is None else [payload.decode()])
        )


class NativeRedisTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        server = os.environ.get("HIROUTE_TEST_REDIS_SERVER")
        if not server:
            raise unittest.SkipTest(
                "set HIROUTE_TEST_REDIS_SERVER for native isolated Redis"
            )
        spec = importlib.util.spec_from_file_location(
            "quota_fixture", ROOT / "scripts/test-quota-provision.py"
        )
        fixture = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fixture)
        cls.directory = tempfile.TemporaryDirectory(
            prefix="redis-recovery-", dir="/tmp"
        )
        root = Path(cls.directory.name)
        cls.sock = root / "redis.sock"
        cls.log = (root / "server.log").open("wb")
        cls.process = subprocess.Popen(
            [
                server,
                "--port",
                "0",
                "--unixsocket",
                str(cls.sock),
                "--unixsocketperm",
                "700",
                "--save",
                "",
                "--appendonly",
                "no",
                "--dir",
                str(root),
            ],
            stdout=cls.log,
            stderr=subprocess.STDOUT,
        )
        cls.redis = fixture.Redis(cls.sock)
        for _ in range(100):
            try:
                if cls.redis.command("PING") == "PONG":
                    break
            except OSError:
                time.sleep(0.02)
        else:
            cls.tearDownClass()
            raise RuntimeError("isolated Redis unavailable")
        cls.restore = (MODULE / "redis_restore.lua").read_text()
        cls.capture = (MODULE / "redis_capture.lua").read_text()

    @classmethod
    def tearDownClass(cls):
        if cls.process.poll() is None:
            cls.process.terminate()
            cls.process.wait(timeout=5)
        cls.log.close()
        cls.directory.cleanup()

    def setUp(self):
        # Only this suite's isolated socket, never an existing instance.
        self.redis.command("FLUSHDB")
        self.payload = {
            "marker": "synthetic:recovery:test",
            "binding": "f" * 64,
            "nodes": remap(assets(), BASE, TARGET),
        }

    def restore_effect(self, payload=None):
        return json.loads(
            self.redis.command(
                "EVAL", self.restore, 0, json.dumps(payload or self.payload)
            )
        )

    def snapshot(self):
        return normalized(
            json.loads(
                self.redis.command(
                    "EVAL",
                    self.capture,
                    0,
                    json.dumps([n["key"] for n in self.payload["nodes"]]),
                )
            )
        )

    def test_native_restore_exact_idempotent_and_no_ttl(self):
        self.assertEqual(
            self.restore_effect(dict(self.payload, verify_only=True))["outcome"],
            "verified",
        )
        self.assertEqual(self.redis.command("EXISTS", TARGET), 0)
        self.assertEqual(self.restore_effect()["outcome"], "restored")
        self.assertEqual(self.snapshot(), self.payload["nodes"])
        self.assertEqual(self.restore_effect()["outcome"], "existing")
        self.assertEqual(self.snapshot(), self.payload["nodes"])
        self.assertEqual(self.redis.command("PTTL", self.payload["marker"]), -1)

    def test_native_conflict_never_overwrites(self):
        self.redis.command("HSET", TARGET, "spent", "900")
        with self.assertRaisesRegex(RuntimeError, "conflict"):
            self.restore_effect()
        self.assertEqual(self.redis.hash(TARGET), {"spent": "900"})
        self.assertEqual(self.redis.command("EXISTS", self.payload["marker"]), 0)

    def test_native_decode_all_before_first_write(self):
        broken = deepcopy(self.payload)
        broken["nodes"][-1]["set"] = ["not-hex"]
        with self.assertRaises(RuntimeError):
            self.restore_effect(broken)
        self.assertEqual(self.redis.command("DBSIZE"), 0)

    def test_native_resume_partial_never_ready_missing_keys(self):
        first = deepcopy(self.payload)
        first["nodes"] = first["nodes"][:1]
        self.restore_effect(first)
        self.assertEqual(self.restore_effect()["outcome"], "restored")
        self.assertEqual(self.snapshot(), self.payload["nodes"])
        with self.assertRaisesRegex(RuntimeError, "marker conflict"):
            self.restore_effect(dict(self.payload, binding="e" * 64))

    def test_native_two_periods_old_policy_unknown_archive_and_repeated_restore(self):
        import hashlib

        adapter = NativeAdapter(self.redis)
        old_expiry = int(time.time() * 1000) + 2500
        new_expiry = old_expiry + 600000
        grants, witnesses = [], []
        provision = (
            ROOT / "crates/daemon/src/quota_provision/provision.lua"
        ).read_text()
        execution = (
            (ROOT / "crates/gateway/src/key_spending/redis.rs")
            .read_text()
            .split('r#"', 1)[1]
            .rsplit('"#', 1)[0]
        )
        db = Mock(schema="control")
        for version, expiry in [(1, old_expiry), (2, new_expiry)]:
            definition = {
                "budget_id": "b",
                "revision": version,
                "display_name": f"policy-{version}",
                "policy": {
                    "currency": "USD",
                    "amount_micros": 2500 * version,
                    "renewal": None,
                },
            }
            budget = {
                "definition": definition,
                "budget_epoch": version,
                "period_id": f"p{version}",
                "expires_at_unix_ms": expiry,
            }
            witness = {
                "budget": budget,
                "definition_digest": "sha256:" + digest(definition),
                "definition_owner_operation_id": f"original-owner-{version}",
            }
            grant = {
                "grant_id": f"original-grant-{version}",
                "workspace_id": "w",
                "control_epoch": "e1",
                "budget_id": "b",
                "definition_digest": witness["definition_digest"],
                "definition_owner_operation_id": witness[
                    "definition_owner_operation_id"
                ],
                "period_id": budget["period_id"],
                "budget_epoch": version,
                "expires_at_unix_ms": expiry,
                "opening_micros": 1000,
                "redis_target": adapter.config["endpoint"],
                "redis_prefix": adapter.prefix,
            }
            gd, policy = "sha256:" + digest(grant), "sha256:" + digest(budget)
            base = (
                adapter.prefix + "quota:" + address("w", "e1", "b", budget["period_id"])
            )
            self.assertEqual(
                self.redis.command(
                    "EVAL",
                    provision,
                    3,
                    base,
                    base + ":pending",
                    base + ":reservations",
                    "synthetic-grant",
                    policy,
                    1000,
                    expiry,
                    1,
                    gd,
                ),
                1,
            )

            def execute(
                token,
                action,
                amount=0,
                charge=0,
                *,
                base=base,
                policy=policy,
                expiry=expiry,
            ):
                return self.redis.command(
                    "EVAL",
                    execution,
                    4,
                    base,
                    base + ":reservation:" + token * 64,
                    base + ":pending",
                    base + ":reservations",
                    "synthetic-op",
                    action,
                    policy,
                    amount,
                    "frozen-estimate",
                    "identity",
                    "synthetic-settlement",
                    charge,
                    30000,
                    expiry,
                    1,
                    "synthetic-request",
                )

            self.assertEqual(execute("1", "reserve", 150), 1)
            self.assertEqual(execute("1", "sent"), 1)
            self.assertEqual(execute("1", "unknown"), 1)
            self.assertEqual(execute("2", "reserve", 30), 1)
            self.assertEqual(execute("2", "sent"), 1)
            self.assertEqual(execute("2", "usage", charge=30), 1)
            grants.append(grant)
            witnesses.append(witness)
        # Let P1 really expire; neither the ledger nor the period metadata is edited.
        while int(time.time() * 1000) <= old_expiry:
            time.sleep(0.01)
        historical = {
            "budget_id": "b",
            "definition_digest": witnesses[0]["definition_digest"],
            "budget_epoch": 1,
            "period_id": "p1",
            "expires_at_unix_ms": old_expiry,
        }

        def capture(version, epoch, mappings):
            grant = grants[version - 1]
            stored = {
                "schema": "hiroute.operation-input/v1",
                "control": {
                    "compute_management_mutation": {
                        "schema": "hiroute.compute-management-mutation/v6",
                        "budgets": {
                            "definitions_after": [
                                witnesses[version - 1]["budget"]["definition"]
                            ]
                        },
                    }
                },
            }
            returned = [
                [
                    {
                        "grant_json": json.dumps(grant),
                        "grant_digest": "sha256:" + digest(grant),
                        "claimed": True,
                    }
                ]
            ]
            if version == 1:
                returned.append(
                    [
                        {
                            "plan_json": json.dumps(stored),
                            "state": "succeeded",
                            "finalization_pending": False,
                        }
                    ]
                )
            with patch.object(owner, "rows", side_effect=returned):
                return owner.capture_account(
                    db,
                    adapter,
                    "w",
                    epoch,
                    ["e1", epoch],
                    historical if version == 1 else witnesses[1],
                    mappings,
                    historical=version == 1,
                )

        first = {
            "state_sha256": "synthetic-first-withdrawn",
            "accounts": [capture(2, "e1", [])],
            "historical_accounts": [capture(1, "e1", [])],
        }
        plan = {
            "workspace": "w",
            "old_epoch": "e1",
            "next_epoch": "e2",
            "recovery_id": "r1",
            "checkpoint_inventory_sha256": "synthetic-checkpoint",
            "epoch_inputs": {},
        }

        def rebuild(source, plan):
            with (
                patch.object(owner, "target_guard"),
                patch.object(owner, "capture", return_value=source),
                patch.object(owner, "periods", return_value=[witnesses[1]]),
            ):
                return owner.rebuild(
                    db,
                    db,
                    adapter,
                    adapter,
                    {"plan": plan, "plan_sha256": plan_digest(plan)},
                    source,
                    {},
                )

        receipt = rebuild(first, plan)
        current, archive = receipt["actual_accounts"]
        self.assertTrue(archive["historical_financial_archive"])
        self.assertEqual(archive["original_expires_at_unix_ms"], old_expiry)
        self.assertEqual(self.redis.hash(archive["target_base"])["occupied"], "150")
        self.assertEqual(self.redis.hash(current["target_base"])["available"], "820")
        self.assertEqual(
            self.redis.command(
                "EXISTS", "synthetic:quota:" + address("w", "e2", "b", "p1")
            ),
            0,
        )
        raw = json.dumps(receipt, indent=2).encode()
        saved = {
            "receipt": plan,
            "readiness": {
                "plan_sha256": plan_digest(plan),
                "redis_namespace_rebuilt": {
                    "evidence_sha256": hashlib.sha256(raw).hexdigest()
                },
            },
        }
        with patch.object(lineage, "entry", return_value=saved):
            mappings = lineage.previous_mappings(db, "w", [raw])
        second = {
            "state_sha256": "synthetic-second-withdrawn",
            "accounts": [capture(2, "e2", mappings)],
            "historical_accounts": [capture(1, "e2", mappings)],
        }
        with self.assertRaisesRegex(RuntimeError, "mapping_unproven"):
            capture(2, "e2", [])
        plan2 = dict(plan, old_epoch="e2", next_epoch="e3", recovery_id="r2")
        receipt2 = rebuild(second, plan2)
        for account in receipt2["actual_accounts"]:
            actual = self.redis.hash(account["target_base"])
            self.assertEqual(
                (actual["available"], actual["occupied"], actual["spent"]),
                ("820", "150", "30"),
            )
            self.assertEqual(
                account["prior_owner_chain"], [hashlib.sha256(raw).hexdigest()]
            )
            self.assertEqual(self.redis.command("PTTL", account["target_base"]), -1)
        self.assertEqual(grants[0]["control_epoch"], "e1")
        # Reusing the original checkpoint can omit r1's intermediate PG journal.
        # r2's ready-pinned raw file still pins r1's exact verified raw file hash.
        raw2 = json.dumps(receipt2, indent=2).encode()
        saved2 = {
            "receipt": plan2,
            "readiness": {
                "plan_sha256": plan_digest(plan2),
                "redis_namespace_rebuilt": {
                    "evidence_sha256": hashlib.sha256(raw2).hexdigest()
                },
            },
        }
        with patch.object(
            lineage,
            "entry",
            side_effect=lambda db, side, rid: saved2 if rid == "r2" else None,
        ):
            mappings2 = lineage.previous_mappings(db, "w", [raw, raw2])
        third = {
            "state_sha256": "synthetic-third-withdrawn",
            "accounts": [capture(2, "e3", mappings2)],
            "historical_accounts": [capture(1, "e3", mappings2)],
        }
        receipt3 = rebuild(
            third, dict(plan, old_epoch="e3", next_epoch="e4", recovery_id="r3")
        )
        for account in receipt3["actual_accounts"]:
            self.assertEqual(
                account["prior_owner_chain"],
                [hashlib.sha256(raw).hexdigest(), hashlib.sha256(raw2).hexdigest()],
            )
            self.assertEqual(self.redis.hash(account["target_base"])["occupied"], "150")


if __name__ == "__main__":
    unittest.main()
