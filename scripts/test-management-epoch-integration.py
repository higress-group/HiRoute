#!/usr/bin/env python3
"""Main-only coordinator integration with an owned PostgreSQL 16.16 fixture.

Runs actual pg_dump/pg_restore and the epoch coordinator CLI. Shared-state owner
receipts and Redis transport are simulated inputs. The production Redis readback
verifier still runs against the PG fixture and the simulated transport. Gateway synchronization, Redis effects, supplier
credentials and full deployment acceptance need their owning product scenarios.
"""

import argparse
from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
import importlib.util
import io
import hashlib
import json
import os
from pathlib import Path
from types import SimpleNamespace
import subprocess
import sys
import uuid
from unittest.mock import patch

from management_pg_recovery import archive
from management_pg_recovery.transition import digest, prepared_target_digest
from management_pg_recovery.redis_ledger import digest as redis_digest, namespace_prefixes
from management_pg_recovery.operator import literal
from management_pg_recovery.redis_ledger import address
from management_pg_recovery.facts import seed_sql
from management_pg_recovery.inventory import database_inventory
from management_pg_recovery.isolated import OPERATOR, RESTORED, SOURCE, new_cluster


WORKSPACE = "drill-workspace"
OLD_EPOCH = "control-2"
OWNERS = (
    "old_writers_and_responses_drained", "redis_namespace_rebuilt",
    "backup_obligations_installed", "observation_read_lineage_bound",
)
COMPENSATION_TABLES = (
    "deletion_compensation_head", "deletion_compensation", "deletion_compensation_replica",
)
PENDING_SHARED = "1" * 64
COMPLETE_FLOOR = "2" * 64
PENDING_REPLICA = "3" * 64
COMPLETE = "4" * 64
UNRELATED = "5" * 64
LATER_JOB = "6" * 64


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def write_json(path, value):
    archive.write_json(path, value)


def seed_gateway(repo):
    ddl = (repo / "crates/management-storage/src/repository/snapshot/schema.sql").read_text()
    return ddl.replace("{schema}", '"hiroute"') + """
        INSERT INTO hiroute.gateway_control_epochs
            (workspace_id,control_epoch,recovery_ready)
            VALUES ('drill-workspace','control-2',true);
        INSERT INTO hiroute.gateway_sync_workspaces
            (workspace_id,control_epoch,protection_key_id,deletion_head)
            VALUES ('drill-workspace','control-2','fixture-protection-key',1);
        INSERT INTO hiroute.gateway_protected_materials
            (workspace_id,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext)
            VALUES ('drill-workspace','fixture-credential',1,'credential','{}',
                    'fixture-ciphertext-fingerprint',decode(repeat('01',12),'hex'),
                    decode('01020304','hex'));
        INSERT INTO hiroute.gateway_deletion_barriers
            (workspace_id,control_epoch,sequence,session_id,session_generation,operation_id)
            VALUES ('drill-workspace','control-2',1,'checkpoint-deleted',1,'checkpoint-delete');
        INSERT INTO hiroute.gateway_budget_periods
            (workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms)
            VALUES ('drill-workspace','control-2','fixture-budget','fixture-definition',1,
                    'checkpoint-period',4102444800000);
        INSERT INTO hiroute.gateway_sync_sessions
            (workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch,
             control_epoch,last_contact_at_ms)
            VALUES
            ('drill-workspace','gateway-system','gateway','gateway-0','pod-a','process-a','control-2',1),
            ('drill-workspace','gateway-system','gateway','gateway-1','pod-b','process-b','control-2',1);
    """


def fixture_budget():
    definition = {"budget_id": "fixture-budget", "maximum": 5000}
    budget = dict(definition=definition, budget_epoch=1, period_id="checkpoint-period",
                  expires_at_unix_ms=4102444800000)
    grant = dict(grant_id="fixture-grant", workspace_id=WORKSPACE, control_epoch=OLD_EPOCH,
                 budget_id=definition["budget_id"], definition_digest="sha256:" + redis_digest(definition),
                 definition_owner_operation_id="fixture-budget-operation", period_id=budget["period_id"],
                 budget_epoch=1, expires_at_unix_ms=budget["expires_at_unix_ms"], opening_micros=10)
    return definition, budget, grant


