#!/usr/bin/env python3
"""Owned single-primary Redis/TLS fixture for enterprise Gateway validation."""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import ssl
import stat
import subprocess
import sys
import tarfile
import time

VERSION = "7.4.12"
SOURCE_SHA256 = "56588ee1648539556f2b6cf4e873e3734afbbe40fa952fec2fcd6b6d7dae2924"
SOURCE_URL = f"https://download.redis.io/releases/redis-{VERSION}.tar.gz"
PREFIX = "hiroute-t70:{workspace-ce1}:"
ROLES = ("gateway", "management", "operator")


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(command, log):
    with log.open("ab") as output:
        subprocess.run(command, stdout=output, stderr=subprocess.STDOUT, check=True)


def bootstrap(root, openssl_prefix):
    source = root / "source"
    source.mkdir(parents=True, exist_ok=True)
    (root / "bin").mkdir(exist_ok=True)
    archive = source / f"redis-{VERSION}.tar.gz"
    if not archive.exists():
        download = source / f".redis-{VERSION}.download"
        subprocess.run(["curl", "--fail", "--location", "--silent", "--show-error",
                        "--connect-timeout", "10", "--max-time", "60", SOURCE_URL,
                        "--output", str(download)], check=True)
        if digest(download) != SOURCE_SHA256:
            raise RuntimeError("Redis download checksum mismatch")
        download.replace(archive)
    if digest(archive) != SOURCE_SHA256:
        raise RuntimeError("Redis source checksum mismatch")
    checkout = source / f"redis-{VERSION}"
    if not checkout.exists():
        with tarfile.open(archive) as contents:
            contents.extractall(source, filter="data")
    command = ["make", "-C", str(checkout), "-j2", "BUILD_TLS=yes", "MALLOC=libc"]
    if openssl_prefix:
        command.append(f"OPENSSL_PREFIX={openssl_prefix}")
    command.extend(["redis-server", "redis-cli"])
    run(command, root / "evidence" / "build.log")
    identities = {}
    for name in ("redis-server", "redis-cli"):
        path = root / "bin" / name
        built = checkout / "src" / name
        if not path.exists() or digest(path) != digest(built):
            shutil.copy2(built, path)
        identities[name] = {
            "sha256": digest(path),
            "identity": subprocess.check_output(["file", str(path)], text=True).strip(),
            "version": subprocess.check_output([str(path), "--version"], text=True).strip(),
        }
    save(root / "evidence" / "toolchain.json", {
        "redis_version": VERSION, "source_url": SOURCE_URL, "source_sha256": SOURCE_SHA256,
        "checksum_authority": "https://github.com/redis/redis-hashes/blob/master/README",
        "build_command": command, "binaries": identities, "python_ssl": ssl.OPENSSL_VERSION,
    })


def certificate_material(root):
    tls = root / "tls"
    private = root / "secrets"
    if (tls / "server.pem").exists():
        subprocess.run(["openssl", "x509", "-in", str(tls / "server.pem"),
                        "-checkend", "0", "-noout"], check=True, capture_output=True)
        return
    log = root / "evidence" / "certificate-generation.log"
    for name in ("ca", "wrong-ca"):
        key = private / f"{name}.key"
        cert = tls / f"{name}.pem"
        run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256",
             "-out", str(key)], log)
        run(["openssl", "req", "-new", "-x509", "-key", str(key), "-sha256", "-days", "30",
             "-subj", f"/CN=HiRoute T70 {name}", "-addext", "basicConstraints=critical,CA:TRUE",
             "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-out", str(cert)], log)
    run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256",
         "-out", str(private / "server.key")], log)
    run(["openssl", "req", "-new", "-key", str(private / "server.key"), "-subj", "/CN=localhost",
         "-out", str(tls / "server.csr")], log)
    extensions = tls / "server.ext"
    extensions.write_text("basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n"
                          "extendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1\n")
    run(["openssl", "x509", "-req", "-in", str(tls / "server.csr"), "-CA", str(tls / "ca.pem"),
         "-CAkey", str(private / "ca.key"), "-CAcreateserial", "-days", "30", "-sha256",
         "-extfile", str(extensions), "-out", str(tls / "server.pem")], log)
    for path in private.iterdir():
        path.chmod(0o600)


