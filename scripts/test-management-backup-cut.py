#!/usr/bin/env python3
"""Prepared offline state-machine regressions; production PG/TLS drills remain explicit."""
import importlib.util
import json
from pathlib import Path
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

if __name__=="__main__":unittest.main()
