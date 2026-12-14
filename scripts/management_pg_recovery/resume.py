"""Stage checkpoint-owned inputs while the recovery transaction stays fenced.

The coordinator verifies the entire restored inventory before calling this
module. The caller owns BEGIN/COMMIT and the active epoch switch. T33/T29/T34
owners subsequently rebuild shared state and return the corresponding receipts.
"""

import hashlib
import json
import re

from .operator import literal
from .deletion_floors import stage as stage_deletion_floors
from .deletion_witnesses import stage as stage_deletion_witnesses


COMPENSATION_TABLES = (
    "deletion_compensation_head", "deletion_compensation",
    "deletion_compensation_replica",
)


def _rows(db, statement):
    return json.loads(db.query(
        "SELECT coalesce(jsonb_agg(to_jsonb(result)), '[]'::jsonb) FROM ("
        + statement + ") result;"
    ))


def _inventory(db, table, predicate):
    hashes = db.query(
        "SELECT encode(sha256(convert_to(to_jsonb(t)::text, 'UTF8')), 'hex') "
        f"FROM {table} t WHERE {predicate} ORDER BY 1;"
    ).splitlines()
    return {"count": len(hashes), "sha256": hashlib.sha256(
        "\n".join(hashes).encode()).hexdigest()}


def prepare_epoch_inputs(db, schema, workspace, checkpoint_epoch, next_epoch, *,
                         recovery_id, checkpoint_inventory_sha256):
    """Copy recovery inputs into a fresh, unready epoch inside the caller's tx.

    T34 jobs remain backed by the original deletion and accepted-change digest.
    Their new shared barrier starts pending, and unresolved original replicas
    retain their obligations. The coordinator persists checkpoint-bound generation
    floors in runtime-read-only tables in this same recovery transaction.
    """
    if (not isinstance(schema, str) or not re.fullmatch(r"[a-z][a-z0-9_]{0,62}", schema)
            or schema in ("public", "information_schema") or schema.startswith("pg_")):
        raise ValueError("invalid management schema")
    if (any(not isinstance(value, str) or not value or "\x00" in value
            for value in (workspace, checkpoint_epoch, next_epoch))
            or checkpoint_epoch == next_epoch):
        raise ValueError("invalid recovery scope")
    namespace = '"' + schema + '"'
    work, old, new = map(literal, (workspace, checkpoint_epoch, next_epoch))
    source = f"workspace_id={work} AND control_epoch={old}"
    target = f"workspace_id={work} AND control_epoch={new}"
    states = _rows(db,
        "SELECT w.deletion_head::text AS head,w.deletion_floor::text AS floor "
        f"FROM {namespace}.gateway_sync_workspaces w "
        f"WHERE w.workspace_id={work} AND w.control_epoch={old} "
        f"AND EXISTS(SELECT 1 FROM {namespace}.gateway_control_epochs e "
        f"WHERE e.workspace_id={work} AND e.control_epoch={new} AND NOT e.recovery_ready)"
    )
    if len(states) != 1:
        raise RuntimeError("recovery input epochs are not fenced")
    head, floor = (int(states[0][name]) for name in ("head", "floor"))
    if not 0 <= floor <= head:
        raise RuntimeError("invalid checkpoint deletion frontier")
    tail = _rows(db,
        "SELECT count(*) FILTER (WHERE sequence>" + str(floor) + ")::text AS live,"
        "coalesce(max(sequence),0)::text AS maximum "
        f"FROM {namespace}.gateway_deletion_barriers WHERE {source}"
    )[0]
    if int(tail["live"]) != head - floor or int(tail["maximum"]) > head:
        raise RuntimeError("checkpoint deletion frontier has missing barriers")

    present = _rows(db,
        "SELECT c.relname,c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace "
        f"WHERE n.nspname={literal(schema)} AND c.relname IN ("
        + ",".join(map(literal, COMPENSATION_TABLES)) + ") ORDER BY c.relname"
    )
    if present and (len(present) != len(COMPENSATION_TABLES)
                    or any(row["relkind"] != "r" for row in present)):
        raise RuntimeError("partial T34 recovery schema")
    for table in ("gateway_deletion_barriers", "gateway_budget_periods"):
        if _rows(db, f"SELECT 1 FROM {namespace}.{table} WHERE {target} LIMIT 1"):
            raise RuntimeError("recovery destination already contains epoch inputs")

    compensation = {"status": "absent", "generation_floors": []}
    if present:
        compensation = _prepare_compensation(db, namespace, work, old, new)
        compensation["generation_floors"] = stage_deletion_floors(
            db, schema, workspace, checkpoint_epoch, next_epoch, recovery_id,
            checkpoint_inventory_sha256, compensation["head"], _rows)
        compensation["local_witnesses"] = stage_deletion_witnesses(
            db, schema, workspace, checkpoint_epoch, next_epoch, _rows)
    db.query(
        f"INSERT INTO {namespace}.gateway_deletion_barriers "
        "(workspace_id,control_epoch,sequence,session_id,session_generation,operation_id) "
        f"SELECT workspace_id,{new},sequence,session_id,session_generation,operation_id "
        f"FROM {namespace}.gateway_deletion_barriers WHERE {source};"
    )
    db.query(
        f"INSERT INTO {namespace}.gateway_budget_periods "
        "(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms) "
        f"SELECT workspace_id,{new},budget_id,definition_digest,budget_epoch,period_id,expires_at_ms "
        f"FROM {namespace}.gateway_budget_periods WHERE {source};"
    )
    return {
        "workspace_id": workspace, "checkpoint_control_epoch": checkpoint_epoch,
        "control_epoch": next_epoch, "deletion_head": head, "deletion_floor": floor,
        "deletion_barriers": _inventory(
            db, f"{namespace}.gateway_deletion_barriers", target),
        "budget_periods": _inventory(db, f"{namespace}.gateway_budget_periods", target),
        "compensation": compensation,
        "shared_state_ready": False,
    }


