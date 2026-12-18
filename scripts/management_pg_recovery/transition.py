"""Management epoch cutover on two operator-fenced databases.

The source owns the one durable choice of destination and generation. A target
becomes eligible for SyncConfig only after comparison, epoch preparation and
owner receipts. Both databases remain physically closed to runtime connections
until the deployment owner promotes the target.
"""
from contextlib import contextmanager
import hashlib
import json
import re
import uuid

from .inventory import database_inventory, verify_checkpoint
from .operator import literal
from .resume import prepare_epoch_inputs
from .read_lineage import stage as stage_read_lineage


def encoded(value):
    return json.dumps(value, ensure_ascii=True, sort_keys=True, separators=(",", ":"), allow_nan=False)


def digest(value):
    return hashlib.sha256(encoded(value).encode()).hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def identity(cut):
    return {k: cut[k] for k in ("system_identifier", "database_oid", "database")}


@contextmanager
def transaction(db):
    db.query("BEGIN ISOLATION LEVEL REPEATABLE READ; SET LOCAL synchronous_commit=on")
    try:
        yield
    except BaseException:
        try:
            db.query("ROLLBACK")
        except RuntimeError:
            pass  # A disconnected backend already discarded the transaction.
        raise
    else:
        db.query("COMMIT")


def journal(db):
    # Separate operator-owned schema avoids runtime default DML privileges in
    # the management schema, including for restored databases.
    db.query("""
        CREATE SCHEMA IF NOT EXISTS hiroute_recovery;
        REVOKE ALL ON SCHEMA hiroute_recovery FROM PUBLIC;
        CREATE TABLE IF NOT EXISTS hiroute_recovery.transitions (
            side text NOT NULL CHECK(side IN ('source','target')),
            recovery_id uuid NOT NULL, management_schema text NOT NULL,
            workspace text NOT NULL, old_epoch text NOT NULL,
            binding jsonb NOT NULL, receipt jsonb NOT NULL, readiness jsonb,
            PRIMARY KEY(side,recovery_id)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS fenced_source_epoch
            ON hiroute_recovery.transitions(management_schema,workspace,old_epoch)
            WHERE side='source'
    """)


def entry(db, side, recovery_id):
    if db.query("SELECT to_regclass('hiroute_recovery.transitions') IS NOT NULL") != "t":
        return None
    raw = db.query(f"""SELECT json_build_object('binding',binding,'receipt',receipt,'readiness',readiness)
                       FROM hiroute_recovery.transitions WHERE side={literal(side)}
                       AND recovery_id={literal(recovery_id)}::uuid""")
    return json.loads(raw) if raw else None


def record(db, side, binding, receipt):
    db.query(f"""INSERT INTO hiroute_recovery.transitions
        (side,recovery_id,management_schema,workspace,old_epoch,binding,receipt)
        VALUES ({literal(side)},{literal(binding['recovery_id'])}::uuid,
                {literal(binding['schema'])},{literal(binding['workspace'])},
                {literal(binding['old_epoch'])},{literal(encoded(binding))}::jsonb,
                {literal(encoded(receipt))}::jsonb)""")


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


def fenced_source(db, binding, *, create):
    schema, workspace = binding["schema"], binding["workspace"]
    old = binding["old_epoch"]
    with transaction(db):
        state = workspace_state(db, schema, workspace)
        require(state["epoch"] == old, "serving source generation changed")
        saved = entry(db, "source", binding["recovery_id"])
        if saved:
            require(saved["binding"] == binding and not state["ready"], "source fence mismatch")
            require(watermarks(db, schema, workspace) == saved["receipt"]["isolated_watermarks"],
                    "fenced source watermarks changed")
            return saved["receipt"]
        require(create and state["ready"], "missing source fence or competing recovery")
        journal(db)
        epoch = uuid.uuid4().hex
        require(epoch != old, "new epoch collision")
        receipt = dict(next_epoch=epoch, isolated_watermarks=watermarks(db, schema, workspace))
        db.query(f"""UPDATE "{schema}".gateway_control_epochs SET recovery_ready=false
                     WHERE workspace_id={literal(workspace)} AND control_epoch={literal(old)}""")
        record(db, "source", binding, receipt)
        db.require_drained()
        return receipt


