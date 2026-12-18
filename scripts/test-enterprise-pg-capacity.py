#!/usr/bin/env python3
"""Offline regressions for the PostgreSQL deployment capacity gate."""

import copy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import mock_open, patch

import enterprise_pg_capacity as capacity


MIB = 1024**2
GIB = 1024**3


def evidence():
    return {
        "schema_version": 1,
        "mode": "existing",
        "filesystem": {
            "pgdata_allocated_bytes": 2458 * MIB,
            "wal_allocated_bytes": 256 * MIB,
            "available_bytes": 2 * GIB,
            "mount_writable": True,
        },
        "pvc": {"request_bytes": 4 * GIB, "bound_bytes": 4 * GIB,
                "ready": True, "allow_expansion": True},
        "quota": {"kind": "none"},
        "postgres": {"database_bytes": 2079 * MIB, "indexes_bytes": 240 * MIB},
        "capture": {"used_bytes": 886 * MIB, "limit_bytes": 2 * GIB},
        "reserve": {"data_growth_bytes": 256 * MIB, "wal_peak_bytes": 512 * MIB,
                    "maintenance_bytes": 384 * MIB, "safety_bytes": 128 * MIB},
    }


class AssessmentTests(unittest.TestCase):
    def setUp(self):
        self.data = evidence()

    def assess(self):
        return capacity.assess(self.data)

    def test_nested_usage_is_not_counted_twice(self):
        self.data["filesystem"]["available_bytes"] = GIB
        self.data["pvc"].update(request_bytes=3482 * MIB, bound_bytes=3482 * MIB)
        result = self.assess()
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["calculation"]["additional_wal_bytes"], 256 * MIB)
        self.assertEqual(result["calculation"]["additional_required_bytes"], GIB)
        self.assertEqual(result["calculation"]["minimum_pvc_bytes"], 3482 * MIB)

    def test_existing_wal_above_budget_is_still_in_baseline(self):
        self.data["reserve"]["wal_peak_bytes"] = 128 * MIB
        result = self.assess()
        self.assertEqual(result["calculation"]["additional_wal_bytes"], 0)
        self.assertEqual(result["calculation"]["minimum_pvc_bytes"], 3226 * MIB)

    def test_nominal_kind_claim_cannot_pass_even_with_shared_disk_space(self):
        self.data["filesystem"]["available_bytes"] = 20 * GIB
        self.data["pvc"].update(request_bytes=GIB, bound_bytes=GIB)
        result = self.assess()
        self.assertEqual(result["status"], "blocked")
        self.assertEqual(result["blockers"], ["pvc_request_insufficient", "pvc_bound_capacity_insufficient"])
        self.assertEqual(result["pvc_action"], "plan_expansion")
        self.data["pvc"]["allow_expansion"] = False
        self.assertEqual(self.assess()["pvc_action"], "plan_replacement_volume")
        self.data["pvc"]["allow_expansion"] = None
        self.assertIn("storageclass_expansion_unknown", self.assess()["unknowns"])

    def test_request_alone_is_not_completed_resize(self):
        self.data["pvc"]["bound_bytes"] = GIB
        result = self.assess()
        self.assertEqual(result["status"], "blocked")
        self.assertIn("pvc_resize_or_binding_incomplete", result["blockers"])
        self.assertEqual(result["pvc_action"], "verify_binding_or_resize")
        self.data["pvc"].update(bound_bytes=4 * GIB, ready=False)
        self.assertEqual(self.assess()["blockers"], ["pvc_not_ready"])

    def test_request_recommendation_does_not_shrink_existing_claim(self):
        self.data["pvc"].update(request_bytes=6 * GIB, bound_bytes=7 * GIB, allow_expansion=False)
        result = self.assess()
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["calculation"]["suggested_pvc_request_bytes"], 7 * GIB)

    def test_filesystem_and_quota_headroom_are_independent(self):
        self.data["quota"] = {"kind": "enforced", "limit_bytes": 4 * GIB, "used_bytes": 3 * GIB}
        self.assertEqual(self.assess()["status"], "pass")
        self.data["filesystem"]["available_bytes"] = GIB - 1
        result = self.assess()
        self.assertEqual(result["blockers"], ["filesystem_headroom_insufficient"])
        self.assertEqual(result["calculation"]["effective_available_bytes"], GIB - 1)
        self.data["filesystem"]["available_bytes"] = 20 * GIB
        self.data["quota"]["used_bytes"] = 3 * GIB + 1
        result = self.assess()
        self.assertEqual(result["blockers"], ["quota_headroom_insufficient"])
        self.assertEqual(result["calculation"]["effective_available_bytes"], GIB - 1)

    def test_hard_quota_already_below_current_usage_blocks(self):
        self.data["quota"] = {"kind": "enforced", "limit_bytes": GIB, "used_bytes": 3 * GIB}
        result = self.assess()
        self.assertIn("quota_headroom_insufficient", result["blockers"])
        self.assertEqual(result["calculation"]["quota_available_bytes"], 0)

    def test_unknown_core_metrics_never_pass(self):
        for group, key in (("filesystem", "available_bytes"), ("filesystem", "wal_allocated_bytes"),
                           ("filesystem", "mount_writable"), ("pvc", "bound_bytes"),
                           ("pvc", "ready"), ("reserve", "maintenance_bytes")):
            with self.subTest(group=group, key=key):
                data = copy.deepcopy(self.data)
                del data[group][key]
                self.assertEqual(capacity.assess(data)["status"], "unknown")
        self.data["quota"] = {"kind": "enforced", "limit_bytes": 4 * GIB}
        self.assertEqual(self.assess()["unknowns"], ["quota_used_bytes_unknown"])
        del self.data["quota"]
        self.assertEqual(self.assess()["unknowns"], ["quota_enforcement_unknown"])

    def test_known_shortfall_survives_unknown_reserve(self):
        del self.data["reserve"]["maintenance_bytes"]
        self.data["pvc"]["request_bytes"] = GIB
        result = self.assess()
        self.assertEqual(result["status"], "blocked")
        self.assertIn("pvc_request_insufficient", result["blockers"])
        self.assertIn("maintenance_bytes_unknown", result["unknowns"])

    def test_read_only_filesystem_blocks_even_with_free_space(self):
        self.data["filesystem"]["mount_writable"] = False
        self.assertEqual(self.assess()["blockers"], ["filesystem_read_only"])

    def test_diagnostics_do_not_change_storage_gate(self):
        self.data["capture"]["used_bytes"] = 2 * GIB
        self.assertEqual(self.assess()["warnings"], ["capture_limit_reached"])
        del self.data["capture"], self.data["postgres"], self.data["pvc"]["allow_expansion"]
        result = self.assess()
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["warnings"], ["postgres_breakdown_incomplete", "capture_breakdown_incomplete"])

    def test_fresh_sizing_needs_bound_empty_target_before_success(self):
        self.data["mode"] = "fresh"
        del self.data["filesystem"], self.data["pvc"], self.data["postgres"]
        result = self.assess()
        self.assertEqual(result["status"], "unknown")
        self.assertEqual(result["calculation"]["minimum_pvc_bytes"], 1280 * MIB)
        self.data["pvc"] = {"request_bytes": 2 * GIB, "bound_bytes": 2 * GIB, "ready": True}
        self.data["filesystem"] = {
            "pgdata_allocated_bytes": 0, "wal_allocated_bytes": 0,
            "available_bytes": 1280 * MIB, "mount_writable": True,
        }
        self.assertEqual(self.assess()["status"], "pass")
        self.data["filesystem"]["pgdata_allocated_bytes"] = 1
        with self.assertRaisesRegex(capacity.Invalid, "fresh_directory_contains_pgdata"):
            self.assess()

    def test_invalid_numbers_and_inconsistent_subset_rejected(self):
        for count in (True, -1, 2**63, 42.5, "2Gi"):
            self.data["filesystem"]["pgdata_allocated_bytes"] = count
            with self.subTest(count=count), self.assertRaisesRegex(capacity.Invalid, "invalid_pgdata_allocated"):
                self.assess()
        self.data["filesystem"]["pgdata_allocated_bytes"] = 1
        with self.assertRaisesRegex(capacity.Invalid, "wal_exceeds_pgdata"):
            self.assess()


