"""Real-Redis production import-Lua cases; inputs are synthetic grant claims.

This helper proves no PG issuer, authenticated source capture or Rust consumer.
It is only invoked explicitly by test-quota-provision.py --include-import.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import time


def run(redis, script, execution):
    policy, grant, proof, manifest = ("sha256:" + digit * 64 for digit in "abcd")
    expiry = int(time.time() * 1000) + 600000
    holds = [dict(token="e" * 64, reservation_id="spend/current", source_budget_epoch="0",
                  source_state="pending", amount_micros="200", current_period=True),
             dict(token="f" * 64, reservation_id="spend/previous", source_budget_epoch="9",
                  source_state="sent", amount_micros="900", current_period=False)]

    def check(ok, message):
        if not ok:
            raise AssertionError(message)

    def opening(name, create=True, available=770, occupied=200, spent=30):
        base = "fixture:import:" + name
        keys = [base, base + ":pending", base + ":reservations"]
        keys += [base + ":import-hold:" + h["token"] for h in holds]
        return redis.command("EVAL", script, len(keys), *keys, "synthetic-import",
                             policy, 1000, expiry, int(create), grant, proof,
                             available, occupied, spent, 1030, 7, "synthetic-source", manifest,
                             json.dumps(holds, separators=(",", ":")))

    def execute(name, action, charge=0):
        base = "fixture:import:" + name
        return redis.command("EVAL", execution, 4, base, base + ":reservation:new",
                             base + ":pending", base + ":reservations", "synthetic-new",
                             action, policy, 100, "synthetic-estimate", "synthetic-key",
                             "synthetic-settlement", charge, 30000, expiry, 1, "synthetic-request")

    with ThreadPoolExecutor(max_workers=8) as pool:
        outcomes = list(pool.map(lambda _: opening("race"), range(24)))
    check(outcomes.count(1) == 1 and outcomes.count(2) == 23, "opening duplicated money")
    base = "fixture:import:race"
    account = redis.hash(base)
    check([account[k] for k in ("available", "occupied", "spent")] == ["770", "200", "30"],
          "policy amount replaced frozen accounting")
    for hold in holds:
        key = base + ":import-hold:" + hold["token"]
        check(redis.hash(key)["state"] == "unknown" and redis.command("PTTL", key) == -1,
              "imported hold became reapable")
    check(opening("race", create=False) == 2, "receipt-loss retry failed verification")
    check(execute("race", "reserve") == 1, "real Gateway script could not reserve opening")
    check(execute("race", "sent") == 1, "real Gateway send failed")
    check(execute("race", "usage", 80) == 1, "real Gateway settlement failed")
    changed = redis.hash(base)
    check([changed[k] for k in ("available", "occupied", "spent")] == ["690", "200", "110"],
          "new spending lost imported occupancy or charged twice")
    check(opening("race", create=False) == -1 and redis.hash(base) == changed,
          "replay reset a used account")
    check(opening("negative", available=-150, occupied=200, spent=950) == 1,
          "representable negative availability refused")
    check(execute("negative", "reserve") == -2, "negative account minted admission")
    check(opening("lost") == 1, "missing-ledger setup failed")
    redis.command("DEL", "fixture:import:lost")
    check(opening("lost", create=False) == -2, "consumed claim recreated a missing ledger")
    orphan = "fixture:import:orphan:import-hold:" + holds[0]["token"]
    redis.command("HSET", orphan, "state", "unknown")
    check(opening("orphan") == -1 and redis.command("EXISTS", "fixture:import:orphan") == 0,
          "orphan hold was overwritten or partial account created")
    return ["import_once_conserves_frozen_balance", "old_period_hold_is_not_current_occupancy",
            "unknown_holds_without_ttl", "gateway_spending_preserves_imported_occupancy",
            "replay_cannot_reset_used_or_lost_account", "negative_available_stays_exhausted",
            "orphan_preflight_is_atomic"]