def prepared_target_digest(db, *, ready_plan=None):
    pre_ready_epoch = None if ready_plan is None else (
        db.schema, ready_plan["workspace"], ready_plan["next_epoch"], ready_plan["recovery_id"]
    )
    inventory = database_inventory(db.query, pre_ready_epoch=pre_ready_epoch)
    # The operator journal contains this digest and the later readiness receipt.
    # Its DDL and privileges, and every business table, are still covered.
    inventory["tables"].pop("hiroute_recovery.transitions")
    return digest(inventory)


def empty_target(db):
    return db.query("""SELECT NOT EXISTS(SELECT 1 FROM pg_namespace
                       WHERE nspname NOT IN ('public','information_schema') AND nspname !~ '^pg_')
                       AND NOT EXISTS(SELECT 1 FROM pg_depend WHERE refclassid='pg_namespace'::regclass
                       AND refobjid='public'::regnamespace)""") == "t"


def prepare_target(db, binding, source, manifest, archive):
    schema, workspace = binding["schema"], binding["workspace"]
    old, new = binding["old_epoch"], source["next_epoch"]
    saved = entry(db, "target", binding["recovery_id"])
    if saved:
        state = workspace_state(db, schema, workspace)
        require(saved["binding"] == binding and saved["receipt"]["next_epoch"] == new
                and state["epoch"] == new and state["recovery_id"] == binding["recovery_id"]
                and state["ready"] == (saved["readiness"] is not None), "target transition mismatch")
        return saved["receipt"]

    with transaction(db):
        require(empty_target(db), "restore target must be an empty, separately provisioned database")
        db.restore(archive)
        inventory = verify_checkpoint(db.query, manifest["facts"], schema)
        state = workspace_state(db, schema, workspace)
        checkpoint = state["epoch"]
        require(state["ready"] and checkpoint != new, "invalid checkpoint generation")
        acks = watermarks(db, schema, workspace)
        require(all(row["control_epoch"] != new for row in acks), "new epoch already has reports")
        read_epochs = [checkpoint]
        if state["recovery_id"]:
            predecessor = entry(db, "target", state["recovery_id"])
            require(predecessor and predecessor["readiness"] and
                    predecessor["receipt"]["next_epoch"] == checkpoint,
                    "restored read lineage unavailable")
            read_epochs = predecessor["receipt"]["read_epochs"]
        require(new not in read_epochs and checkpoint in read_epochs, "invalid restored read lineage")
        journal(db)
        db.query(f"""INSERT INTO "{schema}".gateway_control_epochs
            (workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready)
            VALUES ({literal(workspace)},{literal(new)},{literal(old)},
                    {literal(binding['recovery_id'])},false)""")
        inputs = prepare_epoch_inputs(db, schema, workspace, checkpoint, new,
                                      recovery_id=binding["recovery_id"],
                                      checkpoint_inventory_sha256=digest(inventory))
        db.query(f"""UPDATE "{schema}".gateway_sync_workspaces SET
            control_epoch={literal(new)},active_bundle_revision=NULL
            WHERE workspace_id={literal(workspace)} AND control_epoch={literal(checkpoint)}""")
        receipt = dict(binding, checkpoint_epoch=checkpoint, next_epoch=new,
                       read_epochs=[*read_epochs, new],
                       observation_queries=f"{schema}.observation_query_version" in inventory["tables"],
                       checkpoint_inventory_sha256=digest(inventory),
                       checkpoint_comparison=dict(outcome="match", tables=inventory["tables"],
                                                  schema_sha256=inventory["schema_sha256"],
                                                  sequences_sha256=digest(inventory["sequences"])),
                       prepared_target_sha256=prepared_target_digest(db),
                       checkpoint_watermarks=acks, isolated_watermarks=source["isolated_watermarks"],
                       epoch_inputs=inputs)
        if receipt["observation_queries"]:
            stage_read_lineage(db, schema, workspace, checkpoint, new,
                               binding["recovery_id"], digest(inventory),
                               receipt["read_epochs"],
                               lambda connection, sql: json.loads(connection.query(
                                   "SELECT coalesce(jsonb_agg(to_jsonb(result)), '[]'::jsonb) "
                                   "FROM (" + sql + ") result")))
            receipt["prepared_target_sha256"] = prepared_target_digest(db)
        record(db, "target", binding, receipt)
        db.require_drained()
        return receipt


