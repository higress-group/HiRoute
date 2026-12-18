#!/usr/bin/env python3
"""Prepare a restored management database and release its SyncConfig fence."""
import argparse
import json
import sys
import tempfile
import uuid
from pathlib import Path

from management_pg_recovery.archive import verify_packet
from management_pg_recovery.inventory import require_epoch_inventory
from management_pg_recovery.operator import OperatorDatabase
from management_pg_recovery.redis_transport import RedisClient, private_json
from management_pg_recovery.transition import (
    digest, empty_target, entry, fenced_source, identity, prepare_target, release_target,
    require, workspace_state,
)


def physical(db):
    return (db["system_identifier"], db["database_oid"])


def run(args):
    recovery_id = str(uuid.UUID(args.recovery_id))
    require(args.schema != "hiroute_recovery", "reserved operator schema")
    require(args.old_control_epoch.strip() == args.old_control_epoch and args.old_control_epoch,
            "missing current serving epoch")
    with tempfile.TemporaryDirectory() as staging:
        archive = Path(staging) / "verified.dump"
        manifest = verify_packet(args.packet, args.manifest_sha256, archive)
        require_epoch_inventory(manifest["facts"], args.schema)
        cut = manifest["database_cut"]
        require(all(type(cut.get(k)) is int and cut[k] == 0
                    for k in ("connection_limit", "other_sessions", "prepared_transactions"))
                and isinstance(cut.get("superusers"), list) and len(cut["superusers"]) == 1,
                "selected archive lacks a drained database cut")
        backup_source = identity(cut)
        with (OperatorDatabase(args.pg_bin_dir, args.source_service, args.schema, args.workspace) as source,
              OperatorDatabase(args.pg_bin_dir, args.target_service, args.schema, args.workspace) as target):
            # Compare physical identities, including aliases of the same database,
            # before taking either lock or changing either generation.
            src = identity(source.cut())
            dst = identity(target.cut())
            require(physical(dst) not in (physical(src), physical(backup_source)),
                    "restore requires a separate target database")
            source.lock()
            target.lock()
            source.require_drained()
            target.require_drained()
            if src != backup_source:
                # Replaying the original backup after a previous promotion: the
                # serving epoch must have a durable link back to that lineage.
                state = workspace_state(source, args.schema, args.workspace)
                previous = entry(source, "target", state["recovery_id"]) if state["recovery_id"] else None
                require(previous and previous["binding"]["backup_source"] == backup_source
                        and previous["receipt"]["next_epoch"] == state["epoch"],
                        "selected backup is outside the serving database lineage")
            binding = dict(recovery_id=recovery_id, workspace=args.workspace, schema=args.schema,
                           old_epoch=args.old_control_epoch, source=src, target=dst,
                           backup_source=backup_source, manifest_sha256=args.manifest_sha256,
                           archive_sha256=manifest["archive_sha256"])
            if args.phase == "prepare" and entry(target, "target", recovery_id) is None:
                require(empty_target(target), "selected target database already has objects")
            fence = fenced_source(source, binding, create=args.phase == "prepare")
            if args.phase == "prepare":
                plan = prepare_target(target, binding, fence, manifest, archive)
                return dict(phase="prepared", plan=plan, plan_sha256=digest(plan))
            return release_target(target, binding, fence, args.owner_receipts,
                                  target_redis=RedisClient(private_json(args.target_redis)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="phase", required=True)
    for name in ("prepare", "ready"):
        action = actions.add_parser(name)
        action.add_argument("--pg-bin-dir", type=Path, required=True)
        action.add_argument("--source-service", required=True)
        action.add_argument("--target-service", required=True)
        action.add_argument("--schema", required=True)
        action.add_argument("--workspace", required=True)
        action.add_argument("--old-control-epoch", required=True)
        action.add_argument("--recovery-id", required=True)
        action.add_argument("--packet", type=Path, required=True)
        action.add_argument("--manifest-sha256", required=True)
        if name == "ready":
            action.add_argument("--owner-receipts", type=Path, required=True)
            action.add_argument("--target-redis", type=Path, required=True,
                                help="private Redis operator config used by the rebuild owner")
    try:
        result = run(parser.parse_args())
    except (OSError, ValueError, KeyError, TypeError, RuntimeError) as error:
        print(json.dumps({"ready": False, "error": str(error)}), file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