def seed_financial(repo):
    definition, _, grant = fixture_budget()
    companion = "hiroute_quota_" + hashlib.sha256(b"hiroute").hexdigest()[:32]
    ddl = (repo / "crates/management-storage/src/quota_provision/schema.sql").read_text()
    ddl = ddl.replace("{schema}", '"' + companion + '"').replace("{control_schema}", '"hiroute"')
    return f'CREATE SCHEMA "{companion}";\n' + ddl + f"""
        INSERT INTO hiroute.operations (operation_id,workspace_id,principal,operation_kind,idempotency_key,
            request_digest,accepted_change_digest,expected_revisions_json,schema_version,plan_json,state,steps_json)
        VALUES ('fixture-budget-operation','drill-workspace','fixture','fixture-budget','fixture-budget',
            'request','change','{{}}',1,'{{}}','succeeded','[]');
        INSERT INTO hiroute.key_budget_definitions VALUES
            ('drill-workspace','fixture-budget',{literal(json.dumps(definition))},
             {literal(grant['definition_digest'])},'fixture-budget-operation');
        UPDATE hiroute.gateway_budget_periods SET definition_digest={literal(grant['definition_digest'])};
        INSERT INTO "{companion}".quota_provision_grants
            (grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest,claimed)
        VALUES ('fixture-grant','drill-workspace','rediss://simulated.invalid/0','epoch-fixture:',
                'fixture-address',{literal(json.dumps(grant))},{literal('sha256:' + redis_digest(grant))},true);
    """


def seed_observation(repo):
    ddl = (repo / "crates/management-storage/src/observation_query/schema.sql").read_text()
    return "BEGIN; SET LOCAL search_path=hiroute,pg_catalog;\n" + ddl + """
        INSERT INTO observation_query_content
            (workspace,control_epoch,request_id,content_id,page,expires_at_ms)
            VALUES ('drill-workspace','control-2','request-1','body-1','checkpoint page',4102444800000);
        INSERT INTO observation_query_tombstone VALUES
            ('drill-workspace','control-2','checkpoint-deleted','session-old',true,false,100);
        COMMIT;
    """


def later_writes():
    return """
        BEGIN;
        UPDATE hiroute.workspace_revision_heads SET revision=43 WHERE workspace_id='drill-workspace';
        UPDATE hiroute.plan_heads SET head_revision=5,head_json='{"revision":5}'
            WHERE workspace_id='drill-workspace' AND plan_id='drill-plan';
        INSERT INTO hiroute.plan_versions VALUES
            ('drill-workspace','drill-plan',5,'later-plan','{"version":5}',
             'published','drill-operation');
        INSERT INTO hiroute.tier1_event(stream_id,sequence,event_id,request_id,record)
            SELECT id,3,'after-backup-event','after-backup-request',decode('060708','hex')
            FROM hiroute.tier1_stream WHERE stream=1;
        UPDATE hiroute.tier1_stream SET through_sequence=3 WHERE stream=1;
        INSERT INTO t17_demo.billing_entries VALUES ('after-backup-event',7,500000,'USD',11);
        DELETE FROM t17_demo.body_versions WHERE body_id='body-1';
        DELETE FROM hiroute.observation_query_content
            WHERE workspace='drill-workspace' AND control_epoch='control-2' AND content_id='body-1';
        INSERT INTO hiroute.observation_query_tombstone VALUES
            ('drill-workspace','control-2','request-1','session-later',true,false,200);
        INSERT INTO t17_demo.tombstone_versions
            VALUES ('body-1',13,7,'2026-01-02T00:00:00Z');
        UPDATE hiroute.gateway_protected_materials SET revoked=true
            WHERE material_id='fixture-credential';
        UPDATE hiroute.compute_management_sources SET source_json='{"enabled":false}',revision=8
            WHERE workspace_id='drill-workspace';
        INSERT INTO hiroute.gateway_deletion_barriers
            (workspace_id,control_epoch,sequence,session_id,session_generation,operation_id)
            SELECT workspace_id,control_epoch,deletion_head+1,'body-1',2,'after-backup-delete'
            FROM hiroute.gateway_sync_workspaces WHERE workspace_id='drill-workspace';
        UPDATE hiroute.gateway_sync_workspaces SET deletion_head=deletion_head+1 WHERE workspace_id='drill-workspace';
        COMMIT;
    """


