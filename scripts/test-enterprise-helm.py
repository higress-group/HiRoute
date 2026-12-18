#!/usr/bin/env python3
"""Offline Helm lint and rendered-manifest regressions. No Kubernetes client is used."""

import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CHART = ROOT / "deploy/helm/hiroute"
NAMESPACE = "helm-review"
KUBE_VERSION = "1.32.0"
# Render-only image references. Helm never pulls these images.
IMAGES = (
    "--set-string", "management.image=example.invalid/render/management:fixture",
    "--set-string", "gateway.image=example.invalid/render/gateway:fixture",
)

# Use Helm's own YAML parser, including the same scalar conventions it uses for
# Kubernetes manifests. The temporary chart has no dependencies or cluster calls.
DECODE_MANIFEST = r'''
{{- $objects := list -}}
{{- range regexSplit "(?m)^---[ \t]*$" (.Files.Get "objects.yaml") -1 }}
  {{- $doc := fromYaml . -}}
  {{- if hasKey $doc "Error" }}{{ fail (get $doc "Error") }}{{ end -}}
  {{- if $doc }}{{ $objects = append $objects $doc }}{{ end -}}
{{- end -}}
{{- dict "apiVersion" "v1" "kind" "ConfigMap" "metadata" (dict "name" "decoded")
    "data" (dict "objects" ($objects | mustToJson)) | mustToJson }}
'''


def by_name(items):
    return {item["name"]: item for item in items}


def pod(workload):
    return workload["spec"]["template"]["spec"]


class ChartTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if shutil.which("helm") is None:
            raise RuntimeError("helm must be available for offline chart checks")
        scratch = tempfile.TemporaryDirectory(prefix="hiroute-helm-")
        cls.addClassCleanup(scratch.cleanup)
        cls.decoder = Path(scratch.name)
        cls.decoder.joinpath("Chart.yaml").write_text(
            "apiVersion: v2\nname: decode\nversion: 0.1.0\n", encoding="utf-8"
        )
        cls.decoder.joinpath("templates").mkdir()
        cls.decoder.joinpath("templates/decode.yaml").write_text(DECODE_MANIFEST, encoding="utf-8")

    def helm(self, *args):
        return subprocess.run(["helm", *map(str, args)], cwd=ROOT, text=True,
                              capture_output=True, timeout=30, check=False)

    def values(self, *names):
        return [arg for name in names for arg in ("-f", CHART / "examples" / f"{name}.yaml")]

    def template(self, *args, namespace=NAMESPACE):
        return self.helm("template", "hiroute", CHART, "--namespace", namespace,
                         "--kube-version", KUBE_VERSION, *args)

    def success(self, result):
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def render(self, *args, namespace=NAMESPACE):
        manifest = self.success(self.template(*args, namespace=namespace))
        self.decoder.joinpath("objects.yaml").write_text(manifest, encoding="utf-8")
        decoded = self.success(self.helm("template", "decode", self.decoder))
        config = json.loads(next(line for line in decoded.splitlines() if line.startswith("{")))
        objects = json.loads(config["data"]["objects"])
        indexed = {(item["kind"], item["metadata"]["name"]): item for item in objects}
        self.assertEqual(len(objects), len(indexed), "duplicate resource kind and name")
        for item in objects:
            if item["kind"] not in ("ClusterRole", "ClusterRoleBinding"):
                self.assertEqual(item["metadata"]["namespace"], namespace)
        return indexed

    def assert_no_secret_documents(self, objects):
        self.assertFalse(any(kind == "Secret" for kind, _ in objects))

    def assert_hardened(self, spec, uid):
        security = spec["securityContext"]
        self.assertTrue(security["runAsNonRoot"])
        self.assertEqual((security["runAsUser"], security["runAsGroup"], security["fsGroup"]), (uid,) * 3)
        self.assertEqual(security["seccompProfile"], {"type": "RuntimeDefault"})
        for container in spec["containers"] + spec.get("initContainers", []):
            self.assertEqual(container["securityContext"], {
                "allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                "capabilities": {"drop": ["ALL"]},
            })

    def assert_chart_error(self, result, expected):
        # Helm 3.18 reports schema locations as JSON pointers. Older Helm
        # versions use dotted paths and a singular additional-property error.
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        if expected.startswith("Additional property "):
            alternative = "additional properties '" + expected.split()[-1] + "' not allowed"
        else:
            alternative = "at '/" + expected.replace(".", "/") + "'"
        self.assertTrue(expected in result.stderr or alternative in result.stderr, result.stderr)

    def test_lint_typical_values(self):
        for mode in ("bundled", "external"):
            with self.subTest(mode=mode):
                self.success(self.helm("lint", CHART, "--strict", "--kube-version", KUBE_VERSION,
                                       *self.values(mode, "workloads"), *IMAGES))
        self.success(self.helm("lint", CHART, "--strict", "--kube-version", KUBE_VERSION,
                               *self.values("bundled", "workloads"), *IMAGES,
                               "--set", "phase=gateway,management.walAuthority=static"))

    def test_bundled_first_install_waits_for_database(self):
        values = self.values("bundled")
        release = self.render(*values)
        self.assertEqual(set(release), {
            ("ConfigMap", "hiroute-postgres-provision"), ("ConfigMap", "hiroute-pg-runtime-config"),
            ("Deployment", "hiroute-postgres"),
            ("PersistentVolumeClaim", "hiroute-postgres-data"), ("Service", "hiroute-postgres"),
        })
        lock = json.loads((ROOT / "contracts/management-postgres.v1.json").read_text())
        db = pod(release["Deployment", "hiroute-postgres"])
        self.assert_hardened(db, 70)
        self.assertFalse(db["automountServiceAccountToken"])
        self.assertEqual(db["containers"][0]["image"], lock["postgresql"]["image"])
        self.assertEqual(db["initContainers"][0]["image"], lock["postgresql"]["image"])
        self.assertEqual(set(by_name(db["containers"][0]["volumeMounts"])),
                         {"data", "socket", "provision", "server-tls", "tmp"})
        self.assertIn("ssl=on", db["containers"][0]["args"])
        self.assertIn("ssl_key_file=/run/postgres-tls/tls.key", db["containers"][0]["args"])
        hba = release["ConfigMap", "hiroute-postgres-provision"]["data"]["pg_hba.conf"]
        self.assertIn('hostssl "hiroute_enterprise" "hiroute_migration","hiroute_runtime" all scram-sha-256', hba)
        self.assertRegex(hba, r"host\s+all\s+all\s+all\s+reject")
        pvc = release["PersistentVolumeClaim", "hiroute-postgres-data"]
        self.assertEqual(pvc["metadata"]["annotations"]["helm.sh/resource-policy"], "keep")
        self.assertEqual(pvc["spec"]["resources"]["requests"]["storage"], "10Gi")
        self.assert_no_secret_documents(release)

    def test_bundled_image_family_sets_and_checks_the_runtime_account(self):
        # The Debian digest is render-only. Actual image qualification must run
        # the generated init container, including its account and OS checks.
        for family, uid, overrides in [
            ("alpine", 70, []),
            ("debian", 999, ["--set-string", "postgresql.bundled.distribution=debian,"
                             "postgresql.bundled.image=postgres@sha256:" + "d" * 64]),
        ]:
            with self.subTest(family=family):
                objects = self.render(*self.values("bundled"), *overrides)
                spec = pod(objects["Deployment", "hiroute-postgres"])
                self.assert_hardened(spec, uid)
                env = {item["name"]: item["value"] for item in spec["initContainers"][0]["env"]}
                self.assertEqual(env["HIROUTE_PG_DISTRIBUTION"], family)
                self.assertEqual(env["HIROUTE_PG_UID"], str(uid))
                self.assertEqual(env["HIROUTE_PG_GID"], str(uid))
                script = objects["ConfigMap", "hiroute-postgres-provision"]["data"]["init.sh"]
                self.assertLess(script.index('id -u postgres'), script.index('test -s /run/tls-source/tls.crt'))
                self.assertLess(script.index('id -g postgres'), script.index('if [ -e "$PGDATA" ]'))
                self.assertIn('[ "$actual_distribution" != "$HIROUTE_PG_DISTRIBUTION" ]', script)
                self.assertIn('[ "$(id -u)" != "$HIROUTE_PG_UID" ]', script)
                self.assertIn('[ "$(id -g)" != "$HIROUTE_PG_GID" ]', script)

    def test_hba_names_are_literal_even_when_the_database_is_named_all(self):
        objects = self.render(*self.values("bundled"), "--set-string", "postgresql.database=all")
        provision = objects["ConfigMap", "hiroute-postgres-provision"]["data"]
        online = next(line.split() for line in provision["pg_hba.conf"].splitlines()
                      if line.strip().startswith("hostssl "))
        self.assertEqual(online, ['hostssl', '"all"', '"hiroute_migration","hiroute_runtime"',
                                  'all', 'scram-sha-256'])
        # Both provisioning and the HBA use the same validated identifier.
        env = {item["name"]: item["value"]
               for item in pod(objects["Deployment", "hiroute-postgres"])["initContainers"][0]["env"]}
        self.assertEqual(env["HIROUTE_PG_DATABASE"], "all")
        self.assertIn('CREATE DATABASE :"db" OWNER postgres;', provision["postgres-roles.sql"])
        self.assertIn('GRANT CONNECT ON DATABASE :"db" TO :"migration", :"runtime";',
                      provision["postgres-roles.sql"])

    def test_repeatable_bootstrap_and_external_routing(self):
        for mode, host in (("bundled", f"hiroute-postgres.{NAMESPACE}.svc"),
                           ("external", "postgres.example.internal")):
            with self.subTest(mode=mode):
                phases = self.values(mode, "workloads") + list(IMAGES)
                first = self.render(*phases, "--set-string", "bootstrap.runId=first")
                repeat = self.render(*phases, "--is-upgrade", "--set-string", "bootstrap.runId=retry")
                spec = pod(first["Job", "hiroute-bootstrap-first"])
                self.assert_hardened(spec, 10001)
                self.assertFalse(spec["automountServiceAccountToken"])
                self.assertIn(("Job", "hiroute-bootstrap-retry"), repeat)
                self.assertNotIn(("Job", "hiroute-bootstrap-first"), repeat)
                self.assertNotIn(("Deployment", "hiroute-management"), first)
                steps = spec["containers"][0]["command"][-1]
                self.assertLess(steps.index("bootstrap-control"), steps.index("bootstrap-observation"))
                self.assertLess(steps.index("bootstrap-observation"), steps.index("runtime.json probe"))
                runtime = json.loads(first["ConfigMap", "hiroute-pg-runtime-config"]["data"]["runtime.json"])
                migration = json.loads(first["ConfigMap", "hiroute-pg-migration-config-first"]["data"]["migration.json"])
                for config, role in [(runtime, "runtime"), (migration, "migration")]:
                    self.assertEqual(config["host"], host)
                    self.assertEqual(config["port"], 5432)
                    self.assertEqual(config["username"], f"hiroute_{role}")
                    self.assertEqual(config["password_file"], f"/run/pg-{role}/password")
                    self.assertEqual(config["ca_file"], "/run/pg-ca/ca.pem")
                if mode == "external":
                    self.assertTrue(all("hiroute-postgres" not in name for _, name in first))
                self.assert_no_secret_documents(first)

    def test_wal_scrape_port_is_optional_and_never_changes_service_routing(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=serving,management.walAuthority=reload"]
        default = self.render(*base)
        self.assertEqual(default, self.render(*base, "--set", "gateway.wal.metricsPort=null"))
        enabled = self.render(*base, "--set", "gateway.wal.metricsPort=9090")
        key = ("StatefulSet", "hiroute-gateway")
        gateway = by_name(pod(default[key])["containers"])["gateway"]
        self.assertNotIn("--wal-metrics-listen", gateway["args"])
        self.assertNotIn("wal-metrics", by_name(gateway["ports"]))
        observed = by_name(pod(enabled[key])["containers"])["gateway"]
        index = observed["args"].index("--wal-metrics-listen")
        self.assertEqual(observed["args"][index + 1], "0.0.0.0:9090")
        self.assertEqual(by_name(observed["ports"])["wal-metrics"]["containerPort"], 9090)
        for resource, obj in default.items():
            if resource[0] == "Service":
                self.assertEqual(enabled[resource], obj)
        for port in ("-1", "80", "8317", "65536"):
            with self.subTest(port=port):
                result = self.template(*base, "--set", f"gateway.wal.metricsPort={port}")
                self.assert_chart_error(result, "gateway.wal.metricsPort")

    def test_gateway_and_wal_staging(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        management = self.render(*base, "--set", "phase=management")
        self.assertNotIn(("StatefulSet", "hiroute-gateway"), management)
        stage = self.render(*base, "--set", "phase=gateway")
        static = self.render(*base, "--set", "phase=gateway,management.walAuthority=static")
        reload = self.render(*base, "--set", "phase=gateway,management.walAuthority=reload")
        serving = self.render(*base, "--set", "phase=serving,management.walAuthority=reload")
        controller = ("StatefulSet", "hiroute-gateway")
        self.assertEqual(stage[controller], serving[controller], "opening traffic must not recreate Gateway Pods")
        endpoint = ("Service", "hiroute-gateway")
        for phase, selector in [(stage, "closed"), (static, "closed"), (reload, "closed"), (serving, "accepted")]:
            self.assertEqual(phase[endpoint]["spec"]["selector"]["hiroute.io/traffic"], selector)
            self.assertEqual(phase[endpoint]["spec"]["type"], "ClusterIP")
            self.assert_no_secret_documents(phase)
            self.assertNotIn(("ConfigMap", "hiroute-wal-authority"), phase)
        self.assertEqual(serving["Service", "hiroute-gateway-headless"]["spec"]["clusterIP"], "None")
        sts = serving[controller]["spec"]
        self.assertEqual(sts["serviceName"], "hiroute-gateway-headless")
        self.assertEqual(sts["replicas"], 2)
        self.assertNotIn("hiroute.io/traffic", sts["template"]["metadata"]["labels"])
        self.assertEqual(sts["updateStrategy"], {"type": "OnDelete"})
        self.assertEqual(sts["persistentVolumeClaimRetentionPolicy"], {
            "whenDeleted": "Retain", "whenScaled": "Retain",
        })
        template = sts["volumeClaimTemplates"][0]
        self.assertEqual(template["metadata"]["name"], "wal")
        self.assertEqual(template["spec"]["resources"]["requests"]["storage"], "2Gi")
        self.assertEqual(serving["PodDisruptionBudget", "hiroute-gateway"]["spec"]["minAvailable"], 1)

        cfg = ("ConfigMap", "hiroute-management-config")
        deployment = ("Deployment", "hiroute-management")
        sync_only, v1, v2 = (json.loads(phase[cfg]["data"]["sync.json"]) for phase in (stage, static, reload))
        self.assertNotIn("usage_authority_file", sync_only)
        self.assertNotIn("tier2", sync_only)
        self.assertNotIn("usage_authority_reload", v1)
        self.assertTrue(v2["tier2"]["managed_capture"])
        self.assertEqual(v2["usage_authority_file"], "/run/authority/wal-authority.json")
        self.assertEqual(v2["usage_authority_reload"]["checkpoint_file"],
                         "/state/runtime/wal-authority-checkpoint.json")
        volumes = by_name(pod(serving[deployment])["volumes"])
        self.assertEqual(volumes["wal-authority"]["configMap"]["name"], "hiroute-wal-authority")
        self.assertNotIn("items", volumes["wal-authority"]["configMap"])
        self.assertFalse(any("migration" in name for name in volumes))
        self.assertNotIn("wal-authority", by_name(pod(stage[deployment])["volumes"]))
        self.assertNotEqual(stage[deployment]["spec"]["template"]["metadata"]["annotations"],
                            static[deployment]["spec"]["template"]["metadata"]["annotations"])
        self.assertEqual(serving["PersistentVolumeClaim", "hiroute-management-state"]
                         ["metadata"]["annotations"]["helm.sh/resource-policy"], "keep")
        self.assert_hardened(pod(serving[deployment]), 10001)

        gateway = pod(serving[controller])
        self.assert_hardened(gateway, 10001)
        self.assertFalse(gateway["automountServiceAccountToken"])
        self.assertNotIn("postgres", json.dumps(gateway))
        self.assertNotIn("hiroute-pg-", json.dumps(gateway))
        self.assertEqual({v["secret"]["secretName"] for v in gateway["volumes"] if "secret" in v},
                         {"hiroute-redis-gateway"})
        self.assertNotIn("--redis-content-key-file", gateway["containers"][0]["args"])
        self.assertNotIn("redis-content-key", by_name(gateway["containers"][0]["volumeMounts"]))
        token = by_name(gateway["volumes"])["control-identity"]["projected"]["sources"][1]["serviceAccountToken"]
        self.assertEqual(token["audience"], "hiroute-control-v1")
        self.assertIn(f"https://management.{NAMESPACE}.svc:7443", gateway["containers"][0]["args"])
        self.assertEqual(gateway["containers"][0]["readinessProbe"]["httpGet"]["path"], "/_hiroute/ready")
        subjects = serving["ClusterRoleBinding", f"{NAMESPACE}-hiroute-tokenreview"]["subjects"]
        self.assertEqual(subjects, [{"kind": "ServiceAccount", "name": "hiroute-management",
                                     "namespace": NAMESPACE}])
        self.assertEqual(serving["ClusterRole", f"{NAMESPACE}-hiroute-tokenreview"]["rules"],
                         [{"apiGroups": ["authentication.k8s.io"], "resources": ["tokenreviews"],
                           "verbs": ["create"]}])

    def test_independent_app_identity_and_content_encryption(self):
        for mode in ("bundled", "external"):
            base = self.values(mode, "workloads") + list(IMAGES)
            for nonroot in (True, False):
                identity = f"securityContext.runAsNonRoot={str(nonroot).lower()}"
                job = self.render(*base, "--set", f"bootstrap.runId=identity,{identity}")
                bootstrap = pod(job["Job", "hiroute-bootstrap-identity"])
                for encrypted in (False, True):
                    with self.subTest(pg=mode, nonroot=nonroot, encrypted=encrypted):
                        # A stored new-style Secret name alone must never enable history encryption.
                        args = (f"phase=serving,management.walAuthority=static,{identity},"
                                f"redis.contentEncryption.enabled={str(encrypted).lower()},"
                                "redis.contentEncryption.existingSecret=history-key")
                        objects = self.render(*base, "--is-upgrade", "--set", args)
                        gateway = pod(objects["StatefulSet", "hiroute-gateway"])
                        management = pod(objects["Deployment", "hiroute-management"])
                        for spec in (bootstrap, management, gateway):
                            if nonroot:
                                self.assert_hardened(spec, 10001)
                            else:
                                self.assertEqual(spec["securityContext"], {
                                    "runAsNonRoot": False, "fsGroup": 10001,
                                    "fsGroupChangePolicy": "OnRootMismatch",
                                    "seccompProfile": {"type": "RuntimeDefault"},
                                })
                                self.assertEqual(spec["containers"][0]["securityContext"], {
                                    "allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                    "capabilities": {"drop": ["ALL"]},
                                })
                        if mode == "bundled":
                            self.assert_hardened(pod(objects["Deployment", "hiroute-postgres"]), 70)
                        self.assert_no_secret_documents(objects)
                        self.assertNotIn("history-key", json.dumps([bootstrap, management]))
                        container = gateway["containers"][0]
                        flags = container["args"]
                        volumes = by_name(gateway["volumes"])
                        mounts = by_name(container["volumeMounts"])
                        self.assertTrue(flags[flags.index("--redis-url") + 1].startswith("rediss://"))
                        for flag, filename in [("--redis-ca-file", "ca.pem"),
                                               ("--redis-password-file", "password")]:
                            self.assertEqual(flags[flags.index(flag) + 1], "/var/run/hiroute/redis/" + filename)
                        self.assertEqual(volumes["redis-credentials"]["secret"]["secretName"],
                                         "hiroute-redis-gateway")
                        if encrypted:
                            self.assertEqual(flags.count("--redis-content-key-file"), 1)
                            self.assertEqual(flags[flags.index("--redis-content-key-file") + 1],
                                             "/var/run/hiroute/redis-content/content.key")
                            self.assertEqual(volumes["redis-content-key"]["secret"], {
                                "secretName": "history-key", "defaultMode": 0o440,
                                "items": [{"key": "content.key", "path": "content.key"}],
                            })
                            self.assertTrue(mounts["redis-content-key"]["readOnly"])
                        else:
                            self.assertNotIn("redis-content-key", volumes)
                            self.assertNotIn("redis-content-key", mounts)
                            self.assertNotIn("history-key", json.dumps(gateway))
                            self.assertNotIn("redis-content", json.dumps(flags))

    def test_legacy_content_secret_keeps_encryption_on_upgrade(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade", "--set"]
        legacy = self.render(*base, "phase=gateway,redis.contentKeySecret=old-key")
        current = self.render(*base, "phase=gateway,redis.contentEncryption.enabled=true,"
                              "redis.contentEncryption.existingSecret=old-key")
        self.assertEqual(legacy["StatefulSet", "hiroute-gateway"], current["StatefulSet", "hiroute-gateway"])

    def test_upgrade_keeps_gateway_and_references_existing_claims(self):
        base = self.values("bundled", "workloads") + list(IMAGES)
        stage = self.render(*base, "--is-upgrade", "--set",
                            "phase=gateway,management.paused=true,management.walAuthority=reload",
                            "--set-string", "bootstrap.runId=upgrade-1",
                            "--set", "postgresql.bundled.storage.existingClaim=held-db,"
                                     "management.storage.existingClaim=held-management",
                            namespace="other-namespace")
        self.assertFalse(any(kind == "PersistentVolumeClaim" for kind, _ in stage))
        self.assertEqual(stage["Deployment", "hiroute-management"]["spec"]["replicas"], 0)
        self.assertEqual(stage["StatefulSet", "hiroute-gateway"]["spec"]["replicas"], 2)
        self.assertIn(("Job", "hiroute-bootstrap-upgrade-1"), stage)
        for deploy, volume, claim in [("hiroute-postgres", "data", "held-db"),
                                      ("hiroute-management", "state", "held-management")]:
            volumes = by_name(pod(stage["Deployment", deploy])["volumes"])
            self.assertEqual(volumes[volume]["persistentVolumeClaim"]["claimName"], claim)
        self.assertIn(("ClusterRole", "other-namespace-hiroute-tokenreview"), stage)

    def registrar_values(self):
        return self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=gateway,management.walAuthority=reload,walRegistrar.enabled=true",
            "--set", "walRegistrar.image=example.invalid/render/registrar@sha256:" + "e" * 64,
            "--set", "walRegistrar.managementPod=hiroute-management-abcdef1234-abcde",
            "--set", "walRegistrar.authorityUID=00000000-0000-0000-0000-000000000001",
            "--set", "walRegistrar.gatewayStatefulSetUID=00000000-0000-0000-0000-000000000002",
            "--set", "walRegistrar.managementDeploymentUID=00000000-0000-0000-0000-000000000003",
        ]

    def test_registrar_is_opt_in_and_does_not_change_business_workloads(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=gateway,management.walAuthority=reload"]
        disabled = self.render(*base)
        legacy = self.render(*base, "--set", "walRegistrar=null")
        self.assertEqual(disabled, legacy)
        self.assertFalse(any(name == "hiroute-wal-registrar" for _, name in disabled))
        preview = self.render(*self.registrar_values())
        self.assertEqual(set(preview) - set(disabled), {
            (kind, "hiroute-wal-registrar") for kind in ("Deployment", "ServiceAccount", "Role", "RoleBinding")})
        for key, document in disabled.items():
            self.assertEqual(preview[key], document, key)
        self.assertNotIn(("ConfigMap", "hiroute-wal-authority"), preview)

    def test_registrar_has_scoped_rbac_and_fixed_nonroot_runtime(self):
        base = self.registrar_values()
        preview = self.render(*base, "--set", "securityContext.runAsNonRoot=false")
        name = "hiroute-wal-registrar"
        workload = preview["Deployment", name]
        self.assertEqual(workload["spec"]["replicas"], 1)
        self.assertEqual(workload["spec"]["strategy"], {"type": "Recreate"})
        spec = pod(workload)
        self.assert_hardened(spec, 10001)
        self.assertTrue(spec["automountServiceAccountToken"])
        self.assertFalse(spec["enableServiceLinks"])
        self.assertEqual(spec["serviceAccountName"], name)
        self.assertEqual(spec["volumes"], [{"name": "tmp", "emptyDir": {"sizeLimit": "32Mi"}}])
        container, = spec["containers"]
        self.assertEqual(container["volumeMounts"], [{"name": "tmp", "mountPath": "/tmp"}])
        self.assertEqual(container["command"], ["python3", "-I", "-B", "-u",
            "/opt/hiroute/enterprise-wal-registration.py", "watch", "--in-cluster",
            "--interval-seconds", "30"])
        self.assertEqual(container["readinessProbe"]["exec"]["command"], ["python3", "-I", "-B",
            "/opt/hiroute/enterprise-wal-registration.py", "registrar-ready"])
        env = by_name(container["env"])
        self.assertEqual(env["NS"]["valueFrom"], {"fieldRef": {"fieldPath": "metadata.namespace"}})
        self.assertEqual(env["WORKSPACE"]["value"], "enterprise/main")
        self.assertEqual(env["WAL_MANAGEMENT_POD"]["value"], "hiroute-management-abcdef1234-abcde")
        for key, suffix in (("WAL_AUTHORITY_UID", 1), ("WAL_GATEWAY_UID", 2), ("WAL_MANAGEMENT_UID", 3)):
            self.assertEqual(env[key]["value"], f"00000000-0000-0000-0000-{suffix:012d}")
        self.assertEqual(env["HOME"]["value"], "/tmp")
        self.assertFalse(set(env) & {"KUBECONFIG", "KUBE_CONTEXT", "GOOGLE_APPLICATION_CREDENTIALS"})
        self.assertFalse(preview["ServiceAccount", name]["automountServiceAccountToken"])
        binding = preview["RoleBinding", name]
        self.assertEqual(binding["roleRef"], {"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": name})
        self.assertEqual(binding["subjects"], [{"kind": "ServiceAccount", "name": name, "namespace": NAMESPACE}])
        rules = preview["Role", name]["rules"]
        targets = ["hiroute-gateway-0", "hiroute-gateway-1", "hiroute-management-abcdef1234-abcde"]
        self.assertEqual(rules, [
            {"apiGroups": [""], "resources": ["pods"], "verbs": ["list"]},
            {"apiGroups": [""], "resources": ["pods"], "resourceNames": targets, "verbs": ["get"]},
            {"apiGroups": [""], "resources": ["pods/exec"], "resourceNames": targets, "verbs": ["get", "create"]},
            {"apiGroups": [""], "resources": ["persistentvolumeclaims"],
             "resourceNames": ["wal-hiroute-gateway-0", "wal-hiroute-gateway-1"], "verbs": ["get"]},
            {"apiGroups": ["apps"], "resources": ["deployments"], "resourceNames": ["hiroute-management"], "verbs": ["get"]},
            {"apiGroups": ["apps"], "resources": ["statefulsets"], "resourceNames": ["hiroute-gateway"], "verbs": ["get"]},
            {"apiGroups": [""], "resources": ["configmaps"],
             "resourceNames": ["hiroute-management-config", "hiroute-wal-authority"], "verbs": ["get"]},
        ])
        active = self.render(*base, "--set", "walRegistrar.apply=true,walRegistrar.intervalSeconds=60")
        self.assertEqual(active["Role", name]["rules"], rules + [{"apiGroups": [""], "resources": ["configmaps"],
            "resourceNames": ["hiroute-wal-authority"], "verbs": ["patch"]}])
        self.assertEqual(pod(active["Deployment", name])["containers"][0]["command"][-3:],
                         ["--interval-seconds", "60", "--apply"])
        self.assert_no_secret_documents(active)

    def test_registrar_rejects_unqualified_settings(self):
        base = self.registrar_values()
        cases = [
            ("phase=management", "gateway or serving phase"),
            ("phase=database", "gateway or serving phase"),
            ("management.walAuthority=static", "reload WAL authority"),
            ("management.walAuthority=sync-only", "reload WAL authority"),
            ("management.paused=true", "active Management"),
            ("walRegistrar.image=", "set walRegistrar.image"),
            ("walRegistrar.image=example.invalid/registrar:latest", "walRegistrar.image"),
            ("walRegistrar.managementPod=", "set walRegistrar.managementPod"),
            ("walRegistrar.managementPod=hiroute-postgres-0", "walRegistrar.managementPod"),
            ("walRegistrar.managementPod=hiroute-management-*", "walRegistrar.managementPod"),
            ("walRegistrar.authorityUID=", "set walRegistrar.authorityUID"),
            ("walRegistrar.gatewayStatefulSetUID=", "set walRegistrar.gatewayStatefulSetUID"),
            ("walRegistrar.managementDeploymentUID=", "set walRegistrar.managementDeploymentUID"),
            ("walRegistrar.authorityUID=not-a-uid", "walRegistrar.authorityUID"),
            ("walRegistrar.intervalSeconds=9", "walRegistrar.intervalSeconds"),
            ("walRegistrar.intervalSeconds=601", "walRegistrar.intervalSeconds"),
            ("walRegistrar.unknown=true", "Additional property unknown"),
        ]
        for value, error in cases:
            with self.subTest(value=value):
                result = self.template(*base, "--set", value)
                self.assert_chart_error(result, error)
        for key in ("enabled", "apply"):
            with self.subTest(key=key):
                result = self.template(*base, "--set-string", f"walRegistrar.{key}=false")
                self.assert_chart_error(result, f"walRegistrar.{key}")

    def test_invalid_values_fail_closed(self):
        base = self.values("external", "workloads") + list(IMAGES)
        cases = [
            ("missing PG mode", [], "postgresql.mode"),
            ("mixed PG modes", base + self.values("bundled"), "empty postgresql.external"),
            ("missing bundled image family", self.values("bundled") +
             ["--set", "postgresql.bundled.distribution=null"], "distribution"),
            ("unsupported bundled image family", self.values("bundled") +
             ["--set", "postgresql.bundled.distribution=ubuntu"], "distribution"),
            ("identical roles", base + ["--set", "postgresql.runtimeRole=hiroute_migration"], "roles must differ"),
            ("shared credentials", base + ["--set", "phase=gateway,redis.existingSecret=hiroute-pg-runtime"],
             "separate Secret objects"),
            ("missing history key", base + ["--set", "phase=gateway,redis.contentEncryption.enabled=true"],
             "redis.contentEncryption.existingSecret"),
            ("reused history key", base + ["--set", "phase=gateway,redis.contentEncryption.enabled=true,"
                                           "redis.contentEncryption.existingSecret=hiroute-redis-gateway"],
             "separate Secret objects"),
            ("ambiguous history key", base + ["--set", "phase=gateway,redis.contentKeySecret=old-key,"
                                               "redis.contentEncryption.existingSecret=new-key"],
             "disagree"),
            ("string content switch", base + ["--set-string", "redis.contentEncryption.enabled=false"],
             "redis.contentEncryption.enabled"),
            ("string security switch", base + ["--set-string", "securityContext.runAsNonRoot=false"],
             "securityContext.runAsNonRoot"),
            ("missing Gateway image", self.values("external", "workloads") + list(IMAGES[:2]) +
             ["--set", "phase=gateway"], "set gateway.image"),
            ("plaintext Redis", base + ["--set", "phase=gateway,redis.url=redis://redis.example.internal:6379/0"],
             "redis.url"),
            ("credential-bearing endpoint", base + ["--set", "postgresql.external.host=user@postgres.example.internal"],
             "postgresql.external"),
            ("inline password", base + ["--set", "postgresql.password=forbidden-inline-input"],
             "Additional property password"),
            ("bootstrap beside Management", base + ["--set", "phase=management,bootstrap.runId=next"],
             "paused Management"),
            ("serving before authority", base + ["--is-upgrade", "--set", "phase=serving"], "installed WAL authority"),
            ("serving on fresh install", base + ["--set", "phase=serving,management.walAuthority=static"],
             "upgrade after staged WAL acceptance"),
            ("invalid storage", base + ["--set", "gateway.wal.size=0Gi"], "gateway.wal.size"),
        ]
        for description, args, error in cases:
            with self.subTest(case=description):
                result = self.template(*args)
                self.assert_chart_error(result, error)


if __name__ == "__main__":
    unittest.main(verbosity=2)
