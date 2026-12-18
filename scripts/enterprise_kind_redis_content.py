#!/usr/bin/env python3
"""Fenced AgentHistory encryption cutover for the existing local kind Gateway."""

import argparse
from collections import Counter
from copy import deepcopy
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import urlsplit

from management_pg_recovery.redis_transport import private_bytes


SCRIPTS = Path(__file__).resolve().parent
PROFILE = SCRIPTS.parent / "deploy/kubernetes/local-kind/wal-registration.json"
STATEFULSET = "hiroute-gateway"
PODS = tuple(f"{STATEFULSET}-{ordinal}" for ordinal in range(2))
FLAG = "--redis-content-key-file"
VOLUME = "redis-content-key"
SECRET = "hiroute-redis-content-key"
DIRECTORY = "/var/run/hiroute/redis-content"
KEY_FILE = f"{DIRECTORY}/content.key"
MARKER = "hiroute.io/local-kind-redis-content"
MOUNT = {"name": VOLUME, "mountPath": DIRECTORY, "readOnly": True}
PROJECTION = {
    "name": VOLUME,
    "secret": {
        "secretName": SECRET,
        "defaultMode": 0o440,
        "items": [{"key": "content.key", "path": "content.key"}],
    },
}
TARGET_FLAGS = ("--redis-url", "--redis-prefix", "--sync-workspace")
WRAPPER = "/usr/local/bin/hiroute-local-launch"
SHA256 = re.compile(r"[0-9a-f]{64}")
IMAGE_ID = re.compile(r"(?:[A-Za-z0-9+.-]+://)?(?:[^\s@]+@)?sha256:[0-9a-f]{64}")
VARIABLE = re.compile(r"\$\(([A-Za-z_][A-Za-z0-9_]*)\)")
CELL = re.compile(r"[0-9a-f]{64}:[A-Za-z0-9_-]{1,256}:ah:[0-9a-f]{64}(?::(prepared|gap))?")
UID = re.compile(r"[A-Za-z0-9-]{1,80}")

# Return only an argv digest. Never copy cmdline, environ or key bytes out of the Pod.
PID1_PROBE = r"""
exe=$(readlink /proc/1/exe)
case "$exe" in
    /*/hirouted|/hirouted) ;;
    *) exit 1 ;;
esac
test -z "$2" || test "$exe" = "$2" || exit 1
awk -v uid="$1" '$1 == "Uid:" { ok = ($2 == uid && $3 == uid && $4 == uid && $5 == uid) }
                 END { exit !ok }' /proc/1/status
if [ -n "$3" ]; then
    test "$(id -u)" = "$1" && test -f "$3" && test -r "$3" || exit 1
fi
sha256sum </proc/1/cmdline
"""


class Refused(RuntimeError):
    pass


def require(condition, reason):
    if not condition:
        raise Refused(reason)


def unique_object(fields):
    result = {}
    for key, value in fields:
        require(key not in result, "JSON contains duplicate fields")
        result[key] = value
    return result


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def digest(value):
    return hashlib.sha256(canonical(value).encode()).hexdigest()