def owner_names(plan):
    owners = ["old_writers_and_responses_drained", "redis_namespace_rebuilt"]
    if plan["epoch_inputs"]["compensation"]["status"] == "staged":
        owners.append("backup_obligations_installed")
    if plan["observation_queries"]:
        owners.append("observation_read_lineage_bound")
    return owners


def read_owner_receipts(path, plan):
    evidence = json.loads(path.read_bytes())
    for owner in owner_names(plan):
        raw = path.with_name(owner + ".json").read_bytes()
        receipt = json.loads(raw)
        require(isinstance(receipt, dict) and receipt.get("owner") == owner
                and receipt.get("complete") is True
                and receipt.get("workspace") == plan["workspace"]
                and receipt.get("next_epoch") == plan["next_epoch"]
                and receipt.get("plan_sha256") == evidence["plan_sha256"]
                and hashlib.sha256(raw).hexdigest() == evidence[owner]["evidence_sha256"],
                "owner artifact digest or binding mismatch: " + owner)
        if owner == "old_writers_and_responses_drained":
            require(receipt.get("old_epoch") == plan["old_epoch"]
                    and receipt.get("isolated_watermarks_sha256") == digest(plan["isolated_watermarks"]),
                    "drain receipt does not cover the fenced generation")
        elif owner == "backup_obligations_installed":
            require(receipt.get("epoch_inputs_sha256") == digest(plan["epoch_inputs"]),
                    "restored obligations or generation floors differ")
        elif owner == "observation_read_lineage_bound":
            require(receipt.get("read_epochs") == plan["read_epochs"],
                    "observation reader does not cover the selected checkpoint")
    return evidence


def owner_evidence(plan, evidence):
    # The deployment operator supplies independent receipts, protected like the
    # backup pin. This interface authenticates no remote RPC/user assertions.
    require(isinstance(evidence, dict) and evidence.get("format") == "hiroute.restore-owners/v1"
            and evidence.get("plan_sha256") == digest(plan), "owner receipts for another plan")
    for owner in owner_names(plan):
        receipt = evidence.get(owner)
        require(isinstance(receipt, dict) and receipt.get("complete") is True
                and re.fullmatch("[0-9a-f]{64}", str(receipt.get("evidence_sha256", ""))),
                "missing owner evidence: " + owner)


def release_target(db, binding, source, receipt_path, *, target_redis=None):
    from .redis_ready import verify_ready

    schema, workspace = binding["schema"], binding["workspace"]
    with transaction(db):
        saved = entry(db, "target", binding["recovery_id"])
        require(saved and saved["binding"] == binding, "selected target is not prepared")
        plan = saved["receipt"]
        evidence = read_owner_receipts(receipt_path, plan)
        owner_evidence(plan, evidence)
        state = workspace_state(db, schema, workspace)
        new = source["next_epoch"]
        require(plan["next_epoch"] == new and state["epoch"] == new
                and state["recovery_id"] == binding["recovery_id"], "prepared generation changed")
        raw = receipt_path.with_name("redis_namespace_rebuilt.json").read_bytes()
        require(hashlib.sha256(raw).hexdigest() == evidence["redis_namespace_rebuilt"]["evidence_sha256"],
                "Redis owner artifact changed during readiness")
        if saved["readiness"] is None:
            require(not state["ready"] and watermarks(db, schema, workspace) == plan["checkpoint_watermarks"],
                    "target admission or watermarks changed before readiness")
            require(prepared_target_digest(db) == plan["prepared_target_sha256"],
                    "prepared database changed before readiness")
            verify_ready(db, target_redis, plan, json.loads(raw))
            db.query(f"""UPDATE "{schema}".gateway_control_epochs SET recovery_ready=true
                WHERE workspace_id={literal(workspace)} AND control_epoch={literal(new)};
                UPDATE hiroute_recovery.transitions SET readiness={literal(encoded(evidence))}::jsonb
                WHERE side='target' AND recovery_id={literal(binding['recovery_id'])}::uuid""")
        else:
            require(state["ready"] and saved["readiness"] == evidence, "readiness receipt conflict")
        db.require_drained()
        return dict(phase="sync_ready", plan_sha256=digest(plan), next_epoch=new,
                    recovery_id=binding["recovery_id"], owner_receipts=evidence)
