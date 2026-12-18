"""Assert the required T19 business trajectory from real-service replay output."""
import json
from pathlib import Path
import sys


CASES = ["a_first_contact", "b_first_contact", "v1_confirmed", "v2_staggered",
         "late_confirmation_rejected", "b_unknown", "b_replaced", "old_uid_rejected", "invalid_auth_rejected",
         "cross_workspace_rejected"]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def instance(step, name):
    rows = [row for row in step["rows"] if row["pod_name"] == name]
    require(len(rows) == 1, f"{step['step']} needs exactly one {name} row")
    return rows[0]


def progress(row):
    return {field: row[field] for field in ["namespace", "service_account", "pod_name",
            "pod_uid", "process_epoch", "control_epoch", "confirmed_revision",
            "last_contact_at_ms", "delivered_through", "cleared_through"]}


def verify(trajectory):
    names = [step["step"] for step in trajectory]
    require(len(names) == len(set(names)), "step names must be unique")
    require(all(case in names for case in CASES), "required T19 business cases are missing")
    require([names.index(case) for case in CASES] == sorted(names.index(case) for case in CASES),
            "required business cases must follow the documented sequence")
    steps = {step["step"]: step for step in trajectory}
    first_a, first_b = steps["a_first_contact"], steps["b_first_contact"]
    a_name, b_name = first_a["pod_name"], first_b["pod_name"]
    require(a_name != b_name, "A and B must be distinct Pod names")
    require(len(first_a["rows"]) == 1, "first A contact must show only A")
    for step, name in [(first_a, a_name), (first_b, b_name)]:
        row = instance(step, name)
        require(step["rpc_code"] == "Ok", "first contact must succeed")
        require(row["pod_uid"] == step["pod_uid"], "contact UID mismatch")
        require(row["process_epoch"] == step["process_epoch"], "contact process mismatch")
        require(row["status"] == "unconfirmed" and row["confirmed_revision"] is None,
                "first contact must remain unconfirmed")
        require(step["submitted_confirmation_revision"] is None, "first contact cannot submit confirmation")
        require(row["last_contact_at_ms"] > 0, "contact needs a server timestamp")
    for case in CASES[1:]:
        require(len(steps[case]["rows"]) == 2, f"{case} must show exactly A and B")
        require({row["pod_name"] for row in steps[case]["rows"]} == {a_name, b_name},
                f"{case} includes an uncontacted instance")
    v1 = steps["v1_confirmed"]
    a_v1, b_v1 = instance(v1, a_name), instance(v1, b_name)
    revision = a_v1["confirmed_revision"]
    require(isinstance(revision, int) and revision > 0, "V1 confirmation is missing")
    for row in [a_v1, b_v1]:
        require(row["target_revision"] == row["confirmed_revision"] == revision,
                "A/B must both confirm the first active revision")
        require(row["control_epoch"] == row["target_control_epoch"], "V1 epoch mismatch")
    for row, first in [(a_v1, first_a), (b_v1, first_b)]:
        require(row["pod_uid"] == first["pod_uid"] and row["process_epoch"] == first["process_epoch"],
                "V1 confirmation must belong to the contacted process")
    require(v1["pod_name"] == b_name and v1["submitted_confirmation_revision"] == revision,
            "V1 case must submit B's actual installed confirmation")
    require(v1["submitted_confirmation_epoch"] == b_v1["control_epoch"], "B's V1 confirmation epoch mismatch")
    staggered = steps["v2_staggered"]
    a_v2, b_stale = instance(staggered, a_name), instance(staggered, b_name)
    target = a_v2["target_revision"]
    require(isinstance(target, int) and target > revision, "V2 must advance the active revision")
    require(a_v2["confirmed_revision"] == target and b_stale["confirmed_revision"] == revision,
            "V2 must show staggered A/B confirmations")
    require(b_stale["target_revision"] == target, "B must project current V2 target")
    require(a_v2["target_control_epoch"] == b_stale["target_control_epoch"], "target epoch mismatch")
    for row, prior in [(a_v2, a_v1), (b_stale, b_v1)]:
        require(all(row[field] == prior[field] for field in ["namespace", "service_account", "pod_uid", "process_epoch"]),
                "staggered confirmation must retain the contacted identities")
    require(staggered["pod_name"] == a_name and staggered["submitted_confirmation_revision"] == target,
            "V2 case must submit A's actual installed confirmation")
    require(staggered["submitted_confirmation_epoch"] == a_v2["control_epoch"], "A's V2 confirmation epoch mismatch")
    late = steps["late_confirmation_rejected"]
    require(late["pod_name"] == a_name and late["pod_uid"] == a_v2["pod_uid"]
            and late["process_epoch"] == a_v2["process_epoch"]
            and late["submitted_confirmation_revision"] == revision
            and late["submitted_confirmation_epoch"] == a_v2["control_epoch"]
            and late["rpc_code"] == "FailedPrecondition", "late case must submit old A confirmation")
    require(late["rows"] == staggered["rows"], "late confirmation changed current state/contact time")
    b_unknown = instance(steps["b_unknown"], b_name)
    require(b_unknown["status"] == "unknown", "B must exceed the contact window")
    require(progress(b_unknown) == progress(b_stale), "expiry changed B's saved progress")
    replacement = steps["b_replaced"]
    b_new = instance(replacement, b_name)
    require(replacement["rpc_code"] == "Ok", "new B must authenticate successfully")
    require(b_new["pod_uid"] == replacement["pod_uid"] != b_stale["pod_uid"],
            "same-name replacement needs a new UID")
    require(b_new["status"] == "unconfirmed" and b_new["confirmed_revision"] is None,
            "replacement must start unconfirmed")
    require(replacement["submitted_confirmation_revision"] is None, "replacement cannot inherit confirmation")
    require(b_new["process_epoch"] == replacement["process_epoch"], "replacement process mismatch")
    require(b_new["target_revision"] == target
            and b_new["target_control_epoch"] == b_stale["target_control_epoch"],
            "replacement must project the current active target")
    prior = replacement
    for case, code in [("old_uid_rejected", "FailedPrecondition"),
                       ("invalid_auth_rejected", "Unauthenticated"),
                       ("cross_workspace_rejected", "PermissionDenied")]:
        step = steps[case]
        require(step["rpc_code"] == code, f"{case} returned the wrong status")
        require(step["rows"] == prior["rows"], f"{case} changed visible state/contact time")
        prior = step
    old = steps["old_uid_rejected"]
    require(old["pod_name"] == b_name and old["pod_uid"] == b_stale["pod_uid"],
            "old UID case must replay the retired B identity")
    require(old["submitted_confirmation_revision"] == revision, "old UID must replay its old installed confirmation")
    require(steps["cross_workspace_rejected"]["request_workspace"] != first_a["request_workspace"],
            "cross-workspace case must actually request a different workspace")


if __name__ == "__main__":
    verify([json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines() if line.strip()])
    print("T19 real-service trajectory passed")
