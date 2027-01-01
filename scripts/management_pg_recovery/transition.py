"""Shared PostgreSQL transition-state helpers used by management-backup-cut.py."""
import hashlib
import json

from .inventory import database_inventory
from .operator import literal


def encoded(value):
    return json.dumps(value, ensure_ascii=True, sort_keys=True, separators=(",", ":"), allow_nan=False)


def digest(value):
    return hashlib.sha256(encoded(value).encode()).hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def identity(cut):
    return {k: cut[k] for k in ("system_identifier", "database_oid", "database")}


def entry(db, side, recovery_id):
    if db.query("SELECT to_regclass('hiroute_recovery.transitions') IS NOT NULL") != "t":
        return None
    raw = db.query(f"""SELECT json_build_object('binding',binding,'receipt',receipt,'readiness',readiness)
                       FROM hiroute_recovery.transitions WHERE side={literal(side)}
                       AND recovery_id={literal(recovery_id)}::uuid""")
    return json.loads(raw) if raw else None


def workspace_state(db, schema, workspace):
    # A database-level cutover may not leave a second active workspace serving
    # an epoch copied from the archive.
    raw = db.query(f"""SELECT jsonb_agg(jsonb_build_object('workspace',w.workspace_id,
        'epoch',w.control_epoch,'ready',e.recovery_ready,'recovery_id',e.recovery_id))
        FROM "{schema}".gateway_sync_workspaces w JOIN "{schema}".gateway_control_epochs e
        USING(workspace_id,control_epoch)""")
    rows = json.loads(raw)
    require(rows and len(rows) == 1 and rows[0]["workspace"] == workspace,
            "expected one serving workspace in the selected database")
    return rows[0]


def watermarks(db, schema, workspace):
    raw = db.query(f"""SELECT coalesce(jsonb_agg(to_jsonb(s)
        ORDER BY s.control_epoch,s.producer_epoch,s.stream),'[]'::jsonb)
        FROM (SELECT workspace,control_epoch,producer_epoch,stream,through_sequence
        FROM "{schema}".tier1_stream WHERE workspace={literal(workspace)}) s""")
    return json.loads(raw)


def prepared_target_digest(db, *, ready_plan=None):
    pre_ready_epoch = None if ready_plan is None else (
        db.schema, ready_plan["workspace"], ready_plan["next_epoch"], ready_plan["recovery_id"]
    )
    inventory = database_inventory(db.query, pre_ready_epoch=pre_ready_epoch)
    # The operator journal contains this digest and the later readiness receipt.
    # Its DDL and privileges, and every business table, are still covered.
    inventory["tables"].pop("hiroute_recovery.transitions")
    return digest(inventory)
