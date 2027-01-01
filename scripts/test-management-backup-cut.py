#!/usr/bin/env python3
"""Prepared offline state-machine regressions; production PG/TLS drills remain explicit."""
import importlib.util
import hashlib
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

from management_pg_recovery import inventory

spec = importlib.util.spec_from_file_location("backup_cut",Path(__file__).with_name("management-backup-cut.py"))
backup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(backup)

class DrainTests(unittest.TestCase):
    def setUp(self):
        self.schema_check=patch.object(backup,"require_single_gate")
        self.schema_check.start();self.addCleanup(self.schema_check.stop)

    def test_connection_counts_do_not_replace_a_registered_production_fleet(self):
        with patch.object(backup,"state",return_value={"freeze_id":"freeze-1234567890","registered_boots":0,"participants":[]}):
            with self.assertRaisesRegex(RuntimeError,"no registered production fleet"):
                backup.await_production_drain(object(),"freeze-1234567890",1)

    def test_disappeared_boot_stays_unconfirmed_without_explicit_drained_state(self):
        value={"freeze_id":"freeze-1234567890","registered_boots":1,"participants":[{"boot_id":"old","backend_pid":123,"drained":False}]}
        with patch.object(backup,"state",return_value=value),patch.object(backup.time,"monotonic",side_effect=[0,2]):
            with self.assertRaisesRegex(RuntimeError,"remain unconfirmed"):
                backup.await_production_drain(object(),"freeze-1234567890",1)

    def test_new_registration_is_rechecked_after_t16_exclusive_ownership(self):
        before={"freeze_id":"freeze-1234567890","registered_boots":1,"participants":[]}
        after={**before,"participants":[{"boot_id":"raced","drained":False}]}
        class Database:
            def query(self,_):return "t"
        with patch.object(backup,"state",side_effect=[before,after]):
            with self.assertRaisesRegex(RuntimeError,"after migration exclusion"):
                backup.await_production_drain(Database(),"freeze-1234567890",1)

    def test_changed_freeze_owner_never_becomes_drained(self):
        with patch.object(backup,"state",return_value={"freeze_id":"somebody-else"}):
            with self.assertRaisesRegex(RuntimeError,"ownership changed"):
                backup.await_production_drain(object(),"freeze-1234567890",1)

    def test_preflight_refuses_historical_boot_before_changing_admission(self):
        db = Mock(schema="hiroute")
        db.cut.return_value = {"database": "management", "connection_limit": 12}
        current = {"freeze_id": None, "previous_connection_limit": None, "registered_boots": 2}
        with patch.object(backup, "state", return_value=current), \
                patch.object(backup, "boots_without_backend", return_value=["abandoned-boot"]) as inspect:
            with self.assertRaisesRegex(RuntimeError, "abandoned-boot"):
                backup.request_freeze(db, "freeze-1234567890")
        inspect.assert_called_once_with(db)
        statements = [call.args[0] for call in db.query.call_args_list]
        self.assertTrue(any("pg_advisory_xact_lock" in sql for sql in statements))
        self.assertFalse(any("UPDATE" in sql or "ALTER DATABASE" in sql for sql in statements))

    def test_gate_and_connection_limit_are_set_in_one_transaction(self):
        db = Mock(schema="hiroute")
        db.cut.return_value = {"database": "management", "connection_limit": 12}
        current = {"freeze_id": None, "previous_connection_limit": None, "registered_boots": 1}
        frozen = {**current, "freeze_id": "freeze-1234567890", "previous_connection_limit": 12}
        with patch.object(backup, "state", side_effect=[current, frozen]), \
                patch.object(backup, "boots_without_backend", return_value=[]):
            self.assertEqual(backup.request_freeze(db, frozen["freeze_id"]), frozen)
        statements = [call.args[0] for call in db.query.call_args_list]
        begin, change = statements
        self.assertIn("BEGIN", begin)
        self.assertIn("pg_advisory_xact_lock", begin)
        self.assertIn("UPDATE", change)
        self.assertIn('ALTER DATABASE "management" CONNECTION LIMIT 0', change)
        self.assertTrue(change.endswith("COMMIT;"))

    def test_partial_or_wrong_operator_id_is_rejected(self):
        for value in ["short","freeze-id;SQL","../another-freeze"]:
            with self.assertRaises(ValueError):backup.checked_id(value)

    def test_production_cut_requires_current_control_marker(self):
        db = Mock(schema="hiroute")
        db.query.return_value = json.dumps({"foundation": "1", "control": "3", "sync": "1"})
        backup.require_current_markers(db)
        for version in ("1", "2", "4"):
            db.query.return_value = json.dumps({"foundation": "1", "control": version, "sync": "1"})
            with self.subTest(version=version), self.assertRaisesRegex(RuntimeError, "schema/rollback"):
                backup.require_current_markers(db)

    def test_checkpoint_requires_current_marker_before_inventory_comparison(self):
        facts = {"tables": {}, "schema": {}, "schema_sha256": "pinned", "sequences": {}}
        with patch.object(inventory, "require_epoch_inventory"), \
                patch.object(inventory, "database_inventory", return_value=facts) as read:
            self.assertEqual(inventory.verify_checkpoint(Mock(side_effect=["1", "3", "1"]), facts, "hiroute"), facts)
            read.reset_mock()
            with self.assertRaisesRegex(ValueError, "control_repository_meta"):
                inventory.verify_checkpoint(Mock(side_effect=["1", "2"]), facts, "hiroute")
            read.assert_not_called()

    def test_current_backup_requires_saved_decision_tables(self):
        names = (
            "management_bootstrap control_repository_meta workspace_revision_heads "
            "decision_services decision_service_heads decision_source_effects "
            "publication_heads gateway_sync_meta gateway_control_epochs gateway_sync_workspaces "
            "gateway_protected_materials gateway_bundle_versions gateway_bundle_materials "
            "gateway_budget_periods gateway_native_routes gateway_deletion_barriers "
            "gateway_sync_sessions tier1_stream tier1_event"
        ).split()
        facts = {"tables": {"hiroute." + name: {"count": 1} for name in names}}
        inventory.require_epoch_inventory(facts, "hiroute")
        for name in ("decision_services", "decision_service_heads", "decision_source_effects"):
            incomplete = {"tables": dict(facts["tables"])}
            del incomplete["tables"]["hiroute." + name]
            with self.subTest(table=name), self.assertRaisesRegex(ValueError, "inventory lacks"):
                inventory.require_epoch_inventory(incomplete, "hiroute")


class FailedCutTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.freeze = "freeze-1234567890"
        self.pending = {"boot_id": "abandoned-boot", "backend_pid": 123, "drained": False}
        self.frozen = {"freeze_id": self.freeze, "previous_connection_limit": 12,
                       "registered_boots": 1, "participants": [self.pending]}
        self.db = Mock(schema="hiroute", workspace="workspace")
        self.db.require_drained.return_value = {
            "database": "management", "database_oid": "7", "system_identifier": "19",
        }
        self.db.query.return_value = self.freeze
        self.mocks = {}
        for name, value in {"require_single_gate": None, "flush_frozen_gate": None,
                            "state": self.frozen, "production_facts": {"tables": {"preserved": "hash"}},
                            "workspace_state": {"ready": True, "epoch": "live", "recovery_id": None}}.items():
            replacement = patch.object(backup, name, return_value=value)
            self.mocks[name] = replacement.start()
            self.addCleanup(replacement.stop)
        connection = patch.object(backup, "OperatorDatabase")
        connection.start().return_value.__enter__.return_value = self.db
        self.addCleanup(connection.stop)
        self.args = SimpleNamespace(pg_bin_dir=root, service="operator", schema="hiroute",
                                    workspace="workspace", freeze_id=self.freeze,
                                    checkpoint=root / "snapshot.json", owner_evidence=root / "owner.json")
        backup.archive.write_json(self.args.checkpoint, backup.failed_cut_state(self.db, self.freeze))
        self.db.reset_mock()
        self.evidence = {"format": "hiroute.management-failed-cut-owner/v1",
                         "checkpoint_sha256": self.sha(self.args.checkpoint),
                         "fleet_termination_evidence": "deployment termination record",
                         "source_integrity_evidence": "reconciled source and durable responses"}
        self.write_evidence()

    @staticmethod
    def sha(path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    def write_evidence(self):
        self.args.owner_evidence.write_text(json.dumps(self.evidence))
        self.args.owner_evidence_sha256 = self.sha(self.args.owner_evidence)

    def test_cancellation_checks_exclusion_and_keeps_unconfirmed_boot(self):
        result = backup.cancel_failed_cut(self.args)
        self.assertEqual(result["unconfirmed_boots"], [self.pending["boot_id"]])
        self.assertTrue(result["restart_management_required"])
        self.db.lock.assert_called_once_with()
        self.assertGreaterEqual(self.db.require_drained.call_count, 2)
        sql = self.db.query.call_args.args[0]
        self.assertIn('ALTER DATABASE "management" CONNECTION LIMIT 12', sql)
        self.assertIn("freeze_id=NULL", sql)
        self.assertNotIn("management_backup_participant", sql)

    def test_cancellation_rejects_changed_checkpoint_or_unverified_owner(self):
        with self.subTest("pin changed"):
            self.args.owner_evidence.write_text("{}")
            with self.assertRaisesRegex(RuntimeError, "pin mismatch"):
                backup.cancel_failed_cut(self.args)
        with self.subTest("owner did not establish fleet termination"):
            self.evidence["fleet_termination_evidence"] = " "
            self.write_evidence()
            with self.assertRaisesRegex(RuntimeError, "owner evidence"):
                backup.cancel_failed_cut(self.args)
        self.db.lock.assert_not_called()
        self.db.query.assert_not_called()

    def test_cancellation_refuses_unconfirmed_database_or_changed_source(self):
        with self.subTest("unknown database work"):
            self.db.require_drained.side_effect = RuntimeError("database drain incomplete")
            with self.assertRaisesRegex(RuntimeError, "database drain incomplete"):
                backup.cancel_failed_cut(self.args)
        self.db.require_drained.side_effect = None
        with self.subTest("changed database inventory"):
            self.mocks["production_facts"].return_value = {"tables": {"preserved": "changed"}}
            with self.assertRaisesRegex(RuntimeError, "recovery mismatch.*facts"):
                backup.cancel_failed_cut(self.args)
        with self.subTest("T18 fence"):
            self.mocks["workspace_state"].return_value = {"ready": False, "epoch": "live", "recovery_id": None}
            with self.assertRaisesRegex(RuntimeError, "T18"):
                backup.cancel_failed_cut(self.args)
        self.db.query.assert_not_called()

if __name__=="__main__":unittest.main()
