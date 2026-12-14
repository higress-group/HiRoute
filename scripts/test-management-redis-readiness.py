#!/usr/bin/env python3
"""Offline ready-fence regressions. Redis transport effects need their live fixture."""

import hashlib
import json
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path
from unittest.mock import Mock, patch

from management_pg_recovery import redis_ready, transition
from management_pg_recovery.redis_ledger import address, digest, namespace_prefixes


class ReadinessTests(unittest.TestCase):
    def setUp(self):
        self.plan = dict(workspace="w", next_epoch="new", recovery_id="r", schema="control",
                         checkpoint_inventory_sha256="checkpoint", epoch_inputs={"generation": 3})
        self.redis = Mock(prefix="synthetic:", config={"username": "operator"})
        self.redis.public_binding.return_value = {"endpoint": "rediss://target/0", "prefix": "synthetic:"}
        self.redis.scan.return_value = []
        self.base = "synthetic:quota:" + address("w", "new", "b", "p")
        self.nodes = [{"key": self.base, "type": "hash", "pttl": -1,
                       "hash": [["617661696c61626c65", "3130"]]}]
        self.redis.snapshot.return_value = self.nodes
        self.marker = "synthetic:recovery:" + digest(["w", "new", "r", self.base])
        self.receipt = dict(
            recovery_id="r", checkpoint_inventory_sha256="checkpoint",
            epoch_inputs_sha256=transition.digest(self.plan["epoch_inputs"]),
            source_state_sha256="a" * 64, target_redis=self.redis.public_binding(),
            new_transient_namespaces=namespace_prefixes("synthetic:", "w", "new"),
            actual_accounts=[dict(budget_id="b", period_id="p", historical_financial_archive=False,
                                  original_expires_at_unix_ms=123, target_base=self.base,
                                  recovery_marker=self.marker, target_state_sha256=digest(self.nodes))],
        )
        self.binding = digest(dict(plan_sha256=transition.digest(self.plan), source_state_sha256="a" * 64,
                                   target=self.base, nodes=self.nodes))
        self.receipt["actual_accounts"][0]["recovery_binding"] = self.binding
        self.redis.command.side_effect = lambda command, *args: {
            "ACL": "operator", "GET": self.binding, "PTTL": -1,
        }[command]
        self.periods = [dict(budget=dict(definition={"budget_id": "b"}, period_id="p", expires_at_unix_ms=123))]

    def verify(self):
        with (patch.object(redis_ready, "periods", return_value=self.periods),
              patch.object(redis_ready, "historical_periods", return_value=[]),
              patch.object(redis_ready, "verify_financial")):
            redis_ready.verify_ready(Mock(), self.redis, self.plan, self.receipt)

    def test_exact_rebuilt_namespace_is_accepted(self):
        self.verify()
        self.redis.snapshot.assert_called_once_with(self.base)

    def test_deleted_or_changed_financial_state_is_rejected(self):
        for nodes in ([], [dict(self.nodes[0], hash=[["617661696c61626c65", "3939"]])]):
            with self.subTest(nodes=nodes):
                self.redis.snapshot.return_value = nodes
                with self.assertRaisesRegex(RuntimeError, "readback_mismatch"):
                    self.verify()

    def test_deleted_or_expiring_marker_is_rejected(self):
        for command, value in (("GET", None), ("PTTL", 1000)):
            self.redis.command.side_effect = lambda cmd, *args: value if cmd == command else {
                "ACL": "operator", "GET": self.binding, "PTTL": -1,
            }[cmd]
            with self.subTest(command=command), self.assertRaisesRegex(RuntimeError, "readback_mismatch"):
                self.verify()

    def test_plan_inputs_source_digest_and_redis_binding_are_checked(self):
        for key, value in (("epoch_inputs_sha256", "wrong"), ("source_state_sha256", "wrong"),
                           ("target_redis", {}), ("recovery_id", "other")):
            original = deepcopy(self.receipt)
            self.receipt[key] = value
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, "receipt_binding_mismatch"):
                self.verify()
            self.receipt = original

    def test_changed_well_formed_source_digest_cannot_reuse_marker(self):
        self.receipt["source_state_sha256"] = "b" * 64
        with self.assertRaisesRegex(RuntimeError, "readback_mismatch"):
            self.verify()

    def test_missing_duplicate_and_wrong_periods_are_rejected(self):
        original = deepcopy(self.receipt["actual_accounts"])
        for accounts in ([], original * 2, [dict(original[0], period_id="other")]):
            self.receipt["actual_accounts"] = accounts
            with self.subTest(accounts=accounts), self.assertRaisesRegex(RuntimeError, "periods_differ"):
                self.verify()

    def test_foreign_transient_state_is_rejected(self):
        self.redis.scan.return_value = ["unexpected-session"]
        with self.assertRaisesRegex(RuntimeError, "namespace_changed"):
            self.verify()

    def test_missing_live_client_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "readback_required"):
            redis_ready.verify_ready(Mock(), None, self.plan, self.receipt)

    def test_release_checks_redis_before_opening_pg_fence(self):
        self.plan.update(checkpoint_watermarks=[], prepared_target_sha256="prepared")
        db = Mock()
        db.query.return_value = ""
        binding = dict(schema="control", workspace="w", recovery_id="r")
        evidence = {"redis_namespace_rebuilt": {"evidence_sha256": ""}}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "owners.json"
            raw = json.dumps(self.receipt).encode()
            path.with_name("redis_namespace_rebuilt.json").write_bytes(raw)
            evidence["redis_namespace_rebuilt"]["evidence_sha256"] = hashlib.sha256(raw).hexdigest()
            with (patch.object(transition, "entry", return_value=dict(binding=binding, receipt=self.plan, readiness=None)),
                  patch.object(transition, "read_owner_receipts", return_value=evidence),
                  patch.object(transition, "owner_evidence"),
                  patch.object(transition, "workspace_state", return_value=dict(epoch="new", recovery_id="r", ready=False)),
                  patch.object(transition, "watermarks", return_value=[]),
                  patch.object(transition, "prepared_target_digest", return_value="prepared"),
                  patch.object(redis_ready, "verify_ready", side_effect=RuntimeError("Redis_recovery_readback_mismatch")),
                  self.assertRaisesRegex(RuntimeError, "readback_mismatch")):
                transition.release_target(db, binding, {"next_epoch": "new"}, path, target_redis=self.redis)
        statements = [call.args[0] for call in db.query.call_args_list]
        self.assertFalse(any("recovery_ready=true" in sql for sql in statements))
        self.assertIn("ROLLBACK", statements)

    def test_replayed_ready_receipt_does_not_recheck_live_redis(self):
        db = Mock()
        db.query.return_value = ""
        binding = dict(schema="control", workspace="w", recovery_id="r")
        evidence = {"redis_namespace_rebuilt": {"evidence_sha256": ""}}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "owners.json"
            raw = json.dumps(self.receipt).encode()
            path.with_name("redis_namespace_rebuilt.json").write_bytes(raw)
            evidence["redis_namespace_rebuilt"]["evidence_sha256"] = hashlib.sha256(raw).hexdigest()
            with (patch.object(transition, "entry", return_value=dict(binding=binding, receipt=self.plan, readiness=evidence)),
                  patch.object(transition, "read_owner_receipts", return_value=evidence),
                  patch.object(transition, "owner_evidence"),
                  patch.object(transition, "workspace_state", return_value=dict(epoch="new", recovery_id="r", ready=True)),
                  patch.object(redis_ready, "verify_ready") as verify):
                result = transition.release_target(db, binding, {"next_epoch": "new"}, path)
            self.assertEqual(result["phase"], "sync_ready")
            verify.assert_not_called()