class FilesystemTests(unittest.TestCase):
    @staticmethod
    def local_measure(root, mode):
        # Only the Linux mount topology adapter is simulated here.
        with patch.object(capacity.sys, "platform", "linux"), patch.object(
            capacity, "mount_topology", return_value=[b"1"],
        ):
            return capacity.measure(root, mode)

    def test_measures_allocated_blocks_and_counts_same_inode_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wal = root / "pg_wal"
            wal.mkdir()
            segment = wal / "segment"
            with segment.open("wb") as output:
                output.truncate(32 * MIB)
            (wal / "same-segment").hardlink_to(segment)
            version = root / "PG_VERSION"
            version.write_text("16\n", encoding="utf-8")
            output = self.local_measure(root, "existing")
            self.assertEqual(output["wal_allocated_bytes"], (wal.stat().st_blocks + segment.stat().st_blocks) * 512)
            self.assertEqual(output["pgdata_allocated_bytes"],
                             output["wal_allocated_bytes"] + (root.stat().st_blocks + version.stat().st_blocks) * 512)
            (root / "cross-link").hardlink_to(segment)
            with self.assertRaisesRegex(capacity.Unavailable, "hard_link_crosses_wal_boundary"):
                self.local_measure(root, "existing")

    def test_fresh_directory_must_be_empty(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(self.local_measure(root, "fresh")["pgdata_allocated_bytes"], 0)
            (root / "unexpected").touch()
            with self.assertRaisesRegex(capacity.Unavailable, "fresh_directory_not_empty"):
                self.local_measure(root, "fresh")

    def test_external_wal_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "PG_VERSION").touch()
            (root / "pg_wal").symlink_to("/other-volume")
            with self.assertRaisesRegex(capacity.Unavailable, "in_directory_pg_wal_required"):
                self.local_measure(root, "existing")

    def test_does_not_follow_tablespace_links(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "PG_VERSION").touch()
            (root / "pg_wal").mkdir()
            (root / "pg_tblspc").mkdir()
            (root / "pg_tblspc" / "456").symlink_to("/other-volume")
            with self.assertRaises(capacity.Unavailable):
                self.local_measure(root, "existing")

    def test_mountinfo_detects_nested_bind_mount_with_same_device(self):
        mounts = b"1 0 0:5 / / rw - tmpfs tmpfs rw\n2 1 0:5 /a /pg\\040data/pg_wal rw - tmpfs tmpfs rw\n"
        with patch("builtins.open", mock_open(read_data=mounts)):
            self.assertEqual(capacity.mount_topology(Path("/pg")), [b"1"])
            with self.assertRaisesRegex(capacity.Unavailable, "nested_mount_in_pgdata"):
                capacity.mount_topology(Path("/pg data"))

    def test_linux_mount_and_filesystem_evidence(self):
        if sys.platform != "linux":
            self.skipTest("reads the actual Linux mount namespace")
        with tempfile.TemporaryDirectory() as tmp:
            output = capacity.measure(Path(tmp), "fresh")
            self.assertIs(type(output["available_bytes"]), int)
            self.assertIs(type(output["mount_writable"]), bool)


