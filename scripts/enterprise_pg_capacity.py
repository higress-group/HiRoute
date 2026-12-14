#!/usr/bin/env python3
"""Read-only disk evidence and deployment capacity gate for enterprise PostgreSQL."""

import argparse
import json
import os
from pathlib import Path
import re
import stat
import sys


VERSION = 1
FILESYSTEM_BYTES = ("pgdata_allocated_bytes", "wal_allocated_bytes", "available_bytes")
RESERVE_BYTES = ("data_growth_bytes", "wal_peak_bytes", "maintenance_bytes", "safety_bytes")
EXIT_CODES = {"pass": 0, "measured": 0, "blocked": 1, "unknown": 2, "invalid": 2}


class Invalid(ValueError):
    pass


class Unavailable(RuntimeError):
    pass


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise Invalid("duplicate_json_field")
        result[key] = value
    return result


def fields(value, allowed, name):
    if not isinstance(value, dict) or value.keys() - set(allowed):
        raise Invalid("invalid_" + name)
    return value


def byte_fields(value, names):
    result = {}
    for name in names:
        count = value.get(name)
        if count is not None and (type(count) is not int or not 0 <= count < 2**63):
            raise Invalid("invalid_" + name)
        result[name] = count
    return result


def flag(value, name):
    result = value.get(name)
    if result is not None and type(result) is not bool:
        raise Invalid("invalid_" + name)
    return result


def report(status, **data):
    return {"schema_version": VERSION, "status": status, **data}


