"""Rehearse a retained management application against an owned restored database."""

import hashlib
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import time

from .archive import sha256

WORKSPACE = "enterprise/t17-rollback"
FRAME_LIMIT = 1024 * 1024


def assets_sha256(assets: Path) -> str:
    """Use the console's fingerprint over the exact served file names and bytes."""
    if assets.is_symlink() or not assets.is_dir():
        raise RuntimeError("application assets must be a regular directory")
    digest = hashlib.sha256()
    files = []
    for path in assets.rglob("*"):
        if path.is_symlink():
            raise RuntimeError("application assets must not contain symlinks")
        if path.is_dir():
            continue
        if not path.is_file():
            raise RuntimeError("application assets must contain regular files")
        files.append(path)
    if assets / "index.html" not in files:
        raise RuntimeError("application console index is missing")
    for path in sorted(files, key=lambda path: path.relative_to(assets).as_posix()):
        relative = "/" + path.relative_to(assets).as_posix()
        digest.update(b"console" + relative.encode() + b"\0")
        digest.update(sha256(path).encode() + b"\n")
    return digest.hexdigest()


def _status(endpoint: Path, version: str) -> dict:
    schema = {"major": 2, "minor": 0}
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(2)
        connection.connect(str(endpoint))
        with connection.makefile("rb") as reader:
            def exchange(value):
                connection.sendall(json.dumps(value).encode() + b"\n")
                frame = reader.readline(FRAME_LIMIT + 1)
                if len(frame) > FRAME_LIMIT or not frame.endswith(b"\n"):
                    raise RuntimeError("invalid application control response")
                return json.loads(frame)

            hello = exchange({
                "api_version": schema, "machine_schema_version": schema,
                "client_name": "t17-rollback", "client_version": version,
            })
            if (hello.get("release_version") != version or hello.get("api_version") != schema
                    or hello.get("machine_schema_version") != schema):
                raise RuntimeError("application control release negotiation failed")
            response = exchange({
                "schema_version": schema, "request_id": "t17-rollback-status",
                "operation_id": "GetSystemStatus", "payload": {},
            })
    data = response.get("data", {})
    if (response.get("status") != "succeeded" or response.get("error")
            or response.get("schema_version") != schema
            or response.get("request_id") != "t17-rollback-status"
            or data.get("daemon") != "management"
            or data.get("control_store") != "ready"):
        raise RuntimeError("restored application control store is not ready")
    return data


def _started(log: Path) -> bool:
    if not log.exists():
        return False
    for line in log.read_text().splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue  # The writer may still be appending its last record.
        if record.get("event", {}).get("startup_end", {}).get("outcome") == "success":
            return True
    return False


def rehearse(binary: Path, expected_sha256: str, assets: Path,
             runtime_config: Path, run_dir: Path, expected_revision: int) -> dict:
    """Start and stop only the child created here, preserving all rehearsal evidence.

    The caller must verify the restored database and matching archive/package before
    invoking this entry. It accepts the local t17_* databases created by the drill.
    """
    if sys.platform == "win32":
        raise RuntimeError("application rehearsal requires the Unix Local Control transport")
    binary, assets, runtime_config, run_dir = map(Path, (binary, assets, runtime_config, run_dir))
    if binary.is_symlink() or not stat.S_ISREG(binary.stat().st_mode):
        raise RuntimeError("retained application must be a regular executable")
    if not re.fullmatch(r"[0-9a-f]{64}", expected_sha256) or sha256(binary) != expected_sha256:
        raise RuntimeError("retained application checksum mismatch")
    config = json.loads(runtime_config.read_text())
    if (config.get("host") not in {"localhost", "127.0.0.1"}
            or not re.fullmatch(r"t17_[a-z0-9_]+", config.get("database", ""))):
        raise RuntimeError("application rehearsal requires an owned local t17 database")
    asset_digest = assets_sha256(assets)
    if not run_dir.is_absolute() or run_dir.is_symlink():
        raise RuntimeError("application rehearsal requires a fresh absolute directory")
    endpoint = run_dir / "run/hiroute/control.sock"
    if len(os.fsencode(endpoint)) >= 104:
        raise RuntimeError("application rehearsal requires a short Unix socket path")
    run_dir.mkdir(mode=0o700)  # Reuse would mix readiness evidence and local credentials.
    home = run_dir / "home"
    home.mkdir(mode=0o700)
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith(("HIROUTE_", "PG", "XDG_"))}
    environment.update({
        "HOME": str(home), "XDG_STATE_HOME": str(run_dir / "state"),
        "XDG_DATA_HOME": str(run_dir / "data"), "XDG_CONFIG_HOME": str(run_dir / "config"),
        "XDG_RUNTIME_DIR": str(run_dir / "run"),
    })
    binary, assets, runtime_config = binary.resolve(), assets.resolve(), runtime_config.resolve()
    identity_result = subprocess.run([str(binary), "--version"], env=environment,
                                     cwd=run_dir, capture_output=True, text=True, timeout=10)
    if identity_result.returncode:
        raise RuntimeError("retained application identity command failed")
    identity = json.loads(identity_result.stdout)
    if (identity.get("schema") != "hiroute.build-identity/v1"
            or identity.get("component") != "daemon" or not identity.get("version")):
        raise RuntimeError("retained application build identity is invalid")
    (run_dir / "build-identity.json").write_text(json.dumps(identity, indent=2) + "\n")
    command = [str(binary), "--role", "management", "--workspace", WORKSPACE,
               "--management-config", str(runtime_config),
               "--storage-root", str(run_dir / "storage"),
               "--runtime-root", str(run_dir / "run"),
               "--diagnostics-root", str(run_dir / "diagnostics"),
               "--management-console-assets", str(assets)]
    with (run_dir / "application.log").open("w") as output:
        process = subprocess.Popen(command, cwd=run_dir, env=environment,
                                   stdin=subprocess.DEVNULL, stdout=output, stderr=output)
        try:
            deadline = time.monotonic() + 30
            while not _started(run_dir / "diagnostics/daemon/current.jsonl"):
                if process.poll() is not None:
                    raise RuntimeError("retained application exited before readiness; inspect application.log")
                if time.monotonic() >= deadline:
                    raise RuntimeError("retained application readiness timed out")
                time.sleep(0.1)
            status = _status(endpoint, identity["version"])
            if status.get("setup_revision") != expected_revision:
                raise RuntimeError("restored application did not read the last committed revision")
            if process.poll() is not None:
                raise RuntimeError("retained application exited after readiness")
        finally:
            if process.poll() is None:
                process.terminate()
            try:
                exit_code = process.wait(timeout=45)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=10)
                raise RuntimeError("retained application required forced termination")
    if exit_code != 0:
        raise RuntimeError("retained application shutdown failed; inspect application.log")
    if sha256(binary) != expected_sha256 or assets_sha256(assets) != asset_digest:
        raise RuntimeError("retained application package changed during rehearsal")
    receipt = {"verdict": "pass", "workspace": WORKSPACE, "binary_sha256": expected_sha256,
               "assets_sha256": asset_digest, "build_identity": identity,
               "system_status": status, "shutdown_exit": exit_code,
               "scope": "isolated restored database and verified pre-migration workspace revision"}
    (run_dir / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return receipt
