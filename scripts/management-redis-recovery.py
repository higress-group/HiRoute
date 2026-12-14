#!/usr/bin/env python3
"""Capture actual quota assets or rebuild a never-ready T18 Redis namespace.

This owner does not issue credit, mutate PG business state, or publish readiness.
All source/target access uses existing operator services and mounted credentials.
"""

import argparse
import os
import sys
from contextlib import ExitStack
from pathlib import Path

from management_pg_recovery.archive import write_json
from management_pg_recovery.operator import OperatorDatabase
from management_pg_recovery.redis_owner import capture, checked_plan, rebuild
from management_pg_recovery.redis_transport import (
    RedisClient,
    private_bytes,
    private_json,
)


def run(args, output):
    source_redis = RedisClient(
        private_json(args.source_redis), output / "source-commands"
    )
    prepared = private_json(args.prepared) if args.prepared else None
    drain = private_json(args.drain_receipt) if args.drain_receipt else None
    previous = [private_bytes(path) for path in args.previous_owner_receipt]
    if args.command == "rebuild" or args.phase == "withdrawn":
        plan = checked_plan(prepared)
        if (args.schema, args.workspace, args.old_control_epoch) != (
            plan["schema"],
            plan["workspace"],
            plan["old_epoch"],
        ):
            raise RuntimeError("operator_arguments_differ_from_plan")
    with ExitStack() as sessions:
        source = sessions.enter_context(
            OperatorDatabase(
                args.pg_bin_dir, args.source_service, args.schema, args.workspace
            )
        )
        if args.command == "capture":
            return capture(
                source,
                source_redis,
                args.workspace,
                args.old_control_epoch,
                phase=args.phase,
                prepared=prepared,
                drain_receipt=drain,
                prior_receipts=previous,
            )
        target_redis = RedisClient(
            private_json(args.target_redis), output / "target-commands"
        )
        target = sessions.enter_context(
            OperatorDatabase(
                args.pg_bin_dir, args.target_service, args.schema, args.workspace
            )
        )
        return rebuild(
            source,
            target,
            source_redis,
            target_redis,
            prepared,
            private_json(args.withdrawn_snapshot),
            drain,
            prior_receipts=previous,
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("capture", "rebuild"):
        action = commands.add_parser(command)
        action.add_argument("--pg-bin-dir", type=Path, required=True)
        action.add_argument("--source-service", required=True)
        action.add_argument("--schema", required=True)
        action.add_argument("--workspace", required=True)
        action.add_argument("--old-control-epoch", required=True)
        action.add_argument("--source-redis", type=Path, required=True)
        action.add_argument(
            "--previous-owner-receipt",
            type=Path,
            action="append",
            default=[],
            help="original prior Redis owner file, pinned by source PG ready journal; repeat for each hop",
        )
        action.add_argument("--prepared", type=Path, required=command == "rebuild")
        action.add_argument("--drain-receipt", type=Path, required=command == "rebuild")
        action.add_argument(
            "--output", type=Path, required=True, help="new private directory"
        )
        if command == "capture":
            action.add_argument(
                "--phase", choices=("checkpoint", "withdrawn"), required=True
            )
        else:
            action.add_argument("--target-service", required=True)
            action.add_argument("--target-redis", type=Path, required=True)
            action.add_argument("--withdrawn-snapshot", type=Path, required=True)
    args = parser.parse_args()
    if (
        args.command == "capture"
        and args.phase == "withdrawn"
        and (args.prepared is None or args.drain_receipt is None)
    ):
        parser.error("withdrawn capture requires --prepared and --drain-receipt")
    os.umask(0o077)
    output = args.output.absolute()
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    try:
        result = run(args, output)
    except (OSError, ValueError, KeyError, TypeError, RuntimeError) as error:
        write_json(output / "failure.json", {"error": str(error), "complete": False})
        print(f"Redis recovery failed; see {output / 'failure.json'}", file=sys.stderr)
        return 1
    filename = (
        "redis_namespace_rebuilt.json"
        if args.command == "rebuild"
        else "financial-state.json"
    )
    write_json(output / filename, result)
    print(output / filename)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