def prepare(root):
    for name in ("evidence", "secrets", "tls", "runtime", "runtime/data"):
        path = root / name
        path.mkdir(parents=True, exist_ok=True)
        path.chmod(0o700)
    manifest_path = root / "manifest.json"
    if manifest_path.exists():
        return json.loads(manifest_path.read_text())
    if not (root / "bin" / "redis-server").exists():
        raise RuntimeError("bootstrap the TLS Redis binaries first")
    certificate_material(root)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    users = {}
    common = ["ping", "echo", "hello", "select", "time", "acl|whoami", "client|setname", "client|setinfo",
              "get", "set", "mget", "mset", "del", "unlink", "exists", "type", "ttl", "pttl",
              "expire", "pexpire", "persist", "hget", "hset", "hmget", "hgetall", "hdel", "hlen",
              "hexists", "hincrby", "zadd", "zrem", "zrangebyscore", "sadd", "srem", "smembers", "sismember", "scard",
              "zadd", "zcard", "zrange", "zrangebyscore", "zrem", "zscore", "eval", "evalsha",
              "script|load", "script|exists"]
    # Redis 7.4 rechecks the disabled default user's permissions when replaying
    # Lua's MULTI/EXEC AOF records. Keep it unauthenticatable while admitting
    # only fixture-scoped mutations for that internal replay client.
    replay_commands = [*common, "pexpireat", "multi", "exec"]
    acl = [" ".join(["user default reset off", "~" + PREFIX + "*",
                     *["+" + command for command in replay_commands]])]
    for role in ROLES:
        path = root / "secrets" / f"{role}.password"
        if not path.exists():
            path.write_text(secrets.token_urlsafe(32) + "\n")
        path.chmod(0o600)
        password_hash = hashlib.sha256(path.read_text().strip().encode()).hexdigest()
        patterns = [PREFIX + "session:*"]
        if role != "management":
            patterns.extend([PREFIX + "runtime:*", PREFIX + "quota:*"])
        commands = common.copy()
        if role == "operator":
            commands.extend(["script|flush", "info", "role", "scan", "shutdown"])
        username = "hiroute_t70_" + role
        acl.append(" ".join(["user", username, "reset", "on", "#" + password_hash,
                             *["~" + p for p in patterns], *["+" + c for c in commands]]))
        users[role] = {"username": username, "password_file": str(path), "key_patterns": patterns}
    acl_path = root / "runtime" / "users.acl"
    acl_path.write_text("\n".join(acl) + "\n")
    acl_path.chmod(0o600)
    quote = lambda path: json.dumps(str(path))
    config = ["bind 127.0.0.1 -::1", "protected-mode yes", "port 0", f"tls-port {port}",
              f"tls-cert-file {quote(root / 'tls/server.pem')}",
              f"tls-key-file {quote(root / 'secrets/server.key')}",
              f"tls-ca-cert-file {quote(root / 'tls/ca.pem')}", "tls-auth-clients no",
              'tls-protocols "TLSv1.2 TLSv1.3"', f"aclfile {quote(acl_path)}", "databases 1",
              f"dir {quote(root / 'runtime/data')}", 'save ""', "appendonly yes", "appendfsync always",
              "daemonize yes", f"pidfile {quote(root / 'runtime/redis.pid')}",
              f"logfile {quote(root / 'runtime/redis.log')}"]
    (root / "runtime" / "redis.conf").write_text("\n".join(config) + "\n")
    manifest = {
        "schema": "hiroute.redis-fixture/v1", "mode": "native-single-primary", "redis_version": VERSION,
        "host": "127.0.0.1", "port": port, "url": f"rediss://localhost:{port}", "database": 0,
        "tls": {"server_name": "localhost", "ca_file": str(root / "tls/ca.pem"),
                "client_certificate_required": False,
                "ca_sha256": digest(root / "tls/ca.pem"),
                "server_certificate_not_after": subprocess.check_output(
                    ["openssl", "x509", "-in", str(root / "tls/server.pem"), "-noout", "-enddate"],
                    text=True).strip().removeprefix("notAfter=")},
        "prefix": PREFIX, "users": users, "root": str(root),
        "controls": {"script": str(Path(__file__).resolve()), "commands": ["start", "stop", "restart", "script-flush", "verify", "cli"]},
    }
    save(manifest_path, manifest)
    return manifest


class RedisReplyError(RuntimeError):
    pass


