"""Actual Redis owner effects under the existing closed T18 operator handoff."""

import hashlib
import json
import time

from .operator import literal
from .redis_ledger import (
    address,
    digest,
    fields,
    namespace_prefixes,
    normalized,
    remap,
    require,
    validate,
)
from .redis_lineage import previous_mappings, prove_address
from .transition import (
    digest as plan_digest,
)
from .transition import (
    entry,
    identity,
    prepared_target_digest,
    watermarks,
    workspace_state,
)


def rows(db, sql):
    return json.loads(
        db.query(
            "SELECT coalesce(jsonb_agg(to_jsonb(result)),'[]'::jsonb) FROM ("
            + sql
            + ") result"
        )
    )


def periods(db, workspace, epoch):
    schema = '"' + db.schema + '"'
    w, e = literal(workspace), literal(epoch)
    result = rows(
        db,
        f"SELECT DISTINCT ON (p.budget_id) p.budget_id,p.definition_digest,p.budget_epoch::text,p.period_id,p.expires_at_ms::text,d.definition_json,d.owner_operation_id,o.state,o.finalization_pending FROM {schema}.gateway_budget_periods p JOIN {schema}.key_budget_definitions d USING(workspace_id,budget_id) LEFT JOIN {schema}.operations o ON o.workspace_id=d.workspace_id AND o.operation_id=d.owner_operation_id WHERE p.workspace_id={w} AND p.control_epoch={e} ORDER BY p.budget_id,p.budget_epoch DESC",
    )
    witnesses = []
    for row in result:
        definition = json.loads(row["definition_json"])
        require(
            row["state"] == "succeeded" and not row["finalization_pending"],
            "budget_owner_not_completed",
        )
        require(
            "sha256:" + digest(definition) == row["definition_digest"]
            and definition["budget_id"] == row["budget_id"],
            "period_definition_mismatch",
        )
        budget = {
            "definition": definition,
            "budget_epoch": int(row["budget_epoch"]),
            "period_id": row["period_id"],
            "expires_at_unix_ms": int(row["expires_at_ms"]),
        }
        witnesses.append(
            {
                "budget": budget,
                "definition_digest": row["definition_digest"],
                "definition_owner_operation_id": row["owner_operation_id"],
            }
        )
    return witnesses


def historical_periods(db, workspace, epoch):
    # T07 only serves the highest budget_epoch; the remaining rows are retained
    # financial facts, not additional opening balances for the current period.
    result = rows(
        db,
        f'SELECT budget_id,definition_digest,budget_epoch::text,period_id,expires_at_ms::text FROM (SELECT p.*,row_number() OVER (PARTITION BY budget_id ORDER BY budget_epoch DESC) AS position FROM "{db.schema}".gateway_budget_periods p WHERE workspace_id={literal(workspace)} AND control_epoch={literal(epoch)}) p WHERE position>1 OR NOT EXISTS (SELECT 1 FROM "{db.schema}".key_budget_definitions d WHERE d.workspace_id=p.workspace_id AND d.budget_id=p.budget_id) ORDER BY budget_id,budget_epoch,period_id',
    )
    return [
        {
            "budget_id": r["budget_id"],
            "definition_digest": r["definition_digest"],
            "budget_epoch": int(r["budget_epoch"]),
            "period_id": r["period_id"],
            "expires_at_unix_ms": int(r["expires_at_ms"]),
        }
        for r in result
    ]


def archive_base(prefix, workspace, epoch, budget_id, period_id):
    # Gateway admission can only address quota: accounts. Historical balances
    # live outside that family even if their old expiry has not passed yet.
    return (
        prefix + "recovery:financial:" + address(workspace, epoch, budget_id, period_id)
    )


def original_definition(db, workspace, grant):
    found = rows(
        db,
        f'SELECT plan_json,state,finalization_pending FROM "{db.schema}".operations WHERE workspace_id={literal(workspace)} AND operation_id={literal(grant["definition_owner_operation_id"])}',
    )
    require(
        len(found) == 1
        and found[0]["state"] == "succeeded"
        and found[0]["finalization_pending"] is False,
        "historical_budget_owner_not_completed",
    )
    stored = json.loads(found[0]["plan_json"])
    control = stored.get("control", {}).get("compute_management_mutation", {})
    require(
        stored.get("schema") == "hiroute.operation-input/v1"
        and control.get("schema") == "hiroute.compute-management-mutation/v6",
        "historical_budget_definition_witness_unavailable",
    )
    definitions = [
        d
        for d in control["budgets"]["definitions_after"]
        if d["budget_id"] == grant["budget_id"]
        and "sha256:" + digest(d) == grant["definition_digest"]
    ]
    require(len(definitions) == 1, "historical_budget_definition_digest_mismatch")
    return definitions[0]