def assess(data):
    sections = ("filesystem", "pvc", "quota", "postgres", "capture", "reserve")
    fields(data, ("schema_version", "mode", *sections), "evidence")
    version = data.get("schema_version")
    if type(version) is not int or version != VERSION:
        raise Invalid("unsupported_schema_version")
    mode = data.get("mode")
    if mode not in ("fresh", "existing"):
        raise Invalid("invalid_mode")

    def section(name, names, *extra):
        return fields(data.get(name, {}), (*names, *extra), name)

    fs = section("filesystem", FILESYSTEM_BYTES, "mount_writable")
    pvc_names = ("request_bytes", "bound_bytes")
    pvc = section("pvc", pvc_names, "ready", "allow_expansion")
    quota_names = ("limit_bytes", "used_bytes")
    quota = section("quota", quota_names, "kind")
    fs_usage = byte_fields(fs, FILESYSTEM_BYTES)
    writable = flag(fs, "mount_writable")
    pvc_sizes = byte_fields(pvc, pvc_names)
    ready = flag(pvc, "ready")
    expansion = flag(pvc, "allow_expansion")
    quota_sizes = byte_fields(quota, quota_names)
    quota_kind = quota.get("kind", "unknown")
    if quota_kind not in ("enforced", "none", "unknown"):
        raise Invalid("invalid_quota_kind")
    if quota_kind != "enforced" and any(value is not None for value in quota_sizes.values()):
        raise Invalid("quota_sizes_require_enforcement")
    reserve = byte_fields(section("reserve", RESERVE_BYTES), RESERVE_BYTES)
    pg_names = ("database_bytes", "indexes_bytes")
    capture_names = ("used_bytes", "limit_bytes")
    postgres = byte_fields(section("postgres", pg_names), pg_names)
    capture = byte_fields(section("capture", capture_names), capture_names)

    used, wal, fs_available = fs_usage.values()
    request, bound = pvc_sizes.values()
    quota_limit, quota_used = quota_sizes.values()
    growth, wal_peak, maintenance, safety = reserve.values()
    if wal is not None and used is not None and wal > used:
        raise Invalid("wal_exceeds_pgdata")
    if mode == "fresh" and any(size not in (None, 0) for size in (used, wal)):
        raise Invalid("fresh_directory_contains_pgdata")
    if mode == "existing" and used == 0:
        raise Invalid("existing_pgdata_is_empty")
    if wal_peak == 0 or (mode == "fresh" and growth == 0):
        raise Invalid("invalid_bootstrap_or_wal_reserve")
    if quota_used is not None and used is not None and quota_used < used:
        raise Invalid("quota_usage_below_pgdata")

    blocked = []
    unknown = []
    warnings = []
    required = {
        **fs_usage, "mount_writable": writable, "pvc_request_bytes": request,
        "pvc_bound_bytes": bound, "pvc_ready": ready, **reserve,
    }
    if quota_kind == "enforced":
        required.update(quota_limit_bytes=quota_limit, quota_used_bytes=quota_used)
    elif quota_kind == "unknown":
        unknown.append("quota_enforcement_unknown")
    unknown.extend(name + "_unknown" for name, value in required.items() if value is None)

    sizing_used, sizing_wal = (0, 0) if mode == "fresh" else (used, wal)
    wal_growth = None if sizing_wal is None or wal_peak is None else max(0, wal_peak - sizing_wal)
    extra = None
    if all(value is not None for value in (growth, wal_growth, maintenance, safety)):
        extra = growth + wal_growth + maintenance + safety
    minimum = None if sizing_used is None or extra is None else sizing_used + extra
    known_minimum = minimum if minimum is not None else sizing_used
    quota_available = None if quota_limit is None or quota_used is None else quota_limit - quota_used
    effective_available = fs_available if quota_kind == "none" else None
    if quota_available is not None and fs_available is not None:
        effective_available = max(0, min(fs_available, quota_available))

    if writable is False:
        blocked.append("filesystem_read_only")
    if fs_available is not None and (fs_available == 0 or (extra is not None and fs_available < extra)):
        blocked.append("filesystem_headroom_insufficient")
    if quota_available is not None and (quota_available <= 0 or (extra is not None and quota_available < extra)):
        blocked.append("quota_headroom_insufficient")

    if ready is False:
        blocked.append("pvc_not_ready")
    if request is not None and (request == 0 or (known_minimum is not None and request < known_minimum)):
        blocked.append("pvc_request_insufficient")
    if bound is not None and (bound == 0 or (known_minimum is not None and bound < known_minimum)):
        blocked.append("pvc_bound_capacity_insufficient")
    # A larger request alone does not prove that controller and filesystem resize have finished.
    if request is not None and bound is not None and bound < request:
        blocked.append("pvc_resize_or_binding_incomplete")

    pvc_action = None
    needs_capacity = "pvc_request_insufficient" in blocked or "pvc_bound_capacity_insufficient" in blocked
    if any(reason.startswith("pvc_") for reason in blocked):
        if mode == "fresh":
            pvc_action = "provision_and_measure"
        elif not needs_capacity:
            pvc_action = "verify_binding_or_resize"
        elif expansion is False:
            pvc_action = "plan_replacement_volume"
        elif expansion is None:
            unknown.append("storageclass_expansion_unknown")
            pvc_action = "verify_expansion_support"
        elif "pvc_request_insufficient" in blocked:
            pvc_action = "plan_expansion"
        else:
            pvc_action = "verify_binding_or_resize"

    if mode == "existing" and None in postgres.values():
        warnings.append("postgres_breakdown_incomplete")
    if None in capture.values():
        warnings.append("capture_breakdown_incomplete")
    elif capture["used_bytes"] >= capture["limit_bytes"] > 0:
        warnings.append("capture_limit_reached")

    return report(
        "blocked" if blocked else "unknown" if unknown else "pass",
        mode=mode, blockers=blocked, unknowns=unknown, warnings=warnings,
        filesystem={**fs_usage, "mount_writable": writable},
        pvc={**pvc_sizes, "ready": ready, "allow_expansion": expansion},
        quota={**quota_sizes, "kind": quota_kind},
        postgres=postgres, capture=capture, reserve=reserve,
        calculation={
            "additional_wal_bytes": wal_growth,
            "additional_required_bytes": extra,
            "minimum_pvc_bytes": minimum,
            "suggested_pvc_request_bytes": (
                None if minimum is None else max(minimum, request or 0, bound or 0)
            ),
            "quota_available_bytes": None if quota_available is None else max(0, quota_available),
            "effective_available_bytes": effective_available,
        },
        pvc_action=pvc_action,
    )


def mount_topology(root):
    """Check nested mounts, including same-device bind mounts invisible to st_dev."""
    root_bytes = os.fsencode(root)
    prefix = root_bytes.rstrip(b"/") + b"/"
    covering = []
    with open("/proc/self/mountinfo", "rb") as mounts:
        for line in mounts:
            mount_id, _, _, _, escaped, *_ = line.split()
            location = re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m[1], 8)]), escaped)
            if location.startswith(prefix) and location != root_bytes:
                raise Unavailable("nested_mount_in_pgdata")
            if root_bytes == location or root_bytes.startswith(location.rstrip(b"/") + b"/"):
                covering.append(mount_id)
    if not covering:
        raise Unavailable("mount_scope_unknown")
    return covering


def raise_walk_error(error):
    raise error


