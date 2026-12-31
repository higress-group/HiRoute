#!/usr/bin/env python3
"""Install fresh HiRoute workspaces. Preserve the publication and acceptance gates."""
import argparse
from http.client import HTTPConnection, HTTPException
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

CHART = Path(__file__).resolve().parents[1] / "deploy/helm/hiroute"
RELEASE = "hiroute"
GATEWAY = "hiroute-gateway"
TRAFFIC = "hiroute.io/traffic"


def version():
    return next(line.split()[1] for line in (CHART / "Chart.yaml").read_text().splitlines()
                if line.startswith("version:"))


def node_readiness(kube, pod_name):
    """Read a Pod's authenticated-ready state through a short-lived loopback forward."""
    with tempfile.TemporaryDirectory(prefix="hiroute-node-check-") as directory:
        log_path = Path(directory) / "forward.log"
        with log_path.open("w") as log:
            process = subprocess.Popen(kube + ["port-forward", "pod/" + pod_name,
                "--address", "127.0.0.1", ":8317"], stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 20
                while True:
                    match = re.search(r"Forwarding from 127[.]0[.]0[.]1:([0-9]+) -> 8317",
                                      log_path.read_text())
                    if match:
                        port = int(match.group(1))
                        break
                    if process.poll() is not None or time.monotonic() >= deadline:
                        raise SystemExit(f"Could not forward readiness for Gateway Pod {pod_name}")
                    time.sleep(0.1)
                try:
                    connection = HTTPConnection("127.0.0.1", port, timeout=5)
                    try:
                        connection.request("GET", "/_hiroute/ready")
                        response = connection.getresponse()
                        if response.status != 200:
                            raise ValueError("node is not ready")
                        body = response.read(65537)
                    finally:
                        connection.close()
                    if len(body) > 65536:
                        raise ValueError("oversized readiness response")
                    return json.loads(body)
                except (OSError, HTTPException, ValueError):
                    raise SystemExit(f"Could not verify node readiness for Gateway Pod {pod_name}") from None
            finally:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--context", required=True, help="explicit Kubernetes context")
    cli.add_argument("-n", "--namespace", required=True, help="existing dedicated namespace")
    actions = cli.add_subparsers(dest="action", required=True)
    fresh = actions.add_parser("install", help="initialize PostgreSQL and start Management")
    fresh.add_argument("-f", "--values", action="append", required=True, help="values file, repeatable")
    gateway = actions.add_parser("gateway", help="start closed Gateways after publishing a plan")
    serve = actions.add_parser("serve", help="open the model Service after workload acceptance")
    for action in (gateway, serve):
        action.add_argument("--recover", action="store_true",
                            help="reapply an already recorded failed target phase")
    serve.add_argument("--accepted", required=True, action="store_true",
                       help="confirm per-Pod model requests and corresponding PostgreSQL receipts")
    args = cli.parse_args(argv)
    if not args.context.strip() or not args.namespace.strip():
        cli.error("context and namespace must be explicit")
    if args.action == "install" and any(path == "-" for path in args.values):
        cli.error("use a values file that Helm can read for both preflight and installation")
    helm = ["helm", "--kube-context", args.context, "-n", args.namespace]
    kube = ["kubectl", "--context", args.context, "-n", args.namespace]

    def read(command, optional=False):
        if optional:
            command = command + ["--ignore-not-found"]
        output = subprocess.run(command + ["-o", "json"], check=True,
                                stdout=subprocess.PIPE, text=True).stdout
        return None if optional and not output.strip() else json.loads(output)

    def gateway_specs(config):
        entries = config.get("gateways") or []
        base = config["gateway"]
        if not entries:
            return [{
                "name": GATEWAY,
                "replicas": base.get("replicas", 2),
                "image": base["image"],
                "traffic": None,
                "multi": False,
                "workspace": config["workspace"],
                "join_secret": base["joinTokenSecret"],
            }]
        return [{
            "name": f"{GATEWAY}-{entry['name']}",
            "replicas": entry.get("replicas", base.get("replicas", 2)),
            "image": entry.get("image") or base["image"],
            "traffic": entry.get("traffic"),
            "multi": True,
            "workspace": entry["workspace"],
            "join_secret": entry["joinTokenSecret"],
        } for entry in entries]

    def rollout_deployment(name):
        subprocess.run(kube + ["rollout", "status", "deployment/" + name,
                               "--timeout=5m"], check=True)

    def rollout(component, config=None):
        if component == "gateway" and config is not None:
            for spec in gateway_specs(config):
                rollout_deployment(spec["name"])
            return
        rollout_deployment(RELEASE + "-" + component)

    def latest_release():
        releases = read(helm + ["list", "--filter", "^hiroute$", "--all"])
        if (len(releases) != 1 or releases[0]["name"] != RELEASE
                or releases[0]["namespace"] != args.namespace
                or releases[0]["chart"] != RELEASE + "-" + version()):
            raise SystemExit("Expected the exact HiRoute release and matching chart version in this namespace")
        release = releases[0]
        revision = release["revision"]
        if not revision.isascii() or not revision.isdecimal() or int(revision) < 1:
            raise SystemExit("Expected a positive Helm revision")
        return release["status"], revision

    def release_values(revision):
        config = read(helm + ["get", "values", RELEASE, "--revision", revision, "--all"])
        management = config.get("management") or {}
        bootstrap = config.get("bootstrap") or {}
        if management.get("paused") or management.get("gatewayDrained") or bootstrap.get("enabled"):
            raise SystemExit("Expected active Management and disabled bootstrap outside maintenance")
        return config

    def check_bootstrap():
        for job in read(kube + ["get", "jobs"])["items"]:
            name = job["metadata"]["name"]
            if name.startswith("hiroute-bootstrap-r") and name.removeprefix("hiroute-bootstrap-r").isdecimal():
                status = job.get("status", {})
                if status.get("active") or not any(
                    c["type"] == "Complete" and c["status"] == "True" for c in status.get("conditions", [])
                ):
                    raise SystemExit(f"Inspect unfinished HiRoute bootstrap Job {name} before continuing")

    def require_owned(resource, name):
        metadata = resource["metadata"]
        annotations = metadata.get("annotations", {})
        if (metadata["name"] != name or metadata["namespace"] != args.namespace
                or metadata.get("labels", {}).get("app.kubernetes.io/managed-by") != "Helm"
                or annotations.get("meta.helm.sh/release-name") != RELEASE
                or annotations.get("meta.helm.sh/release-namespace") != args.namespace):
            raise SystemExit(f"Expected {name} to belong to this Helm release")

    def gateway_selector(spec_cfg):
        labels = {"app.kubernetes.io/name": GATEWAY}
        if spec_cfg["multi"]:
            labels["app.kubernetes.io/instance"] = spec_cfg["name"]
        return labels

    def gateway_identity_matches(pod_spec, spec_cfg):
        if pod_spec.get("automountServiceAccountToken") is not False:
            return False
        gateways = [c for c in pod_spec["containers"] if c["name"] == "gateway"]
        if len(gateways) != 1 or gateways[0]["image"] != spec_cfg["image"]:
            return False
        flags = gateways[0].get("args", [])
        for flag, value in [("--sync-workspace", spec_cfg["workspace"]),
                            ("--join-token-file", "/var/run/hiroute/join/join.token")]:
            if flags.count(flag) != 1:
                return False
            index = flags.index(flag)
            if flags[index + 1:index + 2] != [value]:
                return False
        if any(flag in flags for flag in ["--control-plane-token-file", "--pod-namespace",
                                          "--pod-name", "--pod-uid", "--service-account"]):
            return False
        mounts = [m for m in gateways[0].get("volumeMounts", [])
                  if m.get("name") == "join-credential"]
        if mounts != [{"name": "join-credential", "mountPath": "/var/run/hiroute/join", "readOnly": True}]:
            return False
        volumes = [v for v in pod_spec.get("volumes", []) if v.get("name") == "join-credential"]
        return volumes == [{"name": "join-credential", "secret": {
            "secretName": spec_cfg["join_secret"], "defaultMode": 0o440,
            "items": [{"key": "join.token", "path": "join.token"}],
        }}]

    def check_gateway_deployment(spec_cfg, traffic=(), optional=False):
        name = spec_cfg["name"]
        deployment = read(kube + ["get", "deployment", name], optional=optional)
        if deployment is None:
            return None
        require_owned(deployment, name)
        spec = deployment["spec"]
        template = spec["template"]
        replicas = spec_cfg["replicas"]
        if (replicas < 1 or spec.get("replicas") != replicas or spec.get("paused")
                or not gateway_identity_matches(template["spec"], spec_cfg)
                or spec.get("selector") != {"matchLabels": gateway_selector(spec_cfg)}
                or any(template["metadata"]["labels"].get(k) != v
                       for k, v in gateway_selector(spec_cfg).items())):
            raise SystemExit(f"Expected {name} workspace, enrollment Secret, selector, image and active replicas to match release values")
        if traffic and template["metadata"]["labels"].get(TRAFFIC) not in traffic:
            raise SystemExit(f"Unexpected traffic label on {name} Pod template")
        return replicas

    def ready_gateway_uids(spec_cfg):
        name = spec_cfg["name"]
        deployment = read(kube + ["get", "deployment", name])
        require_owned(deployment, name)
        selector = ",".join(f"{k}={v}" for k, v in gateway_selector(spec_cfg).items())
        replicasets = read(kube + ["get", "replicasets", "-l", selector])["items"]
        owners = {rs["metadata"]["uid"] for rs in replicasets if any(
            ref.get("controller") is True and ref.get("kind") == "Deployment"
            and ref.get("uid") == deployment["metadata"]["uid"]
            for ref in rs["metadata"].get("ownerReferences", [])
        )}
        pods = read(kube + ["get", "pods", "-l", selector])["items"]
        pods = [p for p in pods if not p["metadata"].get("deletionTimestamp")]
        ready = {p["metadata"]["uid"] for p in pods if
                 gateway_identity_matches(p["spec"], spec_cfg)
                 and all(p["metadata"].get("labels", {}).get(k) == v
                         for k, v in gateway_selector(spec_cfg).items())
                 and any(ref.get("controller") is True and ref.get("kind") == "ReplicaSet"
                         and ref.get("uid") in owners
                         for ref in p["metadata"].get("ownerReferences", []))
                 and any(c.get("type") == "Ready" and c.get("status") == "True"
                         for c in p.get("status", {}).get("conditions", []))}
        if len(pods) != spec_cfg["replicas"] or len(ready) != spec_cfg["replicas"]:
            raise SystemExit(f"Expected {spec_cfg['replicas']} Ready Pods owned by {name} with its configured workspace and enrollment Secret")
        node_ids = set()
        for pod in pods:
            proof = node_readiness(kube, pod["metadata"]["name"])
            node = proof.get("node_id") if isinstance(proof, dict) else None
            revision = str(proof.get("publication_revision", "")) if isinstance(proof, dict) else ""
            if (not isinstance(node, str) or not node.strip() or node in node_ids
                    or proof.get("workspace_id") != spec_cfg["workspace"]
                    or proof.get("status") != "ready"
                    or not revision.isascii() or not revision.isdecimal() or not revision.lstrip("0")):
                raise SystemExit(f"Expected {name} distinct authenticated nodes with installed configuration for its workspace")
            node_ids.add(node)
        return ready

    def check_workload(component, config, traffic=(), optional=False):
        if component == "gateway":
            results = []
            for spec_cfg in gateway_specs(config):
                results.append(check_gateway_deployment(spec_cfg, traffic, optional=optional))
            return results[0] if len(results) == 1 else results
        name = RELEASE + "-" + component
        deployment = read(kube + ["get", "deployment", name], optional=optional)
        if deployment is None:
            return
        require_owned(deployment, name)
        spec = deployment["spec"]
        template = spec["template"]
        values = config[component]
        replicas = 1
        if (replicas < 1 or spec.get("replicas") != replicas or spec.get("paused")
                or not any(c["name"] == component and c["image"] == values["image"]
                           for c in template["spec"]["containers"])):
            raise SystemExit(f"Expected {name} image and active replicas to match release values")
        if traffic and template["metadata"]["labels"].get(TRAFFIC) not in traffic:
            raise SystemExit(f"Unexpected traffic label on {name} Pod template")
        return replicas

    def check_service(*expected, service_name=GATEWAY, multi=False):
        service = read(kube + ["get", "service", service_name], optional="absent" in expected)
        if service is None:
            return "absent"
        require_owned(service, service_name)
        selector = service["spec"].get("selector") or {}
        state = selector.get(TRAFFIC)
        expected_selector = {"app.kubernetes.io/name": GATEWAY, TRAFFIC: state}
        if multi:
            expected_selector["app.kubernetes.io/instance"] = service_name
        if (state not in {"closed", "accepted"} or state not in expected
                or selector != expected_selector):
            raise SystemExit(f"Expected Gateway Service state: {' or '.join(expected)}")
        return state

    def check_endpoints(replicas=0, service_name=GATEWAY, pod_uids=None):
        # EndpointSlice publication can lag a successful Deployment rollout.
        deadline = time.monotonic() + 30
        while True:
            slices = read(kube + ["get", "endpointslices", "-l",
                                  "kubernetes.io/service-name=" + service_name])
            endpoints = [ep for item in slices["items"] for ep in item.get("endpoints", [])]
            if not replicas:
                if endpoints:
                    raise SystemExit("Gateway endpoints exist before acceptance")
                return
            ready = set()
            for endpoint in endpoints:
                conditions = endpoint.get("conditions", {})
                target = endpoint.get("targetRef", {})
                if (conditions.get("ready") is True and not conditions.get("terminating")
                        and target.get("kind") == "Pod" and target.get("uid")):
                    ready.add(target["uid"])
            if len(ready) == replicas and (pod_uids is None or ready == pod_uids):
                return
            if time.monotonic() >= deadline:
                raise SystemExit(f"Expected {replicas} distinct Ready endpoints for the serving Gateway")
            time.sleep(1)

    def advance(phase, bootstrap=False, release=None, recovery_values=None):
        current = latest_release()
        if release is not None and current != release:
            raise SystemExit("Helm release revision changed before upgrade")
        if recovery_values is None and current[0] != "deployed":
            raise SystemExit("Expected a deployed HiRoute release before reusing values")
        command = helm + ["upgrade", RELEASE, str(CHART), "--wait",
                          "--timeout", "15m", "--set", "phase=" + phase,
                          "--set", "bootstrap.enabled=" + str(bootstrap).lower()]
        if bootstrap:
            command.append("--wait-for-jobs")
        if recovery_values is None:
            subprocess.run(command + ["--reuse-values"], check=True)
        else:
            # Helm reuses the last deployed revision's values even when the
            # latest revision failed. Supply the failed revision's values explicitly.
            subprocess.run(command + ["--reset-values", "-f", "-"], check=True,
                           input=json.dumps(recovery_values), text=True)

    def finish_phase(target, release, config):
        serving = target == "serving"
        specs = gateway_specs(config)
        rollout("management")
        rollout("gateway", config)
        check_workload("management", config)
        replicas_by_gateway = []
        for spec_cfg in specs:
            gw_serving = serving and spec_cfg["traffic"] != "closed"
            replicas = check_gateway_deployment(
                spec_cfg, ("accepted",) if gw_serving else (None,)
            )
            replicas_by_gateway.append((spec_cfg, gw_serving, replicas, ready_gateway_uids(spec_cfg)))
        if latest_release() != release:
            raise SystemExit("Helm release revision changed during post-upgrade checks")
        for spec_cfg, gw_serving, replicas, pod_uids in replicas_by_gateway:
            check_service(
                "accepted" if gw_serving else "closed",
                service_name=spec_cfg["name"],
                multi=spec_cfg["multi"],
            )
            check_endpoints(
                replicas if gw_serving else 0,
                service_name=spec_cfg["name"],
                pod_uids=pod_uids,
            )
        if latest_release() != release:
            raise SystemExit("Helm release revision changed during endpoint checks")
        if serving:
            opened = [spec["name"] for spec, accepted, _, _ in replicas_by_gateway if accepted]
            closed = [spec["name"] for spec, accepted, _, _ in replicas_by_gateway if not accepted]
            if opened:
                print("Traffic is accepted by Gateway Services " + ", ".join(opened) + ".")
            if closed:
                print("Gateway Services " + ", ".join(closed) + " remain closed.")
        else:
            print("Gateway ready with traffic closed. Verify each Pod and its accounting receipts.")

    if args.action == "install":
        values = [part for path in args.values for part in ("-f", path)]
        # Validate the eventual serving configuration before creating any resources.
        subprocess.run(helm + ["template", RELEASE, str(CHART), "--kube-version", "1.32.0",
                               "--is-upgrade", *values, "--set", "phase=serving",
                               "--set", "bootstrap.enabled=false"], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(helm + ["install", RELEASE, str(CHART), *values, "--wait", "--timeout", "15m",
                               "--set", "phase=database", "--set", "bootstrap.enabled=false"], check=True)
        advance("database", bootstrap=True)
        advance("management")
        rollout("management")
        print("Management ready. Publish a plan, provision employee access and issue scoped join credentials before gateway.")
        return

    serving = args.action == "serve"
    previous, target = ("gateway", "serving") if serving else ("management", "gateway")
    status, revision = release = latest_release()
    if status not in {"deployed", "failed"}:
        raise SystemExit(f"Expected a deployed or failed HiRoute release, found {status}")
    config = release_values(revision)
    phase = config.get("phase")
    if status == "failed" and phase == target and not args.recover:
        raise SystemExit(f"Inspect failed {target} revision {revision}, then retry with --recover")
    if phase != target and (args.recover or status != "deployed" or phase != previous):
        raise SystemExit(f"Expected deployed {previous} for promotion or recorded {target} for retry")

    check_bootstrap()
    if status == "deployed" and phase == target:
        finish_phase(target, release, config)
        return

    rollout("management")
    check_workload("management", config)
    specs = gateway_specs(config)
    if serving:
        allowed_service = ("closed", "accepted") if args.recover else ("closed",)
        for spec_cfg in specs:
            state = check_service(*allowed_service, service_name=spec_cfg["name"], multi=spec_cfg["multi"])
            if state == "closed":
                rollout_deployment(spec_cfg["name"])
            # Once the Service is switched, a failed serving revision can have
            # only part of its Gateway rollout complete. Reapply before waiting.
            check_gateway_deployment(spec_cfg, (None, "accepted") if args.recover else (None,))
            if state == "closed":
                ready_gateway_uids(spec_cfg)
                check_service("closed", service_name=spec_cfg["name"], multi=spec_cfg["multi"])
                check_endpoints(0, service_name=spec_cfg["name"])
    else:
        allowed_service = ("closed", "absent") if args.recover else ("absent",)
        for spec_cfg in specs:
            check_service(*allowed_service, service_name=spec_cfg["name"], multi=spec_cfg["multi"])
            if args.recover:
                check_gateway_deployment(spec_cfg, (None,), optional=True)
            check_endpoints(0, service_name=spec_cfg["name"])

    advance(target, release=release, recovery_values=config if args.recover else None)
    deployed = latest_release()
    if deployed != ("deployed", str(int(revision) + 1)):
        raise SystemExit(f"Expected a new deployed {target} revision")
    config = release_values(deployed[1])
    if config.get("phase") != target:
        raise SystemExit(f"Expected saved {target} phase after upgrade")
    finish_phase(target, deployed, config)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"{error.cmd[0]} exited with status {error.returncode}. Inspect the release before retrying.")
