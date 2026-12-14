"""Consistent custom-format dump and isolated restore under a held writer fence."""
import hashlib
import json
import shutil
import tempfile
from pathlib import Path
import subprocess

from .isolated import RESTORED, SOURCE, pg_environment


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def write_json(path, value):
    with path.open("x") as handle:
        json.dump(value, handle, indent=2, sort_keys=True, allow_nan=False)
        handle.write("\n")


def check_equal(expected, actual):
    if actual != expected:
        keys = sorted(key for key in expected.keys() | actual.keys()
                      if expected.get(key) != actual.get(key))
        raise RuntimeError(f"recovery mismatch: {', '.join(keys)}")


def backup(cluster, packet, read_facts, app):
    cut = cluster.require_drained(SOURCE)
    expected = read_facts(SOURCE)
    packet.mkdir(mode=0o700)  # a failed attempt is never reused
    archive = packet / "database.dump"
    subprocess.run([cluster.bin_dir / "pg_dump", *cluster.connection(SOURCE),
                    "--format=custom", "--file", archive],
                   check=True, timeout=180, env=pg_environment())
    subprocess.run([cluster.bin_dir / "pg_restore", "--list", archive], check=True,
                   timeout=30, stdout=subprocess.DEVNULL, env=pg_environment())
    check_equal(cut, cluster.require_drained(SOURCE))
    check_equal(expected, read_facts(SOURCE))
    manifest = {
        "format": "hiroute.isolated-pg-backup/v1", "database_cut": cut,
        "facts": expected, "archive_sha256": sha256(archive),
        "application": app,
    }
    write_json(packet / "manifest.json", manifest)
    return sha256(packet / "manifest.json")


def verify_packet(packet, manifest_hash, private_copy=None):
    # The operator pins this digest from the original cut outside the packet.
    # pg_restore executes SQL; an untrusted archive is never a recovery input.
    manifest = (packet / "manifest.json").read_bytes()
    if hashlib.sha256(manifest).hexdigest() != manifest_hash:
        raise ValueError("manifest checksum mismatch")
    value = json.loads(manifest)
    if value["format"] != "hiroute.isolated-pg-backup/v1":
        raise ValueError("unsupported recovery manifest")
    archive = packet / "database.dump"
    if private_copy is not None:
        # Restore from exactly the verified bytes even if the input path is replaced.
        with archive.open("rb") as source, private_copy.open("xb") as target:
            shutil.copyfileobj(source, target)
        archive = private_copy
    if value["archive_sha256"] != sha256(archive):
        raise ValueError("archive checksum mismatch")
    return value


def restore(cluster, packet, manifest_hash, read_facts):
    with tempfile.TemporaryDirectory(dir=cluster.root) as staging:
        path = Path(staging) / "verified.dump"
        manifest = verify_packet(packet, manifest_hash, path)
        cluster.create_database(RESTORED)
        target = cluster.require_drained(RESTORED)
        cut = manifest["database_cut"]
        identity = ("system_identifier", "database_oid")
        if all(target[key] == cut[key] for key in identity):
            raise RuntimeError("restore target is the backup source")
        subprocess.run([cluster.bin_dir / "pg_restore", *cluster.connection(RESTORED),
                        "--single-transaction", "--exit-on-error", path],
                       check=True, timeout=180, env=pg_environment())
    actual = read_facts(RESTORED)
    check_equal(manifest["facts"], actual)
    check_equal(target, cluster.require_drained(RESTORED))
    return actual
