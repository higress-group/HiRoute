#!/usr/bin/env python3
"""Operator-only production freeze, actual process drain and legacy T17 packet.

No serving endpoint or ACK is forged. A missing boot receipt keeps the cut closed.
The operator session retains the T16 migration lock through the entire dump/cut.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import time

from management_pg_recovery import archive
from management_pg_recovery.application import assets_sha256
from management_pg_recovery.inventory import database_inventory, require_epoch_inventory
from management_pg_recovery.operator import OperatorDatabase, MIGRATION_LOCK, literal, _environment
from management_pg_recovery.transition import digest, entry, identity, prepared_target_digest, watermarks, workspace_state


# Shared with backup_gate.rs. This lock covers just registration and freeze
# admission. The T16 lifetime lock still excludes writers and unknown commits.
REGISTRATION_LOCK = MIGRATION_LOCK + 1


def checked_id(value):
    if not re.fullmatch(r"[A-Za-z0-9_-]{16,128}", value):
        raise ValueError("freeze ID must contain 16..128 ASCII letters, digits, underscores or hyphens")
    return value


def require_single_gate(db):
    schemas=json.loads(db.query("SELECT coalesce(jsonb_agg(DISTINCT n.nspname),'[]'::jsonb) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.relname IN ('management_backup_gate','control_repository_meta') AND n.nspname NOT IN ('pg_catalog','information_schema')"))
    if schemas!=[db.schema]:
        raise RuntimeError("production cut requires one dedicated management schema; other fleets are not implicitly drained")


def state(db):
    namespace = '"' + db.schema + '"'
    return json.loads(db.query(
        "SELECT jsonb_build_object('freeze_id',g.freeze_id,"
        "'previous_connection_limit',g.previous_connection_limit,"
        "'registered_boots',(SELECT count(*) FROM " + namespace + ".management_backup_participant),"
        "'participants',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY p.boot_id),'[]'::jsonb) "
        f"FROM {namespace}.management_backup_participant p WHERE NOT p.drained OR p.drained_at IS NULL)) "
        f"FROM {namespace}.management_backup_gate g WHERE singleton"
    ))


def boots_without_backend(db):
    """Identify pending boots that cannot acknowledge on their original session."""
    return json.loads(db.query(f"""
        SELECT pg_stat_clear_snapshot();
        SELECT coalesce(jsonb_agg(p.boot_id ORDER BY p.boot_id),'[]'::jsonb)
        FROM "{db.schema}".management_backup_participant p
        WHERE (NOT p.drained OR p.drained_at IS NULL) AND NOT EXISTS (
            SELECT FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid
            WHERE a.pid=p.backend_pid AND a.backend_start<=p.joined_at
                AND a.datname=current_database() AND a.backend_type='client backend'
                AND l.locktype='advisory' AND l.database=a.datid AND l.granted
                AND l.mode='ShareLock' AND l.objsubid=1
                AND l.classid={MIGRATION_LOCK >> 32}::oid
                AND l.objid={MIGRATION_LOCK & 0xFFFFFFFF}::oid
        );
    """))


def require_current_markers(db):
    namespace='"'+db.schema+'"'
    markers=json.loads(db.query(f"SELECT json_build_object('foundation',(SELECT version::text FROM {namespace}.management_bootstrap WHERE singleton),'control',(SELECT version::text FROM {namespace}.control_repository_meta WHERE singleton),'sync',(SELECT version::text FROM {namespace}.gateway_sync_meta WHERE singleton))"))
    if markers!={"foundation":"1","control":"3","sync":"1"}:
        raise RuntimeError("T16 current schema/rollback admission is not satisfied")


def production_facts(db):
    # Reuse T17/T18's complete original inventory, never seed or require demo tables.
    require_current_markers(db)
    inventory=database_inventory(db.query)
    require_epoch_inventory(inventory,db.schema)
    namespace='"'+db.schema+'"'
    def rows(statement):
        return json.loads(db.query("SELECT coalesce(jsonb_agg(to_jsonb(value)),'[]'::jsonb) FROM ("+statement+") value"))
    return {**inventory,
            "versions": {
                "configuration": rows(f"SELECT workspace_id,revision FROM {namespace}.workspace_revision_heads ORDER BY workspace_id"),
                "publication": rows(f"SELECT workspace_id,active_revision,lkg_revision,prepared_revision FROM {namespace}.publication_heads ORDER BY workspace_id"),
                "instances": rows(f"SELECT workspace_id,namespace,pod_uid,process_epoch,control_epoch,confirmed_revision,last_contact_at_ms FROM {namespace}.gateway_sync_sessions ORDER BY workspace_id,namespace,pod_uid,process_epoch"),
            },
            "ack_watermarks":rows(f"SELECT workspace,control_epoch,producer_epoch,stream,through_sequence FROM {namespace}.tier1_stream ORDER BY workspace,control_epoch,producer_epoch,stream"),
            "fixture_only_domains":[]}


def request_freeze(db, freeze_id):
    namespace = '"' + db.schema + '"'
    selected = literal(freeze_id)
    require_single_gate(db)
    # The caller owns this connection and closes it on failure, rolling back
    # any uncommitted changes. Read Committed sees registrations that won the
    # lock before the cut, and later registrations see the committed gate.
    db.query("BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL synchronous_commit=on; "
             f"SELECT pg_advisory_xact_lock({REGISTRATION_LOCK}::bigint);")
    current = state(db)
    previous = current["previous_connection_limit"]
    if (current["freeze_id"] is None) != (previous is None) or (
            previous is not None and (type(previous) is not int or previous < -1)):
        raise RuntimeError("inconsistent backup gate state; preserve for diagnosis")
    if current["freeze_id"] not in (None, freeze_id):
        raise RuntimeError("another backup freeze already owns admission")
    missing = boots_without_backend(db)
    if missing:
        raise RuntimeError(f"unconfirmed boots without original backup backends: {json.dumps(missing)}; "
                           "backup admission unchanged; see failed-cut operator recovery")
    if current["registered_boots"] == 0:
        raise RuntimeError("no registered production fleet; connection counts cannot certify legacy writers")
    database_cut = db.cut()
    database = database_cut["database"]
    if not re.fullmatch(r"[a-z][a-z0-9_]{0,62}", database):
        raise RuntimeError("unexpected database identifier")
    limit = database_cut["connection_limit"]
    if previous is not None and limit not in (0, previous):
        raise RuntimeError("connection limit disagrees with retained backup freeze")
    db.query(f"UPDATE {namespace}.management_backup_gate SET freeze_id={selected},"
             "previous_connection_limit=(SELECT datconnlimit FROM pg_database "
             "WHERE datname=current_database()) WHERE singleton AND freeze_id IS NULL; "
             f'ALTER DATABASE "{database}" CONNECTION LIMIT 0; COMMIT;')
    frozen = state(db)
    if frozen["freeze_id"] != freeze_id:
        raise RuntimeError("backup freeze ownership changed")
    return frozen


def flush_frozen_gate(db, freeze_id):
    barrier = db.query("BEGIN; SET LOCAL synchronous_commit=on; "
                       f'UPDATE "{db.schema}".management_backup_gate SET freeze_id=freeze_id '
                       f"WHERE singleton AND freeze_id={literal(freeze_id)} RETURNING freeze_id; COMMIT;")
    if barrier != freeze_id:
        raise RuntimeError("durable T16 cut barrier lost freeze ownership")


def await_production_drain(db, freeze_id, timeout):
    require_single_gate(db)
    deadline = time.monotonic() + timeout
    while True:
        frozen = state(db)
        if frozen["freeze_id"] != freeze_id:
            raise RuntimeError("backup freeze ownership changed")
        if frozen["registered_boots"] == 0:
            raise RuntimeError("no registered production fleet; connection counts cannot certify legacy writers")
        if not frozen["participants"]:
            locked = db.query(f"SELECT pg_try_advisory_lock({MIGRATION_LOCK}::bigint)") == "t"
            if locked:
                # A startup racing the freeze may have held a shared lock before
                # its registration committed. Recheck after exclusive ownership.
                require_single_gate(db)
                final = state(db)
                if final["freeze_id"] != freeze_id or final["participants"] or final["registered_boots"] == 0:
                    raise RuntimeError("unconfirmed production process drain after migration exclusion")
                flush_frozen_gate(db, freeze_id)
                return final
        if time.monotonic() >= deadline:
            boots = json.dumps([row["boot_id"] for row in frozen["participants"]])
            raise RuntimeError("production writers/responses or unknown commits remain unconfirmed; "
                               f"pending boots: {boots}; keep frozen")
        time.sleep(.1)


def application_pair(args):
    if all(value is None for value in (args.hirouted,args.hirouted_sha256,args.console_assets)):
        return None
    if args.hirouted is None or not args.hirouted_sha256 or args.console_assets is None:
        raise ValueError("supply retained hirouted SHA and console assets together")
    if archive.sha256(args.hirouted)!=args.hirouted_sha256:
        raise ValueError("retained management application checksum mismatch")
    return {"hirouted_sha256":args.hirouted_sha256,
            "console_assets_sha256":assets_sha256(args.console_assets)}


def cut(args):
    application=application_pair(args)
    output = args.output.resolve()
    output.mkdir(mode=0o700, parents=False, exist_ok=False)
    packet = output / "backup"
    with OperatorDatabase(args.pg_bin_dir, args.service, args.schema, args.workspace) as db:
        initial=workspace_state(db,args.schema,args.workspace)
        if not initial["ready"]:
            raise RuntimeError("the selected serving workspace is not recovery-ready")
        requested = request_freeze(db, args.freeze_id)
        archive.write_json(output / "freeze-requested.json", requested)
        drained = await_production_drain(db, args.freeze_id, args.timeout)
        # This is additional compatibility evidence, never a replacement for the
        # real process/response receipts plus the retained T16 exclusive owner.
        database_cut = db.require_drained()
        serving=workspace_state(db,args.schema,args.workspace)
        if not serving["ready"]:
            raise RuntimeError("an unready/revoked recovery source is not a new serving cut")
        expected = production_facts(db)
        checkpoint={"format":"hiroute.management-production-checkpoint/v1",
                    "freeze_id":args.freeze_id,"database_cut":database_cut,"facts":expected}
        archive.write_json(output/"cut-checkpoint.json",checkpoint)
        (output/"cut-checkpoint.sha256").write_text(archive.sha256(output/"cut-checkpoint.json")+"\n")
        packet.mkdir(mode=0o700)
        dump = packet / "database.dump"
        subprocess.run([args.pg_bin_dir / "pg_dump", "--no-password", "--dbname",
                        "service=" + args.service, "--format=custom", "--file", dump],
                       check=True, env=_environment())
        subprocess.run([args.pg_bin_dir / "pg_restore", "--list", dump], check=True,
                       stdout=subprocess.DEVNULL, env=_environment())
        archive.check_equal(database_cut, db.require_drained())
        archive.check_equal(expected, production_facts(db))
        archive.check_equal(drained, state(db))
        if application_pair(args)!=application:
            raise RuntimeError("retained application changed during the source cut")
        manifest = {"format": "hiroute.isolated-pg-backup/v1", "database_cut": database_cut,
                    "facts": expected, "archive_sha256": archive.sha256(dump), "application": application}
        archive.write_json(packet / "manifest.json", manifest)
        pin = archive.sha256(packet / "manifest.json")
        (output / "manifest.sha256").write_text(pin + "\n")
        archive.write_json(output / "production-drain.json", {
            "format": "hiroute.management-production-drain/v1", "freeze_id": args.freeze_id,
            "workspace": args.workspace, "old_epoch":serving["epoch"], "database_cut": database_cut,
            "registered_boots":drained["registered_boots"],
            "isolated_watermarks_sha256":digest(expected["ack_watermarks"]),
            "manifest_sha256": pin, "all_registered_boots_explicitly_drained": True,
            "same_backend_t16_lock_held_through_dump": True,
            "source_remains_frozen": True,
        })
    return output / "production-drain.json"


def release(args):
    with OperatorDatabase(args.pg_bin_dir, args.service, args.schema, args.workspace) as db:
        await_production_drain(db, args.freeze_id, args.timeout)
        namespace = '"' + db.schema + '"'
        frozen = state(db)
        db.require_drained()
        # T18 recovery readiness is independent. Never reopen its revoked source
        # epoch or a target still awaiting its existing owner receipts.
        not_ready = int(db.query(f"SELECT count(*) FROM {namespace}.gateway_sync_workspaces w "
                                f"JOIN {namespace}.gateway_control_epochs e USING(workspace_id,control_epoch) "
                                "WHERE NOT e.recovery_ready"))
        if not_ready:
            raise RuntimeError("T18 recovery admission is not ready; backup release cannot override it")
        require_current_markers(db)
        if args.prepared_plan is not None:
            prepared=json.loads(args.prepared_plan.read_bytes());plan=prepared["plan"]
            if prepared["plan_sha256"]!=digest(plan) or identity(db.cut())!=plan["target"]:
                raise RuntimeError("release requires the exact T18 target plan")
            saved=entry(db,"target",plan["recovery_id"])
            serving=workspace_state(db,args.schema,args.workspace)
            if (saved is None or saved["receipt"]!=plan or saved["readiness"] is None
                    or serving["epoch"]!=plan["next_epoch"] or not serving["ready"]):
                raise RuntimeError("T18 target readiness witness is incomplete")
            if prepared_target_digest(db, ready_plan=plan) != plan["prepared_target_sha256"]:
                raise RuntimeError("T18 target changed after readiness; keep frozen")
        elif args.checkpoint is not None:
            if archive.sha256(args.checkpoint)!=args.checkpoint_sha256:
                raise RuntimeError("independent failed-cut checkpoint pin mismatch")
            checkpoint=json.loads(args.checkpoint.read_bytes())
            if (checkpoint["format"]!="hiroute.management-production-checkpoint/v1"
                    or checkpoint["freeze_id"]!=args.freeze_id
                    or identity(checkpoint["database_cut"])!=identity(db.cut())):
                raise RuntimeError("failed-cut checkpoint belongs to another source/freeze")
            archive.check_equal(checkpoint["facts"],production_facts(db))
        else:
            manifest=archive.verify_packet(args.packet,args.manifest_sha256)
            archive.check_equal(manifest["facts"],production_facts(db))
        restore_admission(db, args.freeze_id, frozen, db.require_drained()["database"])
    # Restart is explicit. The old runtime/pool is never silently resumed.
    return {"freeze_id": args.freeze_id, "admission_released": True, "restart_management_required": True}


def restore_admission(db, freeze_id, frozen, database):
    limit = frozen["previous_connection_limit"]
    if frozen["freeze_id"] != freeze_id or type(limit) is not int or limit < -1:
        raise RuntimeError("original connection admission or freeze ownership unavailable")
    if not re.fullmatch(r"[a-z][a-z0-9_]{0,62}", database):
        raise RuntimeError("unexpected database identifier")
    gate = f'"{db.schema}".management_backup_gate'
    selected = literal(freeze_id)
    restored = db.query("BEGIN; SET LOCAL synchronous_commit=on; "
                        f"SELECT pg_advisory_xact_lock({REGISTRATION_LOCK}::bigint); "
                        f"DO $release$ BEGIN IF NOT EXISTS(SELECT FROM {gate} WHERE singleton "
                        f"AND freeze_id={selected} AND previous_connection_limit={limit} FOR UPDATE) "
                        "OR (SELECT datconnlimit FROM pg_database WHERE datname=current_database())<>0 "
                        "THEN RAISE EXCEPTION 'backup admission changed'; END IF; END $release$; "
                        f'ALTER DATABASE "{database}" CONNECTION LIMIT {limit}; '
                        f"UPDATE {gate} SET freeze_id=NULL,previous_connection_limit=NULL "
                        f"WHERE singleton AND freeze_id={selected} RETURNING {selected}; COMMIT;")
    if restored != freeze_id:
        raise RuntimeError("backup admission release unconfirmed; verify the live gate before retry")


def failed_cut_state(db, freeze_id):
    require_single_gate(db)
    db.lock()
    database = db.require_drained()
    frozen = state(db)
    if frozen["freeze_id"] != freeze_id or type(frozen["previous_connection_limit"]) is not int or frozen["previous_connection_limit"] < -1:
        raise RuntimeError("failed-cut inspection requires the exact retained freeze and original limit")
    serving = workspace_state(db, db.schema, db.workspace)
    if not serving["ready"] or serving["recovery_id"] is not None:
        raise RuntimeError("T18 source or target requires the original recovery protocol")
    flush_frozen_gate(db, freeze_id)
    facts = production_facts(db)
    archive.check_equal(database, db.require_drained())
    archive.check_equal(frozen, state(db))
    return {"format": "hiroute.management-failed-cut-state/v1", "database": identity(database),
            "schema": db.schema, "workspace": db.workspace, "epoch": serving["epoch"],
            "gate": frozen, "facts": facts}


def inspect_failed_cut(args):
    with OperatorDatabase(args.pg_bin_dir, args.service, args.schema, args.workspace) as db:
        archive.write_json(args.output, failed_cut_state(db, args.freeze_id))
    return args.output


def read_pinned(path, pin):
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != pin:
        raise RuntimeError("failed-cut snapshot or owner evidence pin mismatch")
    return json.loads(data)


def cancel_failed_cut(args):
    evidence = read_pinned(args.owner_evidence, args.owner_evidence_sha256)
    # This protected, independently pinned record comes from deployment/source
    # owners. PostgreSQL cannot certify process termination or reconcile ACKs.
    if (not isinstance(evidence, dict) or evidence.get("format") != "hiroute.management-failed-cut-owner/v1"
            or any(not isinstance(evidence.get(key), str) or not evidence[key].strip()
                   for key in ("checkpoint_sha256", "fleet_termination_evidence", "source_integrity_evidence"))):
        raise RuntimeError("failed-cut cancellation requires reviewed owner evidence")
    expected = read_pinned(args.checkpoint, evidence["checkpoint_sha256"])
    if not isinstance(expected, dict) or expected.get("format") != "hiroute.management-failed-cut-state/v1":
        raise RuntimeError("failed-cut cancellation requires its inspected source snapshot")
    with OperatorDatabase(args.pg_bin_dir, args.service, args.schema, args.workspace) as db:
        live = failed_cut_state(db, args.freeze_id)
        archive.check_equal(expected, live)
        restore_admission(db, args.freeze_id, live["gate"], live["database"]["database"])
    return {"freeze_id": args.freeze_id, "failed_cut_cancelled": True,
            "restart_management_required": True,
            "unconfirmed_boots": [row["boot_id"] for row in live["gate"]["participants"]]}


def owner_receipt(args):
    prepared=json.loads(args.prepared_plan.read_bytes())
    plan=prepared["plan"]
    if prepared["plan_sha256"]!=digest(plan) or plan["workspace"]!=args.workspace or plan["schema"]!=args.schema:
        raise ValueError("prepared T18 plan binding mismatch")
    with OperatorDatabase(args.pg_bin_dir,args.service,args.schema,args.workspace) as db:
        drained=await_production_drain(db,args.freeze_id,args.timeout)
        cut=db.require_drained()
        if identity(cut)!=plan["source"]:
            raise RuntimeError("drain receipt must be generated on the plan's actual source database")
        serving=workspace_state(db,args.schema,args.workspace)
        if serving["epoch"]!=plan["old_epoch"] or serving["ready"]:
            raise RuntimeError("T18 must first durably revoke the exact source epoch")
        actual=watermarks(db,args.schema,args.workspace)
        if actual!=plan["isolated_watermarks"]:
            raise RuntimeError("source durable prefixes changed since the T18 isolation plan")
        receipt={"owner":"old_writers_and_responses_drained","complete":True,
                 "workspace":args.workspace,"next_epoch":plan["next_epoch"],
                 "plan_sha256":digest(plan),"old_epoch":plan["old_epoch"],
                 "isolated_watermarks_sha256":digest(actual),"freeze_id":args.freeze_id,
                 "database_cut":cut,"registered_boots":drained["registered_boots"],
                 "proof":"explicit production boot/transport/job drain and same-backend T16 exclusive ownership"}
        archive.write_json(args.output,receipt)
    return args.output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = {"cut": cut, "release": release, "owner-receipt": owner_receipt,
                "inspect-failed-cut": inspect_failed_cut, "cancel-failed-cut": cancel_failed_cut}
    parser.add_argument("command", choices=commands)
    parser.add_argument("--pg-bin-dir", required=True, type=Path)
    parser.add_argument("--service", required=True)
    parser.add_argument("--schema", required=True)
    parser.add_argument("--workspace", required=True)
    parser.add_argument("--freeze-id", required=True, type=checked_id)
    parser.add_argument("--timeout", type=float, default=60)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--prepared-plan",type=Path)
    parser.add_argument("--packet",type=Path)
    parser.add_argument("--manifest-sha256")
    parser.add_argument("--checkpoint",type=Path)
    parser.add_argument("--checkpoint-sha256")
    parser.add_argument("--owner-evidence", type=Path)
    parser.add_argument("--owner-evidence-sha256")
    parser.add_argument("--hirouted", type=Path)
    parser.add_argument("--hirouted-sha256")
    parser.add_argument("--console-assets", type=Path)
    args = parser.parse_args()
    if not 0 < args.timeout <= 3600 or (args.command in ("cut", "owner-receipt", "inspect-failed-cut") and args.output is None):
        parser.error("a fresh output and bounded positive timeout are required")
    if args.command=="owner-receipt" and args.prepared_plan is None:
        parser.error("owner-receipt requires the protected actual T18 prepared output")
    if args.command=="release":
        proofs=sum((args.prepared_plan is not None,args.packet is not None,args.checkpoint is not None))
        if proofs!=1 or (args.packet is not None and not args.manifest_sha256) or (args.checkpoint is not None and not args.checkpoint_sha256):
            parser.error("release requires one pinned packet/checkpoint or the actual T18 target plan")
    if args.command == "cancel-failed-cut" and not (args.checkpoint and args.owner_evidence and args.owner_evidence_sha256):
        parser.error("cancel-failed-cut requires the inspected snapshot and independently pinned owner evidence")
    os.umask(0o077)
    result = commands[args.command](args)
    print(json.dumps(result) if isinstance(result, dict) else result)


if __name__ == "__main__":
    main()
