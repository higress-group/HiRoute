#!/usr/bin/env python3
"""Exercise retired reservation pruning on a private, disposable Redis socket.

Synthetic grants test the production Lua only. PostgreSQL authority admission,
Rust transport, deployed ACLs and original-account recovery need separate checks.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
PRUNE = ROOT / "crates/daemon/src/quota_provision/prune.lua"
RETENTION = 7 * 24 * 60 * 60 * 1000
POLICY = "sha256:" + "a" * 64
GRANT = "sha256:" + "b" * 64
SERVER = None
spec = importlib.util.spec_from_file_location("quota_fixture", ROOT / "scripts/test-quota-provision.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


class RetiredPruning(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="quota-prune-", dir="/tmp")
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        log = (root / "server.log").open("wb")
        self.addCleanup(log.close)
        self.process = subprocess.Popen([str(SERVER), "--port", "0", "--unixsocket", str(root / "redis.sock"),
            "--unixsocketperm", "700", "--save", "", "--appendonly", "no", "--dir", str(root)],
            stdout=log, stderr=subprocess.STDOUT)
        self.addCleanup(self.stop)
        self.redis = fixture.Redis(root / "redis.sock")
        for _ in range(100):
            if self.process.poll() is not None:
                self.fail("isolated Redis exited")
            try:
                if self.redis.command("PING") == "PONG":
                    break
            except (OSError, RuntimeError):
                time.sleep(.02)
        else:
            self.fail("isolated Redis did not start")
        sec, micro = self.redis.command("TIME")
        self.now = int(sec) * 1000 + int(micro) // 1000
        self.base = "fixture:quota:" + "c" * 64
        self.account()

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            self.process.wait(timeout=8)

    def balance(self):
        fields = self.redis.command("HGETALL", self.base)
        return dict(zip(fields[::2], fields[1::2]))

    def account(self, occupied=0, spent=30):
        self.redis.command("HSET", self.base, "policy", POLICY, "grant_digest", GRANT,
            "provision_schema", "hiroute.management-quota-provision/v1", "opening_micros", 1000,
            "available", 1000-occupied-spent, "occupied", occupied, "spent", spent)

    def item(self, token, state, closed=True, age=RETENTION+1000, kind="reservation", amount=0):
        suffix = f"{kind}:{token:064x}"
        key = self.base + ":" + suffix
        self.redis.command("HSET", key, "state", state, "amount", amount, "policy", POLICY)
        if closed:
            self.redis.command("HSET", key, "closed_at_ms", self.now-age)
        self.redis.command("SADD", self.base+":reservations", key)
        if state == "reserved":
            self.redis.command("ZADD", self.base+":pending", self.now+1000, key)
        return key, suffix

    def prune(self, cursor="0", pending=None, policy=POLICY, grant=GRANT, expires=None):
        return self.redis.command("EVAL", PRUNE.read_text(), 3, self.base, self.base+":pending",
            self.base+":reservations", "synthetic-prune", policy, 1000,
            self.now-1 if expires is None else expires, grant, RETENTION, cursor, json.dumps(pending or []))

    def scan_all(self):
        scan, pending = "0", []
        inspected = removed = 0
        for _ in range(200):
            scan, pending, seen, gone, kept = self.prune(scan, pending)
            self.assertLessEqual(seen, 32)
            self.assertEqual(seen, gone+kept)
            inspected += seen
            removed += gone
            if scan == "0" and not pending:
                return inspected, removed
        self.fail("cursor did not finish")

    def test_retired_old_terminals_prune_completely_and_leave_balance_unchanged(self):
        keys = [self.item(1, "settled")[0], self.item(2, "released")[0], self.item(3, "released", age=RETENTION)[0]]
        before = self.balance()
        self.assertEqual(self.scan_all()[1], 3)
        self.assertEqual(self.balance(), before)
        self.assertTrue(all(self.redis.command("EXISTS", key) == 0 for key in keys))
        self.assertEqual(self.redis.command("EXISTS", self.base+":reservations"), 0)
        self.assertEqual(self.scan_all(), (0, 0))

    def test_recent_and_legacy_terminals_remain(self):
        keys = [self.item(1, "settled", age=RETENTION-60_000)[0], self.item(2, "released", closed=False)[0]]
        self.assertEqual(self.scan_all()[1], 0)
        self.assertTrue(all(self.redis.command("EXISTS", key) == 1 for key in keys))

    def test_mixed_unresolved_and_imported_records_are_retained(self):
        self.account(occupied=3)
        kept = [self.item(1, "sent", amount=1)[0], self.item(2, "unknown", amount=1)[0],
            self.item(3, "reserved", amount=1)[0], self.item(4, "settled", kind="import-hold")[0]]
        self.item(5, "settled")
        before = self.balance()
        self.assertEqual(self.scan_all()[1], 1)
        self.assertTrue(all(self.redis.command("EXISTS", key) == 1 for key in kept))
        self.assertEqual(self.balance(), before)
        self.assertEqual(self.redis.command("ZCARD", self.base+":pending"), 1)

    def test_cross_account_index_poisoning_rejects_before_deleting_anything(self):
        own, _ = self.item(1, "settled")
        foreign = "fixture:quota:" + "d"*64 + ":reservation:" + "e"*64
        self.redis.command("HSET", foreign, "state", "settled")
        self.redis.command("SADD", self.base+":reservations", foreign)
        self.assertEqual(self.prune(), -1)
        self.assertEqual(self.redis.command("EXISTS", own), 1)
        self.assertEqual(self.redis.command("EXISTS", foreign), 1)

    def test_scan_cursor_and_oversized_scan_pages_keep_the_complete_tail(self):
        for n in range(90):
            self.item(n, "settled")
        self.assertEqual(self.scan_all()[1], 90)
        pending = [self.item(n+100, "released")[1] for n in range(90)]
        scan, tail, seen, removed, _ = self.prune("0", pending)
        self.assertEqual((scan, seen, removed), ("0", 32, 32))
        self.assertEqual(tail, pending[32:])
        while tail:
            scan, tail, _, _, _ = self.prune(scan, tail)
        self.assertEqual(self.redis.command("SCARD", self.base+":reservations"), 0)

    def test_expiry_and_authority_are_checked_without_mutating_balances(self):
        key, suffix = self.item(1, "settled")
        before = self.balance()
        self.assertEqual(self.prune(expires=self.now+60_000), -1)
        self.assertEqual(self.prune(policy="sha256:"+"e"*64), -3)
        self.assertEqual(self.prune(grant="sha256:"+"f"*64), -4)
        self.assertEqual(self.redis.command("EXISTS", key), 1)
        self.assertEqual(self.balance(), before)
        self.assertEqual(self.prune(pending=[suffix])[3], 1)
        self.assertEqual(self.prune(pending=[suffix])[3], 0)

    def test_an_invalid_candidate_rolls_back_the_whole_page(self):
        own, suffix = self.item(1, "settled")
        bad, badsuffix = self.item(2, "settled")
        self.redis.command("HSET", bad, "policy", "invalid-policy")
        self.assertEqual(self.prune(pending=[suffix, badsuffix]), -1)
        self.assertEqual(self.redis.command("EXISTS", own), 1)

    def test_terminal_still_present_in_pending_is_retained(self):
        key, _ = self.item(1, "released")
        self.redis.command("ZADD", self.base+":pending", self.now-1000, key)
        before = self.balance()
        self.assertEqual(self.scan_all()[1], 0)
        self.assertEqual(self.redis.command("ZSCORE", self.base+":pending", key), str(self.now-1000))
        self.assertEqual(self.redis.command("EXISTS", key), 1)
        self.assertEqual(self.balance(), before)

    def test_missing_delete_permission_cannot_partially_remove_the_index(self):
        key, suffix = self.item(1, "settled")
        self.redis.command("ACL", "SETUSER", "pruner", "on", ">synthetic", "~"+self.base+"*", "+@all", "-del")
        def send(connection, *args):
            values = [str(value).encode() for value in args]
            connection.sendall(b"*%d\r\n" % len(values) + b"".join(b"$%d\r\n" % len(value)+value+b"\r\n" for value in values))
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.settimeout(5)
            connection.connect(str(self.redis.path))
            with connection.makefile("rb") as stream:
                send(connection, "AUTH", "pruner", "synthetic")
                self.assertEqual(fixture.Redis.read(stream), "OK")
                send(connection, "EVAL", PRUNE.read_text(), 3, self.base, self.base+":pending", self.base+":reservations",
                     "synthetic-prune", POLICY, 1000, self.now-1, GRANT, RETENTION, "0", json.dumps([suffix]))
                self.assertEqual(fixture.Redis.read(stream), -1)
        self.assertEqual(self.redis.command("EXISTS", key), 1)
        self.assertEqual(self.redis.command("SISMEMBER", self.base+":reservations", key), 1)

    def test_new_presend_cancellation_gets_a_server_time_for_future_retention(self):
        script = fixture.EXECUTION.read_text().split('const SCRIPT: &str = r#"', 1)[1].split('"#;', 1)[0]
        key = self.base+":reservation:"+"f"*64
        result = self.redis.command("EVAL", script, 4, self.base, key, self.base+":pending",
            self.base+":reservations", "synthetic-op", "unsent", POLICY, 0, "", "", "closed", 0, 30000,
            self.now-1, 0, "synthetic-request")
        self.assertEqual(result, 1)
        self.assertGreaterEqual(int(self.redis.command("HGET", key, "closed_at_ms")), self.now)
        self.assertEqual(self.scan_all()[1], 0)


def main():
    global SERVER
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--redis-server", default=shutil.which("redis-server"))
    args = parser.parse_args()
    if not args.redis_server:
        parser.error("provide --redis-server with an isolated Redis 7.4+ binary")
    SERVER = Path(args.redis_server).resolve()
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(RetiredPruning)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    print(json.dumps({"scope": "production pruning Lua on disposable Redis with synthetic retired grants",
        "passed": result.testsRun-len(result.failures)-len(result.errors), "failed": len(result.failures)+len(result.errors),
        "gaps": ["PostgreSQL admission", "Rust transport", "deployed ACLs", "epoch recovery"]}))
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