def seed_compensation(ddl):
    # The optional file is the T34 owner's actual schema. These are scenario
    # rows for that component, including a completed later session generation.
    return "BEGIN; SET LOCAL search_path=hiroute,pg_catalog;\n" + ddl + f"""
        INSERT INTO hiroute.deletion_compensation_head VALUES
            ('drill-workspace','control-2',9),
            ('drill-workspace','unrelated-history',1);
        INSERT INTO hiroute.deletion_compensation
            (workspace,control_epoch,operation_id,session_id,content_only,delete_rollups,
             through_ms,accepted_change_digest,sequence,session_generation,barrier_generation)
            VALUES
            ('drill-workspace','control-2','{PENDING_SHARED}','floor-session',true,false,
             1000,'sha256:{PENDING_SHARED}',1,2,NULL),
            ('drill-workspace','control-2','{COMPLETE_FLOOR}','floor-session',false,true,
             2000,'sha256:{COMPLETE_FLOOR}',2,9,'checkpoint-floor-cleared'),
            ('drill-workspace','control-2','{PENDING_REPLICA}','replica-session',false,true,
             3000,'sha256:{PENDING_REPLICA}',3,4,'checkpoint-shared-cleared'),
            ('drill-workspace','control-2','{COMPLETE}','complete-session',true,false,
             4000,'checkpoint-complete-digest',9,1,'checkpoint-all-cleared'),
            ('drill-workspace','unrelated-history','{UNRELATED}','foreign-session',true,false,
             500,'unrelated-digest',1,1,NULL);
        INSERT INTO hiroute.deletion_compensation_replica VALUES
            ('drill-workspace','control-2','{PENDING_SHARED}','pod-a','process-a',NULL),
            ('drill-workspace','control-2','{PENDING_SHARED}','pod-cleared','process-cleared',1),
            ('drill-workspace','control-2','{COMPLETE_FLOOR}','pod-floor','process-floor',2),
            ('drill-workspace','control-2','{PENDING_REPLICA}','pod-b','process-b',NULL),
            ('drill-workspace','control-2','{COMPLETE}','pod-complete','process-complete',9),
            ('drill-workspace','unrelated-history','{UNRELATED}','pod-foreign','process-foreign',NULL);
        INSERT INTO hiroute.observation_query_delete_job VALUES
            ('drill-workspace','control-2','sha256:{PENDING_SHARED}',
             '{{"session":{{"new_store_revision":1,"garbage_collected_blobs":0}},"managed_native_cleanup_pending":false,"managed_object_cleanup_pending":false,"object_cleanup_pending":false}}'),
            ('drill-workspace','control-2','sha256:{PENDING_REPLICA}',
             '{{"session":{{"new_store_revision":2,"garbage_collected_blobs":0}},"managed_native_cleanup_pending":false,"managed_object_cleanup_pending":false,"object_cleanup_pending":false}}');
        INSERT INTO hiroute.observation_query_session_tombstone VALUES
            ('drill-workspace','control-2','floor-session',false,true,2000,2000),
            ('drill-workspace','control-2','replica-session',false,true,3000,3000);
        DELETE FROM hiroute.gateway_deletion_barriers
            WHERE workspace_id='drill-workspace' AND control_epoch='control-2';
        INSERT INTO hiroute.gateway_deletion_barriers
            SELECT workspace,control_epoch,sequence,session_id,session_generation,operation_id
            FROM hiroute.deletion_compensation
            WHERE workspace='drill-workspace' AND control_epoch='control-2';
        INSERT INTO hiroute.gateway_deletion_barriers
            SELECT 'drill-workspace','control-2',n,'fixture-session-'||n,1,'fixture-op-'||n
            FROM generate_series(4,8) n;
        UPDATE hiroute.gateway_sync_workspaces SET deletion_head=9
            WHERE workspace_id='drill-workspace';
        COMMIT;
    """


