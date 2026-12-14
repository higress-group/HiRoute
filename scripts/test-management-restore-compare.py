#!/usr/bin/env python3
"""Offline T18 comparison regressions using explicitly synthetic T17 JSON.

No database, archive, backup or reset is created by these fixtures. The documents
exercise the comparison contract and carry no claim of a successful PG restore.
"""

import copy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CLI = Path(__file__).with_name("management-restore-compare.py")


def fixture_documents():
    """Return frozen schema2 T17 comparison vectors, not current bootstrap output."""
    table_counts = {
        "hiroute.management_bootstrap": 1,
        "hiroute.control_repository_meta": 1,
        "hiroute.workspace_revision_heads": 2,
        "hiroute.publication_heads": 1,
        "hiroute.gateway_publications": 2,
        "hiroute.plan_heads": 1,
        "hiroute.plan_versions": 1,
        "hiroute.control_effects": 1,
        "hiroute.operations": 1,
        "hiroute.workspace_state": 1,
        "hiroute.tier1_stream": 3,
        "hiroute.tier1_event": 4,
        "t17_demo.instance_versions": 1,
        "t17_demo.billing_entries": 2,
        "t17_demo.body_versions": 1,
        "t17_demo.tombstone_versions": 1,
    }
    tables = {
        name: {"count": count, "sha256": hashlib.sha256(name.encode()).hexdigest()}
        for name, count in table_counts.items()
    }
    schema = {
        "tables": [dict(zip(("schema", "name"), name.split(".")), kind="r")
                   for name in sorted(tables)],
        "relations": [], "columns": [], "constraints": [], "indexes": [], "views": [],
    }
    versions = {
        "schema": [{"marker": "management_bootstrap", "version": 1},
                   {"marker": "control_repository_meta", "version": 2}],
        "configuration": [{"workspace_id": "drill-workspace", "revision": 42},
                          {"workspace_id": "enterprise/t17-rollback", "revision": 31}],
        "publication": [{"workspace_id": "drill-workspace", "active_revision": 9,
                         "lkg_revision": 8, "prepared_revision": None}],
        "plans": [{"workspace_id": "drill-workspace", "plan_id": "drill-plan", "head_revision": 4}],
        "compensation": [{"operation_id": "drill-operation", "before_revision": 40,
                          "after_revision": 41, "activated": True, "compensated": True}],
        "operations": [{"operation_id": "drill-operation", "schema_version": 1,
                        "generation": 3, "state": "failed", "finalization_pending": False}],
        "instances_demo": [{"instance_id": "instance-1", "registry_version": 5,
                            "control_epoch": "control-2", "generation": 3}],
        "billing_demo": [{"event_id": event, "accounting_version": 6,
                          "price_version": 11, "currency": "USD"}
                         for event in ("event-1", "event-2")],
        "bodies_demo": [{"body_id": "body-1", "body_version": 2, "bytes": 6}],
        "tombstones_demo": [{"identity": "request-retired", "tombstone_version": 12,
                             "accounting_version": 6}],
    }
    facts = {
        "tables": tables, "schema": schema,
        "schema_sha256": hashlib.sha256(json.dumps(schema, sort_keys=True).encode()).hexdigest(),
        "sequences": {}, "versions": versions,
        "accounting_demo": [{"currency": "USD", "entries": 2, "amount_micros": 1000000}],
        "ack_watermarks": [
            {"workspace": "drill-workspace", "control_epoch": "control-2",
             "producer_epoch": "producer-3", "stream": stream, "through_sequence": through}
            for stream, through in ((1, 2), (2, 1), (3, 1))
        ],
        "fixture_only_domains": ["instances", "billing", "bodies", "tombstones"],
    }
    cut = {
        "database": "t17_source", "database_oid": "100", "system_identifier": "1234567890",
        "server_version_num": "160016", "connection_limit": 0, "other_sessions": 0,
        "prepared_transactions": 0, "superusers": ["hiroute_operator"],
    }
    manifest = {
        "format": "hiroute.isolated-pg-backup/v1", "database_cut": cut,
        "facts": copy.deepcopy(facts), "archive_sha256": "a" * 64, "application": None,
    }
    restored_cut = dict(cut, database="t17_restored", database_oid="101")
    receipt = {
        "operation": "restore", "scope": "isolated fixture", "verdict": "pass",
        "application": "unexercised", "archive_sha256": "a" * 64,
        "source_cut": copy.deepcopy(cut), "restored_cut": restored_cut,
        "tables_verified": len(tables), "accounting": copy.deepcopy(facts["accounting_demo"]),
        "ack_watermarks": copy.deepcopy(facts["ack_watermarks"]),
        "postgres_tools_sha256": {name: "b" * 64
                                  for name in ("postgres", "psql", "pg_dump", "pg_restore")},
    }
    return manifest, facts, receipt


