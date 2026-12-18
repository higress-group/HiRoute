"""Recovery readdresses real ledgers; policy limits never become credit."""

import hashlib
import json
import re


def digest(value):
    return hashlib.sha256(
        json.dumps(
            value,
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
            allow_nan=False,
        ).encode()
    ).hexdigest()


def require(value, code):
    if not value:
        raise RuntimeError(code)


def address(workspace, epoch, budget, period):
    result = hashlib.sha256(b"hiroute-key-spend/v1")
    for value in (workspace, epoch, budget, period):
        raw = value.encode()
        result.update(len(raw).to_bytes(8, "big"))
        result.update(raw)
    return result.hexdigest()


def namespace_prefixes(prefix, workspace, epoch):
    realm = hashlib.sha256(b"hiroute-session-realm/v1")
    for value in (workspace, epoch):
        raw = value.encode()
        realm.update(len(raw).to_bytes(8, "big"))
        realm.update(raw)
    runtime = f"{len(workspace.encode())}:{workspace}{len(epoch.encode())}:{epoch}"
    return [
        prefix + "session:" + realm.hexdigest() + ":",
        prefix + "runtime:{" + hashlib.sha256(runtime.encode()).hexdigest() + "}:",
    ]


def text(value):
    try:
        return bytes.fromhex(value).decode("utf8")
    except (ValueError, UnicodeError) as error:
        raise RuntimeError("invalid_financial_text") from error


def fields(node):
    values = node.get("hash", [])
    result = {text(key): text(value) for key, value in values}
    require(len(result) == len(values), "duplicate_financial_field")
    return result


def number(value, low, high):
    require(
        isinstance(value, str)
        and re.fullmatch(r"-?(0|[1-9][0-9]*)", value)
        and value != "-0",
        "invalid_financial_integer",
    )
    result = int(value)
    require(low <= result <= high, "financial_integer_out_of_range")
    return result


def normalized(nodes):
    result = []
    for original in nodes:
        node = dict(original)
        for key in ("hash", "set", "zset"):
            if key in node:
                node[key] = sorted(node[key])
        result.append(node)
    require(
        len({node["key"] for node in result}) == len(result), "duplicate_ledger_key"
    )
    return sorted(result, key=lambda node: node["key"])


def validate(nodes, base, policy, grant):
    require(
        type(grant["opening_micros"]) is int and 0 <= grant["opening_micros"] <= 10**12,
        "invalid_original_opening",
    )
    nodes = normalized(nodes)
    by_key = {node["key"]: node for node in nodes}
    require(base in by_key and by_key[base]["type"] == "hash", "source_ledger_missing")
    account = fields(by_key[base])
    require(
        account.get("policy") == policy
        and account.get("grant_digest") == grant["digest"],
        "source_ledger_authority_mismatch",
    )
    require(
        account.get("reconciliation_required") in (None, "1"),
        "invalid_reconciliation_flag",
    )
    available = number(account.get("available"), -(10**12), 10**12)
    occupied = number(account.get("occupied"), 0, 10**12)
    spent = number(account.get("spent"), 0, 2 * 10**12)
    require(
        available + occupied + spent == grant["opening_micros"],
        "source_opening_not_conserved",
    )
    if "opening_micros" in account:
        require(
            number(account["opening_micros"], 0, 10**12) == grant["opening_micros"],
            "source_opening_mismatch",
        )
    expected_reservations = set()
    held = 0
    states = {}
    for key, node in by_key.items():
        require(
            node["type"] == "none"
            and node["pttl"] == -2
            or node["type"] != "none"
            and node["pttl"] == -1,
            "ledger_state_has_TTL",
        )
        if key == base:
            continue
        if key in (base + ":pending", base + ":reservations"):
            continue
        require(key.startswith(base + ":"), "ledger_key_outside_account")
        suffix = key[len(base) + 1 :]
        require(
            re.fullmatch(r"(reservation|import-hold):[0-9a-f]{64}", suffix)
            and node["type"] == "hash",
            "unexpected_ledger_key",
        )
        value = fields(node)
        state = value.get("state")
        require(
            state in ("reserved", "sent", "unknown", "settled", "released"),
            "invalid_reservation_state",
        )
        amount = number(value.get("amount"), 0, 10**12)
        require(
            state == "released" and amount == 0 or value.get("policy") == policy,
            "reservation_policy_mismatch",
        )
        expected_reservations.add(key)
        states[key] = value
        if (
            state in ("reserved", "sent", "unknown")
            and value.get("current_period", "1") == "1"
        ):
            held += amount
    require(held == occupied, "occupied_reservation_closure_mismatch")
    index = by_key.get(base + ":reservations", {"type": "none", "set": []})
    require(
        index["type"] in ("none", "set")
        and {text(value) for value in index.get("set", [])} == expected_reservations,
        "reservation_index_closure_mismatch",
    )
    pending = by_key.get(base + ":pending", {"type": "none", "zset": []})
    require(pending["type"] in ("none", "zset"), "pending_index_type")
    pending_keys = set()
    for member, score in pending.get("zset", []):
        key = text(member)
        require(
            key in states
            and states[key]["state"] == "reserved"
            and text(score) == states[key].get("lease_until_ms"),
            "pending_reservation_mismatch",
        )
        pending_keys.add(key)
    require(
        pending_keys
        == {key for key, value in states.items() if value["state"] == "reserved"},
        "pending_index_closure_mismatch",
    )
    return nodes


def remap(nodes, source, target):
    require(
        source != target
        and not source.startswith(target + ":")
        and not target.startswith(source + ":"),
        "overlapping_ledger_namespaces",
    )

    def key(value):
        require(
            value == source or value.startswith(source + ":"),
            "source_key_outside_account",
        )
        return target + value[len(source) :]

    result = []
    for original in nodes:
        node = dict(original)
        node["key"] = key(node["key"])
        if "set" in node:
            node["set"] = [key(text(value)).encode().hex() for value in node["set"]]
        if "zset" in node:
            node["zset"] = [
                [key(text(member)).encode().hex(), score]
                for member, score in node["zset"]
            ]
        result.append(node)
    return normalized(result)
