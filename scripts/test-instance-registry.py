#!/usr/bin/env python3
"""Build and replay the T19 PG component from its recorded checkout contents."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

REPOSITORY = Path(__file__).resolve().parent.parent
T07_SOURCE = "6d51958f688fee26ce214f663d7741021e10fefd"
T07_SCHEMA = "crates/management-storage/src/repository/snapshot/schema.sql"
CASE = "real_pg_instance_registry_projection_uid_fence_and_restart"


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def git(*arguments):
    return subprocess.check_output(["git", "-C", str(REPOSITORY), *arguments])


def source_identity():
    # HEAD supplies unchanged files. This patch digest and the hashes of every
    # untracked build input also identify a delivered, uncommitted worktree.
    names = git("ls-files", "--others", "--exclude-standard", "--",
                "crates", "tools", "scripts", ".cargo").decode().splitlines()
    names.extend([
        "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "crates/domain/src/lib.rs",
        "crates/domain/src/sync_instance.rs", "crates/management-storage/Cargo.toml",
        "crates/management-storage/src/repository/queries.rs",
        "crates/management-storage/src/repository/queries/instance_registry.rs",
        "crates/management-storage/tests/instance_registry.rs",
        "crates/management-storage/tests/instance_registry/support.rs",
        "scripts/test-instance-registry.py", "scripts/management-pg-fixture.py",
    ])
    files = {name: hashlib.sha256((REPOSITORY / name).read_bytes()).hexdigest()
             for name in sorted(set(names)) if (REPOSITORY / name).is_file()}
    identity = {
        "base_commit": git("rev-parse", "HEAD").decode().strip(),
        "base_tree": git("rev-parse", "HEAD^{tree}").decode().strip(),
        "tracked_diff_sha256": hashlib.sha256(git("diff", "--binary", "HEAD")).hexdigest(),
        "file_sha256": files,
    }
    identity["content_sha256"] = hashlib.sha256(
        json.dumps(identity, sort_keys=True).encode()).hexdigest()
    return identity


def build(directory, environment):
    command = ["cargo", "test", "--locked", "--offline", "-p", "hiroute-management-storage",
               "--test", "instance_registry", "--no-run", "--message-format=json"]
    with (directory / "cargo-build.jsonl").open("w") as output:
        result = subprocess.run(command, cwd=REPOSITORY, env=environment,
                                stdout=output, stderr=subprocess.STDOUT)
    result.check_returncode()
    executables = []
    for line in (directory / "cargo-build.jsonl").read_text().splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (message.get("reason") == "compiler-artifact"
                and message.get("target", {}).get("name") == "instance_registry"
                and "test" in message.get("target", {}).get("kind", [])
                and message.get("executable")):
            executables.append(Path(message["executable"]).resolve(strict=True))
    if len(executables) != 1:
        raise RuntimeError("expected one compiler-identified instance_registry test executable")
    return executables[0], command


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-bin-dir", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True, help="new owned receipt directory")
    parser.add_argument("--fixture-root", type=Path,
                        help="new exclusive PG directory, useful for short Unix socket paths")
    arguments = parser.parse_args()
    if "CARGO_TARGET_DIR" in os.environ or "CARGO_BUILD_TARGET_DIR" in os.environ:
        parser.error("use the checkout's default Cargo target")
    source = source_identity()
    directory = arguments.evidence.expanduser().absolute()
    directory.mkdir(mode=0o700, parents=True, exist_ok=False)
    schema = git("show", f"{T07_SOURCE}:{T07_SCHEMA}")
    schema_file = directory / "t07-schema.sql"
    schema_file.write_bytes(schema)
    fixture = (arguments.fixture_root or directory / "pg-native").expanduser().absolute()
    # The fixture adds a five-digit port to its socket filename. Darwin allows
    # 103 path bytes plus NUL, including the resolved /private/tmp prefix.
    def socket_fits(root):
        return len(os.fsencode(root.resolve() / "socket" / ".s.PGSQL.65535")) < 104

    if not socket_fits(fixture):
        if arguments.fixture_root:
            parser.error("use a shorter --fixture-root for the PostgreSQL Unix socket")
        fixture = Path(tempfile.mkdtemp(prefix="t19-pg-", dir="/tmp")).resolve() / "pg"
    if fixture.exists():
        parser.error("fixture root must be a new exclusive directory")
    environment = dict(os.environ)
    environment.update(HIROUTE_PG_FIXTURE_MANIFEST=str(fixture / "manifest.json"),
                       HIROUTE_T19_T07_SCHEMA=str(schema_file),
                       HIROUTE_T19_EVIDENCE=str(directory),
                       HIROUTE_BUILD_SOURCE_SHA=source["base_commit"])
    receipt = {
        "source": source,
        "dependency_alias_heads": dict(line.split(" ", 1) for line in git(
            "for-each-ref", "--format=%(refname:short) %(objectname)",
            "refs/heads/gateway/m4-management-sync",
            "refs/heads/gateway/m4-management-rpc-host").decode().splitlines()),
        "t07_source": T07_SOURCE, "t09_source": "dd71f60245974dd93029aa063bc4debf46c523f1",
        "t07_schema_path": T07_SCHEMA, "fixture_root": str(fixture),
        "t07_schema_sha256": hashlib.sha256(schema).hexdigest(),
        "scope": "PG component with explicit committed T07 session inputs",
        "pending": "real T07/T09 management SyncConfig composition and cluster TokenReview",
    }
    save(directory / "source.json", receipt)
    fixture_command = ["python3", str(REPOSITORY / "scripts/management-pg-fixture.py"),
                       "--root", str(fixture), "--pg-bin-dir", str(arguments.pg_bin_dir.resolve())]
    started = time.monotonic()
    code = 1
    phase = "build"
    try:
        binary, build_command = build(directory, environment)
        if source_identity() != source:
            raise RuntimeError("source inputs changed during compilation")
        command = [str(binary), "--ignored", "--exact", CASE, "--nocapture"]
        receipt.update(build_command=build_command, test_binary=str(binary), command=command,
                       test_binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
        save(directory / "source.json", receipt)
        phase = "fixture_prepare"
        subprocess.run([*fixture_command, "prepare"], check=True, env=environment,
                       stdout=subprocess.DEVNULL)
        phase = "test"
        with (directory / "test.log").open("w") as output:
            result = subprocess.run(command, cwd=REPOSITORY, env=environment,
                                    stdout=output, stderr=subprocess.STDOUT)
        code = result.returncode
        log = (directory / "test.log").read_text()
        if code == 0 and (f"test {CASE} ... ok" not in log or "1 passed" not in log):
            code = 1
        if source_identity() != source:
            code = 1
    finally:
        stopped = False
        manifest_path = fixture / "manifest.json"
        if manifest_path.is_file():
            manifest = json.loads(manifest_path.read_text())
            if (Path(manifest["root"]) == fixture.resolve()
                    and Path(manifest["data_dir"]) == fixture.resolve() / "data"):
                # Reuse the fixture owner's PID/data-dir checks even if initial
                # provisioning failed after starting its newly created server.
                spec = importlib.util.spec_from_file_location(
                    "t19_pg_fixture", REPOSITORY / "scripts/management-pg-fixture.py")
                owner = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(owner)
                owner.stop(manifest)
                stopped = True
        save(directory / "result.json", {
            "source": source, "exit_code": code, "seconds": time.monotonic() - started,
            "case": CASE, "fixture_stopped": stopped,
            "phase": phase,
            "scenario": "passed" if code == 0 else "failed",
        })
    raise SystemExit(code)


if __name__ == "__main__":
    main()