def _prepare_compensation(db, schema, workspace, old, new):
    source = f"workspace={workspace} AND control_epoch={old}"
    target = f"workspace={workspace} AND control_epoch={new}"
    for table in COMPENSATION_TABLES:
        if _rows(db, f"SELECT 1 FROM {schema}.{table} WHERE {target} LIMIT 1"):
            raise RuntimeError("recovery destination already contains T34 inputs")
    frontiers = _rows(db,
        f"SELECT h.sequence::text AS head,(SELECT coalesce(max(c.sequence),0)::text "
        f"FROM {schema}.deletion_compensation c WHERE c.workspace=h.workspace "
        "AND c.control_epoch=h.control_epoch) AS maximum "
        f"FROM {schema}.deletion_compensation_head h WHERE {source}"
    )
    all_jobs = _rows(db,
        "SELECT session_id,max(session_generation)::text AS generation "
        f"FROM {schema}.deletion_compensation WHERE {source} GROUP BY session_id ORDER BY session_id"
    )
    if ((all_jobs and len(frontiers) != 1)
            or (frontiers and int(frontiers[0]["head"]) < int(frontiers[0]["maximum"]))):
        raise RuntimeError("invalid checkpoint T34 frontier")
    # A prior shared receipt cannot certify the new epoch's empty namespace.
    # Include completed shared jobs while an original replica still owes a clear.
    eligible = (
        "c.barrier_generation IS NULL OR EXISTS(SELECT 1 "
        f"FROM {schema}.deletion_compensation_replica r "
        "WHERE r.workspace=c.workspace AND r.control_epoch=c.control_epoch "
        "AND r.operation_id=c.operation_id AND r.cleared_through IS NULL)"
    )
    db.query(
        f"INSERT INTO {schema}.deletion_compensation_head(workspace,control_epoch,sequence) "
        f"SELECT workspace,{new},sequence FROM {schema}.deletion_compensation_head WHERE {source};"
    )
    db.query(
        f"INSERT INTO {schema}.deletion_compensation "
        "(workspace,control_epoch,operation_id,session_id,content_only,delete_rollups,through_ms,"
        "accepted_change_digest,sequence,session_generation,barrier_generation) "
        f"SELECT c.workspace,{new},c.operation_id,c.session_id,c.content_only,c.delete_rollups,"
        "c.through_ms,c.accepted_change_digest,c.sequence,c.session_generation,NULL "
        f"FROM {schema}.deletion_compensation c WHERE c.workspace={workspace} "
        f"AND c.control_epoch={old} AND ({eligible});"
    )
    db.query(
        f"INSERT INTO {schema}.deletion_compensation_replica "
        "(workspace,control_epoch,operation_id,pod_uid,process_epoch,cleared_through) "
        f"SELECT r.workspace,{new},r.operation_id,r.pod_uid,r.process_epoch,NULL "
        f"FROM {schema}.deletion_compensation_replica r "
        f"JOIN {schema}.deletion_compensation c ON c.workspace=r.workspace "
        f"AND c.control_epoch={new} AND c.operation_id=r.operation_id "
        f"WHERE r.workspace={workspace} AND r.control_epoch={old} AND r.cleared_through IS NULL;"
    )
    return {
        "status": "staged", "generation_floors": all_jobs,
        "head": int(frontiers[0]["head"]) if frontiers else 0,
        "jobs": _inventory(db, f"{schema}.deletion_compensation", target),
        "replicas": _inventory(db, f"{schema}.deletion_compensation_replica", target),
        "shared_barriers_ready": False,
    }