def later_compensation_writes():
    return f"""
        BEGIN;
        INSERT INTO hiroute.deletion_compensation
            (workspace,control_epoch,operation_id,session_id,content_only,delete_rollups,
             through_ms,accepted_change_digest,sequence,session_generation,barrier_generation)
            VALUES ('drill-workspace','control-2','{LATER_JOB}','floor-session',false,true,
                    9000,'after-backup-digest',10,10,NULL);
        INSERT INTO hiroute.deletion_compensation_replica VALUES
            ('drill-workspace','control-2','{LATER_JOB}','pod-later','process-later',NULL);
        UPDATE hiroute.deletion_compensation_head SET sequence=10
            WHERE workspace='drill-workspace' AND control_epoch='control-2';
        UPDATE hiroute.deletion_compensation SET barrier_generation='late-source-receipt'
            WHERE workspace='drill-workspace' AND control_epoch='control-2'
              AND operation_id='{PENDING_SHARED}';
        UPDATE hiroute.deletion_compensation_replica SET cleared_through=10
            WHERE workspace='drill-workspace' AND control_epoch='control-2'
              AND operation_id='{PENDING_SHARED}' AND pod_uid='pod-a';
        COMMIT;
    """


def compensation_snapshot(cluster, database):
    return {
        table: json.loads(cluster.query(database,
            "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text),'[]'::jsonb) "
            f"FROM hiroute.{table} t"))
        for table in COMPENSATION_TABLES
    }


def same_rows(actual, expected):
    key = lambda row: json.dumps(row, sort_keys=True)
    return sorted(actual, key=key) == sorted(expected, key=key)


def assert_compensation_restore(checkpoint, target, plan):
    epoch = plan["next_epoch"]
    for table in COMPENSATION_TABLES:
        historical = [row for row in target[table] if row["control_epoch"] != epoch]
        require(same_rows(historical, checkpoint[table]),
                "restore changed original compensation history in " + table)
    originals = checkpoint["deletion_compensation"]
    eligible = [row for row in originals
                if row["control_epoch"] == OLD_EPOCH
                and row["operation_id"] in (PENDING_SHARED, PENDING_REPLICA)]
    expected_jobs = [dict(row, control_epoch=epoch, barrier_generation=None) for row in eligible]
    new_jobs = [row for row in target["deletion_compensation"] if row["control_epoch"] == epoch]
    require(same_rows(new_jobs, expected_jobs), "recovery selected wrong checkpoint compensation jobs")
    original_replicas = checkpoint["deletion_compensation_replica"]
    expected_replicas = [dict(row, control_epoch=epoch) for row in original_replicas
                         if row["control_epoch"] == OLD_EPOCH and row["cleared_through"] is None]
    new_replicas = [row for row in target["deletion_compensation_replica"]
                    if row["control_epoch"] == epoch]
    require(same_rows(new_replicas, expected_replicas),
            "recovery lost an unresolved replica or copied an old clear receipt")
    new_heads = [row for row in target["deletion_compensation_head"] if row["control_epoch"] == epoch]
    require(new_heads == [{"workspace": WORKSPACE, "control_epoch": epoch, "sequence": 9}],
            "recovery lost checkpoint compensation sequence head")
    inputs = plan["epoch_inputs"]["compensation"]
    floors = {row["session_id"]: int(row["generation"]) for row in inputs["generation_floors"]}
    selected_floor = next(row["session_generation"] for row in new_jobs
                          if row["operation_id"] == PENDING_SHARED)
    require(inputs["status"] == "staged" and inputs["head"] == 9
            and floors["floor-session"] == 9 and selected_floor == 2
            and floors["floor-session"] > selected_floor,
            "recovery lost a completed session generation above pending work")
    require(inputs["jobs"]["count"] == 2 and inputs["replicas"]["count"] == 2
            and inputs["shared_barriers_ready"] is False,
            "recovery reported incorrect compensation readiness or obligations")


def state(cluster, database):
    return json.loads(cluster.query(database, """
        SELECT json_build_object('epoch',w.control_epoch,'ready',e.recovery_ready,
            'recovery_id',e.recovery_id,'active_bundle',w.active_bundle_revision,
            'deletion_head',w.deletion_head)
        FROM hiroute.gateway_sync_workspaces w JOIN hiroute.gateway_control_epochs e
            USING(workspace_id,control_epoch) WHERE w.workspace_id='drill-workspace'
    """))