def capture_account(
    db, redis, workspace, epoch, allowed, witness, mappings, *, historical=False
):
    if historical:
        bid, pid = witness["budget_id"], witness["period_id"]
    else:
        bid, pid = (
            witness["budget"]["definition"]["budget_id"],
            witness["budget"]["period_id"],
        )
    base = redis.prefix + "quota:" + address(workspace, epoch, bid, pid)
    snapshot = redis.snapshot(base)
    if historical:
        archived = archive_base(redis.prefix, workspace, epoch, bid, pid)
        saved = redis.snapshot(archived)
        quota_exists = any(n["key"] == base and n["type"] != "none" for n in snapshot)
        archive_exists = any(
            n["key"] == archived and n["type"] != "none" for n in saved
        )
        require(
            not (quota_exists and archive_exists),
            "historical_financial_address_ambiguous",
        )
        if archive_exists:
            base, snapshot = archived, saved
    account = next((node for node in snapshot if node["key"] == base), None)
    require(account and account["type"] == "hash", "source_ledger_missing")
    gd = fields(account).get("grant_digest")
    companion = "hiroute_quota_" + hashlib.sha256(db.schema.encode()).hexdigest()[:32]
    found = rows(
        db,
        f'SELECT grant_json,grant_digest,claimed FROM "{companion}".quota_provision_grants WHERE workspace_id={literal(workspace)} AND grant_digest={literal(gd)}',
    )
    require(
        len(found) == 1 and found[0]["claimed"] is True, "source_formal_claim_missing"
    )
    grant = json.loads(found[0]["grant_json"])
    require(
        "sha256:" + digest(grant) == gd == found[0]["grant_digest"],
        "source_grant_digest_mismatch",
    )
    if historical:
        require(
            all(
                grant[k] == witness[k]
                for k in (
                    "budget_id",
                    "definition_digest",
                    "period_id",
                    "budget_epoch",
                    "expires_at_unix_ms",
                )
            ),
            "historical_grant_period_mismatch",
        )
        definition = original_definition(db, workspace, grant)
        witness = {
            "budget": {
                "definition": definition,
                "budget_epoch": grant["budget_epoch"],
                "period_id": pid,
                "expires_at_unix_ms": grant["expires_at_unix_ms"],
            },
            "definition_digest": grant["definition_digest"],
            "definition_owner_operation_id": grant["definition_owner_operation_id"],
        }
    budget = witness["budget"]
    require(
        grant["workspace_id"] == workspace
        and grant["control_epoch"] in allowed
        and grant["budget_id"] == bid
        and grant["definition_digest"] == witness["definition_digest"]
        and grant["definition_owner_operation_id"]
        == witness["definition_owner_operation_id"]
        and grant["period_id"] == pid
        and grant["budget_epoch"] == budget["budget_epoch"]
        and grant["expires_at_unix_ms"] == budget["expires_at_unix_ms"],
        "source_grant_coordinates_mismatch",
    )
    policy = "sha256:" + digest(budget)
    chain = prove_address(redis, workspace, grant, gd, policy, base, mappings)
    financial = {
        "digest": gd,
        "grant_id": grant["grant_id"],
        "opening_micros": grant["opening_micros"],
        "original_grant": grant,
    }
    return {
        "witness": witness,
        "financial_origin": financial,
        "base": base,
        "policy": policy,
        "nodes": validate(snapshot, base, policy, financial),
        "prior_owner_chain": chain,
    }


def checked_plan(prepared):
    plan = prepared["plan"]
    require(
        prepared["plan_sha256"] == plan_digest(plan), "prepared_plan_digest_mismatch"
    )
    return plan


def source_scope(db, workspace, epoch):
    db.lock()
    cut = db.require_drained()
    state = workspace_state(db, db.schema, workspace)
    require(state["epoch"] == epoch, "source_financial_epoch_changed")
    allowed = [epoch]
    if state.get("recovery_id"):
        previous = entry(db, "target", state["recovery_id"])
        require(
            previous
            and previous["readiness"]
            and previous["receipt"]["next_epoch"] == epoch,
            "source_financial_lineage_missing",
        )
        allowed = previous["receipt"]["read_epochs"]
    return identity(cut), state, allowed


