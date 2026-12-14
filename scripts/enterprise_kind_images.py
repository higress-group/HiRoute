#!/usr/bin/env python3
"""Build and preflight an exact-revision enterprise image pair for local kind."""
import argparse
import hashlib
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import tomllib
from urllib.parse import unquote, urlsplit


REPO = Path(__file__).resolve().parents[1]
RECIPE = Path("deploy/kubernetes/local-kind/images/Dockerfile")
DAEMON = "/usr/local/bin/hirouted"
LAUNCHER = "/usr/local/bin/hiroute-local-launch"
PLATFORMS = {"linux/amd64": "x86_64", "linux/arm64": "aarch64"}
BINARIES = {
    "management": ("hirouted", "hiroute", "hiroute-management-db"),
    "gateway": ("hirouted",),
}
SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"[0-9a-f]{64}")
IMAGE_ID = re.compile(r"sha256:[0-9a-f]{64}")
READ_BINARIES = """
expected_arch=$1
shift
test "$(id -u):$(id -g)" = 10001:10001
test "$(uname -m)" = "$expected_arch"
test "$HOME" = /home/hiroute
test -x /bin/sleep
command -v curl >/dev/null
cd /usr/local/bin
sha256sum --check --strict /usr/local/share/hiroute/binaries.sha256 >/dev/null
for binary do
    test -x "$binary"
    dependencies=$(ldd "./$binary" 2>&1)
    case "$dependencies" in *"not found"*) exit 1 ;; esac
done
sha256sum "$@"
"""
READ_CONSOLE = """
test ! -L /opt/hiroute/console
cd /opt/hiroute/console
test -s index.html
unsupported=$(find . ! -type f ! -type d -print -quit)
test -z "$unsupported"
sha256sum --check --strict /usr/local/share/hiroute/console.sha256 >/dev/null
find . -type f -exec sha256sum {} +
"""


def require(condition, message):
    if not condition:
        raise ValueError(message)


def docker_run(image_id, platform, step, args, *, entrypoint=None, trace=False, raw=False):
    command = [
        "docker", "run", "--rm", "--init=false", "--platform", platform, "--user", "10001:10001",
        "--read-only", "--network", "none", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--env", "LC_ALL=C",
    ]
    if entrypoint:
        command += ["--entrypoint", entrypoint]
    if trace:
        command += ["--env", "LD_DEBUG=files"]
    result = subprocess.run([*command, image_id, *args], capture_output=True,
                            encoding=None if raw else "utf-8")
    # A supplied launcher can print local configuration. Keep its output out of the handoff.
    require(result.returncode == 0, f"{step}: isolated image check failed (exit {result.returncode})")
    return result


class ConsoleReferences(HTMLParser):
    def __init__(self):
        super().__init__()
        self.paths = set()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        rel = (attrs.get("rel") or "").lower().split()
        if tag == "base" and "href" in attrs:
            raise ValueError("Console index must use paths relative to the serving root")
        if tag == "script":
            url = attrs.get("src")
        elif tag == "link" and (
            {"stylesheet", "modulepreload"}.intersection(rel)
            or ("preload" in rel and attrs.get("as") in ("script", "style"))
        ):
            url = attrs.get("href")
            require(url, "Console resource link lacks href")
        else:
            return
        if url is None:
            return
        parts = urlsplit(url)
        path = unquote(parts.path).removeprefix("/")
        while path.startswith("./"):
            path = path[2:]
        require(
            not (parts.scheme or parts.netloc) and path and all(
                re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9_.-]*", component)
                for component in path.split("/")
            ),
            "Console index references a nonlocal or unsupported asset path",
        )
        self.paths.add(path)


def verify_console(index, digests):
    require(
        "index.html" in digests
        and hashlib.sha256(index).hexdigest() == digests["index.html"],
        "Console index differs from the readable file inventory",
    )
    references = ConsoleReferences()
    references.feed(index.decode("utf-8"))
    references.close()
    require(
        any(path.endswith(".js") for path in references.paths),
        "Console index lacks a JavaScript entry asset",
    )
    require(references.paths <= digests.keys(), "Console index references a missing asset")


def read_digests(output):
    digests = {}
    for line in output.splitlines():
        digest, sep, name = line.partition("  ")
        name = name.removeprefix("./")
        require(sep and DIGEST.fullmatch(digest) and name and name not in digests,
                "Invalid image file digest inventory")
        digests[name] = digest
    return digests


def inspect_image(reference):
    data = subprocess.check_output(["docker", "image", "inspect", reference], text=True)
    return json.loads(data)[0]


