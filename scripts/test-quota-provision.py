#!/usr/bin/env python3
"""Exercise management provision and Gateway quota Lua against isolated real Redis.

This fixture supplies synthetic, already-authorized grant inputs. PostgreSQL grant
admission, the Rust transport, deployed ACLs and publication require their own
checks. No existing Redis instance, credentials or fixture manifest is accessed.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import time


ROOT = Path(__file__).resolve().parents[1]
PROVISION = ROOT / "crates/daemon/src/quota_provision/provision.lua"
EXECUTION = ROOT / "crates/gateway/src/key_spending/redis.rs"
POLICY = "sha256:" + "a" * 64
GRANT = "sha256:" + "b" * 64

# This model implements Redis commands only. The production Lua remains the sole
# implementation of provisioning and quota transitions exercised by these cases.
LUA_REDIS = r'''
local database = {}
local now = tonumber(arg[1])
local unpack = table.unpack or unpack
local function row(key, kind)
  local value = database[key]
  if value then assert(value.kind == kind, 'WRONGTYPE'); return value end
  value = {kind=kind, value={}, ttl=-1}; database[key]=value; return value
end
redis = {call=function(command, key, ...)
  local args, value = {...}, database[key]
  if command == 'TYPE' then return {ok=value and value.kind or 'none'} end
  if command == 'TIME' then return {tostring(math.floor(now/1000)), tostring((now%1000)*1000)} end
  if command == 'PTTL' then return value and value.ttl or -2 end
  if command == 'EXISTS' then return value and 1 or 0 end
  if command == 'DEL' then database[key]=nil; return value and 1 or 0 end
  if command == 'SET' then database[key]={kind='string', value=args[1], ttl=-1}; return 'OK' end
  if command == 'PEXPIRE' then assert(value); value.ttl=tonumber(args[1]); return 1 end
  if command == 'HGET' then return value and value.value[args[1]] or false end
  if command == 'HEXISTS' then return value and value.value[args[1]] and 1 or 0 end
  if command == 'HGETALL' then
    local result={}; if value then for field,item in pairs(value.value) do result[#result+1]=field; result[#result+1]=item end end
    return result
  end
  if command == 'HSET' then
    value=row(key,'hash'); for i=1,#args,2 do value.value[args[i]]=args[i+1] end; return 1
  end
  if command == 'HINCRBY' then
    value=row(key,'hash'); local number=tonumber(value.value[args[1]] or 0)+tonumber(args[2]); value.value[args[1]]=string.format('%.0f',number); return number
  end
  if command == 'SADD' then value=row(key,'set'); value.value[args[1]]=true; return 1 end
  if command == 'SMEMBERS' then
    local result={}; if value then for member in pairs(value.value) do result[#result+1]=member end end; return result
  end
  if command == 'ZADD' then value=row(key,'zset'); value.value[args[2]]=tonumber(args[1]); return 1 end
  if command == 'ZREM' then
    if value then value.value[args[1]]=nil; if next(value.value)==nil then database[key]=nil end end; return 1
  end
  if command == 'ZRANGE' or command == 'ZRANGEBYSCORE' then
    local entries={}; if value then for member,score in pairs(value.value) do entries[#entries+1]={member,score} end end
    table.sort(entries,function(a,b) return a[2]<b[2] or a[2]==b[2] and a[1]<b[1] end)
    local result={}
    for _,entry in ipairs(entries) do
      if command=='ZRANGE' or entry[2]<=tonumber(args[2]) then
        result[#result+1]=entry[1]
        if args[3]=='WITHSCORES' then result[#result+1]=tostring(entry[2]) end
      end
    end
    return result
  end
  error('unexpected Redis command '..command)
end}
local function response(value)
  if value == nil or value == false then io.write('$-1\r\n')
  elseif type(value)=='number' then io.write(':',string.format('%.0f',value),'\r\n')
  elseif type(value)=='table' and value.ok then response(value.ok)
  elseif type(value)=='table' then io.write('*',#value,'\r\n'); for _,item in ipairs(value) do response(item) end
  else io.write('$',#value,'\r\n',value,'\r\n') end
end
for line in io.lines() do
  local ok,value=pcall(function()
    local command=assert((loadstring or load)(line))()
    if command[1]=='EVAL' then
      KEYS={}; ARGV={}; local count=tonumber(command[3])
      for i=1,count do KEYS[i]=command[3+i] end
      for i=4+count,#command do ARGV[#ARGV+1]=command[i] end
      return assert((loadstring or load)(command[2]))()
    end
    return redis.call(unpack(command))
  end)
  if ok then response(value) else io.write('-',tostring(value):gsub('[\r\n]',' '),'\r\n') end
  io.flush()
end
'''


class Redis:
    def __init__(self, path):
        self.path = path

    def command(self, *args):
        values = [str(arg).encode() for arg in args]
        request = b"*%d\r\n" % len(values)
        request += b"".join(b"$%d\r\n" % len(value) + value + b"\r\n" for value in values)
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.settimeout(5)
            connection.connect(str(self.path))
            connection.sendall(request)
            with connection.makefile("rb") as stream:
                return self.read(stream)

    @classmethod
    def read(cls, stream):
        kind = stream.read(1)
        if not kind:
            raise EOFError("Redis connection closed")
        line = stream.readline().removesuffix(b"\r\n")
        if kind == b"-":
            raise RuntimeError(line.decode())
        if kind == b"+":
            return line.decode()
        if kind == b":":
            return int(line)
        if kind == b"$":
            length = int(line)
            if length == -1:
                return None
            value = stream.read(length)
            assert stream.read(2) == b"\r\n"
            return value.decode()
        if kind == b"*":
            return [cls.read(stream) for _ in range(int(line))]
        raise RuntimeError("invalid Redis response")

    def hash(self, key):
        values = self.command("HGETALL", key)
        return dict(zip(values[::2], values[1::2]))


class LuaRedis(Redis):
    def __init__(self, interpreter, root):
        source = root / "redis-command-model.lua"
        source.write_text(LUA_REDIS)
        self.process = subprocess.Popen([str(interpreter), str(source), str(int(time.time() * 1000))],
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.lock = threading.Lock()

    def command(self, *args):
        # Serialize whole EVAL operations as Redis does. This checks the atomic
        # command transitions, without establishing native concurrency evidence.
        expression = "return {" + ",".join(json.dumps(str(arg), ensure_ascii=True) for arg in args) + "}\n"
        with self.lock:
            self.process.stdin.write(expression.encode())
            self.process.stdin.flush()
            return self.read(self.process.stdout)

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=5)


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run_cases(redis, provision, execution):
    expiry = int(time.time() * 1000) + 600_000
    passed = []

    def provision_account(name, opening=1000, create=True, policy=POLICY, until=expiry,
                          grant=GRANT):
        base = "fixture:quota:" + name
        return redis.command("EVAL", provision, 3, base, base + ":pending",
                             base + ":reservations", "synthetic-grant", policy,
                             opening, until, int(create), grant)

    def execute(name, token, action, amount=0, charge=0, settlement="", priced=True):
        base = "fixture:quota:" + name
        return redis.command("EVAL", execution, 4, base, base + ":reservation:" + token,
                             base + ":pending", base + ":reservations", "synthetic-op",
                             action, POLICY, amount, "synthetic-frozen-estimate",
                             "synthetic-key-generation", settlement, charge, 30000,
                             expiry, int(priced), "request-synthetic")

    def unchanged(name, operation):
        base = "fixture:quota:" + name
        before = redis.hash(base)
        pending = redis.command("ZRANGE", base + ":pending", 0, -1, "WITHSCORES")
        reservations = sorted(redis.command("SMEMBERS", base + ":reservations"))
        result = operation()
        check(redis.hash(base) == before, "provision changed account")
        check(redis.command("ZRANGE", base + ":pending", 0, -1, "WITHSCORES") == pending,
              "provision changed pending reservations")
        check(sorted(redis.command("SMEMBERS", base + ":reservations")) == reservations,
              "provision changed reservation index")
        return result

    with ThreadPoolExecutor(max_workers=12) as pool:
        outcomes = list(pool.map(lambda _: provision_account("race"), range(48)))
    check(outcomes.count(1) == 1 and outcomes.count(2) == 47,
          "concurrent initialization did not converge on one account")
    check(redis.hash("fixture:quota:race")["available"] == "1000", "wrong opening")
    passed.append("concurrent_create_single_credit")

    check(execute("race", "unknown", "reserve", 400) == 1, "reserve failed")
    check(execute("race", "unknown", "sent") == 1, "mark_sent failed")
    check(execute("race", "unknown", "unknown", settlement="missing-usage") == 1,
          "Unknown transition failed")
    unknown = redis.hash("fixture:quota:race:reservation:unknown")
    check(unchanged("race", lambda: provision_account("race")) == 2, "retry rejected")
    check(redis.hash("fixture:quota:race:reservation:unknown") == unknown,
          "Unknown reservation changed")
    check(unknown["state"] == "unknown", "Unknown evidence missing")
    check(redis.command("PTTL", "fixture:quota:race:reservation:unknown") == -1,
          "Unknown gained TTL")
    check(redis.hash("fixture:quota:race")["occupied"] == "400", "Unknown credit reset")
    passed.append("retry_preserves_unknown_occupancy")

    check(execute("race", "charged", "reserve", 200) == 1, "second reserve failed")
    check(execute("race", "charged", "sent") == 1, "second mark_sent failed")
    check(execute("race", "charged", "usage", charge=150, settlement="usage-150") == 1,
          "usage settlement failed")
    check(execute("race", "pending", "reserve", 100) == 1, "pending reserve failed")
    check(unchanged("race", lambda: provision_account("race", create=False)) == 2,
          "check-only existing rejected")
    account = redis.hash("fixture:quota:race")
    check((account["available"], account["occupied"], account["spent"]) == ("350", "500", "150"),
          "spent or pending balance changed")
    with ThreadPoolExecutor(max_workers=12) as pool:
        outcomes = list(pool.map(lambda _: provision_account("race"), range(48)))
    check(outcomes == [2] * 48, "concurrent retry failed")
    check(redis.hash("fixture:quota:race") == account, "concurrent retry reset balance")
    passed.append("retry_preserves_spent_pending_and_concurrent_execution_state")

    check(execute("race", "unknown", "usage", charge=450, settlement="late-usage-450") == 1,
          "late Unknown usage did not settle")
    check(unchanged("race", lambda: provision_account("race")) == 2,
          "late usage account retry failed")
    account = redis.hash("fixture:quota:race")
    check((account["available"], account["occupied"], account["spent"]) == ("300", "100", "600"),
          "late settlement changed during provision")
    check(redis.command("PTTL", "fixture:quota:race:reservation:unknown") == -1,
          "closed reservation gained TTL")
    passed.append("late_usage_and_closed_reservation_preserved")

    check(provision_account("overrun") == 1, "overrun setup failed")
    check(execute("overrun", "known", "reserve", 100) == 1, "overrun reserve failed")
    check(execute("overrun", "known", "sent") == 1, "overrun sent failed")
    check(execute("overrun", "known", "overrun", charge=1_000_000_000_001,
                  settlement="exact-overrun") == 1, "overrun transition failed")
    overrun = redis.hash("fixture:quota:overrun:reservation:known")
    check(unchanged("overrun", lambda: provision_account("overrun")) == 2,
          "overrun ledger retry failed")
    check(redis.hash("fixture:quota:overrun")["reconciliation_required"] == "1",
          "provision removed reconciliation requirement")
    check(redis.hash("fixture:quota:overrun:reservation:known") == overrun,
          "provision changed exact overrun evidence")
    passed.append("overrun_reconciliation_and_exact_charge_preserved")

    check(unchanged("race", lambda: provision_account("race", opening=999)) == -1,
          "conflicting opening accepted")
    check(unchanged("race", lambda: provision_account("race", policy="sha256:" + "c" * 64)) == -3,
          "conflicting policy accepted")
    check(unchanged("race", lambda: provision_account("race", grant="sha256:" + "c" * 64)) == -4,
          "conflicting authority accepted")
    passed.append("conflicting_grant_refused_without_mutation")

    check(provision_account("missing", create=False) == -2, "spent grant recreated ledger")
    check(redis.command("EXISTS", "fixture:quota:missing") == 0, "missing account created")
    for name, command in [("orphan-pending", ("ZADD", "pending", 1, "orphan")),
                          ("orphan-index", ("SADD", "reservations", "orphan"))]:
        redis.command(command[0], "fixture:quota:" + name + ":" + command[1], *command[2:])
        check(provision_account(name) == -1, "orphan index accepted")
        check(redis.command("EXISTS", "fixture:quota:" + name) == 0, "orphan reset account")
    passed.append("missing_grant_and_orphan_indexes_refused")

    check(provision_account("expired", until=1) == -1, "expired period accepted")
    check(redis.command("EXISTS", "fixture:quota:expired") == 0, "expired account created")
    for opening in [-1, 1_000_000_000_001, "1.5", "001", "1e3"]:
        check(provision_account("invalid-opening", opening=opening) == -1,
              "invalid opening accepted")
    passed.append("expired_period_and_invalid_openings_refused")

    check(provision_account("lost-index") == 1, "index-loss setup failed")
    check(execute("lost-index", "held", "reserve", 150) == 1, "index-loss reserve failed")
    check(execute("lost-index", "held", "sent") == 1, "index-loss mark_sent failed")
    check(execute("lost-index", "held", "unknown") == 1, "index-loss Unknown failed")
    redis.command("DEL", "fixture:quota:lost-index:reservations")
    check(unchanged("lost-index", lambda: provision_account("lost-index", create=False)) == -1,
          "accepted occupancy after losing the reservation index")
    passed.append("missing_unknown_reservation_index_refused")

    for field, value in [("available", "1001"), ("available", "1.5"),
                         ("occupied", "-1"), ("spent", "2000000000001"),
                         ("provision_schema", "foreign")]:
        name = "corrupt-" + field
        redis.command("DEL", "fixture:quota:" + name)
        check(provision_account(name) == 1, "corruption setup failed")
        redis.command("HSET", "fixture:quota:" + name, field, value)
        check(unchanged(name, lambda: provision_account(name)) == -1,
              "corrupt account accepted")
    passed.append("malformed_counters_schema_and_conservation_refused")

    for suffix, command in [("", ("SET", "wrong-type")),
                            (":pending", ("SET", "wrong-type")),
                            (":reservations", ("SET", "wrong-type"))]:
        name = "type-" + suffix.replace(":", "")
        redis.command(command[0], "fixture:quota:" + name + suffix, *command[1:])
        check(provision_account(name) == -1, "wrong Redis type accepted")
    passed.append("wrong_key_types_refused")

    check(provision_account("ttl") == 1, "TTL setup failed")
    redis.command("PEXPIRE", "fixture:quota:ttl", 600_000)
    check(provision_account("ttl") == -1, "expiring account accepted")
    check(0 < redis.command("PTTL", "fixture:quota:ttl") <= 600_000, "TTL repaired")
    for suffix, command in [(":pending", ("ZADD", 1, "orphan")),
                            (":reservations", ("SADD", "orphan"))]:
        name = "ttl-" + suffix.removeprefix(":")
        check(provision_account(name) == 1, "index TTL setup failed")
        key = "fixture:quota:" + name + suffix
        redis.command(command[0], key, *command[1:])
        redis.command("PEXPIRE", key, 600_000)
        check(provision_account(name) == -1, "expiring index accepted")
        check(0 < redis.command("PTTL", key) <= 600_000, "index TTL repaired")
    passed.append("existing_ttls_refused_and_preserved")

    check(provision_account("zero", opening=0) == 1, "explicit zero opening refused")
    check(execute("zero", "positive", "reserve", 1) == -2, "zero account minted credit")
    check(execute("zero", "free", "reserve", 0) == 1, "priced zero request refused")
    check(provision_account("zero", opening=0) == 2, "zero retry failed")
    passed.append("explicit_zero_opening_gateway_semantics")
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--redis-server", default=shutil.which("redis-server"))
    parser.add_argument("--lua", type=Path,
                        help="run production Lua using an in-memory Redis command model")
    parser.add_argument("--evidence", type=Path)
    parser.add_argument("--include-import", action="store_true",
                        help="also exercise frozen-source opening using native Redis")
    args = parser.parse_args()
    if args.include_import and args.lua:
        parser.error("import cases require native Redis and its cjson/ACL command semantics")
    if not args.redis_server and not args.lua:
        parser.error("supply --redis-server with a native Redis 7.4+ binary")
    server = Path(args.redis_server).resolve() if args.redis_server else None
    provision = PROVISION.read_text()
    execution = EXECUTION.read_text().split('const SCRIPT: &str = r#"', 1)[1].split('"#;', 1)[0]
    started = time.monotonic()
    result = {
        "scope": "isolated real Redis scripts with synthetic authorized inputs",
        "production_gaps": ["PostgreSQL authority admission", "Rust transport and orchestration",
                            "deployment ACL ownership", "Gateway publication and product chain"],
        "scripts": {str(PROVISION.relative_to(ROOT)): sha256(PROVISION),
                    str(EXECUTION.relative_to(ROOT)): sha256(EXECUTION),
                    str(Path(__file__).relative_to(ROOT)): sha256(Path(__file__))},
        "source_sha": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                              text=True).strip(),
    }
    if args.lua:
        result["scope"] = "production Lua with in-memory Redis command model"
        result["production_gaps"].append("native Redis execution and concurrent clients")
        result["interpreter"] = {"path": str(args.lua), "sha256": sha256(args.lua)}
    else:
        result["server"] = {"sha256": sha256(server), "version": subprocess.check_output(
            [str(server), "--version"], text=True).strip()}
    process = None
    try:
        with tempfile.TemporaryDirectory(prefix="quota-", dir="/tmp") as directory:
            root = Path(directory)
            if args.lua:
                redis = LuaRedis(args.lua, root)
                try:
                    result["passed"] = run_cases(redis, provision, execution)
                    result["status"] = "passed"
                finally:
                    redis.close()
                return report(result, started, args.evidence)
            sock = root / "redis.sock"
            with (root / "server.log").open("wb") as log:
                process = subprocess.Popen([str(server), "--port", "0", "--unixsocket", str(sock),
                                            "--unixsocketperm", "700", "--save", "",
                                            "--appendonly", "no", "--dir", str(root)],
                                           stdout=log, stderr=subprocess.STDOUT)
                redis = Redis(sock)
                for _ in range(100):
                    if process.poll() is not None:
                        raise RuntimeError("fixture Redis exited: " + (root / "server.log").read_text())
                    try:
                        if redis.command("PING") == "PONG":
                            break
                    except (OSError, RuntimeError):
                        time.sleep(0.02)
                else:
                    raise RuntimeError("fixture Redis did not become ready")
                result["passed"] = run_cases(redis, provision, execution)
                if args.include_import:
                    from quota_import_cases import run
                    imported = ROOT / "crates/daemon/src/quota_provision/import.lua"
                    result["scripts"][str(imported.relative_to(ROOT))] = sha256(imported)
                    result["passed"].extend(run(redis, imported.read_text(), execution))
                result["status"] = "passed"
                try:
                    redis.command("SHUTDOWN", "NOSAVE")
                except EOFError:
                    pass
    except Exception as error:
        result.update(status="failed", error=str(error))
    finally:
        if process is not None and process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
    return report(result, started, args.evidence)


def report(result, started, evidence):
    result["duration_seconds"] = round(time.monotonic() - started, 3)
    encoded = json.dumps(result, indent=2, sort_keys=True)
    if evidence:
        evidence.parent.mkdir(parents=True, exist_ok=True)
        evidence.write_text(encoded + "\n")
    print(encoded)
    return 0 if result["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
