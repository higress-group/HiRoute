#!/usr/bin/env python3
"""Offline negative controls for the recovery gate, packet and isolated restore."""
from copy import deepcopy
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

from management_pg_recovery import archive
from management_pg_recovery.application import assets_sha256, rehearse
from management_pg_recovery.facts import seed_sql, verify_demo_cut
from management_pg_recovery.isolated import IsolatedCluster, NotDrained, OPERATOR, RESTORED, SOURCE

CUT = {"database": SOURCE, "system_identifier": "100", "database_oid": "42",
       "superusers": [OPERATOR], "other_sessions": 0, "prepared_transactions": 0,
       "connection_limit": 0}
FACTS = {"tables": {"events": {"count": 2, "sha256": "ab"}},
         "ack_watermarks": [2], "accounting_demo": [{"amount_micros": 7}],
         "versions": {"schema": [1, 2]}}


class RecoveryTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.packet = self.root / "backup"
        self.cluster = Mock(root=self.root, bin_dir=self.root)
        self.cluster.require_drained.return_value = CUT
        self.cluster.connection.return_value = ["-d", RESTORED]
        self.run = self.enter_patch(patch("management_pg_recovery.archive.subprocess.run"))
        self.run.side_effect = self.pg_tool

    def enter_patch(self, patcher):
        result = patcher.start()
        self.addCleanup(patcher.stop)
        return result

    def pg_tool(self, args, **kwargs):
        if args[0].name == "pg_dump":
            Path(args[args.index("--file") + 1]).write_bytes(b"dump vector")

    def backup(self):
        return archive.backup(self.cluster, self.packet, lambda _: deepcopy(FACTS), None)

    def test_gate_refuses_unfenced_session_prepared_and_other_superuser(self):
        for field, value in [("connection_limit", -1), ("other_sessions", 1),
                             ("prepared_transactions", 1), ("superusers", ["foreign", OPERATOR])]:
            with self.subTest(field=field):
                self.cluster.fence_state.return_value = dict(CUT, **{field: value})
                with self.assertRaises(NotDrained):
                    IsolatedCluster.require_drained(self.cluster, SOURCE)

    def test_backup_refuses_open_gate_before_dump(self):
        self.cluster.require_drained.side_effect = NotDrained
        with self.assertRaises(NotDrained):
            self.backup()
        self.run.assert_not_called()
        self.assertFalse(self.packet.exists())

    def test_backup_with_changed_cut_never_seals_manifest(self):
        self.cluster.require_drained.side_effect = [CUT, dict(CUT, database_oid="43")]
        with self.assertRaisesRegex(RuntimeError, "database_oid"):
            self.backup()
        self.assertFalse((self.packet / "manifest.json").exists())

    def test_failed_dump_and_changed_ack_do_not_seal(self):
        self.run.side_effect = OSError("disk full")
        with self.assertRaises(OSError):
            self.backup()
        self.assertFalse((self.packet / "manifest.json").exists())
        self.packet = self.root / "retry"
        self.run.side_effect = self.pg_tool
        with self.assertRaisesRegex(RuntimeError, "ack_watermarks"):
            archive.backup(self.cluster, self.packet,
                           Mock(side_effect=[FACTS, dict(FACTS, ack_watermarks=[3])]), None)
        self.assertFalse((self.packet / "manifest.json").exists())

    def test_untrusted_or_corrupt_input_rejected_before_database_creation(self):
        digest = self.backup()
        for path, contents, message in [("database.dump", b"bad", "archive checksum"),
                                       ("manifest.json", b"{}", "manifest checksum")]:
            with self.subTest(path=path):
                (self.packet / path).write_bytes(contents)
                with self.assertRaisesRegex(ValueError, message):
                    archive.restore(self.cluster, self.packet, digest, Mock())
        self.cluster.create_database.assert_not_called()

    def test_restore_requires_new_closed_target(self):
        digest = self.backup()
        self.run.reset_mock()
        with self.assertRaisesRegex(RuntimeError, "target is the backup source"):
            archive.restore(self.cluster, self.packet, digest, Mock())
        self.cluster.require_drained.side_effect = NotDrained
        with self.assertRaises(NotDrained):
            archive.restore(self.cluster, self.packet, digest, Mock())
        self.run.assert_not_called()

    def test_restore_preserves_all_facts_and_uses_atomic_restore(self):
        digest = self.backup()
        self.cluster.require_drained.return_value = dict(CUT, database=RESTORED, database_oid="43")
        self.assertEqual(archive.restore(self.cluster, self.packet, digest, lambda _: FACTS), FACTS)
        self.cluster.create_database.assert_called_once_with(RESTORED)
        self.assertIn("--single-transaction", self.run.call_args.args[0])
        self.assertNotIn("--clean", self.run.call_args.args[0])

    def test_packet_replacement_during_provisioning_cannot_change_restored_sql(self):
        digest = self.backup()
        self.cluster.require_drained.return_value = dict(CUT, database=RESTORED, database_oid="43")
        self.cluster.create_database.side_effect = lambda _: (self.packet / "database.dump").write_bytes(b"changed")
        def check_input(argv, **kwargs):
            self.assertEqual(argv[-1].read_bytes(), b"dump vector")
        self.run.side_effect = check_input
        archive.restore(self.cluster, self.packet, digest, lambda _: FACTS)

    def test_failed_restore_never_verifies_or_opens_application(self):
        digest = self.backup()
        self.cluster.require_drained.return_value = dict(CUT, database=RESTORED, database_oid="43")
        self.run.side_effect = subprocess.CalledProcessError(1, "pg_restore")
        read = Mock()
        with self.assertRaises(subprocess.CalledProcessError):
            archive.restore(self.cluster, self.packet, digest, read)
        read.assert_not_called()

    def test_demo_cut_rejects_old_schema_even_when_restore_matches(self):
        for version in (1, 2, 4):
            with self.subTest(version=version), self.assertRaisesRegex(RuntimeError, "unsupported drill schema"):
                verify_demo_cut({"versions": {"schema": [
                    {"marker": "management_bootstrap", "version": 1},
                    {"marker": "control_repository_meta", "version": version}]}})

    def test_equal_counts_cannot_mask_different_content_versions_ack_or_billing(self):
        digest = self.backup()
        self.cluster.require_drained.return_value = dict(CUT, database=RESTORED, database_oid="43")
        for key, value in [("tables", {"events": {"count": 2, "sha256": "cd"}}),
                           ("accounting_demo", [{"amount_micros": 8}]),
                           ("versions", {"schema": [1, 1]}), ("ack_watermarks", [3])]:
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, key):
                archive.restore(self.cluster, self.packet, digest, lambda _: dict(FACTS, **{key: value}))

    def test_unknown_database_rejected_before_command(self):
        with self.assertRaises(ValueError):
            IsolatedCluster.create_database(self.cluster, "existing_db")
        self.cluster.query.assert_not_called()

    def test_app_asset_edits_change_identity_and_links_are_rejected(self):
        index = self.root / "index.html"
        index.write_text("first")
        initial = assets_sha256(self.root)
        index.write_text("replacement")
        self.assertNotEqual(initial, assets_sha256(self.root))
        (self.root / "alias").symlink_to(index)
        with self.assertRaisesRegex(RuntimeError, "symlinks"):
            assets_sha256(self.root)

    def test_application_checksum_and_foreign_config_refused_before_launch(self):
        binary = self.root / "hirouted"
        binary.write_bytes(b"retained image")
        config = self.root / "runtime.json"
        config.write_text('{"database":"existing_db","host":"localhost"}')
        image_hash = archive.sha256(binary)
        for digest, error in [("0" * 64, "checksum"), (image_hash, "owned local")]:
            with self.subTest(digest=digest), self.assertRaisesRegex(RuntimeError, error):
                rehearse(binary, digest, self.root, config, self.root / "app", 31)
        self.assertFalse((self.root / "app").exists())

    def test_seed_uses_current_business_tables(self):
        sql = seed_sql(Path(__file__).resolve().parents[1])
        self.assertNotIn("{schema}", sql)
        for name in ("gateway_publications", "publication_heads", "control_effects", "tier1_event",
                     "tier1_stream", "plan_heads", "decision_services", "decision_service_heads",
                     "decision_source_effects", "t17_demo.tombstone_versions"):
            self.assertIn(name, sql)
        self.assertIn("UPDATE hiroute.control_repository_meta SET version=3;", sql)
        self.assertTrue(sql.startswith("BEGIN;"))
        self.assertTrue(sql.rstrip().endswith("COMMIT;"))


if __name__ == "__main__":
    unittest.main()