def watermarks(cluster, database):
    return json.loads(cluster.query(database, """
        SELECT json_agg(to_jsonb(s) ORDER BY s.control_epoch,s.producer_epoch,s.stream)
        FROM (SELECT workspace,control_epoch,producer_epoch,stream,through_sequence
            FROM hiroute.tier1_stream WHERE workspace='drill-workspace') s
    """))


class SimulatedRedisReadback:
    """Explicit PG-only integration double. No command reaches a Redis service."""

    prefix = "epoch-fixture:"
    config = {"username": "fixture-owner"}

    def __init__(self):
        self.calls = []
        self.nodes = []
        self.binding = None
        self.marker = None

    def public_binding(self):
        return dict(endpoint="rediss://simulated.invalid/0", prefix=self.prefix,
                    username="fixture-owner", redis_cli_sha256="0" * 64)

    def scan(self, prefix):
        self.calls.append(dict(command="SCAN", prefix=prefix))
        return []

    def snapshot(self, base):
        self.calls.append(dict(command="SNAPSHOT", base=base))
        return deepcopy(self.nodes)

    def command(self, command, *arguments):
        self.calls.append(dict(command=command, arguments=list(arguments)))
        if (command, arguments) == ("ACL", ("WHOAMI",)):
            return self.config["username"]
        require(arguments == (self.marker,), "unexpected simulated Redis marker")
        if command == "GET":
            return self.binding
        require(command == "PTTL", "unexpected simulated Redis command")
        return -1

    def owner_receipt(self, plan):
        _, budget, grant = fixture_budget()
        policy = "sha256:" + redis_digest(budget)
        grant_digest = "sha256:" + redis_digest(grant)
        base = self.prefix + "quota:" + address(WORKSPACE, plan["next_epoch"], "fixture-budget", "checkpoint-period")
        values = dict(available="10", occupied="0", spent="0", opening_micros="10", policy=policy, grant_digest=grant_digest)
        self.nodes = [{"key": base, "type": "hash", "pttl": -1,
                       "hash": sorted([[k.encode().hex(), v.encode().hex()] for k, v in values.items()])}]
        source = "a" * 64
        self.marker = self.prefix + "recovery:" + redis_digest(
            [WORKSPACE, plan["next_epoch"], plan["recovery_id"], base])
        self.binding = redis_digest(dict(plan_sha256=digest(plan), source_state_sha256=source,
                                         target=base, nodes=self.nodes))
        return dict(
            recovery_id=plan["recovery_id"], checkpoint_inventory_sha256=plan["checkpoint_inventory_sha256"],
            epoch_inputs_sha256=digest(plan["epoch_inputs"]), source_state_sha256=source,
            target_redis=self.public_binding(),
            new_transient_namespaces=namespace_prefixes(self.prefix, WORKSPACE, plan["next_epoch"]),
            actual_accounts=[dict(budget_id="fixture-budget", period_id="checkpoint-period",
                                  historical_financial_archive=False, policy_digest=policy, financial_origin_grant_digest=grant_digest, original_expires_at_unix_ms=4102444800000,
                                  target_base=base, recovery_marker=self.marker, recovery_binding=self.binding,
                                  target_state_sha256=redis_digest(self.nodes))],
        )


def simulated_ready_command(repo, argv, environment, redis):
    """Run the public CLI with only its RedisClient dependency substituted."""
    spec = importlib.util.spec_from_file_location("epoch_coordinator_fixture", repo / "scripts/management-epoch-recovery.py")
    coordinator = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(coordinator)
    stdout, stderr = io.StringIO(), io.StringIO()
    with (patch.dict(os.environ, environment, clear=True), patch.object(sys, "argv", argv[2:]),
          patch.object(coordinator, "RedisClient", return_value=redis),
          redirect_stdout(stdout), redirect_stderr(stderr)):
        returncode = coordinator.main()
    return subprocess.CompletedProcess(argv, returncode, stdout.getvalue(), stderr.getvalue())


