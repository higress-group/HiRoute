"""Read back the never-served Redis namespace before opening the PG epoch fence."""

import hashlib
import json
import re

from .redis_ledger import address, digest, fields, namespace_prefixes, normalized, require, validate
from .redis_owner import archive_base, historical_periods, original_definition, periods, rows
from .operator import literal
from .transition import digest as plan_digest


def verify_financial(db, plan, witness, historical, base, nodes, account):
    ledger = next((node for node in nodes if node["key"] == base and node["type"] == "hash"), None)
    require(ledger is not None, "source_ledger_missing")
    gd = fields(ledger).get("grant_digest")
    require(isinstance(gd, str), "source_formal_claim_missing")
    companion = "hiroute_quota_" + hashlib.sha256(db.schema.encode()).hexdigest()[:32]
    found = rows(db, f'SELECT grant_json,grant_digest,claimed FROM "{companion}".quota_provision_grants '
                    f'WHERE workspace_id={literal(plan["workspace"])} AND grant_digest={literal(gd)}')
    require(len(found) == 1 and found[0]["claimed"] is True, "source_formal_claim_missing")
    grant = json.loads(found[0]["grant_json"])
    require("sha256:" + digest(grant) == gd == found[0]["grant_digest"], "source_grant_digest_mismatch")
    if historical:
        require(all(grant[k] == witness[k] for k in (
            "budget_id", "definition_digest", "period_id", "budget_epoch", "expires_at_unix_ms"
        )), "historical_grant_period_mismatch")
        witness = dict(budget=dict(definition=original_definition(db, plan["workspace"], grant),
                                   budget_epoch=grant["budget_epoch"], period_id=grant["period_id"],
                                   expires_at_unix_ms=grant["expires_at_unix_ms"]),
                       definition_digest=grant["definition_digest"],
                       definition_owner_operation_id=grant["definition_owner_operation_id"])
    budget = witness["budget"]
    require(grant["workspace_id"] == plan["workspace"]
            and grant["control_epoch"] in [plan["old_epoch"], *plan["read_epochs"]]
            and grant["budget_id"] == budget["definition"]["budget_id"]
            and grant["definition_digest"] == witness["definition_digest"]
            and grant["definition_owner_operation_id"] == witness["definition_owner_operation_id"]
            and all(grant[k] == budget[k] for k in ("period_id", "budget_epoch", "expires_at_unix_ms")),
            "source_grant_coordinates_mismatch")
    policy = "sha256:" + digest(budget)
    require(account.get("financial_origin_grant_digest") == gd and account.get("policy_digest") == policy,
            "Redis_readiness_financial_authority_mismatch")
    validate(nodes, base, policy, dict(digest=gd, opening_micros=grant["opening_micros"]))


def verify_ready(db, redis, plan, receipt):
    require(redis is not None, "Redis_readback_required_before_readiness")
    require(
        receipt.get("recovery_id") == plan["recovery_id"]
        and receipt.get("checkpoint_inventory_sha256") == plan["checkpoint_inventory_sha256"]
        and receipt.get("epoch_inputs_sha256") == plan_digest(plan["epoch_inputs"])
        and re.fullmatch("[0-9a-f]{64}", str(receipt.get("source_state_sha256", "")))
        and receipt.get("target_redis") == redis.public_binding(),
        "Redis_readiness_receipt_binding_mismatch",
    )
    require(redis.command("ACL", "WHOAMI") == redis.config["username"], "Redis_actual_identity_mismatch")
    realms = namespace_prefixes(redis.prefix, plan["workspace"], plan["next_epoch"])
    require(receipt.get("new_transient_namespaces") == realms, "Redis_transient_namespace_binding_mismatch")
    require(all(not redis.scan(prefix) for prefix in realms), "new_session_or_runtime_namespace_changed")
    expected = {}
    for witness in periods(db, plan["workspace"], plan["next_epoch"]):
        budget = witness["budget"]
        expected[(budget["definition"]["budget_id"], budget["period_id"])] = (
            False, witness
        )
    for period in historical_periods(db, plan["workspace"], plan["next_epoch"]):
        expected[(period["budget_id"], period["period_id"])] = (True, period)
    accounts = receipt.get("actual_accounts")
    require(isinstance(accounts, list) and len(accounts) == len(expected), "Redis_readiness_periods_differ")
    seen = set()
    for account in accounts:
        key = (account["budget_id"], account["period_id"])
        require(key in expected and key not in seen, "Redis_readiness_periods_differ")
        seen.add(key)
        historical, witness = expected[key]
        expires = witness["expires_at_unix_ms"] if historical else witness["budget"]["expires_at_unix_ms"]
        base = (
            archive_base(redis.prefix, plan["workspace"], plan["next_epoch"], *key)
            if historical else redis.prefix + "quota:" + address(plan["workspace"], plan["next_epoch"], *key)
        )
        marker = redis.prefix + "recovery:" + digest(
            [plan["workspace"], plan["next_epoch"], plan["recovery_id"], base]
        )
        require(
            account.get("historical_financial_archive") is historical
            and account.get("original_expires_at_unix_ms") == expires
            and account.get("target_base") == base
            and account.get("recovery_marker") == marker,
            "Redis_readiness_account_binding_mismatch",
        )
        nodes = normalized(redis.snapshot(base))
        binding = digest({
            "plan_sha256": plan_digest(plan),
            "source_state_sha256": receipt["source_state_sha256"],
            "target": base,
            "nodes": nodes,
        })
        require(
            digest(nodes) == account.get("target_state_sha256")
            and binding == account.get("recovery_binding")
            and redis.command("GET", marker) == binding
            and redis.command("PTTL", marker) == -1,
            "Redis_recovery_readback_mismatch",
        )
        verify_financial(db, plan, witness, historical, base, nodes, account)
    require(all(not redis.scan(prefix) for prefix in realms), "new_session_or_runtime_namespace_changed")
