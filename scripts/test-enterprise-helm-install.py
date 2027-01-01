#!/usr/bin/env python3
"""Exercise staged installation and recovery without accessing a cluster."""
from contextlib import redirect_stderr, redirect_stdout
import io
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import enterprise_helm_install as install


class DeployTest(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.upgrade_inputs = []
        self.phase = "management"
        self.version = install.version()
        self.name = "hiroute"
        self.namespace = "site"
        self.revision = 4
        self.traffic = None
        self.gateway_template = None
        self.gateway_ready = True
        self.ready_endpoints = 2
        self.paused = False
        self.bootstrap = False
        self.jobs = []
        self.failed = None
        self.fail_after_upgrade = False
        self.fail_gateway_rollout_after_upgrade = False
        self.status = "deployed"
        self.unexpected_endpoint = False
        self.selector_extra = {}
        self.service_owner = "hiroute"
        self.release_changed_during_rollout = False
        self.gateways = []
        self.deployment_drift = None
        self.endpoint_drift = None
        self.release_changed_during_endpoints = False
        self.pod_drift = None
        self.proof_drift = None
        probe = patch.object(install, "node_readiness", side_effect=self.ready_proof)
        probe.start()
        self.addCleanup(probe.stop)
        self.args = ["--context", "kind-fixture", "-n", "site"]

    def set_phase(self, phase):
        self.phase = phase
        self.traffic = {"gateway": "closed", "serving": "accepted"}.get(phase)
        self.gateway_template = self.traffic

    def metadata(self, name, owner="hiroute"):
        return {"name": name, "namespace": "site", "labels": {"app.kubernetes.io/managed-by": "Helm"},
                "annotations": {"meta.helm.sh/release-name": owner,
                                "meta.helm.sh/release-namespace": "site"}}

    def saved_values(self):
        return {"phase": self.phase, "workspace": "retained/recovery",
                "management": {"paused": self.paused, "image": "example.invalid/management:fixture"},
                "gateway": {"replicas": 2, "image": "example.invalid/gateway:fixture", "joinTokenSecret": "join-default"},
                "bootstrap": {"enabled": self.bootstrap}, "gateways": self.gateways}

    def gateway_fixture(self, name):
        entry = next((g for g in self.gateways if name == "hiroute-gateway-" + g["name"]), None)
        return {
            "name": name,
            "workspace": entry["workspace"] if entry else self.saved_values()["workspace"],
            "join_secret": entry["joinTokenSecret"] if entry else "join-default",
            "replicas": entry.get("replicas", 2) if entry else 2,
            "image": entry.get("image", "example.invalid/gateway:fixture") if entry else "example.invalid/gateway:fixture",
            "closed": bool(entry and entry.get("traffic") == "closed"),
        }

    def selector(self, name):
        return {"app.kubernetes.io/name": "hiroute-gateway", **(
            {"app.kubernetes.io/instance": name} if self.gateways else {})}

    def gateway_pod_spec(self, config):
        return {"automountServiceAccountToken": False, "containers": [{
            "name": "gateway", "image": config["image"],
            "args": ["--sync-workspace", config["workspace"], "--join-token-file", "/var/run/hiroute/join/join.token"],
            "volumeMounts": [{"name": "join-credential", "mountPath": "/var/run/hiroute/join", "readOnly": True}]}],
            "volumes": [{"name": "join-credential", "secret": {"secretName": config["join_secret"],
                "defaultMode": 0o440, "items": [{"key": "join.token", "path": "join.token"}]}}]}

    def ready_proof(self, kube, pod_name):
        name = pod_name.rsplit("-pod-", 1)[0]
        config = self.gateway_fixture(name)
        proof = {"node_id": "node-" + pod_name, "workspace_id": config["workspace"],
                 "status": "ready", "publication_revision": 9}
        if self.proof_drift:
            self.proof_drift(proof)
        return proof

    def selected_gateway(self, args):
        labels = dict(part.split("=", 1) for part in args[args.index("-l") + 1].split(","))
        return labels.get("app.kubernetes.io/instance", "hiroute-gateway")

    def run_command(self, args, **kwargs):
        self.calls.append(args)
        self.assertIn("kind-fixture", args)
        self.assertIn("site", args)
        if self.failed and self.failed in args:
            raise subprocess.CalledProcessError(1, args)
        data = {}
        if "list" in args:
            self.assertEqual(args[args.index("--filter") + 1], "^hiroute$")
            self.assertIn("--all", args)
            data = [{"name": self.name, "namespace": self.namespace, "revision": str(self.revision),
                     "chart": "hiroute-" + self.version, "status": self.status}]
        elif "get" in args and "values" in args:
            self.assertEqual(args[args.index("values") + 1], "hiroute")
            self.assertEqual(args[args.index("--revision") + 1], str(self.revision))
            self.assertIn("--all", args)
            data = self.saved_values()
        elif "rollout" in args:
            if self.release_changed_during_rollout:
                self.revision += 1
            if "deployment/hiroute-gateway" in args and not self.gateway_ready:
                raise subprocess.CalledProcessError(1, args)
        elif "service" in args:
            name = args[args.index("service") + 1]
            if self.traffic is None:
                if "--ignore-not-found" in args:
                    return subprocess.CompletedProcess(args, 0, "")
                raise subprocess.CalledProcessError(1, args)
            config = self.gateway_fixture(name)
            traffic = "closed" if config["closed"] else self.traffic
            data = {"metadata": self.metadata(name, self.service_owner),
                    "spec": {"type": "ClusterIP", "selector": {**self.selector(name),
                        "hiroute.io/traffic": traffic, **self.selector_extra},
                        "ports": [{"name": "http", "port": 8317, "targetPort": "http", "protocol": "TCP"}]}}
        elif "endpointslices" in args:
            name = args[args.index("-l") + 1].split("=", 1)[1]
            config = self.gateway_fixture(name)
            count = self.ready_endpoints if (self.traffic == "accepted" and not config["closed"]) or self.unexpected_endpoint else 0
            if config["replicas"] != 2 and count:
                count = config["replicas"]
            endpoints = [{"conditions": {"ready": True},
                          "targetRef": {"kind": "Pod", "uid": f"{name}-pod-{number}"}} for number in range(count)]
            if self.endpoint_drift:
                self.endpoint_drift(endpoints)
            if self.release_changed_during_endpoints:
                self.revision += 1
            data = {"items": [{"endpoints": endpoints}, {"endpoints": endpoints}]}
        elif "replicasets" in args:
            name = self.selected_gateway(args)
            data = {"items": [{"metadata": {"uid": name + "-rs", "ownerReferences": [
                {"kind": "Deployment", "uid": name + "-deployment", "controller": True}]}}]}
        elif "pods" in args:
            name = self.selected_gateway(args)
            config = self.gateway_fixture(name)
            pods = [{"metadata": {"uid": f"{name}-pod-{i}", "name": f"{name}-pod-{i}", "labels": self.selector(name),
                                "ownerReferences": [{"kind": "ReplicaSet", "uid": name + "-rs", "controller": True}]},
                     "spec": self.gateway_pod_spec(config),
                     "status": {"conditions": [{"type": "Ready", "status": "True"}]}}
                    for i in range(config["replicas"])]
            if self.pod_drift:
                self.pod_drift(pods)
            data = {"items": pods}
        elif "jobs" in args:
            data = {"items": self.jobs}
        elif "deployment" in args:
            name = args[args.index("deployment") + 1]
            component = "management" if name == "hiroute-management" else "gateway"
            if component == "gateway" and self.gateway_template is None:
                if "--ignore-not-found" in args:
                    return subprocess.CompletedProcess(args, 0, "")
                raise subprocess.CalledProcessError(1, args)
            config = self.gateway_fixture(name)
            labels = {"hiroute.io/traffic": "accepted"} if (
                component == "gateway" and self.gateway_template == "accepted" and not config["closed"]) else {}
            if component == "gateway":
                labels.update(self.selector(name))
            metadata = {**self.metadata(name), "uid": name + "-deployment"}
            data = {"metadata": metadata,
                    "spec": {"replicas": 1 if component == "management" else config["replicas"],
                             "selector": {"matchLabels": self.selector(name)} if component == "gateway" else {},
                             "template": {"metadata": {"labels": labels},
                                          "spec": self.gateway_pod_spec(config) if component == "gateway" else {"containers": [
                                              {"name": component, "image": self.saved_values()[component]["image"]}
                                          ]}}}}
            if self.deployment_drift and component == "gateway":
                self.deployment_drift(data)
        elif "upgrade" in args:
            self.upgrade_inputs.append(kwargs.get("input"))
            phase = next(arg.split("=")[1] for arg in args if arg.startswith("phase="))
            self.set_phase(phase)
            self.revision += 1
            self.status = "failed" if self.fail_after_upgrade else "deployed"
            if self.fail_after_upgrade:
                self.gateway_ready = False
                raise subprocess.CalledProcessError(1, args)
            if self.fail_gateway_rollout_after_upgrade:
                self.gateway_ready = False
        return subprocess.CompletedProcess(args, 0, json.dumps(data))

    def invoke(self, *args):
        with patch.object(subprocess, "run", side_effect=self.run_command):
            install.main(self.args + list(args))

    def writes(self):
        return [c for c in self.calls if "install" in c or "upgrade" in c]

    def test_install_stops_at_management(self):
        self.invoke("install", "-f", "pg.yaml", "-f", "site.yaml")
        database, job, management = self.writes()
        self.assertIn("template", self.calls[0])
        self.assertIn("install", database)
        self.assertIn("phase=database", database)
        self.assertLess(database.index(str(Path("pg.yaml"))), database.index("site.yaml"))
        self.assertIn("--wait", database)
        self.assertIn("bootstrap.enabled=true", job)
        self.assertIn("--wait-for-jobs", job)
        self.assertIn("phase=management", management)
        self.assertIn("bootstrap.enabled=false", management)
        self.assertTrue(all("--reuse-values" in cmd for cmd in (job, management)))
        self.assertFalse(any("phase=serving" in cmd for cmd in self.writes()))

    def test_real_helm_preflight_before_any_cluster_write(self):
        # Run the actual preflight command, intercept every subsequent operation.
        real = subprocess.run

        def check(args, **kwargs):
            if "template" in args:
                self.assertIn("--is-upgrade", args)
                self.assertIn("phase=serving", args)
                return real(args, **kwargs)
            return self.run_command(args, **kwargs)

        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "run", side_effect=check):
            site = Path(tmp) / "site.yaml"
            site.write_text("gateway: {image: example.invalid/gateway:fixture}\n"
                            "management: {image: example.invalid/management:fixture}\n")
            examples = install.CHART / "examples"
            for mode in ["bundled", "external"]:
                self.calls.clear()
                install.main(self.args + ["install", "-f", str(examples / (mode + ".yaml")),
                                          "-f", str(examples / "workloads.yaml"), "-f", str(site)])
                self.assertEqual(len(self.writes()), 3)

    def test_rejects_missing_acceptance_or_one_shot_input_before_any_call(self):
        for args in (["serve"], ["install", "-f", "-"]):
            with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                self.invoke(*args)
        self.assertFalse(self.calls)

    def test_failed_release_or_existing_endpoint_blocks_promotion(self):
        self.set_phase("gateway")
        for self.status, self.unexpected_endpoint in [("failed", False), ("deployed", True)]:
            self.calls.clear()
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted")
            self.assertFalse(self.writes())

    def test_failure_stops_before_next_stage(self):
        for failure, count in [("template", 0), ("install", 1), ("--wait-for-jobs", 2)]:
            self.calls.clear()
            self.failed = failure
            with self.assertRaises(subprocess.CalledProcessError):
                self.invoke("install", "-f", "site.yaml")
            self.assertEqual(len(self.writes()), count)

    def test_gateway_stays_closed_and_can_only_follow_management(self):
        self.invoke("gateway")
        self.assertIn("phase=gateway", self.writes()[0])
        self.assertIn("endpointslices", self.calls[-2])
        self.calls.clear()
        self.set_phase("serving")
        with self.assertRaises(SystemExit):
            self.invoke("gateway")
        self.assertFalse(self.writes())

    def test_serve_checks_release_and_readiness_before_opening(self):
        self.set_phase("gateway")
        self.invoke("serve", "--accepted")
        self.assertIn("phase=serving", self.writes()[0])
        self.assertTrue(any("deployment/hiroute-gateway" in c
                            for c in self.calls[:self.calls.index(self.writes()[0])]))
        self.assertIn("endpointslices", self.calls[-2])

    def test_no_bypass_on_wrong_phase_version_or_open_endpoint(self):
        for phase, version, traffic in [
            ("management", install.version(), "closed"),
            ("gateway", "0.1.0", "closed"),
            ("gateway", install.version(), "accepted"),
        ]:
            self.calls.clear()
            self.set_phase(phase)
            self.version, self.traffic = version, traffic
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted")
            self.assertFalse(self.writes())

    def test_rollout_failure_prevents_opening(self):
        self.set_phase("gateway")
        self.failed = "deployment/hiroute-gateway"
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_repeat_deployed_target_only_rechecks_after_post_upgrade_rollout_failure(self):
        for source, target, command, traffic in [
            ("management", "gateway", ["gateway"], "closed"),
            ("gateway", "serving", ["serve", "--accepted"], "accepted"),
        ]:
            with self.subTest(target=target):
                self.set_phase(source)
                self.gateway_ready = True
                self.fail_gateway_rollout_after_upgrade = True
                self.calls.clear()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.invoke(*command)
                self.assertEqual((self.phase, self.traffic, self.status), (target, traffic, "deployed"))
                self.assertEqual(len(self.writes()), 1)
                self.calls.clear()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.invoke(*command)
                self.assertFalse(self.writes())
                self.gateway_ready = True
                self.invoke(*command)
                self.assertFalse(self.writes())
                self.assertIn("endpointslices", self.calls[-2])

    def test_failed_target_recovery_reapplies_its_values_with_partial_rollout(self):
        for source, target, command, traffic in [
            ("management", "gateway", ["gateway"], "closed"),
            ("gateway", "serving", ["serve", "--accepted"], "accepted"),
        ]:
            with self.subTest(target=target):
                self.set_phase(source)
                self.gateway_ready = True
                self.ready_endpoints = 1
                self.fail_after_upgrade = True
                self.calls.clear()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.invoke(*command)
                self.assertEqual((self.phase, self.traffic, self.status, self.gateway_ready),
                                 (target, traffic, "failed", False))
                self.calls.clear()
                with self.assertRaisesRegex(SystemExit, "--recover"):
                    self.invoke(*command)
                self.assertFalse(self.writes())

                failed_values = self.saved_values()
                def finish_rollout(args, **kwargs):
                    result = self.run_command(args, **kwargs)
                    if "upgrade" in args:
                        self.gateway_ready = True
                        self.ready_endpoints = 2
                    return result

                self.calls.clear()
                self.fail_after_upgrade = False
                with patch.object(subprocess, "run", side_effect=finish_rollout):
                    install.main(self.args + command + ["--recover"])
                write, = self.writes()
                self.assertIn("phase=" + target, write)
                self.assertIn("bootstrap.enabled=false", write)
                self.assertIn("--reset-values", write)
                self.assertEqual(write[write.index("-f") + 1], "-")
                self.assertFalse(set(write) & {"--reuse-values", "--atomic", "--rollback-on-failure",
                                               "--cleanup-on-fail", "--force", "--install"})
                self.assertFalse(any("deployment/hiroute-gateway" in call
                                     for call in self.calls[:self.calls.index(write)]))
                self.assertEqual(json.loads(self.upgrade_inputs[-1]), failed_values)
                self.assertEqual((self.phase, self.traffic, self.status), (target, traffic, "deployed"))
                self.assertIn("endpointslices", self.calls[-2])
                self.calls.clear()
                self.invoke(*command, "--recover")
                self.assertFalse(self.writes())

    def test_failed_serving_with_closed_service_still_requires_healthy_closed_gate(self):
        self.set_phase("serving")
        self.status = "failed"
        self.traffic = self.gateway_template = "closed"
        self.gateway_ready = False
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke("serve", "--accepted", "--recover")
        self.assertFalse(self.writes())
        self.gateway_ready = True
        self.invoke("serve", "--accepted", "--recover")
        self.assertEqual(self.traffic, "accepted")
        self.assertEqual(len(self.writes()), 1)

    def test_failed_closed_gateway_can_recreate_resources_with_no_endpoints(self):
        self.set_phase("gateway")
        self.traffic = self.gateway_template = None
        self.status = "failed"
        self.invoke("gateway", "--recover")
        self.assertEqual((self.phase, self.traffic, self.status), ("gateway", "closed", "deployed"))
        self.assertEqual(len(self.writes()), 1)

    def test_failed_gateway_with_open_service_cannot_be_implicitly_closed(self):
        self.set_phase("gateway")
        self.status = "failed"
        self.traffic = "accepted"
        with self.assertRaises(SystemExit):
            self.invoke("gateway", "--recover")
        self.assertFalse(self.writes())

    def test_recovery_never_advances_from_previous_phase_or_bypasses_acceptance(self):
        self.set_phase("serving")
        for status in ("deployed", "failed"):
            self.status = status
            with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
                self.invoke("serve", "--recover")
        self.assertFalse(self.calls)
        self.set_phase("gateway")
        for status in ("deployed", "failed"):
            self.status = status
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted", "--recover")
        self.assertFalse(self.writes())

    def test_recovery_needs_exact_release_chart_closed_bootstrap_and_owned_service(self):
        self.set_phase("serving")
        self.status = "failed"
        for attr, value in [
            ("name", "hiroute-neighbor"), ("namespace", "neighbor"), ("revision", 0),
            ("version", "0.1.0"), ("status", "pending-upgrade"), ("bootstrap", True),
            ("paused", True), ("service_owner", "neighbor"), ("selector_extra", {"other": "value"}),
            ("jobs", [{"metadata": {"name": "hiroute-bootstrap-r3"}, "status": {"active": 1}}]),
        ]:
            with self.subTest(attr=attr), patch.object(self, attr, value):
                with self.assertRaises(SystemExit):
                    self.invoke("serve", "--accepted", "--recover")
                self.assertFalse(self.writes())

    def test_open_service_recheck_requires_all_distinct_ready_replicas(self):
        self.set_phase("serving")
        self.ready_endpoints = 1
        with patch.object(install.time, "monotonic", side_effect=[0, 31]):
            with self.assertRaisesRegex(SystemExit, "Ready endpoints"):
                self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())
        self.ready_endpoints = 2
        self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_release_change_during_readiness_checks_blocks_write(self):
        self.set_phase("gateway")
        self.release_changed_during_rollout = True
        with self.assertRaisesRegex(SystemExit, "revision changed"):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_multi_workspace_gateways_verify_each_deployment_service_and_endpoints(self):
        gateways = [
            {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev", "replicas": 2},
            {"name": "support", "joinTokenSecret": "join-support", "workspace": "enterprise/support", "replicas": 3, "traffic": "closed"},
        ]
        self.set_phase("gateway")

        self.gateways = gateways
        self.invoke("serve", "--accepted")

        self.assertEqual(len(self.writes()), 1)
        self.assertTrue(any("deployment/hiroute-gateway-dev" in c for c in self.calls))
        self.assertTrue(any("deployment/hiroute-gateway-support" in c for c in self.calls))
        self.assertTrue(any("kubernetes.io/service-name=hiroute-gateway-dev" in c for c in self.calls))
        self.assertTrue(any("kubernetes.io/service-name=hiroute-gateway-support" in c for c in self.calls))

    def test_each_gateway_retains_its_own_identity_and_open_state(self):
        self.gateways = [
            {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev"},
            {"name": "support", "joinTokenSecret": "join-support", "workspace": "enterprise/support", "replicas": 3,
             "image": "example.invalid/support:fixture", "traffic": "closed"},
        ]
        self.set_phase("gateway")
        output = io.StringIO()
        with redirect_stdout(output):
            self.invoke("serve", "--accepted")
        self.assertIn("Traffic is accepted by Gateway Services hiroute-gateway-dev.", output.getvalue())
        self.assertIn("hiroute-gateway-support remain closed", output.getvalue())
        self.assertTrue(any("app.kubernetes.io/instance=hiroute-gateway-support" in part
                            for command in self.calls for part in command))
        self.set_phase("gateway")
        self.calls.clear()
        def wrong_support_identity(deployment):
            if deployment["metadata"]["name"] == "hiroute-gateway-support":
                deployment["spec"]["template"]["spec"]["volumes"][0]["secret"]["secretName"] = "join-dev"
        self.deployment_drift = wrong_support_identity
        with self.assertRaisesRegex(SystemExit, "enrollment Secret"):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_gateway_identity_drift_blocks_opening_before_any_upgrade(self):
        self.set_phase("gateway")
        for name, mutate in [
            ("workspace", lambda d: d["spec"]["template"]["spec"]["containers"][0]["args"].__setitem__(1, "another/workspace")),
            ("enrollment", lambda d: d["spec"]["template"]["spec"]["volumes"][0]["secret"].__setitem__("secretName", "join-other")),
            ("writable enrollment", lambda d: d["spec"]["template"]["spec"]["containers"][0]["volumeMounts"][0].__setitem__("readOnly", False)),
            ("projected token", lambda d: d["spec"]["template"]["spec"].__setitem__("automountServiceAccountToken", True)),
            ("selector", lambda d: d["spec"]["selector"]["matchLabels"].__setitem__("other", "gateway")),
        ]:
            with self.subTest(name=name):
                self.calls.clear()
                self.deployment_drift = mutate
                with self.assertRaises(SystemExit):
                    self.invoke("serve", "--accepted")
                self.assertFalse(self.writes())

    def test_foreign_or_unready_pods_cannot_pass_closed_gateway_acceptance(self):
        self.set_phase("gateway")
        for mutate in [
            lambda pods: pods[0]["metadata"]["ownerReferences"][0].__setitem__("uid", "foreign-rs"),
            lambda pods: pods[0]["status"]["conditions"][0].__setitem__("status", "False"),
            lambda pods: pods[0]["spec"]["containers"][0]["args"].__setitem__(1, "other/workspace"),
        ]:
            self.calls.clear()
            self.pod_drift = mutate
            with self.assertRaises(SystemExit):
                self.invoke("serve", "--accepted")
            self.assertFalse(self.writes())

    def test_kubernetes_default_service_account_does_not_select_the_workspace(self):
        self.set_phase("gateway")
        self.pod_drift = lambda pods: [p["spec"].__setitem__("serviceAccountName", "default") for p in pods]
        self.invoke("serve", "--accepted")
        self.assertEqual(len(self.writes()), 1)

    def test_ready_pods_need_distinct_registered_nodes_for_the_expected_workspace(self):
        self.set_phase("gateway")
        for name, mutate in [
            ("wrong workspace", lambda p: p.__setitem__("workspace_id", "enterprise/other")),
            ("duplicate node", lambda p: p.__setitem__("node_id", "shared-node")),
            ("missing node", lambda p: p.pop("node_id")),
            ("no confirmed configuration", lambda p: p.__setitem__("publication_revision", 0)),
        ]:
            with self.subTest(name=name):
                self.calls.clear()
                self.proof_drift = mutate
                with self.assertRaisesRegex(SystemExit, "distinct authenticated nodes"):
                    self.invoke("serve", "--accepted")
                self.assertFalse(self.writes())

    def test_release_change_during_endpoint_check_cannot_report_success(self):
        self.set_phase("serving")
        self.release_changed_during_endpoints = True
        with self.assertRaisesRegex(SystemExit, "revision changed during endpoint checks"):
            self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())

    def test_matching_endpoint_count_with_foreign_uid_is_rejected(self):
        self.set_phase("serving")
        self.endpoint_drift = lambda endpoints: endpoints[0]["targetRef"].__setitem__("uid", "foreign-pod")
        with self.assertRaisesRegex(SystemExit, "Ready endpoints"):
            with patch.object(install.time, "monotonic", side_effect=[0, 31]):
                self.invoke("serve", "--accepted")
        self.assertFalse(self.writes())


class ReadinessProbeTest(unittest.TestCase):
    def check_probe(self, body, status=200):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(status)
                self.end_headers()
                self.wfile.write(body)
            def log_message(self, *args):
                pass
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        process = MagicMock()
        process.poll.return_value = None
        def forward(command, **options):
            self.assertEqual(command, ["kubectl", "-n", "site", "port-forward", "pod/gateway-1",
                                       "--address", "127.0.0.1", ":8317"])
            options["stdout"].write(f"Forwarding from 127.0.0.1:{server.server_port} -> 8317\n")
            options["stdout"].flush()
            return process
        try:
            with patch.object(subprocess, "Popen", side_effect=forward):
                return install.node_readiness(["kubectl", "-n", "site"], "gateway-1")
        finally:
            process.terminate.assert_called_once()
            process.wait.assert_called_once_with(timeout=5)
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_loopback_probe_reads_actual_json_and_retires_the_forward(self):
        proof = {"node_id": "registered-node", "workspace_id": "enterprise/main",
                 "publication_revision": "9007199254740993", "status": "ready"}
        self.assertEqual(self.check_probe(json.dumps(proof).encode()), proof)

    def test_invalid_and_oversized_responses_retire_the_forward(self):
        for body in [b"invalid-json", b" " * 65537]:
            with self.subTest(size=len(body)), self.assertRaisesRegex(SystemExit, "verify node readiness"):
                self.check_probe(body)

    def test_redirects_and_unready_status_are_not_accepted(self):
        for status in [302, 503]:
            with self.subTest(status=status), self.assertRaisesRegex(SystemExit, "verify node readiness"):
                self.check_probe(b'{}', status=status)

    def test_forward_timeout_kills_a_process_that_does_not_exit(self):
        process = MagicMock()
        process.poll.return_value = None
        process.wait.side_effect = [subprocess.TimeoutExpired("kubectl", 5), 0]
        with patch.object(subprocess, "Popen", return_value=process), \
             patch.object(install.time, "monotonic", side_effect=[0, 21]):
            with self.assertRaisesRegex(SystemExit, "forward readiness"):
                install.node_readiness(["kubectl", "-n", "site"], "gateway-1")
        process.terminate.assert_called_once()
        process.kill.assert_called_once()


if __name__ == "__main__":
    unittest.main()