class FinancialReadinessTests(unittest.TestCase):
    def setUp(self):
        self.plan = dict(workspace="w", old_epoch="old", read_epochs=["old", "new"])
        self.budget = dict(definition={"budget_id": "b"}, period_id="p", budget_epoch=1, expires_at_unix_ms=123)
        self.grant = dict(workspace_id="w", control_epoch="old", budget_id="b", period_id="p", budget_epoch=1,
                          expires_at_unix_ms=123, opening_micros=10, definition_digest="definition",
                          definition_owner_operation_id="owner")
        self.witness = dict(budget=self.budget, definition_digest="definition", definition_owner_operation_id="owner")
        self.gd = "sha256:" + digest(self.grant)
        self.policy = "sha256:" + digest(self.budget)
        self.account = dict(financial_origin_grant_digest=self.gd, policy_digest=self.policy)
        self.values = dict(available="10", occupied="0", spent="0", policy=self.policy, grant_digest=self.gd)

    def verify(self, *, claimed=True):
        nodes = [dict(key="base", type="hash", pttl=-1,
                      hash=[[k.encode().hex(), v.encode().hex()] for k, v in self.values.items()])]
        with patch.object(redis_ready, "rows", return_value=[dict(grant_json=json.dumps(self.grant),
                                                                  grant_digest=self.gd, claimed=claimed)]):
            redis_ready.verify_financial(Mock(schema="control"), self.plan, self.witness, False,
                                         "base", nodes, self.account)

    def test_conserved_balance_uses_pg_claimed_opening(self):
        self.verify()

    def test_coherently_rehashed_receipt_cannot_increase_opening(self):
        self.values["available"] = "999"
        with self.assertRaisesRegex(RuntimeError, "opening_not_conserved"):
            self.verify()

    def test_unclaimed_pg_grant_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "formal_claim_missing"):
            self.verify(claimed=False)

    def test_period_and_policy_are_bound_to_pg(self):
        self.witness["budget"]["period_id"] = "another"
        with self.assertRaisesRegex(RuntimeError, "coordinates_mismatch"):
            self.verify()


if __name__ == "__main__":
    unittest.main()