def capture(
    db,
    redis,
    workspace,
    epoch,
    *,
    phase,
    prepared=None,
    drain_receipt=None,
    prior_receipts=(),
):
    require(phase in ("checkpoint", "withdrawn"), "invalid_financial_capture_phase")
    physical, state, allowed = source_scope(db, workspace, epoch)
    binding = None
    freeze_id = None
    if phase == "withdrawn":
        plan = checked_plan(prepared)
        require(
            db.schema == plan["schema"]
            and workspace == plan["workspace"]
            and physical == plan["source"]
            and epoch == plan["old_epoch"]
            and not state["ready"],
            "source_not_withdrawn_for_plan",
        )
        require(
            drain_receipt
            and drain_receipt["owner"] == "old_writers_and_responses_drained"
            and drain_receipt["complete"] is True
            and drain_receipt["plan_sha256"] == plan_digest(plan)
            and drain_receipt["old_epoch"] == epoch
            and drain_receipt["workspace"] == workspace
            and drain_receipt["next_epoch"] == plan["next_epoch"]
            and identity(drain_receipt["database_cut"]) == physical
            and drain_receipt["isolated_watermarks_sha256"]
            == plan_digest(plan["isolated_watermarks"]),
            "actual_source_drain_receipt_required",
        )
        saved = entry(db, "source", plan["recovery_id"])
        binding_keys = (
            "recovery_id",
            "workspace",
            "schema",
            "old_epoch",
            "source",
            "target",
            "backup_source",
            "manifest_sha256",
            "archive_sha256",
        )
        require(
            saved
            and saved["binding"] == {key: plan[key] for key in binding_keys}
            and saved["receipt"]["next_epoch"] == plan["next_epoch"]
            and saved["receipt"]["isolated_watermarks"] == plan["isolated_watermarks"]
            and watermarks(db, db.schema, workspace) == plan["isolated_watermarks"],
            "source_financial_fence_binding_mismatch",
        )
        binding = {
            "plan_sha256": plan_digest(plan),
            "recovery_id": plan["recovery_id"],
            "checkpoint_inventory_sha256": plan["checkpoint_inventory_sha256"],
        }
    else:
        gate = rows(
            db,
            f'SELECT freeze_id FROM "{db.schema}".management_backup_gate WHERE singleton',
        )[0]
        require(
            gate["freeze_id"] is not None,
            "checkpoint_financial_capture_requires_actual_freeze",
        )
        freeze_id = gate["freeze_id"]
    require(
        redis.command("ACL", "WHOAMI") == redis.config["username"],
        "Redis_actual_identity_mismatch",
    )
    mappings = previous_mappings(db, workspace, prior_receipts)
    witnesses = periods(db, workspace, epoch)
    historical = historical_periods(db, workspace, epoch)
    accounts = [
        capture_account(db, redis, workspace, epoch, allowed, witness, mappings)
        for witness in witnesses
    ]
    archives = [
        capture_account(
            db, redis, workspace, epoch, allowed, witness, mappings, historical=True
        )
        for witness in historical
    ]
    cut = db.require_drained()
    require(
        identity(cut) == physical
        and workspace_state(db, db.schema, workspace) == state
        and periods(db, workspace, epoch) == witnesses
        and historical_periods(db, workspace, epoch) == historical,
        "source_PG_changed_during_capture",
    )
    data = {
        "workspace": workspace,
        "source_epoch": epoch,
        "source_database": physical,
        "database_cut": cut,
        "freeze_id": freeze_id,
        "phase": phase,
        "recovery_binding": binding,
        "redis": redis.public_binding(),
        "accounts": accounts,
        "historical_accounts": archives,
    }
    data["state_sha256"] = digest(data)
    data["captured_at_ns"] = time.time_ns()
    return data


def target_guard(db, plan):
    db.lock()
    cut = db.require_drained()
    require(
        db.schema == plan["schema"]
        and db.workspace == plan["workspace"]
        and identity(cut) == plan["target"],
        "prepared_target_identity_mismatch",
    )
    saved = entry(db, "target", plan["recovery_id"])
    require(
        saved and saved["receipt"] == plan and saved["readiness"] is None,
        "target_not_never_ready_prepared_plan",
    )
    state = workspace_state(db, db.schema, plan["workspace"])
    require(
        state["epoch"] == plan["next_epoch"]
        and state["recovery_id"] == plan["recovery_id"]
        and state["ready"] is False,
        "target_readiness_gate_changed",
    )
    require(
        prepared_target_digest(db) == plan["prepared_target_sha256"],
        "prepared_target_inventory_changed",
    )


