"""Verify prior actual owner receipts against the source's durable ready journal."""

import hashlib
import json

from .redis_ledger import address, digest, require
from .transition import digest as plan_digest
from .transition import entry


def coordinates(redis):
    return {"endpoint": redis.config["endpoint"], "prefix": redis.prefix}


def previous_mappings(db, workspace, raw_receipts):
    """Raw original bytes are essential: readiness pins the exact file digest."""
    documents = {}
    authenticated = set()
    for raw in raw_receipts:
        require(isinstance(raw, bytes), "previous_owner_requires_original_bytes")
        receipt = json.loads(raw)
        require(
            receipt.get("owner") == "redis_namespace_rebuilt"
            and receipt.get("complete") is True
            and receipt.get("workspace") == workspace,
            "previous_financial_owner_scope_mismatch",
        )
        raw_digest = hashlib.sha256(raw).hexdigest()
        documents[raw_digest] = receipt
        saved = entry(db, "target", receipt["recovery_id"])
        if (
            saved
            and saved["readiness"]
            and saved["receipt"]["next_epoch"] == receipt["next_epoch"]
            and saved["receipt"]["workspace"] == workspace
            and plan_digest(saved["receipt"]) == receipt["plan_sha256"]
            and saved["readiness"]["plan_sha256"] == receipt["plan_sha256"]
            and saved["readiness"]["redis_namespace_rebuilt"]["evidence_sha256"]
            == raw_digest
        ):
            authenticated.add(raw_digest)
    # Reusing an older checkpoint need not retain every intermediate journal.
    # A ready-pinned newer owner file authenticates the exact ancestor files it
    # verified, through its immutable per-account prior_owner_chain hashes.
    pending = list(authenticated)
    while pending:
        current = documents[pending.pop()]
        for account in current["actual_accounts"]:
            for ancestor in account.get("prior_owner_chain", []):
                if ancestor in documents and ancestor not in authenticated:
                    authenticated.add(ancestor)
                    pending.append(ancestor)
    require(set(documents) == authenticated, "previous_financial_owner_not_ready_bound")
    result = []
    for raw_digest, receipt in documents.items():
        for account in receipt["actual_accounts"]:
            result.append(
                {
                    "source": {
                        k: receipt["source_redis"][k] for k in ("endpoint", "prefix")
                    },
                    "target": {
                        k: receipt["target_redis"][k] for k in ("endpoint", "prefix")
                    },
                    "source_base": account["source_base"],
                    "target_base": account["target_base"],
                    "grant_digest": account["financial_origin_grant_digest"],
                    "policy": account["policy_digest"],
                    "marker": account["recovery_marker"],
                    "binding": account["recovery_binding"],
                    "evidence_sha256": raw_digest,
                }
            )
    return result


def prove_address(redis, workspace, grant, grant_digest, policy, base, mappings):
    """Follow original issuance to this address, never changing the grant itself.

    Earlier edges are authenticated by the source's ready journal. The final edge
    additionally requires the real immutable marker at the current Redis target.
    Financial balances may have changed since that receipt; the marker proves
    address ancestry, not today's spend/occupancy, which capture reads separately.
    """
    origin = {"endpoint": grant["redis_target"], "prefix": grant["redis_prefix"]}
    origin_base = (
        grant["redis_prefix"]
        + "quota:"
        + address(
            workspace, grant["control_epoch"], grant["budget_id"], grant["period_id"]
        )
    )
    destination = coordinates(redis)
    if origin == destination and origin_base == base:
        return []
    todo = [(origin, origin_base, [])]
    visited = set()
    while todo:
        current, current_base, path = todo.pop(0)
        state = digest([current, current_base])
        if state in visited:
            continue
        visited.add(state)
        for mapping in mappings:
            if (
                mapping["source"] != current
                or mapping["source_base"] != current_base
                or mapping["grant_digest"] != grant_digest
                or mapping["policy"] != policy
            ):
                continue
            trail = [*path, mapping["evidence_sha256"]]
            if mapping["target"] == destination and mapping["target_base"] == base:
                require(
                    redis.command("TYPE", mapping["marker"]) == "string"
                    and redis.command("PTTL", mapping["marker"]) == -1
                    and redis.command("GET", mapping["marker"]) == mapping["binding"],
                    "previous_financial_mapping_marker_missing",
                )
                return trail
            todo.append((mapping["target"], mapping["target_base"], trail))
    raise RuntimeError("original_grant_to_current_Redis_mapping_unproven")
