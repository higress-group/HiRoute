import copy
import unittest

from verify import verify


def row(name, uid, revision, confirmed, status="contacted", time=100):
    return {"namespace": "gateways", "service_account": "gateway", "pod_name": name,
            "pod_uid": uid, "process_epoch": uid + "-process", "control_epoch": "epoch",
            "target_control_epoch": "epoch", "target_revision": revision,
            "confirmed_revision": confirmed, "delivered_through": 3, "cleared_through": 2,
            "last_contact_at_ms": time, "status": status}


def trajectory():
    a = row("a", "uid-a", 1, None, "unconfirmed")
    b = row("b", "uid-b", 1, None, "unconfirmed")
    stages = [
        ("a_first_contact", [a], "a", "uid-a", "Ok"),
        ("b_first_contact", [a, b], "b", "uid-b", "Ok"),
        ("v1_confirmed", [row("a", "uid-a", 1, 1), row("b", "uid-b", 1, 1)], "b", "uid-b", "Ok"),
        ("v2_staggered", [row("a", "uid-a", 2, 2), row("b", "uid-b", 2, 1)], "a", "uid-a", "Ok"),
        ("late_confirmation_rejected", [row("a", "uid-a", 2, 2), row("b", "uid-b", 2, 1)], "a", "uid-a", "FailedPrecondition"),
        ("b_unknown", [row("a", "uid-a", 2, 2), row("b", "uid-b", 2, 1, "unknown")], None, None, None),
    ]
    replacement = [row("a", "uid-a", 2, 2), row("b", "uid-new", 2, None, "unconfirmed", 200)]
    stages += [("b_replaced", replacement, "b", "uid-new", "Ok"),
               ("old_uid_rejected", replacement, "b", "uid-b", "FailedPrecondition"),
               ("invalid_auth_rejected", replacement, "b", "uid-new", "Unauthenticated"),
               ("cross_workspace_rejected", replacement, "b", "uid-new", "PermissionDenied")]
    result = []
    for name, rows, pod, uid, code in stages:
        step = {"step": name, "rows": copy.deepcopy(rows), "pod_name": pod, "pod_uid": uid,
                "process_epoch": str(uid) + "-process", "rpc_code": code,
                "submitted_confirmation_revision": {"v1_confirmed": 1, "v2_staggered": 2,
                    "late_confirmation_rejected": 1, "old_uid_rejected": 1}.get(name),
                "submitted_confirmation_epoch": "epoch" if name in ["v1_confirmed", "v2_staggered", "late_confirmation_rejected", "old_uid_rejected"] else None,
                "request_workspace": "other" if name == "cross_workspace_rejected" else "workspace-a"}
        result.append(step)
    return result


class VerifyTests(unittest.TestCase):
    def test_required_business_trajectory_passes(self):
        verify(trajectory())

    def test_empty_or_arbitrary_steps_cannot_establish_acceptance(self):
        for records in [[], [{"step": "arbitrary", "rows": []}]]:
            with self.assertRaises(ValueError):
                verify(records)

    def test_expiry_cannot_mutate_contact_or_confirmation(self):
        for field, value in [("last_contact_at_ms", 101), ("confirmed_revision", 2)]:
            records = trajectory()
            records[5]["rows"][1][field] = value
            with self.assertRaises(ValueError):
                verify(records)

    def test_retired_request_cannot_refresh_replacement_timestamp(self):
        records = trajectory()
        records[7]["rows"][1]["last_contact_at_ms"] += 1
        with self.assertRaises(ValueError):
            verify(records)

    def test_fake_replacement_and_absent_version_skew_fail(self):
        for index, field, value in [(6, "pod_uid", "uid-b"), (3, "confirmed_revision", 2),
                                    (2, "pod_uid", "uncontacted-uid")]:
            records = trajectory()
            records[index]["rows"][1][field] = value
            with self.assertRaises(ValueError):
                verify(records)


if __name__ == "__main__":
    unittest.main()
