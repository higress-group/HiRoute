"""Hash and verify management backup packets and pinned recovery facts."""
import hashlib
import json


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


def verify_packet(packet, manifest_hash):
    # The operator pins this digest from the original cut outside the packet.
    manifest = (packet / "manifest.json").read_bytes()
    if hashlib.sha256(manifest).hexdigest() != manifest_hash:
        raise ValueError("manifest checksum mismatch")
    value = json.loads(manifest)
    if value["format"] != "hiroute.isolated-pg-backup/v1":
        raise ValueError("unsupported recovery manifest")
    if value["archive_sha256"] != sha256(packet / "database.dump"):
        raise ValueError("archive checksum mismatch")
    return value