class Client:
    def __init__(self, manifest, role=None, ca_file=None, server_name=None):
        context = ssl.create_default_context(cafile=ca_file or manifest["tls"]["ca_file"])
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        raw = socket.create_connection((manifest["host"], manifest["port"]), timeout=2)
        try:
            self.socket = context.wrap_socket(raw, server_hostname=server_name or manifest["tls"]["server_name"])
        except BaseException:
            raw.close()
            raise
        self.stream = self.socket.makefile("rb")
        if role:
            user = manifest["users"][role]
            try:
                self.command("AUTH", user["username"], Path(user["password_file"]).read_text().strip())
            except BaseException:
                self.close()
                raise

    def command(self, *arguments):
        parts = [p if isinstance(p, bytes) else str(p).encode() for p in arguments]
        wire = b"*" + str(len(parts)).encode() + b"\r\n"
        for part in parts:
            wire += b"$" + str(len(part)).encode() + b"\r\n" + part + b"\r\n"
        self.socket.sendall(wire)
        return self.read_reply()

    def read_reply(self):
        line = self.stream.readline()
        if not line:
            raise ConnectionError("Redis connection closed")
        marker, value = line[:1], line[1:-2]
        if marker == b"+":
            return value.decode()
        if marker == b"-":
            raise RedisReplyError(value.decode())
        if marker == b":":
            return int(value)
        if marker == b"$":
            size = int(value)
            if size == -1:
                return None
            data = self.stream.read(size + 2)
            if len(data) != size + 2 or data[-2:] != b"\r\n":
                raise ConnectionError("Redis reply truncated")
            return data[:-2].decode()
        if marker == b"*":
            size = int(value)
            return None if size == -1 else [self.read_reply() for _ in range(size)]
        raise RuntimeError("unsupported fixture RESP reply")

    def close(self):
        self.stream.close()
        self.socket.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def start(root, manifest):
    try:
        with Client(manifest, "operator") as client:
            if client.command("PING") == "PONG":
                return
    except (OSError, ConnectionError, RedisReplyError):
        pass
    subprocess.run([str(root / "bin/redis-server"), str(root / "runtime/redis.conf")], check=True)
    for _ in range(300):
        try:
            with Client(manifest, "operator") as client:
                if client.command("PING") == "PONG":
                    return
        except (OSError, ConnectionError, RedisReplyError):
            time.sleep(0.05)
    raise RuntimeError("Redis fixture did not become ready")


def stop(manifest):
    try:
        with Client(manifest, "operator") as client:
            client.command("SHUTDOWN", "NOSAVE")
    except ConnectionError:
        return


def cli(root, manifest, role, arguments):
    user = manifest["users"][role]
    environment = os.environ.copy()
    environment["REDISCLI_AUTH"] = Path(user["password_file"]).read_text().strip()
    return subprocess.run([str(root / "bin/redis-cli"), "--tls", "--cacert", manifest["tls"]["ca_file"],
                           "--sni", manifest["tls"]["server_name"], "-h", manifest["host"], "-p", str(manifest["port"]),
                           "--user", user["username"], "--raw", *arguments],
                          env=environment, text=True, capture_output=True)


def expect_denied(client, *arguments):
    try:
        client.command(*arguments)
    except RedisReplyError as error:
        if any(code in str(error) for code in ("NOPERM", "can't access", "not allowed", "ACL failure in script")):
            return
        raise
    raise AssertionError("command unexpectedly authorized")


def server_info(client):
    return dict(line.split(":", 1) for line in client.command("INFO", "server").splitlines()
                if ":" in line and not line.startswith("#"))