def fixture_inputs(root, manifest=None, facts=None, receipt=None):
    """Write synthetic JSON to root and return comparison CLI arguments.

    Callers may supply modified dictionaries. The manifest digest is calculated
    from the exact written bytes and inserted into the synthetic receipt.
    """
    defaults = fixture_documents()
    manifest = copy.deepcopy(defaults[0] if manifest is None else manifest)
    facts = copy.deepcopy(defaults[1] if facts is None else facts)
    receipt = copy.deepcopy(defaults[2] if receipt is None else receipt)
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    manifest_path = root / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    digest = hashlib.sha256(manifest_path.read_bytes()).hexdigest()
    receipt.setdefault("manifest_sha256", digest)
    (root / "restored-facts.json").write_text(json.dumps(facts, indent=2, sort_keys=True) + "\n")
    (root / "receipt.json").write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n")
    return ["--manifest", str(manifest_path), "--manifest-sha256", digest,
            "--restored-facts", str(root / "restored-facts.json"),
            "--receipt", str(root / "receipt.json"),
            "--old-control-epoch", "control-2", "--new-control-epoch", "control-3"]


class RestoreComparisonTests(unittest.TestCase):
    def invoke(self, manifest=None, facts=None, receipt=None, alter_args=None, after=None):
        with tempfile.TemporaryDirectory(prefix="t18-compare-test-") as directory:
            arguments = fixture_inputs(directory, manifest, facts, receipt)
            if after is not None:
                after_path = Path(directory) / "after-resync-facts.json"
                after_path.write_text(json.dumps(after, indent=2, sort_keys=True) + "\n")
                arguments.extend(("--after-resync-facts", str(after_path)))
            if alter_args:
                alter_args(arguments)
            before = {path.name: path.read_bytes() for path in Path(directory).iterdir()}
            result = subprocess.run([sys.executable, "-B", str(CLI), *arguments],
                                    capture_output=True, text=True, timeout=20)
            after = {path.name: path.read_bytes() for path in Path(directory).iterdir()}
            self.assertEqual(before, after, "comparison changed input files")
        try:
            report = json.loads(result.stdout)
        except ValueError:
            self.fail(f"CLI emitted invalid JSON (exit {result.returncode}): {result.stdout!r} {result.stderr!r}")
        self.assertIs(report["restore_accepted"], False)
        return result.returncode, report

    def assert_different(self, facts, reason=None):
        code, report = self.invoke(facts=facts)
        self.assertEqual(code, 1, report)
        self.assertEqual(report["comparison"], "different")
        self.assertTrue(report["differences"])
        if reason:
            self.assertIn(reason, json.dumps(report["differences"]))
        return report

    def test_matching_synthetic_inventory_never_accepts_restore(self):
        code, report = self.invoke()
        self.assertEqual(code, 0, report)
        self.assertEqual(report["comparison"], "match")
        self.assertEqual(report["differences"], [])

    def test_each_required_domain_detects_independent_version_drift(self):
        changes = (
            ("configuration", "revision", 43), ("publication", "active_revision", 10),
            ("plans", "head_revision", 5), ("compensation", "compensated", False),
            ("operations", "generation", 4), ("instances_demo", "registry_version", 6),
            ("billing_demo", "accounting_version", 7), ("bodies_demo", "body_version", 3),
            ("tombstones_demo", "tombstone_version", 13),
        )
        for domain, field, value in changes:
            with self.subTest(domain=domain):
                _, facts, _ = fixture_documents()
                facts["versions"][domain][0][field] = value
                self.assert_different(facts)

    def test_equal_count_body_bytes_and_billing_fact_changes_are_detected(self):
        for table in ("t17_demo.body_versions", "t17_demo.billing_entries",
                      "hiroute.gateway_publications", "hiroute.control_effects"):
            with self.subTest(table=table):
                _, facts, _ = fixture_documents()
                facts["tables"][table]["sha256"] = "f" * 64
                self.assert_different(facts)

    def test_accounting_total_drift_is_detected(self):
        _, facts, _ = fixture_documents()
        facts["accounting_demo"][0]["amount_micros"] += 1
        self.assert_different(facts)

    def test_old_epoch_ack_advance_is_identified(self):
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"][0]["through_sequence"] += 1
        self.assert_different(facts, "old_epoch_advanced")

    def test_new_producer_does_not_hide_old_epoch_insertion(self):
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"].append(dict(facts["ack_watermarks"][0], producer_epoch="late-producer"))
        self.assert_different(facts, "old_epoch_added")

    def test_new_epoch_ack_does_not_compare_equal_to_backup(self):
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"].append(dict(facts["ack_watermarks"][0], control_epoch="control-3"))
        self.assert_different(facts)

    def test_old_epoch_ack_regression_and_missing_stream_are_detected(self):
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"][0]["through_sequence"] = 1
        self.assert_different(facts)
        facts["ack_watermarks"].pop()
        self.assert_different(facts)

    def test_epoch_rename_does_not_make_restore_match(self):
        _, facts, _ = fixture_documents()
        for row in facts["ack_watermarks"]:
            row["control_epoch"] = "control-3"
        self.assert_different(facts)

    def test_identical_control_epochs_are_incomplete(self):
        code, report = self.invoke(alter_args=lambda args: args.__setitem__(-1, "control-2"))
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_manifest_pin_mismatch_is_incomplete(self):
        def alter(args):
            args[args.index("--manifest-sha256") + 1] = "0" * 64
        code, report = self.invoke(alter_args=alter)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_receipt_mismatch_cannot_establish_complete_input(self):
        for field, value in (("manifest_sha256", "0" * 64),
                             ("archive_sha256", "c" * 64), ("verdict", "fail")):
            with self.subTest(field=field):
                _, _, receipt = fixture_documents()
                receipt[field] = value
                code, report = self.invoke(receipt=receipt)
                self.assertEqual(code, 2, report)
                self.assertEqual(report["comparison"], "incomplete")

    def test_source_and_target_database_identity_must_differ(self):
        manifest, _, receipt = fixture_documents()
        receipt["restored_cut"] = dict(manifest["database_cut"], database="t17_restored")
        code, report = self.invoke(receipt=receipt)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_missing_receipt_file_is_incomplete(self):
        def alter(args):
            Path(args[args.index("--receipt") + 1]).unlink()
        code, report = self.invoke(alter_args=alter)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_without_receipt_still_reports_old_epoch_drift(self):
        def omit_receipt(args):
            start = args.index("--receipt")
            del args[start:start + 2]
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"][0]["through_sequence"] = 3
        code, report = self.invoke(facts=facts, alter_args=omit_receipt)
        self.assertEqual((code, report["comparison"]), (2, "incomplete"))
        self.assertEqual(report["checkpoint_comparison"], "different")
        delta, = report["differences"]
        self.assertEqual(delta["reason"], "old_epoch_advanced")
        self.assertEqual(delta["expected"]["through_sequence"], 2)
        self.assertEqual(delta["observed"]["through_sequence"], 3)

    def test_missing_required_domain_is_incomplete(self):
        _, facts, _ = fixture_documents()
        del facts["versions"]["bodies_demo"]
        code, report = self.invoke(facts=facts)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_duplicate_ack_coordinates_are_incomplete(self):
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"].append(copy.deepcopy(facts["ack_watermarks"][0]))
        code, report = self.invoke(facts=facts)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_duplicate_configuration_coordinates_are_incomplete(self):
        _, facts, _ = fixture_documents()
        facts["versions"]["configuration"].append(copy.deepcopy(facts["versions"]["configuration"][0]))
        code, report = self.invoke(facts=facts)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_missing_backup_table_is_incomplete(self):
        manifest, _, _ = fixture_documents()
        del manifest["facts"]["tables"]["hiroute.plan_versions"]
        code, report = self.invoke(manifest=manifest)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_restored_missing_or_extra_table_is_a_difference(self):
        _, facts, _ = fixture_documents()
        del facts["tables"]["hiroute.plan_versions"]
        self.assert_different(facts)
        _, facts, _ = fixture_documents()
        facts["tables"]["hiroute.unexpected"] = {"count": 1, "sha256": "d" * 64}
        self.assert_different(facts)

    def test_receipt_source_cut_must_identify_selected_backup(self):
        _, _, receipt = fixture_documents()
        receipt["source_cut"]["database_oid"] = "999"
        code, report = self.invoke(receipt=receipt)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_unfenced_restore_receipt_is_incomplete(self):
        _, _, receipt = fixture_documents()
        receipt["restored_cut"]["other_sessions"] = 1
        code, report = self.invoke(receipt=receipt)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_bool_negative_or_fractional_ack_is_incomplete(self):
        for invalid in (True, -1, 1.5):
            with self.subTest(value=invalid):
                _, facts, _ = fixture_documents()
                facts["ack_watermarks"][0]["through_sequence"] = invalid
                code, report = self.invoke(facts=facts)
                self.assertEqual(code, 2, report)
                self.assertEqual(report["comparison"], "incomplete")

    def test_schema_checksum_mismatch_is_incomplete(self):
        _, facts, _ = fixture_documents()
        facts["schema"]["relations"].append({"schema": "hiroute", "name": "unexpected"})
        code, report = self.invoke(facts=facts)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_proposed_epoch_cannot_already_be_present_in_backup(self):
        manifest, facts, receipt = fixture_documents()
        old_instance = manifest["facts"]["versions"]["instances_demo"][0]
        old_instance["control_epoch"] = "control-3"
        facts["versions"]["instances_demo"][0]["control_epoch"] = "control-3"
        code, report = self.invoke(manifest, facts, receipt)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_proposed_epoch_cannot_already_be_present_in_backup_ack(self):
        manifest, facts, receipt = fixture_documents()
        row = dict(manifest["facts"]["ack_watermarks"][0], control_epoch="control-3")
        manifest["facts"]["ack_watermarks"].append(row)
        facts["ack_watermarks"].append(copy.deepcopy(row))
        receipt["ack_watermarks"].append(copy.deepcopy(row))
        code, report = self.invoke(manifest, facts, receipt)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_duplicate_json_member_is_incomplete(self):
        def alter(args):
            path = Path(args[args.index("--restored-facts") + 1])
            text = path.read_text()
            path.write_text(text.replace('"sequences": {},', '"sequences": {}, "sequences": {},', 1))
        code, report = self.invoke(alter_args=alter)
        self.assertEqual(code, 2, report)
        self.assertEqual(report["comparison"], "incomplete")

    def test_ack_input_order_does_not_change_comparison(self):
        _, facts, _ = fixture_documents()
        facts["ack_watermarks"].reverse()
        facts["versions"]["configuration"].reverse()
        code, report = self.invoke(facts=facts)
        self.assertEqual(code, 0, report)
        self.assertEqual(report["comparison"], "match")

    def test_after_resync_accepts_positive_new_prefix_with_frozen_old_prefix(self):
        _, after, _ = fixture_documents()
        # Same producer and stream numbers in different control epochs remain distinct.
        after["ack_watermarks"].append(dict(after["ack_watermarks"][0], control_epoch="control-3"))
        code, report = self.invoke(after=after)
        self.assertEqual(code, 0, report)
        self.assertEqual(report["comparison"], "match")
        self.assertEqual(report["after_resync_acks"]["status"], "consistent")

    def test_after_resync_old_ack_advance_is_visible_beside_new_traffic(self):
        _, after, _ = fixture_documents()
        after["ack_watermarks"].append(dict(after["ack_watermarks"][0], control_epoch="control-3"))
        after["ack_watermarks"][0]["through_sequence"] += 1
        code, report = self.invoke(after=after)
        self.assertEqual(code, 1, report)
        self.assertEqual(report["comparison"], "different")
        self.assertIn("old_epoch_advanced", json.dumps(report["differences"]))

    def test_after_resync_old_producer_addition_is_visible_beside_new_traffic(self):
        _, after, _ = fixture_documents()
        after["ack_watermarks"].append(dict(after["ack_watermarks"][0], control_epoch="control-3"))
        after["ack_watermarks"].append(dict(after["ack_watermarks"][0], producer_epoch="late-producer"))
        code, report = self.invoke(after=after)
        self.assertEqual(code, 1, report)
        self.assertEqual(report["comparison"], "different")
        self.assertIn("old_epoch_added", json.dumps(report["differences"]))

    def test_after_resync_unknown_epoch_is_a_difference(self):
        _, after, _ = fixture_documents()
        after["ack_watermarks"].extend([
            dict(after["ack_watermarks"][0], control_epoch="control-3"),
            dict(after["ack_watermarks"][0], control_epoch="unexpected-control"),
        ])
        code, report = self.invoke(after=after)
        self.assertEqual(code, 1, report)
        self.assertEqual(report["comparison"], "different")

    def test_after_resync_requires_positive_new_prefix(self):
        for watermark in (None, 0):
            with self.subTest(watermark=watermark):
                _, after, _ = fixture_documents()
                if watermark is not None:
                    after["ack_watermarks"].append(dict(after["ack_watermarks"][0],
                                                       control_epoch="control-3", through_sequence=watermark))
                code, report = self.invoke(after=after)
                self.assertEqual(code, 2, report)
                self.assertEqual(report["comparison"], "incomplete")

    def test_after_resync_positive_prefix_cannot_mask_checkpoint_drift(self):
        _, facts, _ = fixture_documents()
        facts["versions"]["plans"][0]["head_revision"] += 1
        _, after, _ = fixture_documents()
        after["ack_watermarks"].append(dict(after["ack_watermarks"][0], control_epoch="control-3"))
        code, report = self.invoke(facts=facts, after=after)
        self.assertEqual(code, 1, report)
        self.assertEqual(report["comparison"], "different")
        self.assertTrue(any(row["section"] == "plans" for row in report["differences"]))


if __name__ == "__main__":
    unittest.main()
