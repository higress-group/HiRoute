#!/usr/bin/env python3
"""Isolated PostgreSQL/TLS fixture owned by this explicit directory only."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess

OWNER = "hiroute-management-pg-fixture-1"


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def run(command, *, data=None, check=True):
    environment = {key: value for key, value in os.environ.items() if not key.startswith("PG")}
    result = subprocess.run(command, input=data, text=True, capture_output=True, env=environment)
    if check and result.returncode:
        raise RuntimeError(f"owned PG command failed: {Path(command[0]).name} (exit {result.returncode})")
    return result


def owned(path):
    path = path.expanduser().absolute()
    if path.is_symlink():
        raise RuntimeError("fixture root must not be a symlink")
    marker = path / ".hiroute-management-pg-fixture"
    if path.exists() and any(path.iterdir()) and (not marker.is_file() or marker.read_text().strip() != OWNER):
        raise RuntimeError("use an empty directory or this exact owned fixture")
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    path.chmod(0o700)
    marker.write_text(OWNER + "\n")
    return path.resolve()


def sql(manifest, statement, database="hiroute_enterprise"):
    return run([str(Path(manifest["bin_dir"]) / "psql"), "-X", "-v", "ON_ERROR_STOP=1", "-h", manifest["socket_dir"], "-p", str(manifest["port"]), "-U", "hiroute_operator", "-d", database, "-At"], data=statement)


def running(manifest):
    result = run([str(Path(manifest["bin_dir"]) / "pg_ctl"), "-D", manifest["data_dir"], "status"], check=False)
    if result.returncode:
        return False
    pid_file = Path(manifest["data_dir"]) / "postmaster.pid"
    lines = pid_file.read_text().splitlines()
    if len(lines) < 2 or Path(lines[1]).resolve() != Path(manifest["data_dir"]).resolve():
        raise RuntimeError("postmaster is not bound to this owned data directory")
    command = run(["ps", "-p", lines[0], "-o", "command="], check=False).stdout
    if manifest["data_dir"] not in command or "postgres" not in command:
        raise RuntimeError("refuse to act on a reused or foreign PID")
    return True


def start(manifest):
    if not running(manifest):
        run([str(Path(manifest["bin_dir"]) / "pg_ctl"), "-D", manifest["data_dir"], "-l", str(Path(manifest["root"]) / "server.log"), "-w", "start"])


def stop(manifest):
    if running(manifest):
        run([str(Path(manifest["bin_dir"]) / "pg_ctl"), "-D", manifest["data_dir"], "-m", "fast", "-w", "stop"])


def prepare(root, bin_dir):
    path = root / "manifest.json"
    if path.exists():
        manifest = json.loads(path.read_text())
        if (manifest["root"] != str(root) or manifest.get("backend") != "native"
                or manifest.get("data_dir") != str(root / "data")
                or manifest.get("socket_dir") != str(root / "socket")):
            raise RuntimeError("manifest root/backend/data directory mismatch")
        if not manifest.get("provisioned"):
            raise RuntimeError("incomplete initial provisioning; preserve this root and inspect its evidence")
        return manifest
    if bin_dir is None:
        raise RuntimeError("first preparation requires --pg-bin-dir pointing to pinned PostgreSQL 16.16 tools")
    bin_dir = bin_dir.expanduser().resolve()
    version = run([str(bin_dir / "postgres"), "--version"]).stdout.strip()
    if version != "postgres (PostgreSQL) 16.16":
        raise RuntimeError("fixture tools must match the locked PostgreSQL 16.16 version")
    for name in ["tls", "secrets", "socket", "evidence"]:
        (root / name).mkdir(mode=0o700)
    tls = root / "tls"
    for authority in ["ca", "wrong-ca"]:
        run(["openssl", "req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=HiRoute PG " + authority,
             "-addext", "basicConstraints=critical,CA:TRUE", "-keyout", str(root / "secrets" / (authority + ".key")), "-out", str(tls / (authority + ".pem"))])
    run(["openssl", "req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", str(root / "secrets/server.key"), "-out", str(tls / "server.csr")])
    (tls / "server.ext").write_text("subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n")
    run(["openssl", "x509", "-req", "-in", str(tls / "server.csr"), "-CA", str(tls / "ca.pem"), "-CAkey", str(root / "secrets/ca.key"), "-set_serial", str(secrets.randbits(80)), "-days", "30", "-extfile", str(tls / "server.ext"), "-out", str(tls / "server.pem")])
    for role in ["operator", "migrate", "runtime"]:
        (root / "secrets" / (role + ".password")).write_text(secrets.token_urlsafe(32) + "\n")
    for private in (root / "secrets").iterdir():
        private.chmod(0o600)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    data = root / "data"
    manifest = {"format_version": 1, "backend": "native", "provisioned": False, "root": str(root), "bin_dir": str(bin_dir), "data_dir": str(data), "socket_dir": str(root / "socket"), "port": port, "postgres_version": version, "database": "hiroute_enterprise", "schema": "hiroute", "configs": {}, "tools": {name: hashlib.sha256((bin_dir / name).read_bytes()).hexdigest() for name in ["postgres", "initdb", "pg_ctl", "psql"]}}
    save(path, manifest)
    result = run([str(bin_dir / "initdb"), "-D", str(data), "-U", "hiroute_operator", "--pwfile", str(root / "secrets/operator.password"), "--auth-host=scram-sha-256", "--auth-local=trust", "--no-locale", "--encoding=UTF8"])
    (root / "evidence/initdb.log").write_text(result.stdout + result.stderr)
    def literal(value):
        return "'" + str(value).replace("'", "''") + "'"
    with (data / "postgresql.conf").open("a") as config:
        config.write(f"\nlisten_addresses='127.0.0.1'\nport={port}\nunix_socket_directories={literal(root / 'socket')}\nssl=on\nssl_cert_file={literal(tls / 'server.pem')}\nssl_key_file={literal(root / 'secrets/server.key')}\nssl_min_protocol_version='TLSv1.2'\npassword_encryption='scram-sha-256'\nlog_statement='none'\nlog_min_error_statement='panic'\n")
    (data / "pg_hba.conf").write_text("local all all trust\nhostssl all all 127.0.0.1/32 scram-sha-256\nhostnossl all all 0.0.0.0/0 reject\n")
    start(manifest)
    # Only this newly owned database is provisioned. These identities have no
    # memberships, admin privileges, database/schema creation or TEMP grants.
    runtime_password = (root / "secrets/runtime.password").read_text().strip()
    migration_password = (root / "secrets/migrate.password").read_text().strip()
    sql(manifest, "CREATE DATABASE hiroute_enterprise OWNER hiroute_operator;", database="postgres")
    sql(manifest, f"""
      CREATE ROLE hiroute_migrate LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION NOBYPASSRLS PASSWORD '{migration_password}';
      CREATE ROLE hiroute_runtime LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION NOBYPASSRLS PASSWORD '{runtime_password}';
      REVOKE ALL ON DATABASE hiroute_enterprise FROM PUBLIC;
      GRANT CONNECT ON DATABASE hiroute_enterprise TO hiroute_migrate,hiroute_runtime;
      REVOKE ALL ON SCHEMA public FROM PUBLIC;
      CREATE SCHEMA hiroute AUTHORIZATION hiroute_migrate;
      REVOKE ALL ON SCHEMA hiroute FROM PUBLIC;
      GRANT USAGE ON SCHEMA hiroute TO hiroute_runtime;
    """)
    for role in ["runtime", "migrate"]:
        config = {"host": "localhost", "port": port, "database": "hiroute_enterprise", "username": "hiroute_" + role, "schema": "hiroute", "password_file": str(root / "secrets" / (role + ".password")), "ca_file": str(tls / "ca.pem"), "pool_max_size": 2, "acquire_timeout_ms": 500, "connect_timeout_ms": 1000, "statement_timeout_ms": 1000}
        config_path = root / (role + ".json")
        save(config_path, config)
        manifest["configs"][role] = str(config_path)
    manifest["provisioned"] = True
    save(path, manifest)
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--pg-bin-dir", type=Path)
    parser.add_argument("command", choices=["prepare", "start", "stop", "restart", "status"])
    args = parser.parse_args()
    os.umask(0o077)
    root = owned(args.root)
    manifest = prepare(root, args.pg_bin_dir)
    if args.command in ["stop", "restart"]:
        stop(manifest)
    if args.command in ["start", "restart"]:
        start(manifest)
    if args.command == "status":
        print(json.dumps({"running": running(manifest), "data_directory": manifest["data_dir"]}))
    else:
        print(root / "manifest.json")


if __name__ == "__main__":
    main()