def verify(root, manifest):
    start(root, manifest)
    checks = []
    tag = secrets.token_hex(6)
    session = PREFIX + "session:fixture-" + tag
    runtime, quota = PREFIX + "runtime:fixture-" + tag, PREFIX + "quota:fixture-" + tag
    with Client(manifest, "gateway") as gateway, Client(manifest, "management") as management, Client(manifest, "operator") as operator:
        original_server = server_info(operator)
        assert original_server["redis_version"] == VERSION
        assert gateway.command("ACL", "WHOAMI") == manifest["users"]["gateway"]["username"]
        assert management.command("ACL", "WHOAMI") == manifest["users"]["management"]["username"]
        for key in (session, runtime, quota):
            assert gateway.command("SET", key, "fixture-value") == "OK"
        assert management.command("GET", session) == "fixture-value"
        for key in (runtime, quota):
            expect_denied(management, "GET", key)
            expect_denied(management, "SET", key, "forbidden")
        for client in (gateway, management):
            expect_denied(client, "SET", "other-tenant:fixture", "forbidden")
            expect_denied(client, "SCRIPT", "FLUSH")
            expect_denied(client, "FLUSHALL")
            expect_denied(client, "FLUSHDB")
            expect_denied(client, "ACL", "SETUSER", "fixture-unapproved", "on")
            expect_denied(client, "SHUTDOWN")
            expect_denied(client, "CONFIG", "SET", "maxmemory", "1")
        checks.append("two workload ACLs separate session from runtime/quota and other tenants")
        expect_denied(management, "EVAL", "return redis.call('SET',ARGV[1],ARGV[2])", 0, quota, "forbidden")
        assert gateway.command("GET", quota) == "fixture-value"
        for client in (gateway, management):
            now = client.command("EVAL", "return redis.call('TIME')", 0)
            assert abs(int(now[0]) - int(time.time())) <= 2
        barrier = session + ":barrier"
        assert management.command("EVAL", "redis.call('SET',KEYS[1],ARGV[1]); return redis.call('UNLINK',KEYS[2])", 2, barrier, session, "deleted") == 1
        assert gateway.command("GET", barrier) == "deleted"
        checks.append("management Lua cleanup/TIME stays in scope and cannot bypass quota ACL")
        script = "return redis.call('GET',KEYS[1])"
        sha = gateway.command("SCRIPT", "LOAD", script)
        assert gateway.command("EVALSHA", sha, 1, runtime) == "fixture-value"
        assert operator.command("SCRIPT", "FLUSH", "SYNC") == "OK"
        try:
            gateway.command("EVALSHA", sha, 1, runtime)
        except RedisReplyError as error:
            assert str(error).startswith("NOSCRIPT")
        else:
            raise AssertionError("SCRIPT FLUSH did not produce NOSCRIPT")
        assert gateway.command("SCRIPT", "LOAD", script) == sha
        assert gateway.command("EVALSHA", sha, 1, runtime) == "fixture-value"
        checks.append("operator flush yields repeatable NOSCRIPT and reload restores the same script SHA/data")
        role = operator.command("ROLE")
        assert role[0] == "master" and role[2] == []
        tls_version = gateway.socket.version()
    with Client(manifest) as unauthenticated:
        try:
            unauthenticated.command("PING")
        except RedisReplyError as error:
            assert str(error).startswith("NOAUTH")
        else:
            raise AssertionError("default user accepted unauthenticated command")
        try:
            unauthenticated.command("AUTH", manifest["users"]["gateway"]["username"], "WRONG-FIXTURE-PASSWORD")
        except RedisReplyError as error:
            assert str(error).startswith("WRONGPASS")
        else:
            raise AssertionError("wrong password accepted")
    for settings in ({"ca_file": str(root / "tls/wrong-ca.pem")}, {"server_name": "wrong.hiroute-t70.test"}):
        try:
            client = Client(manifest, **settings)
        except ssl.SSLCertVerificationError:
            continue
        client.close()
        raise AssertionError("wrong CA or server name accepted")
    with socket.create_connection((manifest["host"], manifest["port"]), timeout=2) as plaintext:
        plaintext.sendall(b"*1\r\n$4\r\nPING\r\n")
        try:
            assert b"PONG" not in plaintext.recv(128)
        except (ConnectionResetError, socket.timeout):
            pass
    checks.append("TLS trust/name and workload password negatives are rejected")
    independent = cli(root, manifest, "gateway", ["PING"])
    assert independent.returncode == 0 and independent.stdout.strip() == "PONG", independent.stderr
    checks.append("independent native redis-cli authenticates over TLS without argv passwords")
    old = Client(manifest, "gateway")
    assert old.command("SET", session, "survives-restart") == "OK"
    transaction = session + ":lua"
    assert old.command("EVAL", "redis.call('HSET',KEYS[1],'value',ARGV[1]); return redis.call('PEXPIRE',KEYS[1],60000)",
                       1, transaction, "lua-survives-restart") == 1
    stop(manifest)
    try:
        old.command("PING")
    except (OSError, ConnectionError):
        pass
    else:
        raise AssertionError("old connection survived server shutdown")
    old.close()
    start(root, manifest)
    with Client(manifest, "gateway") as gateway:
        assert gateway.command("GET", session) == "survives-restart"
        assert gateway.command("HGET", transaction, "value") == "lua-survives-restart"
        assert 0 < gateway.command("PTTL", transaction) <= 60000
        assert gateway.command("PING") == "PONG"
        gateway.command("UNLINK", session, barrier, runtime, quota, transaction)
    with Client(manifest, "operator") as operator:
        restarted_server = server_info(operator)
        assert restarted_server["run_id"] != original_server["run_id"]
        assert restarted_server["redis_version"] == VERSION
    checks.append("old connection breaks and fresh TLS/auth reconnect restores plain and Lua AOF data/TTL")
    process_arguments = subprocess.check_output(["ps", "-axo", "command="], text=True)
    logs = [root / "manifest.json", root / "runtime/users.acl", root / "runtime/redis.conf",
            root / "runtime/redis.log", *sorted((root / "evidence").glob("*.log"))]
    for user in manifest["users"].values():
        password_file = Path(user["password_file"])
        assert stat.S_IMODE(password_file.stat().st_mode) == 0o600
        password = password_file.read_text().strip()
        assert password not in process_arguments
        for path in logs:
            assert password not in path.read_text(errors="replace")
    checks.append("password files are private and current process argv/logs contain no cleartext fixture passwords")
    report = {"schema": "hiroute.redis-fixture-verification/v1", "passed": len(checks), "failed": 0,
              "checks": checks, "tls_version": tls_version, "redis_version": restarted_server["redis_version"],
              "initial_process_id": original_server["process_id"], "process_id": restarted_server["process_id"],
              "run_id_before": original_server["run_id"], "run_id_after": restarted_server["run_id"],
              "script_sha": sha, "verified_at_utc": datetime.datetime.now(datetime.UTC).isoformat()}
    save(root / "evidence" / "verification.json", report)
    print(json.dumps(report, indent=2))


