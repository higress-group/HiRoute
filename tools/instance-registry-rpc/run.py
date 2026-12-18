#!/usr/bin/env python3
"""Validate the integrated instance registry and optionally replay a TLS scenario."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True
from verify import verify


def command(argv, **kwargs):
    return subprocess.run(argv, check=True, text=True, **kwargs)


def logged_command(argv, path, repository):
    with path.open("x") as log:
        result = subprocess.run(argv, text=True, cwd=repository, stdout=log, stderr=subprocess.STDOUT)
    print(f"exit={result.returncode} log={path}", flush=True)
    result.check_returncode()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-root", type=Path, required=True,
                        help="New private evidence directory outside the checkout")
    parser.add_argument("--prepare-only", action="store_true")
    parser.add_argument("--scenario", type=Path,
                        help="Explicitly replay requests against the scenario's management service")
    args = parser.parse_args()
    if args.prepare_only and args.scenario:
        parser.error("--prepare-only cannot be combined with --scenario")
    os.umask(0o077)
    here = Path(__file__).resolve().parent
    repository = here.parent.parent
    source = command(["git", "rev-parse", "HEAD"], cwd=repository, capture_output=True).stdout.strip()
    changed = command(["git", "status", "--porcelain", "--untracked-files=no"],
                      cwd=repository, capture_output=True).stdout
    if changed:
        raise RuntimeError("Commit tracked changes before revision-bound validation")
    ref = command(["git", "symbolic-ref", "--quiet", "HEAD"],
                  cwd=repository, capture_output=True).stdout.strip()
    build = args.build_root.resolve()
    if build == repository or repository in build.parents:
        raise RuntimeError("Evidence directory must be outside the source checkout")
    build.mkdir(mode=0o700, parents=True, exist_ok=False)
    source_files = [repository / "Cargo.toml", repository / "Cargo.lock",
                    repository / "crates/management-rpc/Cargo.toml",
                    *sorted(path for path in here.iterdir() if path.suffix in {".rs", ".py", ".json", ".md"})]
    identity = {
        "source_revision": source,
        "source_ref": ref,
        "source_files": {str(path.relative_to(repository)): hashlib.sha256(path.read_bytes()).hexdigest()
                         for path in source_files},
    }
    (build / "source.json").write_text(json.dumps(identity, indent=2) + "\n")
    runner = [sys.executable, str(repository / "scripts/validation.py")]
    common = ["backend", "run", "--ref", ref, "--sha", source,
              "--plan", "instance-registry", "--phase", "focused", "--wait-for-lock", "--cargo-only"]
    tests = [*runner, *common, "--", "cargo", "test", "--locked", "--offline", "-p",
             "hiroute-management-rpc", "--test", "identity_adapter"]
    compile_replay = [*runner, *common, "--keep", "--", "cargo", "build", "--locked", "--offline",
                      "-p", "hiroute-management-rpc", "--example", "instance-registry-replay"]
    (build / "commands.json").write_text(json.dumps({"identity_tests": tests, "replay_build": compile_replay}, indent=2) + "\n")
    print(build / "source.json", flush=True)
    if args.prepare_only:
        return
    config = json.loads(command([*runner, "show"], cwd=repository, capture_output=True).stdout)
    if config["targets"]["backend"]["transport"] != "local":
        raise RuntimeError("This helper needs a local backend; run the recorded commands on the configured host")
    logged_command([sys.executable, "-B", "-m", "unittest", "discover", "-s", str(here),
                    "-p", "test_verify.py"], build / "verifier-tests.log", repository)
    logged_command(tests, build / "adapter-tests.log", repository)
    result = subprocess.run(compile_replay, cwd=repository, text=True, capture_output=True)
    (build / "replay-build.json").write_text(result.stdout)
    (build / "replay-build.stderr").write_text(result.stderr)
    result.check_returncode()
    record = json.loads(result.stdout)
    if record.get("sha") != source or record.get("process_exit") != 0 or record.get("scenario") != "green":
        raise RuntimeError("Replay build did not validate the selected source")
    artifact = Path(record["checkout"]) / "target/debug/examples/instance-registry-replay"
    executable = build / "instance-registry-replay"
    shutil.copy2(artifact, executable)
    for path in source_files:
        if hashlib.sha256(path.read_bytes()).hexdigest() != identity["source_files"][str(path.relative_to(repository))]:
            raise RuntimeError("Source changed during validation; rerun against the final source")
    (build / "validation.json").write_text(json.dumps({"status": "passed", "identity_adapter_tests": "passed",
        "trajectory_validator_tests": "passed", "replay_build": "passed", "managed_build_run": record["id"],
        "replay_binary_sha256": hashlib.sha256(executable.read_bytes()).hexdigest(),
        "source": identity}, indent=2) + "\n")
    print(f"Retained managed build run={record['id']}; finish it after saving evidence", flush=True)
    if args.scenario:
        trace = build / "state-trajectory.ndjson"
        with trace.open("x") as output, (build / "replay-errors.log").open("x") as errors:
            replay = subprocess.run([str(executable), str(args.scenario.resolve())], cwd=repository,
                                    stdout=output, stderr=errors)
        replay.check_returncode()
        verify([json.loads(line) for line in trace.read_text().splitlines() if line.strip()])
        print("Instance registry real-service trajectory passed")
        (build / "acceptance.json").write_text(json.dumps({"status": "passed", "trace": str(trace), "source": identity}, indent=2) + "\n")


if __name__ == "__main__":
    main()