def rebuild(
    source_db,
    target_db,
    source_redis,
    target_redis,
    prepared,
    source_snapshot,
    drain_receipt,
    *,
    prior_receipts=(),
):
    plan = checked_plan(prepared)
    target_guard(target_db, plan)
    fresh = capture(
        source_db,
        source_redis,
        plan["workspace"],
        plan["old_epoch"],
        phase="withdrawn",
        prepared=prepared,
        drain_receipt=drain_receipt,
        prior_receipts=prior_receipts,
    )
    require(
        fresh["state_sha256"] == source_snapshot["state_sha256"],
        "fenced_financial_source_changed",
    )
    expected = periods(target_db, plan["workspace"], plan["next_epoch"])
    require(
        len(expected) == len(fresh["accounts"]), "source_and_checkpoint_periods_differ"
    )
    new_realms = namespace_prefixes(
        target_redis.prefix, plan["workspace"], plan["next_epoch"]
    )
    require(
        all(not target_redis.scan(prefix) for prefix in new_realms),
        "new_session_or_runtime_namespace_not_empty",
    )
    require(
        target_redis.command("ACL", "WHOAMI") == target_redis.config["username"],
        "Redis_actual_identity_mismatch",
    )
    # Reject a mismatched checkpoint or any existing target conflict before the
    # first financial write, even when a later account is the conflicting one.
    for witness, source in zip(expected, fresh["accounts"]):
        require(
            witness == source["witness"],
            "source_and_checkpoint_policy_or_period_differ",
        )
    work = []
    all_accounts = [(a, False) for a in fresh["accounts"]] + [
        (a, True) for a in fresh.get("historical_accounts", [])
    ]
    for source, historical in all_accounts:
        budget = source["witness"]["budget"]
        bid, pid = budget["definition"]["budget_id"], budget["period_id"]
        target = (
            archive_base(
                target_redis.prefix, plan["workspace"], plan["next_epoch"], bid, pid
            )
            if historical
            else target_redis.prefix
            + "quota:"
            + address(plan["workspace"], plan["next_epoch"], bid, pid)
        )
        nodes = remap(source["nodes"], source["base"], target)
        existing = target_redis.snapshot(target)
        require(
            {node["key"] for node in existing} <= {node["key"] for node in nodes},
            "unexpected_target_financial_keys",
        )
        marker = (
            target_redis.prefix
            + "recovery:"
            + digest(
                [plan["workspace"], plan["next_epoch"], plan["recovery_id"], target]
            )
        )
        binding = digest(
            {
                "plan_sha256": plan_digest(plan),
                "source_state_sha256": fresh["state_sha256"],
                "target": target,
                "nodes": nodes,
            }
        )
        payload = {"marker": marker, "binding": binding, "nodes": nodes}
        preflight = target_redis.eval(
            "redis_restore.lua", dict(payload, verify_only=True)
        )
        require(
            preflight.get("outcome") == "verified"
            and preflight.get("binding") == binding,
            "Redis_recovery_preflight_unconfirmed",
        )
        work.append(
            (source, budget, target, nodes, marker, binding, payload, historical)
        )
    results = []
    for source, budget, target, nodes, marker, binding, payload, historical in work:
        effect = target_redis.eval("redis_restore.lua", payload)
        require(
            effect.get("outcome") in ("restored", "existing")
            and effect.get("binding") == binding,
            "Redis_recovery_effect_unconfirmed",
        )
        after = target_redis.snapshot(target)
        require(normalized(after) == nodes, "Redis_recovery_readback_mismatch")
        validate(after, target, source["policy"], source["financial_origin"])
        results.append(
            {
                "budget_id": budget["definition"]["budget_id"],
                "historical_financial_archive": historical,
                "original_expires_at_unix_ms": budget["expires_at_unix_ms"],
                "prior_owner_chain": source.get("prior_owner_chain", []),
                "period_id": budget["period_id"],
                "source_base": source["base"],
                "target_base": target,
                "financial_origin_grant_digest": source["financial_origin"]["digest"],
                "policy_digest": source["policy"],
                "actual_outcome": effect["outcome"],
                "target_state_sha256": digest(after),
                "recovery_marker": marker,
                "recovery_binding": binding,
            }
        )
    after_source = capture(
        source_db,
        source_redis,
        plan["workspace"],
        plan["old_epoch"],
        phase="withdrawn",
        prepared=prepared,
        drain_receipt=drain_receipt,
        prior_receipts=prior_receipts,
    )
    require(
        after_source["state_sha256"] == fresh["state_sha256"],
        "source_changed_during_Redis_rebuild",
    )
    target_guard(target_db, plan)
    require(
        all(not target_redis.scan(prefix) for prefix in new_realms),
        "new_session_or_runtime_namespace_changed",
    )
    return {
        "owner": "redis_namespace_rebuilt",
        "complete": True,
        "workspace": plan["workspace"],
        "next_epoch": plan["next_epoch"],
        "plan_sha256": plan_digest(plan),
        "recovery_id": plan["recovery_id"],
        "checkpoint_inventory_sha256": plan["checkpoint_inventory_sha256"],
        "source_state_sha256": fresh["state_sha256"],
        "source_redis": source_redis.public_binding(),
        "target_redis": target_redis.public_binding(),
        "new_transient_namespaces": new_realms,
        "no_old_session_or_runtime_cache_copied": True,
        "actual_accounts": results,
        "epoch_inputs_sha256": plan_digest(plan["epoch_inputs"]),
        "prepared_target_inventory_unchanged": True,
        "target_never_ready_during_effect": True,
        "issued_at_ns": time.time_ns(),
    }