def verify_entrypoint(image_id, platform, *, entrypoint=None):
    result = docker_run(image_id, platform, "Gateway entrypoint", ["--help"],
                        entrypoint=entrypoint, trace=True)
    # The Debian glibc loader reports the PID before handing control to the program.
    # Help alone could succeed with a shell still acting as PID 1.
    exec_line = rf"^[ \t]*1:[ \t]+transferring control: {re.escape(DAEMON)}[ \t]*$"
    require(
        re.search(exec_line, result.stderr, re.MULTILINE)
        and "HiRoute standalone gateway listener" in result.stdout,
        "Gateway entrypoint did not exec the expected hirouted as PID 1",
    )


def verify_version(identity, component, revision, platform):
    require(
        (identity.get("component"), identity.get("source_revision"),
         identity.get("os"), identity.get("arch"))
        == (component, revision, "linux", PLATFORMS[platform]),
        f"{component} compiled identity does not match the requested revision and platform",
    )


def preflight_role(role, image, image_id, revision, platform, launcher_digest=None):
    require(IMAGE_ID.fullmatch(image_id), f"{role}: invalid image ID")
    entrypoint = LAUNCHER if role == "gateway" and launcher_digest else DAEMON
    info = inspect_image(image_id)
    config = info["Config"]
    labels = config.get("Labels") or {}
    require(
        info["Id"] == image_id and f'{info["Os"]}/{info["Architecture"]}' == platform
        and labels.get("org.opencontainers.image.revision") == revision
        and config.get("Entrypoint") == [entrypoint] and config.get("User") == "10001:10001"
        and not config.get("Volumes"),
        f"{role}: image ID, revision, platform, entrypoint, user or volumes differ",
    )
    output = docker_run(
        image_id, platform, f"{role} binary access",
        ["-ec", READ_BINARIES, "sh", PLATFORMS[platform], *BINARIES[role]], entrypoint="/bin/sh",
    )
    digests = read_digests(output.stdout)
    require(digests.keys() == set(BINARIES[role]), f"{role}: incomplete binary digest inventory")
    record = dict(image=image, id=image_id, commit=revision, arch=platform,
                  binary_sha256=digests["hirouted"], binaries=digests, entrypoint=entrypoint)
    if role == "management":
        require(labels.get("org.hiroute.console.revision") == revision, "Console revision differs")
        daemon = docker_run(image_id, platform, "daemon version", ["--version"])
        verify_version(json.loads(daemon.stdout), "daemon", revision, platform)
        cli = docker_run(image_id, platform, "CLI version", ["version", "--output", "json"],
                         entrypoint="/usr/local/bin/hiroute")
        verify_version(json.loads(cli.stdout)["data"], "cli", revision, platform)
        docker_run(image_id, platform, "database tool help", ["--help"],
                   entrypoint="/usr/local/bin/hiroute-management-db")
        console = docker_run(image_id, platform, "Console file access", ["-ec", READ_CONSOLE],
                             entrypoint="/bin/sh")
        index = docker_run(image_id, platform, "Console index access",
                           ["/opt/hiroute/console/index.html"], entrypoint="/bin/cat", raw=True)
        record["console_sha256"] = read_digests(console.stdout)
        verify_console(index.stdout, record["console_sha256"])
    else:
        if launcher_digest:
            launcher = docker_run(image_id, platform, "Gateway launcher digest", [LAUNCHER],
                                  entrypoint="/usr/bin/sha256sum")
            require(read_digests(launcher.stdout) == {LAUNCHER: launcher_digest},
                    "Gateway launcher differs from the approved input")
            record["launcher_sha256"] = launcher_digest
        verify_entrypoint(image_id, platform)
        if launcher_digest:
            verify_entrypoint(image_id, platform, entrypoint=DAEMON)
    return record


def stage_source(revision, context):
    resolved = subprocess.check_output(
        ["git", "--no-replace-objects", "rev-parse", "--verify", f"{revision}^{{commit}}"],
        cwd=REPO, text=True,
    ).strip()
    require(resolved == revision, "--revision must identify a complete commit")
    with tempfile.TemporaryFile() as archive:
        subprocess.run(["git", "--no-replace-objects", "archive", "--format=tar", revision],
                       cwd=REPO, stdout=archive, check=True)
        archive.seek(0)
        with tarfile.open(fileobj=archive) as source:
            source.extractall(context / "source", filter="data")
    return tomllib.loads((context / "source/rust-toolchain.toml").read_text())["toolchain"]["channel"]


