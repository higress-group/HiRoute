#!/usr/bin/env python3
"""Rehearse a pre-migration backup or replay its verified packet into a new PG fixture."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import traceback

from management_pg_recovery import archive
from management_pg_recovery.facts import facts, seed_sql, verify_demo_cut
from management_pg_recovery.isolated import RESTORED, SOURCE, new_cluster

REPO = Path(__file__).resolve().parents[1]


def app_identity(args):
    if args.hirouted is None and args.console_assets is None and args.hirouted_sha256 is None:
        return None
    if None in (args.hirouted, args.console_assets, args.hirouted_sha256):
        raise ValueError("supply --hirouted, --hirouted-sha256 and --console-assets together")
    from management_pg_recovery.application import assets_sha256
    if archive.sha256(args.hirouted) != args.hirouted_sha256:
        raise ValueError("retained application checksum mismatch")
    return {"hirouted_sha256": args.hirouted_sha256,
            "console_assets_sha256": assets_sha256(args.console_assets)}


def execute(args, run):
    app = app_identity(args)
    packet = run / "backup" if args.command == "demo" else args.packet.resolve()
    if args.command == "restore":
        manifest_hash = args.manifest_sha256
        manifest = archive.verify_packet(packet, manifest_hash)
        if app and manifest["application"] != app:
            raise ValueError("application did not match retained cut")
    receipt = {"operation": args.command, "scope": "isolated fixture", "application": "unexercised"}
    with new_cluster(args.pg_bin_dir.resolve(), run) as cluster:
        def read_facts(db):
            state = facts(lambda sql: cluster.query(db, sql))
            verify_demo_cut(state)
            return state
        if args.command == "demo":
            cluster.create_database(SOURCE)
            cluster.query(SOURCE, seed_sql(REPO))
            receipt["drain"] = cluster.close_and_drain()
            manifest_hash = archive.backup(cluster, packet, read_facts, app)
            # Publish the cut identity independently of the packet for later replay.
            (run / "manifest.sha256").write_text(manifest_hash + "\n")
            manifest = archive.verify_packet(packet, manifest_hash)
            cluster.inject_failed_migration()
            receipt["migration_fault"] = "t17_migration_fault"
            receipt["after_failed_migration"] = cluster.reject_writer()
            archive.check_equal(manifest["facts"], read_facts(SOURCE))
        actual = archive.restore(cluster, packet, manifest_hash, read_facts)
        archive.write_json(run / "restored-facts.json", actual)
        receipt.update(manifest_sha256=manifest_hash, archive_sha256=manifest["archive_sha256"],
                       tables_verified=len(actual["tables"]), accounting=actual["accounting_demo"],
                       ack_watermarks=actual["ack_watermarks"], source_cut=manifest["database_cut"],
                       restored_cut=cluster.require_drained(RESTORED))
        receipt["postgres_tools_sha256"] = {
            name: archive.sha256(cluster.bin_dir / name)
            for name in ("postgres", "psql", "pg_dump", "pg_restore")
        }
        if app:
            from management_pg_recovery.application import WORKSPACE, rehearse
            if app_identity(args) != manifest["application"]:
                raise ValueError("application changed after cut")
            config = json.loads(Path(cluster.manifest["configs"]["runtime"]).read_bytes())
            config["database"] = RESTORED
            config_path = cluster.root / "t17-rollback-runtime.json"
            archive.write_json(config_path, config)
            # No writer can enter the disposable target except the old app's runtime.
            # The original source remains closed throughout the application rehearsal.
            cluster.query("postgres", f"REVOKE CONNECT ON DATABASE {RESTORED} FROM drill_writer; "
                          f"ALTER DATABASE {RESTORED} CONNECTION LIMIT -1")
            revisions = {row["workspace_id"]: row["revision"]
                         for row in actual["versions"]["configuration"]}
            receipt["application"] = rehearse(args.hirouted, args.hirouted_sha256,
                                              args.console_assets, config_path, cluster.root / "app",
                                              revisions[WORKSPACE])
        if args.command == "demo":
            archive.check_equal(manifest["database_cut"], cluster.require_drained(SOURCE))
            receipt["after_restore"] = cluster.reject_writer()
            archive.check_equal(manifest["facts"], read_facts(SOURCE))
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    commands = [sub.add_parser("demo"), sub.add_parser("restore")]
    commands[1].add_argument("--packet", required=True, type=Path)
    commands[1].add_argument("--manifest-sha256", required=True)
    for command in commands:
        command.add_argument("--pg-bin-dir", required=True, type=Path)
        command.add_argument("--output", required=True, type=Path, help="new private results directory")
        command.add_argument("--hirouted", type=Path, help="retained management binary")
        command.add_argument("--hirouted-sha256", help="expected digest of the pre-migration binary")
        command.add_argument("--console-assets", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    run = args.output.absolute()
    run.mkdir(mode=0o700, exist_ok=False)
    try:
        receipt = execute(args, run)
    except (ValueError, OSError, RuntimeError, subprocess.SubprocessError) as exc:
        # SQL input is private. Keep psql stderr in the protected result only.
        stderr = getattr(exc, "stderr", None)
        if isinstance(stderr, bytes):
            stderr = stderr.decode(errors="replace")
        location = traceback.extract_tb(exc.__traceback__)[-1]
        archive.write_json(run / "failure.json", {
            "error": str(exc), "stderr": stderr, "file": Path(location.filename).name,
            "line": location.lineno, "function": location.name,
        })
        print(f"Recovery failed; see {run / 'failure.json'}", file=sys.stderr)
        return 1
    archive.write_json(run / "receipt.json", dict(receipt, verdict="pass"))
    print(run / "receipt.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
