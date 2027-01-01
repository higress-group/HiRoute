"""Fingerprint the retained management application console assets."""

import hashlib
from pathlib import Path

from .archive import sha256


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