def run(args):
    repo = Path(__file__).resolve().parents[1]
    tools = args.pg_bin_dir.resolve()
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    evidence = {"format": "hiroute.epoch-coordinator-integration/v1",
                "scope": "isolated PostgreSQL coordinator with simulated owner receipts and Redis transport; production readback verifier runs",
                "gateway_redis_e2e": "unexercised", "commands": [],
                "t34": {"exercised": args.compensation_schema is not None}}
    redis = SimulatedRedisReadback()
    redis_config = output / "simulated-target-redis.json"
    write_json(redis_config, redis.public_binding())
    redis_config.chmod(0o600)
    compensation_ddl = None
    if args.compensation_schema:
        compensation_path = args.compensation_schema.resolve(strict=True)
        compensation_bytes = compensation_path.read_bytes()
        compensation_ddl = compensation_bytes.decode("utf-8")
        evidence["t34"].update(schema=str(compensation_path),
                                 schema_sha256=hashlib.sha256(compensation_bytes).hexdigest())
    fixture_run = output / "fixture"
    fixture_run.mkdir(mode=0o700)
    with new_cluster(tools, fixture_run) as cluster:
        cluster.create_database(SOURCE)
        cluster.query(SOURCE, seed_sql(repo) + "\n" + seed_gateway(repo) + "\n" + seed_observation(repo) + "\n" + seed_financial(repo))
        if compensation_ddl is not None:
            cluster.query(SOURCE, seed_compensation(compensation_ddl))
            checkpoint_compensation = compensation_snapshot(cluster, SOURCE)
            write_json(output / "checkpoint-compensation.json", checkpoint_compensation)
        cluster.query("postgres", f"ALTER DATABASE {SOURCE} CONNECTION LIMIT 0")
        cluster.require_drained(SOURCE)
        before = database_inventory(lambda sql: cluster.query(SOURCE, sql))
        write_json(output / "checkpoint-inventory.json", before)
        checkpoint_acks = watermarks(cluster, SOURCE)
        packet = output / "backup"
        pin = archive.backup(cluster, packet,
                             lambda database: database_inventory(lambda sql: cluster.query(database, sql)), None)
        (output / "manifest.sha256").write_text(pin + "\n")
        cluster.query(SOURCE, later_writes())
        if compensation_ddl is not None:
            cluster.query(SOURCE, later_compensation_writes())
            later_compensation = compensation_snapshot(cluster, SOURCE)
            require(later_compensation != checkpoint_compensation,
                    "post-backup compensation source did not change")
            write_json(output / "later-source-compensation.json", later_compensation)
        source_before = database_inventory(lambda sql: cluster.query(SOURCE, sql))
        require(source_before != before, "post-backup source mutations did not change inventory")
        isolated_acks = watermarks(cluster, SOURCE)
        require(isolated_acks != checkpoint_acks, "post-backup Tier1 watermark did not advance")
        write_json(output / "later-source-inventory.json", source_before)
        cluster.create_database(RESTORED)
        services = output / "pg_service.conf"
        services.write_text("".join(
            f"[{name}]\nhost={cluster.root / 'socket'}\nport={cluster.manifest['port']}\n"
            f"user={OPERATOR}\ndbname={database}\n\n"
            for name, database in (("t18-source", SOURCE), ("t18-target", RESTORED))))
        services.chmod(0o600)
        environment = {key: value for key, value in os.environ.items() if not key.startswith("PG")}
        environment.update(PGSERVICEFILE=str(services), PGPASSFILE=os.devnull)
        recovery_id = str(uuid.uuid4())
        common = ["--pg-bin-dir", str(tools), "--source-service", "t18-source",
                  "--target-service", "t18-target", "--schema", "hiroute",
                  "--workspace", WORKSPACE, "--old-control-epoch", OLD_EPOCH,
                  "--recovery-id", recovery_id, "--packet", str(packet), "--manifest-sha256", pin]

        def command(name, phase, extra=(), expect_success=True):
            argv = [sys.executable, "-B", str(repo / "scripts/management-epoch-recovery.py"), phase,
                    *common, *extra]
            if phase == "ready":
                argv += ["--target-redis", str(redis_config)]
                result = simulated_ready_command(repo, argv, environment, redis)
            else:
                result = subprocess.run(argv, cwd=repo, env=environment, capture_output=True,
                                        text=True, timeout=240)
            (output / (name + ".stdout")).write_text(result.stdout)
            (output / (name + ".stderr")).write_text(result.stderr)
            evidence["commands"].append({"name": name, "argv": argv, "returncode": result.returncode})
            require((result.returncode == 0) == expect_success, name + " returned unexpected exit status")
            return json.loads(result.stdout) if expect_success else None

        command("wrong-manifest", "prepare", ("--manifest-sha256", "0" * 64), expect_success=False)
        command("source-as-target", "prepare", ("--target-service", "t18-source"), expect_success=False)
        require(state(cluster, SOURCE)["ready"], "invalid recovery inputs withdrew source admission")
        prepared = command("prepare", "prepare")
        require(prepared["phase"] == "prepared", "prepare did not return its committed plan")
        plan, plan_hash = prepared["plan"], prepared["plan_sha256"]
        new_epoch = plan["next_epoch"]
        require(new_epoch != OLD_EPOCH and plan["checkpoint_epoch"] == OLD_EPOCH,
                "prepare did not allocate a fresh checkpoint transition")
        require(plan["checkpoint_watermarks"] == checkpoint_acks
                and plan["isolated_watermarks"] == isolated_acks, "plan lost separate checkpoint/source watermarks")
        require(command("prepare-retry", "prepare") == prepared, "prepare retry changed the durable plan")
        target_state = state(cluster, RESTORED)
        require(target_state["epoch"] == new_epoch and not target_state["ready"]
                and target_state["active_bundle"] is None
                and target_state["deletion_head"] == (9 if compensation_ddl else 1),
                "prepared target bypassed readiness or retained later deletion state")
        require(state(cluster, SOURCE)["epoch"] == OLD_EPOCH and not state(cluster, SOURCE)["ready"],
                "source generation was not fenced")
        target_before_ready = database_inventory(lambda sql: cluster.query(RESTORED, sql))
        epoch_tables = {"hiroute.gateway_control_epochs", "hiroute.gateway_sync_workspaces",
                        "hiroute.gateway_deletion_barriers", "hiroute.gateway_budget_periods"}
        if compensation_ddl is not None:
            epoch_tables.update("hiroute." + table for table in COMPENSATION_TABLES)
            epoch_tables.add("hiroute.observation_query_session_tombstone")
            target_compensation = compensation_snapshot(cluster, RESTORED)
            assert_compensation_restore(checkpoint_compensation, target_compensation, plan)
            require(target_compensation != later_compensation,
                    "restore mixed post-backup compensation jobs or late ACKs")
            write_json(output / "prepared-target-compensation.json", target_compensation)
        for table, original in before["tables"].items():
            if table not in epoch_tables:
                require(target_before_ready["tables"][table] == original,
                        "restored checkpoint changed business table " + table)
        require(watermarks(cluster, RESTORED) == checkpoint_acks, "restore mixed later old WAL coordinates")
        simulated = {"format": "hiroute.restore-owners/v1", "plan_sha256": plan_hash}
        for owner in OWNERS:
            if owner == "backup_obligations_installed" and compensation_ddl is None:
                continue
            artifact = output / (owner + ".json")
            sample = {"simulated": True, "owner": owner, "plan_sha256": plan_hash,
                      "workspace": WORKSPACE, "next_epoch": new_epoch, "complete": True}
            if owner == "old_writers_and_responses_drained":
                sample.update(old_epoch=OLD_EPOCH, isolated_watermarks_sha256=digest(isolated_acks))
            if owner == "redis_namespace_rebuilt":
                sample.update(redis.owner_receipt(plan))
            if owner == "backup_obligations_installed":
                sample["epoch_inputs_sha256"] = digest(plan["epoch_inputs"])
            if owner == "observation_read_lineage_bound":
                require(plan["read_epochs"] == [OLD_EPOCH, new_epoch], "unexpected read lineage")
                sample["read_epochs"] = plan["read_epochs"]
            write_json(artifact, sample)
            simulated[owner] = {"complete": True, "evidence_sha256": archive.sha256(artifact)}
        invalid = dict(simulated, plan_sha256="0" * 64)
        invalid_file = output / "wrong-owner-receipts.json"
        write_json(invalid_file, invalid)
        command("wrong-owner", "ready", ("--owner-receipts", str(invalid_file)), expect_success=False)
        require(not state(cluster, RESTORED)["ready"], "mismatched owner receipt released target")
        owners = output / "simulated-owner-receipts.json"
        write_json(owners, simulated)
        cluster.query(RESTORED, "UPDATE t17_demo.body_versions SET body_version=999 WHERE body_id='body-1'")
        command("target-drift", "ready", ("--owner-receipts", str(owners)), expect_success=False)
        require(not state(cluster, RESTORED)["ready"], "target drift bypassed the prepared checkpoint")
        cluster.query(RESTORED, "UPDATE t17_demo.body_versions SET body_version=2 WHERE body_id='body-1'")
        original_nodes, redis.nodes = redis.nodes, []
        command("redis-state-drift", "ready", ("--owner-receipts", str(owners)), expect_success=False)
        require("Redis_recovery_readback_mismatch" in (output / "redis-state-drift.stderr").read_text(),
                "Redis drift case failed before the live readback assertion")
        require(not state(cluster, RESTORED)["ready"], "changed Redis state released target")
        redis.nodes = original_nodes
        ready = command("ready", "ready", ("--owner-receipts", str(owners)))
        require(ready["phase"] == "sync_ready" and ready["next_epoch"] == new_epoch,
                "readiness did not release the prepared epoch for SyncConfig")
        reads_before_retry = len(redis.calls)
        redis.nodes = []  # Simulate legitimate balance changes after the committed release.
        require(command("ready-retry", "ready", ("--owner-receipts", str(owners))) == ready,
                "ready retry changed the receipt")
        require(len(redis.calls) == reads_before_retry, "committed readiness replay rechecked pre-service Redis state")
        evidence["simulated_redis_readback_calls"] = redis.calls
        evidence["redis_drift_rejected"] = True
        evidence["ready_replay_skips_live_readback"] = True
        require(state(cluster, RESTORED)["ready"] and not state(cluster, SOURCE)["ready"],
                "readiness released the source or failed to release target SyncConfig")
        require(watermarks(cluster, SOURCE) == isolated_acks
                and watermarks(cluster, RESTORED) == checkpoint_acks, "readiness changed old WAL watermarks")
        if compensation_ddl is not None:
            require(compensation_snapshot(cluster, SOURCE) == later_compensation,
                    "recovery changed fenced source compensation history")
            require(compensation_snapshot(cluster, RESTORED) == target_compensation,
                    "readiness changed prepared compensation obligations")
            evidence["t34"].update(
                checkpoint_sha256=digest(checkpoint_compensation),
                later_source_sha256=digest(later_compensation),
                prepared_target_sha256=digest(target_compensation),
                pending_jobs=2, unresolved_replicas=2, checkpoint_head=9,
                checkpoint_generation_floor=9, selected_pending_generation=2,
            )
        target_reader = SimpleNamespace(schema="hiroute", query=lambda sql: cluster.query(RESTORED, sql))
        require(prepared_target_digest(target_reader, ready_plan=plan) == plan["prepared_target_sha256"],
                "release did not recognize the prepared checkpoint after readiness")
        change_other_epoch = ("UPDATE hiroute.gateway_control_epochs SET recovery_ready=NOT recovery_ready "
                              f"WHERE workspace_id='{WORKSPACE}' AND control_epoch='{OLD_EPOCH}'")
        cluster.query(RESTORED, change_other_epoch)
        try:
            require(prepared_target_digest(target_reader, ready_plan=plan) != plan["prepared_target_sha256"],
                    "release ignored a change to a different epoch")
        finally:
            cluster.query(RESTORED, change_other_epoch)
        source_cut = cluster.require_drained(SOURCE)
        target_cut = cluster.require_drained(RESTORED)
        write_json(output / "prepared-target-inventory.json", target_before_ready)
        write_json(output / "ready-target-inventory.json",
                   database_inventory(lambda sql: cluster.query(RESTORED, sql)))
        evidence.update(verdict="pass", recovery_id=recovery_id, next_epoch=new_epoch,
                        checkpoint_watermarks=checkpoint_acks, isolated_watermarks=isolated_acks,
                        source_cut=source_cut, target_cut=target_cut, prepared=prepared, ready=ready)
    write_json(output / "receipt.json", evidence)
    return evidence


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-bin-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True,
                        help="new evidence directory whose parent exists")
    parser.add_argument("--compensation-schema", type=Path,
                        help="trusted T34 owner's deletion compensation DDL to exercise in the owned fixture")
    args = parser.parse_args()
    try:
        result = run(args)
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        print(json.dumps({"verdict": "fail", "error": str(error)}), file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