def build_images(revision, platform, launcher):
    with tempfile.TemporaryDirectory(prefix="hiroute-kind-images-") as temporary:
        context = Path(temporary) / "context"
        context.mkdir()
        rust_version = stage_source(revision, context)
        require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", rust_version),
                "The candidate requires a pinned Rust release")
        launcher_digest = None
        if launcher:
            require(launcher.is_file(), "Gateway launcher must be an approved regular file")
            code = launcher.read_bytes()
            require(code, "Gateway launcher is empty")
            (context / "hiroute-local-launch").write_bytes(code)
            launcher_digest = hashlib.sha256(code).hexdigest()

        records = {}
        for role in BINARIES:
            wrapped = role == "gateway" and launcher_digest is not None
            iidfile = Path(temporary) / f"{role}.iid"
            subprocess.run([
                "docker", "buildx", "build", "--load", "--platform", platform, "--target",
                "gateway-wrapped" if wrapped else role, "--iidfile", str(iidfile),
                "--build-arg", f"RUST_VERSION={rust_version}",
                "--build-arg", f"SOURCE_SHA={revision}",
                "--file", str(context / "source" / RECIPE), str(context),
            ], check=True)
            image_id = iidfile.read_text().strip()
            require(IMAGE_ID.fullmatch(image_id), f"{role}: build did not return an image ID")
            # Include the content ID to avoid aliasing different builds of the same commit.
            arch = platform.split("/")[1]
            image = f"hiroute/{role}:{revision}-{arch}-{image_id.removeprefix('sha256:')}"
            records[role] = preflight_role(role, image, image_id, revision, platform,
                                           launcher_digest if wrapped else None)

        verify_pair(records)
        for record in records.values():
            subprocess.run(["docker", "image", "tag", record["id"], record["image"]], check=True)
        verify_tags(records)
        return records


def verify_pair(records):
    management, gateway = records["management"], records["gateway"]
    require(
        management["id"] != gateway["id"]
        and management["binary_sha256"] != gateway["binary_sha256"],
        "Management and Gateway must contain distinct hirouted binaries",
    )


def verify_tags(records):
    for record in records.values():
        require(inspect_image(record["image"])["Id"] == record["id"],
                "A delivery tag does not resolve to its checked image ID")


def verify_receipt(records, revision, platform):
    require(isinstance(records, dict) and records.keys() == BINARIES.keys(),
            "images.json must contain management and gateway records")
    for role, record in records.items():
        require(
            record["commit"] == revision and record["arch"] in PLATFORMS
            and (platform is None or record["arch"] == platform)
            and record["arch"] == records["management"]["arch"],
            f"{role}: receipt revision or platform differs",
        )
        launcher_digest = record.get("launcher_sha256")
        require(
            launcher_digest is None or (role == "gateway" and DIGEST.fullmatch(launcher_digest)),
            f"{role}: invalid launcher digest",
        )
        actual = preflight_role(role, record["image"], record["id"], revision, record["arch"],
                                launcher_digest)
        require(actual == record, f"{role}: checked image files or identity differ from images.json")
    verify_pair(records)
    verify_tags(records)


def write_receipt(path, records):
    # Publish the pair only after both checks pass. Never overwrite another build's receipt.
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, encoding="utf-8") as temporary:
        json.dump(records, temporary, indent=2, sort_keys=True)
        temporary.write("\n")
        temporary.flush()
        os.link(temporary.name, path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", required=True, help="complete Git commit SHA")
    parser.add_argument("--output-dir", type=Path, required=True, help="directory for images.json")
    parser.add_argument("--platform", choices=PLATFORMS, help="target platform (build default: linux/arm64)")
    parser.add_argument("--gateway-launcher", type=Path, help="approved existing launcher code to preserve")
    parser.add_argument("--preflight-only", action="store_true", help="recheck a saved images.json")
    args = parser.parse_args()
    if not SHA.fullmatch(args.revision):
        parser.error("--revision requires a complete lowercase 40-digit Git SHA")
    if args.preflight_only and args.gateway_launcher:
        parser.error("--gateway-launcher is a build input")
    receipt = args.output_dir / "images.json"
    try:
        if args.preflight_only:
            verify_receipt(json.loads(receipt.read_text()), args.revision, args.platform)
        else:
            args.output_dir.mkdir(parents=True, exist_ok=True)
            require(not os.path.lexists(receipt), "images.json already exists")
            records = build_images(args.revision, args.platform or "linux/arm64", args.gateway_launcher)
            write_receipt(receipt, records)
        print(f"Verified management and Gateway images for {args.revision}.")
        return 0
    except (OSError, ValueError, KeyError, TypeError, AttributeError, IndexError,
            subprocess.CalledProcessError, tarfile.TarError) as error:
        parser.exit(1, f"Image preparation failed: {error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
