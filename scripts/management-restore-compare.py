#!/usr/bin/env python3
"""Compare a T17 isolated restore export with its pinned backup cut, before new traffic."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import sys


# Identifiers and projections emitted by T17 management_pg_recovery.facts.
VERSION_KEYS = {
    "configuration": "workspace_id", "plans": "workspace_id plan_id",
    "publication": "workspace_id", "compensation": "operation_id",
    "operations": "operation_id", "schema": "marker", "instances_demo": "instance_id",
    "billing_demo": "event_id", "bodies_demo": "body_id", "tombstones_demo": "identity",
}
VERSION_VALUES = {
    "configuration": "revision", "plans": "head_revision",
    "publication": "active_revision lkg_revision prepared_revision",
    "compensation": "before_revision after_revision activated compensated",
    "operations": "schema_version generation state finalization_pending", "schema": "version",
    "instances_demo": "registry_version control_epoch generation",
    "billing_demo": "accounting_version price_version currency", "bodies_demo": "body_version bytes",
    "tombstones_demo": "tombstone_version accounting_version",
}
REQUIRED_TABLES = {
    "hiroute.management_bootstrap", "hiroute.control_repository_meta", "hiroute.workspace_state",
    "hiroute.workspace_revision_heads", "hiroute.plan_heads", "hiroute.plan_versions",
    "hiroute.publication_heads", "hiroute.gateway_publications", "hiroute.control_effects",
    "hiroute.operations", "hiroute.tier1_stream", "hiroute.tier1_event",
    "t17_demo.instance_versions", "t17_demo.billing_entries", "t17_demo.body_versions",
    "t17_demo.tombstone_versions",
}
ACK_KEY = "workspace control_epoch producer_epoch stream"
FIXTURE_DOMAINS = ["instances", "billing", "bodies", "tombstones"]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def encoded(value):
    # Match T17's schema_sha256 serialization. This also distinguishes false from 0.
    return json.dumps(value, sort_keys=True, allow_nan=False).encode()


def digest(value):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{64}", value) is not None


def unique_object(pairs):
    result = {}
    for name, value in pairs:
        require(name not in result, "duplicate JSON member")
        result[name] = value
    return result


def finite_float(token):
    value = float(token)
    require(math.isfinite(value), "non-finite JSON number")
    return value


def load_file(path, name, hashes):
    require(path.is_file(), f"{name} must be an explicit regular file")
    data = path.read_bytes()
    hashes[name] = sha(data)
    result = json.loads(data, object_pairs_hook=unique_object, parse_constant=finite_float,
                        parse_float=finite_float)
    require(isinstance(result, dict), f"expected a JSON object for {name}")
    return result


def index(rows, keys, values, section):
    require(isinstance(rows, list), f"expected rows in {section}")
    result = {}
    for row in rows:
        require(isinstance(row, dict) and row.keys() == set((keys + " " + values).split()),
                f"unsupported row in {section}")
        identity = tuple(row[k] for k in keys.split())
        for k, value in zip(keys.split(), identity):
            if k == "stream":
                require(type(value) is int and value in (1, 2, 3), "invalid ACK stream")
            else:
                require(isinstance(value, str) and value.strip(), f"invalid identity in {section}")
        require(identity not in result, f"duplicate coordinate in {section}")
        result[identity] = row
    return result


def inventory(facts, baseline):
    require(facts.keys() == {"tables", "versions", "ack_watermarks", "schema", "schema_sha256",
                             "sequences", "accounting_demo", "fixture_only_domains"},
            "unsupported T17 facts sections")
    tables = facts["tables"]
    require(isinstance(tables, dict), "missing table inventory")
    if baseline:
        require(REQUIRED_TABLES <= tables.keys(), "incomplete backup table inventory")
    for table in tables.values():
        require(table.keys() == {"count", "sha256"} and type(table["count"]) is int
                and table["count"] >= 0 and digest(table["sha256"]),
                "invalid table count or digest")
    schema = facts["schema"]
    require(all(isinstance(schema[k], list) for k in
                ("tables", "relations", "columns", "constraints", "indexes", "views")),
            "incomplete schema inventory")
    require(sha(encoded(schema)) == facts["schema_sha256"], "schema checksum mismatch")
    require(isinstance(facts["sequences"], dict), "invalid sequence inventory")
    require(facts["fixture_only_domains"] == FIXTURE_DOMAINS, "unknown fixture domain coverage")
    versions = facts["versions"]
    require(versions.keys() == VERSION_KEYS.keys(), "unsupported T17 version coordinates")
    projections = {
        name: index(versions[name], keys, VERSION_VALUES[name], name)
        for name, keys in VERSION_KEYS.items()
    }
    projections["accounting_demo"] = index(facts["accounting_demo"], "currency",
                                          "entries amount_micros", "accounting_demo")
    acks = index(facts["ack_watermarks"], ACK_KEY, "through_sequence", "ACK")
    for row in acks.values():
        high = row["through_sequence"]
        require(type(high) is int and high >= 0, "invalid ACK watermark")
    if baseline:
        require(all(projections.values()) and acks, "missing populated T17 backup coordinates")
    return projections, acks


def checked_cut(cut, db):
    require(cut["database"] == db and all(isinstance(cut[k], str) and cut[k].isascii()
            and cut[k].isdigit() and int(cut[k]) > 0 for k in ("system_identifier", "database_oid")),
            "invalid isolated database identity")
    require(all(type(cut[k]) is int and cut[k] == 0 for k in
                ("connection_limit", "other_sessions", "prepared_transactions"))
            and cut["superusers"] == ["hiroute_operator"], "incomplete database fence")
    return cut["system_identifier"], cut["database_oid"]


def check_receipt(receipt, manifest, pin, reference, reference_acks):
    require(receipt["verdict"] == "pass" and receipt["scope"] == "isolated fixture"
            and receipt["operation"] in ("demo", "restore"), "missing completed isolated T17 receipt")
    require(receipt["manifest_sha256"] == pin and receipt["archive_sha256"] == manifest["archive_sha256"],
            "T17 receipt checksum does not identify this backup")
    source = manifest["database_cut"]
    require(encoded(receipt["source_cut"]) == encoded(source), "receipt source cut mismatch")
    require(checked_cut(source, "t17_source") != checked_cut(receipt["restored_cut"], "t17_restored"),
            "restored database is the source")
    receipt_acks = index(receipt["ack_watermarks"], ACK_KEY, "through_sequence", "receipt ACK")
    require(type(receipt["tables_verified"]) is int and receipt["tables_verified"] == len(reference["tables"])
            and encoded(receipt["accounting"]) == encoded(reference["accounting_demo"])
            and receipt_acks == reference_acks
            and all(type(r["through_sequence"]) is int for r in receipt_acks.values()),
            "T17 receipt does not cover the selected facts")


def ack_reason(key, before, after, old, new):
    epoch = key[1]
    if before is None:
        if epoch == old:
            return "old_epoch_added"
        return "new_epoch_before_reopen" if epoch == new else "unexpected_epoch_added"
    if after is None:
        return "checkpoint_ack_missing"
    if epoch == old and after["through_sequence"] > before["through_sequence"]:
        return "old_epoch_advanced"
    return "checkpoint_ack_changed"


def compare(args, report):
    old, new = args.old_control_epoch, args.new_control_epoch
    require(old.strip() == old and new.strip() == new and old and new and old != new,
            "supply distinct, nonblank old and new control epochs")
    hashes = report["input_sha256"]
    manifest = load_file(args.manifest, "manifest", hashes)
    require(hashes["manifest"] == args.manifest_sha256, "manifest checksum mismatch")
    require(manifest["format"] == "hiroute.isolated-pg-backup/v1" and digest(manifest["archive_sha256"]),
            "unsupported or incomplete T17 manifest")
    reference = manifest["facts"]
    expected, old_acks = inventory(reference, True)
    require(any(key[1] == old for key in old_acks), "old control epoch absent from backup ACKs")
    require(all(key[1] != new for key in old_acks)
            and all(r["control_epoch"] != new for r in expected["instances_demo"].values()),
            "proposed new control epoch already occurs in backup")
    restored = load_file(args.restored_facts, "restored_facts", hashes)
    actual, observed_acks = inventory(restored, False)
    differences = report["differences"]

    def record(section, identity, before, after, reason="changed"):
        if encoded(before) != encoded(after):
            differences.append(dict(section=section, coordinate=identity, expected=before,
                                    observed=after, reason=reason))

    for table in sorted(reference["tables"].keys() | restored["tables"].keys()):
        record("tables", table, reference["tables"].get(table), restored["tables"].get(table))
    for name in expected:
        keys = ("currency" if name == "accounting_demo" else VERSION_KEYS[name]).split()
        for key in sorted(expected[name].keys() | actual[name].keys()):
            record(name, dict(zip(keys, key)), expected[name].get(key), actual[name].get(key))
    for key in sorted(old_acks.keys() | observed_acks.keys()):
        before, after = old_acks.get(key), observed_acks.get(key)
        record("ack_watermarks", dict(zip(ACK_KEY.split(), key)), before, after,
               ack_reason(key, before, after, old, new))

    record("schema_sha256", None, reference["schema_sha256"], restored["schema_sha256"])
    for sequence in sorted(reference["sequences"].keys() | restored["sequences"].keys()):
        record("sequences", sequence, reference["sequences"].get(sequence), restored["sequences"].get(sequence))
    checkpoint = "different" if differences else "match"
    report.update(
        comparison=checkpoint, checkpoint_comparison=checkpoint,
        old_control_epoch=old, proposed_new_control_epoch=new,
        manifest_archive_sha256=manifest["archive_sha256"],
        tables_compared=len(reference["tables"].keys() | restored["tables"].keys()),
        backup_ack_watermarks=reference["ack_watermarks"], observed_ack_watermarks=restored["ack_watermarks"],
        fixture_only_domains=FIXTURE_DOMAINS,
    )
    # A failed or interrupted T17 run may have no completion receipt. Preserve
    # any independently supplied snapshot differences when provenance is incomplete.
    require(args.receipt is not None, "missing isolated T17 receipt")
    receipt = load_file(args.receipt, "receipt", hashes)
    check_receipt(receipt, manifest, hashes["manifest"], reference, old_acks)
    report["database_cuts"] = {"source": receipt["source_cut"], "restored": receipt["restored_cut"]}
    if args.after_resync_facts:
        later = load_file(args.after_resync_facts, "after_resync_facts", hashes)
        _, later_acks = inventory(later, False)
        count_before = len(differences)
        for key in sorted(old_acks.keys() | later_acks.keys()):
            if key[1] != new:
                before, after = old_acks.get(key), later_acks.get(key)
                record("after_resync_acks", dict(zip(ACK_KEY.split(), key)), before, after,
                       ack_reason(key, before, after, old, new))
        new_prefix = any(k[1] == new and r["through_sequence"] > 0 for k, r in later_acks.items())
        status = "consistent" if new_prefix else "new_epoch_unobserved"
        if len(differences) > count_before:
            status = "different"
        report["after_resync_acks"] = dict(status=status, watermarks=later["ack_watermarks"],
                                           positive_new_epoch_prefix=new_prefix)
        if differences:
            report["comparison"] = "different"
        elif not new_prefix:
            raise ValueError("post-resync export has no positive ACK in the proposed new epoch")
    return int(bool(differences))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("manifest", "restored-facts"):
        parser.add_argument("--" + arg, type=Path, required=True)
    parser.add_argument("--receipt", type=Path, help="T17 completion receipt binding the isolated cuts")
    parser.add_argument("--manifest-sha256", required=True, help="digest retained at the original backup cut")
    parser.add_argument("--old-control-epoch", required=True)
    parser.add_argument("--new-control-epoch", required=True, help="proposed epoch for reopening after this cut")
    parser.add_argument("--after-resync-facts", type=Path,
                        help="optional later export from the same isolated target for ACK comparison")
    args = parser.parse_args()
    report = dict(scope="offline T17 checkpoint and optional post-resync ACK comparison",
                  comparison="incomplete", restore_accepted=False, input_sha256={}, differences=[])
    try:
        code = compare(args, report)
    except (KeyError, ValueError, TypeError, AttributeError, OSError, RecursionError) as exc:
        report["comparison"] = "incomplete"
        report["error"] = str(exc)
        code = 2
    print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))
    return code


if __name__ == "__main__":
    sys.exit(main())