class CliTests(unittest.TestCase):
    def invoke(self, payload):
        return subprocess.run(
            [sys.executable, "-B", str(Path(capacity.__file__)), "assess", "-"],
            input=payload, text=True, capture_output=True, check=False,
        )

    def test_json_and_exit_status_contract(self):
        for expected in ("pass", "blocked", "unknown"):
            data = evidence()
            if expected == "blocked":
                data["pvc"]["request_bytes"] = GIB
            if expected == "unknown":
                del data["filesystem"]
            with self.subTest(expected=expected):
                outcome = self.invoke(json.dumps(data))
                self.assertEqual(outcome.stderr, "")
                self.assertEqual(outcome.returncode, {"pass": 0, "blocked": 1, "unknown": 2}[expected])
                self.assertEqual(json.loads(outcome.stdout)["status"], expected)

    def test_duplicate_json_fails_without_echoing_untrusted_values(self):
        outcome = self.invoke('{"schema_version":1,"schema_version":"private-marker"}')
        self.assertEqual(outcome.returncode, 2)
        self.assertEqual(outcome.stderr, "")
        self.assertEqual(json.loads(outcome.stdout)["errors"], ["duplicate_json_field"])
        self.assertNotIn("private-marker", outcome.stdout)

    def test_permission_denied_is_machine_readable(self):
        args = ["enterprise_pg_capacity.py", "measure", "--mode", "existing", "--directory", "/pg"]
        with patch.object(sys, "argv", args), patch.object(capacity, "measure", side_effect=PermissionError), patch(
            "builtins.print",
        ) as emit:
            self.assertEqual(capacity.main(), 2)
        self.assertEqual(json.loads(emit.call_args.args[0])["unknowns"], ["filesystem_permission_denied"])


if __name__ == "__main__":
    unittest.main()