class Kubectl:
    def __init__(self, profile):
        self.target = ["kubectl", "--context", profile["context"], "--namespace", profile["namespace"]]

    def run(self, *arguments, payload=None):
        try:
            result = subprocess.run(
                [*self.target, *arguments], input=payload, capture_output=True,
                timeout=45, check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise Refused("Kubernetes operation unavailable or outcome unknown; reread state") from error
        require(result.returncode == 0, "Kubernetes operation rejected; reread state and check access")
        return result.stdout

    def get(self, *resource):
        return json.loads(self.run("get", *resource, "-o", "json"), object_pairs_hook=unique_object)

    def exec(self, pod, *command):
        return self.run("exec", pod, "-c", "gateway", "--", *command)

    def secret_uid(self):
        # Select only metadata and the immutability bit for the subprocess reply.
        result = self.run(
            "get", "secret", SECRET, "-o", r'jsonpath={.metadata.uid}{" "}{.immutable}',
        ).decode().split()
        require(len(result) == 2 and UID.fullmatch(result[0]) and result[1] == "true",
                "install the dedicated immutable content Secret before enabling")
        return result[0]

    def patch(self, operations):
        self.run("patch", "statefulset", STATEFULSET, "--type=json",
                 "--patch-file=/dev/stdin", payload=canonical(operations).encode())


def identity(resource):
    value = resource["metadata"]["uid"]
    require(isinstance(value, str) and UID.fullmatch(value), "Kubernetes object UID is missing or invalid")
    return value


def named(items, name):
    return [(i, item) for i, item in enumerate(items) if item.get("name") == name]


def one(items, name):
    matches = named(items, name)
    require(len(matches) == 1, f"expected exactly one {name} entry")
    return matches[0]


def flag(args, name, required=True):
    matches = []
    for i, arg in enumerate(args):
        if arg == name:
            require(i + 1 < len(args) and not args[i + 1].startswith("--"), "loader argument is incomplete")
            matches.append((i, 2, args[i + 1]))
        elif arg.startswith(name + "="):
            matches.append((i, 1, arg.split("=", 1)[1]))
    require(len(matches) <= 1 and (matches or not required), "loader argument is absent or ambiguous")
    return matches[0] if matches else None


def gateway(spec):
    index, container = one(spec["containers"], "gateway")
    require(not any(spec.get(field) for field in ("schedulingGates", "hostPID", "shareProcessNamespace")),
            "finish the permissions transition and require a container-local PID 1")
    command = container.get("command", [])
    require(not command or (len(command) == 1 and "$" not in command[0]
                            and command[0].split("/")[-1] == "hirouted"),
            "expected a direct hirouted command or the reviewed image entrypoint")
    args = container["args"]
    for i, arg in enumerate(args):
        require(arg != "--" and "\0" not in arg and "$" not in VARIABLE.sub("", arg),
                "Gateway args use an unsupported flag or expansion")
        if "$(" in arg:
            option = arg if arg.startswith("--") else (args[i - 1] if i else "")
            require(option.startswith("--") and "$" not in option.split("=", 1)[0]
                    and (("=" in option) == arg.startswith("--")),
                    "Gateway flag names must be literal")
    require(flag(args, "--role")[2] == "gateway"
            and flag(args, "--wal-directory")[2] == "/var/lib/hiroute/wal/records",
            "Gateway role or WAL directory differs from the local profile")
    _, mount = one(container["volumeMounts"], "wal")
    require(mount.get("mountPath") == "/var/lib/hiroute/wal"
            and not any(mount.get(key) for key in ("readOnly", "subPath", "subPathExpr")),
            "expected the original whole WAL mount")
    return index, container


def projection_mode(spec, container):
    path = flag(container["args"], FLAG, required=False)
    mounts = [m for m in container["volumeMounts"]
              if m["name"] == VOLUME or m["mountPath"] == DIRECTORY
              or m["mountPath"].startswith(DIRECTORY + "/")]
    volumes = [value for _, value in named(spec.get("volumes", []), VOLUME)]
    others = [c for c in spec["containers"] if c["name"] != "gateway"]
    others += spec.get("initContainers", []) + spec.get("ephemeralContainers", [])
    require(not any(m["name"] == VOLUME for c in others for m in c.get("volumeMounts", [])),
            "another container uses the dedicated content volume")
    if path is None and not mounts and not volumes:
        return "plain"
    require(path is not None and path[2] == KEY_FILE and mounts == [MOUNT]
            and volumes == [PROJECTION], "content-key flag or projection conflicts with the local profile")
    return "encrypted"


def attest_nonroot(spec, container):
    pod = spec.get("securityContext", {})
    local = container.get("securityContext", {})
    uid = local.get("runAsUser", pod.get("runAsUser"))
    gid = pod.get("fsGroup")
    require(type(uid) is int and uid > 0 and local.get("runAsNonRoot", pod.get("runAsNonRoot")) is True
            and type(gid) is int and gid > 0,
            "Gateway requires its existing non-root UID and Pod fsGroup for the 0440 mount")
    return uid


def expand(kube, raw, container, fields=None):
    def substitute(match):
        _, env = one(container.get("env", []), match[1])
        if "value" in env:
            value = env["value"]
        else:
            source = env.get("valueFrom", {})
            if fields is not None and "fieldRef" in source:
                value = fields[source["fieldRef"]["fieldPath"]]
            else:
                ref = source.get("configMapKeyRef")
                require(ref and not ref.get("optional"),
                        "Gateway args require literal, Downward API or required ConfigMap values")
                value = kube.get("configmap", ref["name"])["data"][ref["key"]]
        require(isinstance(value, str) and "$" not in value and "\0" not in value
                and not value.startswith("--"), "unsupported Gateway argument substitution")
        return value

    return VARIABLE.sub(substitute, raw)


def literal_target(kube, container):
    values = [expand(kube, flag(container["args"], option)[2], container) for option in TARGET_FLAGS]
    for raw in values:
        require(raw and not any(c.isspace() for c in raw),
                "Redis target is absent or uses unsupported syntax")
    return tuple(values)


def plain_spec(spec, mode):
    result = deepcopy(spec)
    _, container = one(result["containers"], "gateway")
    if mode == "encrypted":
        start, width, _ = flag(container["args"], FLAG)
        del container["args"][start:start + width]
        container["volumeMounts"].remove(MOUNT)
        result["volumes"].remove(PROJECTION)
    if not result.get("volumes"):
        result.pop("volumes", None)
    return result


def pod_launch(spec):
    # Exclude API/scheduler additions unrelated to launch. The generated WAL volume
    # is compared separately with the Pod's ordinal and its original Bound claim.
    return {
        "containers": spec["containers"],
        "initContainers": spec.get("initContainers", []),
        "ephemeralContainers": spec.get("ephemeralContainers", []),
        "volumes": [vol for vol in spec.get("volumes", []) if vol["name"] != "wal"],
        "securityContext": spec.get("securityContext", {}),
        "serviceAccountName": spec.get("serviceAccountName", "default"),
    }


def reviewed_launch(review, sts, template_sha256, target, container, stage):
    command = container.get("command")
    if review is None:
        require(command and stage != "enable",
                "supply the reviewed permissions, image and original Redis baseline")
        return None
    require(review.keys() == {"controller_uid", "template_sha256", "target_sha256", "launch"}
            and review["controller_uid"] == identity(sts)
            and review["template_sha256"] == template_sha256
            and review["target_sha256"] == digest(target),
            "post-permissions template or original Redis binding differs from the reviewed baseline")
    launch = review["launch"]
    require(launch.keys() == {"image", "image_id", "entrypoint", "executable", "argv0", "tier2_args"}
            and launch["image"] == container["image"] and IMAGE_ID.fullmatch(launch["image_id"])
            and re.fullmatch(r"/(?:[^\s/]+/)*hirouted", launch["executable"])
            and launch["argv0"] in (launch["executable"], "hirouted")
            and launch["entrypoint"] == (command or [WRAPPER]),
            "Gateway image or entrypoint differs from the reviewed launch")
    extra = launch["tier2_args"]
    if command:
        require(not extra and launch["argv0"] == command[0],
                "direct hirouted must use its explicit command and args")
    else:
        require(isinstance(extra, list) and all(isinstance(arg, str) and "$" not in arg and "\0" not in arg
                                               for arg in extra)
                and all(re.fullmatch(r"--tier2-(?:managed-content|content-directory|timeout-ms)(?:=.*)?",
                                     arg) for arg in extra if arg.startswith("--"))
                and all(arg.startswith("--") or (i > 0 and extra[i - 1] in
                        ("--tier2-content-directory", "--tier2-timeout-ms"))
                        for i, arg in enumerate(extra)),
                "only reviewed managed Tier 2 arguments may be injected by the entrypoint")
    return launch


def attest_pid1(kube, pod, container, uid, launch, target, encrypted):
    meta = pod["metadata"]
    fields = {"metadata.name": meta["name"], "metadata.uid": identity(pod),
              "metadata.namespace": meta["namespace"],
              "spec.serviceAccountName": pod["spec"].get("serviceAccountName", "default")}
    args = [expand(kube, arg, container, fields) for arg in container["args"]]
    identity_flags = {"--pod-name": "metadata.name", "--pod-uid": "metadata.uid",
                      "--pod-namespace": "metadata.namespace", "--service-account": "spec.serviceAccountName"}
    require(tuple(flag(args, option)[2] for option in TARGET_FLAGS) == target
            and all(flag(args, option)[2] == fields[field] for option, field in identity_flags.items()),
            "Gateway arguments do not bind the expected Redis target and Pod identity")
    command = container.get("command")
    argv0 = launch["argv0"] if launch else command[0]
    executable = launch["executable"] if launch else (argv0 if argv0.startswith("/") else "")
    extra = launch["tier2_args"] if launch else []
    if not command:
        effective = args + extra
        require(effective.count("--tier2-managed-content") == 1
                and not any(arg.startswith("--tier2-managed-content=") for arg in effective)
                and not any(arg == "--tier2-capture-content" or arg.startswith("--tier2-capture-content=")
                            for arg in effective)
                and flag(effective, "--tier2-content-directory")[2].startswith("/")
                and re.fullmatch(r"[1-9][0-9]*", flag(effective, "--tier2-timeout-ms")[2]),
                "reviewed wrapper must retain the effective managed Tier 2 options")
    expected = {hashlib.sha256("\0".join([argv0, *variant, ""]).encode()).hexdigest()
                for variant in (extra + args, args + extra)}
    try:
        output = kube.exec(meta["name"], "sh", "-ec", PID1_PROBE, "sh", str(uid),
                           executable, KEY_FILE if encrypted else "")
    except Refused as error:
        raise Refused("Gateway PID 1 executable, non-root UID or content-key access could not be verified") from error
    require(output.decode().strip() in {value + "  -" for value in expected},
            "Gateway PID 1 arguments differ from the reviewed template and launch")


def redis_address(endpoint, prefix):
    uri = urlsplit(endpoint)
    require(uri.scheme == "rediss" and uri.hostname and uri.username is None
            and uri.password is None and not any(c in endpoint for c in "?#")
            and uri.port != 0 and re.fullmatch(r"/(?:[0-9]+)?|", uri.path)
            and prefix.endswith(":") and not any(c in prefix for c in "*?[]\\")
            and all(32 < ord(c) < 127 for c in prefix), "invalid TLS Redis endpoint or literal prefix")
    return uri.hostname, uri.port or 6379, int(uri.path.lstrip("/") or "0")


def redis_client(access, endpoint, prefix):
    host, port, database = redis_address(endpoint, prefix)
    require(access["endpoint"] == endpoint and access["prefix"] == prefix,
            "operator Redis target differs from the Gateway Redis endpoint or prefix")
    # The fixture client already checks the TLS server name and uses RESP bulk
    # framing. Reuse it for this local-kind read-only operation.
    spec = importlib.util.spec_from_file_location("hiroute_local_redis_transport", SCRIPTS / "redis-fixture.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    password = private_bytes(access["password_file"]).decode()
    password = password[:-2] if password.endswith("\r\n") else password.removesuffix("\n")
    require(password and not any(c in password for c in "\r\n\0") and access["username"],
            "operator Redis authentication file is invalid")
    client = module.Client({
        "host": access.get("connect_host", host),
        "port": access.get("connect_port", port),
        "tls": {"server_name": host, "ca_file": access["ca_file"]},
    })
    try:
        require(client.command("AUTH", access["username"], password) == "OK",
                "operator Redis authentication failed")
        if database:
            require(client.command("SELECT", database) == "OK", "cannot select the Gateway Redis database")
        role = client.command("ROLE")
        require(isinstance(role, list) and role and role[0] == "master",
                "Redis inventory requires the writable primary")
    except BaseException:
        client.close()
        raise
    return client


def inventory(redis, prefix):
    root = prefix + "session:"
    cursor = "0"
    keys = set()
    for _ in range(10_000):
        page = redis.command("SCAN", cursor, "MATCH", root + "*:ah:*", "COUNT", 512)
        require(isinstance(page, list) and len(page) == 2, "Redis returned an invalid SCAN page")
        cursor, batch = page
        require(isinstance(cursor, str) and re.fullmatch(r"[0-9]+", cursor) and isinstance(batch, list)
                and all(isinstance(k, str) and k.startswith(root) for k in batch),
                "Redis returned an invalid SCAN cursor or scope")
        keys.update(batch)
        require(len(keys) <= 100_000, "Redis inventory exceeded its bound; preserve the existing mode")
        if cursor == "0":
            break
    else:
        raise Refused("Redis inventory did not finish; preserve the existing mode")

    counts = Counter(main=0, prepared=0, gap=0, unexpected=0, no_expiry=0, max_ttl_ms=0)
    for key in keys:
        cell = CELL.fullmatch(key[len(root):])
        if cell is None:
            counts["unexpected"] += 1
            continue
        ttl = redis.command("PTTL", key)
        require(type(ttl) is int and ttl >= -2, "Redis returned an invalid expiry")
        if ttl == -2:
            continue
        kind = cell.group(1) or "main"
        counts[kind] += 1
        if kind != "gap":
            counts["no_expiry"] += int(ttl == -1)
            counts["max_ttl_ms"] = max(counts["max_ttl_ms"], ttl)
    return dict(counts)


def ready(pod):
    return (not pod["metadata"].get("deletionTimestamp")
            and any(c["type"] == "Ready" and c["status"] == "True"
                    for c in pod.get("status", {}).get("conditions", [])))


def process(pod):
    statuses = named(pod.get("status", {}).get("containerStatuses", []), "gateway")
    require(len(statuses) <= 1, "Gateway container status is ambiguous")
    status = statuses[0][1] if statuses else {}
    if ready(pod):
        require(status.get("ready") is True and status.get("state", {}).get("running", {}).get("startedAt")
                and pod["spec"].get("nodeName") and status.get("containerID")
                and type(status.get("restartCount")) is int
                and status["restartCount"] >= 0 and IMAGE_ID.fullmatch(status.get("imageID") or ""),
                "Ready Gateway lacks its process identity")
    return {
        "uid": identity(pod),
        "container_id": status.get("containerID"),
        "image_id": status.get("imageID"),
        "restart_count": status.get("restartCount"),
        "state": status.get("state"),
        "ready": ready(pod),
        "deleting": bool(pod["metadata"].get("deletionTimestamp")),
        "spec": digest(pod["spec"]),
    }


def read_workload(kube):
    sts = kube.get("statefulset", STATEFULSET)
    controller = identity(sts)
    spec = sts["spec"]
    retention = spec.get("persistentVolumeClaimRetentionPolicy", {})
    require(not sts["metadata"].get("deletionTimestamp") and spec["replicas"] == 2
            and spec.get("ordinals", {}).get("start", 0) == 0
            and spec["updateStrategy"]["type"] == "OnDelete"
            and all(retention.get(key, "Retain") == "Retain" for key in ("whenScaled", "whenDeleted")),
            "requires the existing two-ordinal OnDelete StatefulSet and retained claims")
    one([v["metadata"] for v in spec["volumeClaimTemplates"]], "wal")
    all_pods = kube.get("pods")["items"]
    pods = {}
    for pod in all_pods:
        name = pod["metadata"]["name"]
        owners = pod["metadata"].get("ownerReferences", [])
        owned = any(ref.get("controller") is True and ref.get("kind") == "StatefulSet"
                    and ref.get("name") == STATEFULSET and ref.get("uid") == controller for ref in owners)
        if name in PODS or owned:
            require(owned and name in PODS and name not in pods,
                    "a Gateway Pod or controller has unexpected ownership")
            pods[name] = pod

    claims = {}
    for name in PODS:
        claim_name = f"wal-{name}"
        claim = kube.get("pvc", claim_name)
        require(claim["status"]["phase"] == "Bound" and not claim["metadata"].get("deletionTimestamp"),
                "both original WAL claims must remain Bound")
        claims[name] = identity(claim)
        for other in all_pods:
            if other.get("status", {}).get("phase") in ("Failed", "Succeeded"):
                continue
            attached = [v for v in other["spec"].get("volumes", [])
                        if v.get("persistentVolumeClaim", {}).get("claimName") == claim_name]
            if attached or other["metadata"]["name"] == name:
                require(other["metadata"]["name"] == name and len(attached) == 1
                        and attached[0]["name"] == "wal" and not attached[0]["persistentVolumeClaim"].get("readOnly"),
                        "a live Pod has an unexpected WAL attachment")
    require(len(set(claims.values())) == 2, "the Gateway ordinals must have separate WAL claims")
    return sts, pods, claims


def recorded_cutover(sts, mode, claims, target, template_sha256, review):
    raw = sts["metadata"].get("annotations", {}).get(MARKER)
    if raw is None:
        require(mode == "plain", "encrypted template is outside this cutover; retain its key")
        return None
    marker = json.loads(raw, object_pairs_hook=unique_object)
    require(isinstance(marker, dict) and marker.keys() ==
            {"phase", "secret_uid", "claims", "target", "template", "review"}
            and marker["phase"] in ("pending", "active") and mode == "encrypted"
            and UID.fullmatch(marker["secret_uid"]) and marker["claims"] == claims
            and marker["target"] == digest(target) and marker["template"] == template_sha256
            and review is not None and marker["review"] == digest(review),
            "cutover marker, Redis binding, reviewed template or original WAL claim identities differ")
    return marker


def add_items(path, present, values):
    if present:
        return [{"op": "add", "path": path + "/-", "value": value} for value in values]
    return [{"op": "add", "path": path, "value": values}]


def patch_for(stage, sts, index, container, marker):
    pod_path = "/spec/template/spec"
    container_path = f"{pod_path}/containers/{index}"
    annotations = sts["metadata"].get("annotations")
    marker_path = "/metadata/annotations/" + MARKER.replace("/", "~1")
    patch = [{"op": "test", "path": f"/metadata/{key}", "value": sts["metadata"][key]}
             for key in ("uid", "resourceVersion")]
    if stage == "enable":
        patch += add_items(container_path + "/args", True, [FLAG, KEY_FILE])
        patch += add_items(container_path + "/volumeMounts", True, [MOUNT])
        patch += add_items(pod_path + "/volumes", "volumes" in sts["spec"]["template"]["spec"], [PROJECTION])
        if annotations is None:
            patch.append({"op": "add", "path": "/metadata/annotations", "value": {MARKER: canonical(marker)}})
        else:
            patch.append({"op": "add", "path": marker_path, "value": canonical(marker)})
    elif stage == "rollback":
        start, width, _ = flag(container["args"], FLAG)
        mount_index, _ = one(container["volumeMounts"], VOLUME)
        volume_index, _ = one(sts["spec"]["template"]["spec"]["volumes"], VOLUME)
        patch += [{"op": "remove", "path": f"{container_path}/args/{i}"}
                  for i in reversed(range(start, start + width))]
        patch += [{"op": "remove", "path": path} for path in
                  (f"{container_path}/volumeMounts/{mount_index}", f"{pod_path}/volumes/{volume_index}", marker_path)]
    elif stage == "complete":
        patch.append({"op": "replace", "path": marker_path, "value": canonical(dict(marker, phase="active"))})
    return patch


def workload_binding(sts, pods, claims):
    fingerprints = {name: process(pod) for name, pod in pods.items()}
    pod_uids = [value["uid"] for value in fingerprints.values()]
    containers = [value["container_id"] for value in fingerprints.values() if value["container_id"]]
    require(len(set(pod_uids)) == len(pod_uids) and len(set(containers)) == len(containers),
            "Gateway ordinals must have separate Pod and container identities")
    return {
        "controller_uid": identity(sts),
        "generation": sts["metadata"]["generation"],
        "spec": digest(sts["spec"]),
        "marker": sts["metadata"].get("annotations", {}).get(MARKER),
        "claims": claims,
        "processes": fingerprints,
    }


def inspect(kube, profile, access, stage, apply, confirmation, writers_fenced, connect=redis_client, review=None):
    sts, pods, claims = read_workload(kube)
    bound = workload_binding(sts, pods, claims)
    template = sts["spec"]["template"]
    spec = template["spec"]
    index, container = gateway(spec)
    mode = projection_mode(spec, container)
    base_spec = plain_spec(spec, mode)
    template_sha256 = digest(dict(template, spec=base_spec))
    expected_pod = pod_launch(base_spec)
    attest_nonroot(spec, container)
    target = literal_target(kube, container)
    endpoint, prefix, workspace = target
    require(workspace == profile["workspace"] and target[:2] == (access["endpoint"], access["prefix"]),
            "StatefulSet belongs to a different workspace, Redis endpoint or prefix")
    marker = recorded_cutover(sts, mode, claims, target, template_sha256, review)
    launch = reviewed_launch(review, sts, template_sha256, target, container, stage)
    pod_modes = {}
    images = set()
    for name, pod in pods.items():
        pod_spec = pod["spec"]
        _, running = gateway(pod_spec)
        pod_mode = projection_mode(pod_spec, running)
        pod_modes[name] = pod_mode
        require(pod["metadata"]["namespace"] == profile["namespace"]
                and pod_launch(plain_spec(pod_spec, pod_mode)) == expected_pod,
                "Gateway Pod launch differs from the reviewed StatefulSet template")
        require(pod_mode == mode or marker is not None or stage in ("preview", "verify"),
                "Gateway Pod content mode differs from the cutover stage")
        image = bound["processes"][name]["image_id"]
        if image:
            require(IMAGE_ID.fullmatch(image) and (launch is None or image == launch["image_id"]),
                    "Gateway runtime image differs from the reviewed image digest")
            images.add(image)
        if ready(pod):
            attest_pid1(kube, pod, running, attest_nonroot(pod_spec, running), launch, target,
                        pod_mode == "encrypted" and stage in ("verify", "complete"))
    require(len(images) <= 1, "Gateway ordinals have different runtime image digests")

    with connect(access, endpoint, prefix) as redis:
        counts = inventory(redis, prefix)
    report = {
        "stage": stage,
        "phase": marker["phase"] if marker else "unconfigured",
        "template": mode,
        "template_sha256": template_sha256,
        "pods": {name: pod_modes.get(name, "absent") for name in PODS},
        "wal_claim_uids": claims,
        "history": counts,
    }
    if stage != "verify" and counts["unexpected"]:
        return dict(report, decision="stop_unrecognized_history_keys")
    if stage in ("enable", "rollback", "complete") and counts["main"] + counts["prepared"]:
        return dict(report, decision="stop_live_history_preserve_current_mode")

    all_ready = all(name in pods and ready(pods[name]) and pod_modes[name] == mode for name in PODS)
    if stage == "enable":
        require(mode == "plain" and all_ready, "enable needs both original plaintext Pods Ready")
        marker = {"phase": "pending", "secret_uid": kube.secret_uid(), "claims": claims,
                  "target": digest(target), "template": template_sha256, "review": digest(review)}
    elif stage == "rollback":
        require(marker and marker["phase"] == "pending",
                "rollback is limited to a pending cutover before any encrypted history writes")
    elif stage in ("verify", "complete"):
        require(all_ready, "both Pods must be Ready on the template's content mode")
        if stage == "complete":
            require(marker and marker["phase"] == "pending", "complete requires a pending encrypted cutover")
        if marker:
            require(kube.secret_uid() == marker["secret_uid"], "the pinned immutable content Secret changed")
        for name in PODS:
            diagnostics = json.loads(kube.exec(name, "curl", "-fsS", "--max-time", "3",
                                              "http://127.0.0.1:8317/_hiroute/redis"))
            require(diagnostics.get("status") == "healthy", "Gateway Redis diagnostics are not healthy")

    current, current_pods, current_claims = read_workload(kube)
    require(workload_binding(current, current_pods, current_claims) == bound
            and literal_target(kube, container) == target,
            "Gateway controller, process, Redis target or WAL claim changed during this operation")
    if marker and stage in ("enable", "verify", "complete"):
        require(kube.secret_uid() == marker["secret_uid"], "the pinned immutable content Secret changed")
    if stage == "preview":
        decision = ("history_present_keep_current_mode" if counts["main"] + counts["prepared"]
                    else "no_payload_cells_seen_requires_fenced_recheck")
        return dict(report, decision=decision)
    if stage == "verify":
        return dict(report, decision="both_pods_match_template")

    connect_route = [access.get(key) for key in ("connect_host", "connect_port", "ca_file")]
    token = digest([stage, bound, target, connect_route, mode, marker])
    if not apply:
        return dict(report, decision="preview_only", confirmation=token)
    require(writers_fenced, "apply requires explicit confirmation that all history writers are fenced and drained")
    require(token == confirmation, "apply inputs changed; preview this stage again")
    kube.patch(patch_for(stage, current, index, container, marker))
    return dict(report, decision="applied_keep_traffic_fenced")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--redis-access", required=True, type=Path, help="private Redis operator TLS configuration file")
    parser.add_argument("--launch-review", type=Path, help="private post-permissions launch and original Redis baseline")
    parser.add_argument("stage", choices=("preview", "enable", "verify", "rollback", "complete"))
    parser.add_argument("--apply", action="store_true", help="apply a previously previewed stage")
    parser.add_argument("--confirm", help="confirmation value from the current stage preview")
    parser.add_argument("--writers-fenced", action="store_true", help="attest ingress and all history writers are fenced")
    args = parser.parse_args()
    try:
        require(not args.apply or args.stage in ("enable", "rollback", "complete"),
                "this stage is read-only")
        profile = json.loads(PROFILE.read_bytes(), object_pairs_hook=unique_object)
        access = json.loads(private_bytes(args.redis_access), object_pairs_hook=unique_object)
        review = json.loads(private_bytes(args.launch_review), object_pairs_hook=unique_object) if args.launch_review else None
        report = inspect(Kubectl(profile), profile, access, args.stage,
                         args.apply, args.confirm, args.writers_fenced, review=review)
        print(canonical(report))
        return 2 if report["decision"].startswith("stop_") else 0
    except Refused as error:
        print(f"Redis content cutover refused: {error}", file=sys.stderr)
    except (OSError, ValueError, KeyError, AttributeError, TypeError, RuntimeError):
        # Downstream exceptions can contain server replies and private file data.
        print("Redis content cutover refused: target, configuration or reply unavailable; reread state",
              file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