def owned_root(path):
    root = path.expanduser().resolve()
    marker = root / ".hiroute-redis-fixture"
    if root.exists() and any(root.iterdir()) and not marker.exists():
        manifest = root / "manifest.json"
        if not manifest.exists():
            raise RuntimeError("use an empty directory or an existing Redis fixture root")
        previous = json.loads(manifest.read_text())
        if previous.get("schema") != "hiroute.redis-fixture/v1" or previous.get("root") != str(root):
            raise RuntimeError("existing directory is not this owned Redis fixture")
    if marker.exists() and marker.read_text().strip() != "hiroute.redis-fixture/v1":
        raise RuntimeError("unsupported Redis fixture owner marker")
    root.mkdir(parents=True, exist_ok=True)
    root.chmod(0o700)
    marker.write_text("hiroute.redis-fixture/v1\n")
    return root


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True)
    sub = parser.add_subparsers(dest="command", required=True)
    boot = sub.add_parser("bootstrap")
    boot.add_argument("--openssl-prefix", type=Path)
    for command in ("prepare", "start", "stop", "restart", "script-flush", "verify", "status"):
        sub.add_parser(command)
    shell = sub.add_parser("cli")
    shell.add_argument("role", choices=ROLES)
    shell.add_argument("arguments", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = owned_root(args.root)
    (root / "evidence").mkdir(exist_ok=True)
    os.umask(0o077)
    if args.command == "bootstrap":
        bootstrap(root, args.openssl_prefix)
        return
    manifest = prepare(root)
    if args.command in ("start", "restart", "verify"):
        if args.command == "restart":
            stop(manifest)
        start(root, manifest)
    if args.command == "stop":
        stop(manifest)
    elif args.command == "script-flush":
        with Client(manifest, "operator") as client:
            print(client.command("SCRIPT", "FLUSH", "SYNC"))
    elif args.command == "cli":
        result = cli(root, manifest, args.role, args.arguments)
        print(result.stdout, end="")
        print(result.stderr, end="", file=sys.stderr)
        raise SystemExit(result.returncode)
    elif args.command == "verify":
        verify(root, manifest)
    elif args.command == "status":
        with Client(manifest, "operator") as client:
            print(json.dumps({"ping": client.command("PING"), "role": client.command("ROLE")[0],
                              "pid": (root / "runtime/redis.pid").read_text().strip(),
                              "url": manifest["url"]}, indent=2))
    elif args.command in ("prepare", "start", "restart"):
        print(str(root / "manifest.json"))


if __name__ == "__main__":
    main()