def allocated(root, device, root_blocks, mode):
    pgdata_blocks = root_blocks
    wal_blocks = 0
    linked_files = {}
    for path, dirs, files, fd in os.fwalk(root, onerror=raise_walk_error, follow_symlinks=False):
        if mode == "fresh" and (dirs or files):
            raise Unavailable("fresh_directory_not_empty")
        relative = Path(path).relative_to(root)
        if relative.parts and relative.parts[0] == "pg_tblspc" and (dirs or files):
            raise Unavailable("tablespaces_outside_pgdata_unsupported")
        for name in dirs + files:
            entry = os.stat(name, dir_fd=fd, follow_symlinks=False)
            if entry.st_dev != device or not (stat.S_ISREG(entry.st_mode) or stat.S_ISDIR(entry.st_mode)):
                raise Unavailable("unsupported_pgdata_entry")
            in_wal = (relative.parts or (name,))[0] == "pg_wal"
            if stat.S_ISREG(entry.st_mode) and entry.st_nlink > 1:
                if entry.st_ino in linked_files:
                    if linked_files[entry.st_ino] != in_wal:
                        raise Unavailable("hard_link_crosses_wal_boundary")
                    continue
                linked_files[entry.st_ino] = in_wal
            pgdata_blocks += entry.st_blocks
            if in_wal:
                wal_blocks += entry.st_blocks
    if mode == "fresh":
        return 0, 0
    return pgdata_blocks * 512, wal_blocks * 512


def measure(directory, mode):
    if sys.platform != "linux":
        raise Unavailable("linux_mount_evidence_required")
    root = directory.resolve(strict=True)
    start = root.stat()
    if not stat.S_ISDIR(start.st_mode):
        raise Unavailable("pgdata_directory_required")
    mounts = mount_topology(root)
    if mode == "existing":
        if not stat.S_ISREG((root / "PG_VERSION").lstat().st_mode):
            raise Unavailable("pg_version_file_required")
        if not stat.S_ISDIR((root / "pg_wal").lstat().st_mode):
            raise Unavailable("in_directory_pg_wal_required")
    used, wal = allocated(root, start.st_dev, start.st_blocks, mode)
    space = os.statvfs(root)
    end = root.stat()
    if (start.st_dev, start.st_ino) != (end.st_dev, end.st_ino) or mounts != mount_topology(root):
        raise Unavailable("pgdata_mount_changed")
    if space.f_frsize <= 0 or space.f_bavail < 0:
        raise Unavailable("filesystem_available_unknown")
    writable = not bool(space.f_flag & os.ST_RDONLY)
    if writable and not os.access(root, os.W_OK | os.X_OK):
        raise Unavailable("pgdata_write_access_unconfirmed")
    return {
        "pgdata_allocated_bytes": used,
        "wal_allocated_bytes": wal,
        "available_bytes": space.f_bavail * space.f_frsize,
        "mount_writable": writable,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    check = commands.add_parser("assess", help="evaluate versioned evidence without connecting to PG or Kubernetes")
    check.add_argument("evidence", help="evidence JSON file, or - for stdin")
    probe = commands.add_parser("measure", help="measure an explicitly selected local Linux PGDATA directory")
    probe.add_argument("--mode", required=True, choices=("fresh", "existing"))
    probe.add_argument("--directory", required=True, type=Path)
    args = parser.parse_args()

    if args.command == "measure":
        try:
            result = report("measured", mode=args.mode, filesystem=measure(args.directory, args.mode))
        except (OSError, RuntimeError) as error:
            # Never publish local paths or underlying exception text.
            if isinstance(error, Unavailable):
                reason = str(error)
            elif isinstance(error, PermissionError):
                reason = "filesystem_permission_denied"
            else:
                reason = "filesystem_measurement_failed"
            result = report("unknown", mode=args.mode, unknowns=[reason])
    else:
        try:
            if args.evidence == "-":
                evidence = json.load(sys.stdin, object_pairs_hook=unique_object)
            else:
                with open(args.evidence, encoding="utf-8") as source:
                    evidence = json.load(source, object_pairs_hook=unique_object)
            result = assess(evidence)
        except Invalid as error:
            result = report("invalid", errors=[str(error)])
        except PermissionError:
            result = report("unknown", unknowns=["evidence_permission_denied"])
        except OSError:
            result = report("unknown", unknowns=["evidence_unavailable"])
        except (ValueError, RecursionError):
            result = report("invalid", errors=["invalid_evidence_json"])
    print(json.dumps(result, sort_keys=True))
    return EXIT_CODES[result["status"]]


if __name__ == "__main__":
    sys.exit(main())
