#!/usr/bin/env python3
"""Offline Helm lint and rendered-manifest regressions. No cluster is accessed."""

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
    "data" (dict "objects" ($objects | mustToJson) "nested" (.Files.Get "nested.yaml" | fromYaml | mustToJson)) | mustToJson }}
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
        return self.decode(manifest, namespace)

    def decode(self, manifest, namespace):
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
                               "--set", "phase=gateway"))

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

    def render_bootstrap_revision(self, revision, *args):
        # helm template fixes Release.Revision at 1. Inject a later revision into
        # a disposable copy to exercise Helm upgrade naming and volume references.
        with tempfile.TemporaryDirectory(prefix="hiroute-revision-") as directory:
            chart = Path(directory) / "chart"
            shutil.copytree(CHART, chart)
            bootstrap = chart / "templates/bootstrap.yaml"
            bootstrap.write_text('{{- $_ := set .Release "Revision" ' + str(revision) + ' -}}\n' +
                                 bootstrap.read_text())
            manifest = self.success(self.helm("template", "hiroute", chart, "--is-upgrade",
                                             "--namespace", NAMESPACE, *args))
            return self.decode(manifest, NAMESPACE)

    def test_repeatable_bootstrap_and_external_routing(self):
        for mode, host in (("bundled", f"hiroute-postgres.{NAMESPACE}.svc"),
                           ("external", "postgres.example.internal")):
            with self.subTest(mode=mode):
                phases = self.values(mode, "workloads") + list(IMAGES)
                first = self.render(*phases, "--set", "bootstrap.enabled=true")
                repeat = self.render_bootstrap_revision(2, *phases, "--set", "phase=database,bootstrap.enabled=true")
                again = self.render_bootstrap_revision(3, *phases, "--set", "phase=database,bootstrap.enabled=true")
                self.assertEqual(first, self.render(*phases, "--set", "bootstrap.enabled=true"))
                for revision, rendered in ((1, first), (2, repeat), (3, again)):
                    name = f"hiroute-bootstrap-r{revision}"
                    migration_name = f"hiroute-pg-migration-config-r{revision}"
                    self.assertIn(("Job", name), rendered)
                    self.assertIn(("ConfigMap", migration_name), rendered)
                    self.assertEqual(sum(kind == "Job" for kind, _ in rendered), 1)
                    self.assertEqual(by_name(pod(rendered["Job", name])["volumes"])
                                     ["pg-migration-config"]["configMap"]["name"], migration_name)
                spec = pod(first["Job", "hiroute-bootstrap-r1"])
                self.assertEqual(first["Job", "hiroute-bootstrap-r1"]["spec"]["activeDeadlineSeconds"], 600)
                self.assert_hardened(spec, 10001)
                self.assertFalse(spec["automountServiceAccountToken"])
                self.assertNotIn("hiroute-node-ca", json.dumps(spec))
                self.assertNotIn("ca.key", json.dumps(spec))
                self.assertNotIn(("Deployment", "hiroute-management"), first)
                steps = spec["containers"][0]["command"][-1]
                self.assertLess(steps.index("bootstrap-control"), steps.index("bootstrap-observation"))
                self.assertLess(steps.index("bootstrap-observation"), steps.index("runtime.json probe"))
                runtime = json.loads(first["ConfigMap", "hiroute-pg-runtime-config"]["data"]["runtime.json"])
                migration = json.loads(first["ConfigMap", "hiroute-pg-migration-config-r1"]["data"]["migration.json"])
                for config, role in [(runtime, "runtime"), (migration, "migration")]:
                    self.assertEqual(config["host"], host)
                    self.assertEqual(config["port"], 5432)
                    self.assertEqual(config["username"], f"hiroute_{role}")
                    self.assertEqual(config["password_file"], f"/run/pg-{role}/password")
                    self.assertEqual(config["ca_file"], "/run/pg-ca/ca.pem")
                    self.assertEqual(config["acquire_timeout_ms"], 1000)
                    self.assertEqual(config["connect_timeout_ms"], 2000)
                if mode == "external":
                    self.assertTrue(all("hiroute-postgres" not in name for _, name in first))
                self.assert_no_secret_documents(first)

    def test_phase_and_bootstrap_advanced_defaults_and_nulls(self):
        base = self.values("external", "workloads") + list(IMAGES)
        source = CHART.joinpath("values.yaml").read_text()
        self.assertNotIn("\nphase:", source)
        self.assertNotIn("\nbootstrap:", source)
        default = self.render(*base)
        self.assertNotIn(("Deployment", "hiroute-management"), default)
        self.assertFalse(any(kind == "Job" or name.startswith("hiroute-pg-migration-config-")
                             for kind, name in default))
        for setting in ("phase=null", "bootstrap=null", "bootstrap.enabled=false",
                        "bootstrap.enabled=null", "phase=database"):
            with self.subTest(setting=setting):
                self.assertEqual(default, self.render(*base, "--set", setting))
        self.assertEqual(default, self.render(*base, "--set-json", "bootstrap={}"))
        self.assertEqual(default, self.render(*base, "--is-upgrade", "--set", "phase=database"))
        for extra in ([], ["--set", "phase=null"]):
            self.assert_chart_error(self.template(*base, "--is-upgrade", *extra),
                                    "explicit phase on upgrade")
        self.assert_chart_error(self.template(*base, "--set", "bootstrap.runId=old"),
                                "Additional property runId")
        for setting in ("bootstrap.enabled=true,bootstrap.activeDeadlineSeconds=null",
                        "bootstrap.enabled=true"):
            enabled = self.render(*base, "--set", setting)
            self.assertEqual(enabled["Job", "hiroute-bootstrap-r1"]["spec"]["activeDeadlineSeconds"], 600)
        custom = self.render(*base, "--set", "bootstrap.enabled=true,bootstrap.activeDeadlineSeconds=900")
        self.assertEqual(custom["Job", "hiroute-bootstrap-r1"]["spec"]["activeDeadlineSeconds"], 900)
        for phase in ("management", "gateway", "serving"):
            with self.subTest(phase=phase):
                self.assert_chart_error(self.template(*base, "--is-upgrade", "--set",
                                        f"phase={phase},bootstrap.enabled=true"), "paused Management")
        self.assert_chart_error(self.template(*base, "--is-upgrade", "--set",
                                "phase=serving,management.paused=true,bootstrap.enabled=true"),
                                "serving requires active Management")
        paused = self.render(*base, "--is-upgrade", "--set",
                             "phase=management,management.paused=true,bootstrap.enabled=true")
        self.assertEqual(paused["Deployment", "hiroute-management"]["spec"]["replicas"], 0)
        self.assertIn(("Job", "hiroute-bootstrap-r1"), paused)
        for setting in ("bootstrap.activeDeadlineSeconds=0",
                        "bootstrap.enabled=invalid", "phase=unknown", "phase="):
            self.assertNotEqual(self.template(*base, "--set", setting).returncode, 0)

    def test_usage_scrape_port_is_automatic_and_never_changes_service_routing(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=serving"]
        default = self.render(*base)
        gateway = by_name(pod(default["Deployment", "hiroute-gateway"])["containers"])["gateway"]
        self.assertEqual(by_name(gateway["ports"])["usage-metrics"]["containerPort"], 9317)
        for flag in ("--usage-metrics-listen", "--usage-buffer-max-bytes", "--usage-buffer-max-batches"):
            self.assertNotIn(flag, gateway["args"])
        self.assertNotIn(("ConfigMap", "hiroute-usage-monitor"), default)
        for (kind, _), resource in default.items():
            if kind == "Service":
                self.assertNotIn("usage-metrics", by_name(resource["spec"]["ports"]))
                self.assertNotIn(9317, [port["port"] for port in resource["spec"]["ports"]])
        for old in ("{}", "metricsPort=0", "metricsPort=9090", "maxBufferBytes=1024",
                    "maxBufferBatches=16", "monitoring.enabled=true"):
            with self.subTest(old=old):
                path = f"gateway.directUsage={old}" if old == "{}" else f"gateway.directUsage.{old}"
                self.assert_chart_error(self.template(*base, "--set", path),
                                        "Additional property directUsage")

    def decode_yaml(self, document):
        self.decoder.joinpath("nested.yaml").write_text(document, encoding="utf-8")
        value = self.success(self.helm("template", "decode", self.decoder))
        config = json.loads(next(line for line in value.splitlines() if line.startswith("{")))
        return json.loads(config["data"]["nested"])

    def test_direct_monitoring_discovers_each_pod_and_alerts_without_public_service(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        settings = ["--set", "monitoring.enabled=true,"
                    "monitoring.serviceAccount=prometheus,"
                    "monitoring.namespace=monitoring"]
        quiet = self.render(*base, "--set", "phase=serving")
        self.assertNotIn(("ConfigMap", "hiroute-usage-monitor"), quiet)
        for phase in ("database", "management"):
            self.assertNotIn(("ConfigMap", "hiroute-usage-monitor"),
                             self.render(*base, "--set", f"phase={phase}", *settings))
        rendered = self.render(*base, "--set", "phase=serving", *settings)
        self.assertEqual(rendered[("Service", "hiroute-gateway")],
                         quiet[("Service", "hiroute-gateway")])
        config = rendered[("ConfigMap", "hiroute-usage-monitor")]["data"]
        scrape = self.decode_yaml(config["prometheus.yaml"])
        self.assertEqual(scrape["rule_files"], ["/etc/hiroute-usage/rules.yaml"])
        job, = scrape["scrape_configs"]
        self.assertEqual(job["job_name"], f"hiroute-usage-{NAMESPACE}")
        self.assertEqual(job["kubernetes_sd_configs"],
                         [{"role": "pod", "namespaces": {"names": [NAMESPACE]}}])
        selectors = {tuple(rule["source_labels"]): rule for rule in job["relabel_configs"]}
        self.assertEqual(selectors[("__meta_kubernetes_pod_container_port_name",)]["regex"],
                         "usage-metrics")
        self.assertEqual(selectors[("__meta_kubernetes_pod_phase",)]["regex"], "Running")
        self.assertEqual(selectors[("__meta_kubernetes_pod_uid",)]["target_label"], "pod_uid")
        role = rendered[("Role", "hiroute-usage-monitor")]
        self.assertEqual(role["rules"],
                         [{"apiGroups": [""], "resources": ["pods"],
                           "verbs": ["get", "list", "watch"]}])
        subject, = rendered[("RoleBinding", "hiroute-usage-monitor")]["subjects"]
        self.assertEqual(subject, {"kind": "ServiceAccount", "name": "prometheus",
                                   "namespace": "monitoring"})
        rules = self.decode_yaml(config["rules.yaml"])["groups"][0]["rules"]
        self.assertEqual({rule["alert"] for rule in rules},
                         {"HiRouteUsageDropped", "HiRouteUsageProducerDropped", "HiRouteUsageRejected",
                          "HiRouteUsageBacklog", "HiRouteUsageScrapeUnavailable"})
        for rule in rules:
            self.assertIn(f'job="hiroute-usage-{NAMESPACE}"', rule["expr"])
        producer = next(rule for rule in rules if rule["alert"] == "HiRouteUsageProducerDropped")
        self.assertIn("increase(hiroute_usage_producer_dropped_total{", producer["expr"])
        self.assertEqual(producer["labels"]["severity"], "critical")
        unavailable = next(rule for rule in rules if rule["alert"] == "HiRouteUsageScrapeUnavailable")
        self.assertIn("absent(up", unavailable["expr"])
        self.assertIn("unless on(job,instance)", unavailable["expr"])
        self.assertEqual(unavailable["for"], "2m")

    def test_monitoring_requires_an_explicit_collector_identity(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=serving,monitoring.enabled=true"]
        self.assert_chart_error(self.template(*base), "monitoring.serviceAccount")
        self.assert_chart_error(self.template(*base, "--set", "monitoring.serviceAccount=prometheus"),
                                "monitoring.namespace")
        for removed in ("metricsPort=9090", "maxBufferBytes=1024", "maxBufferBatches=16"):
            self.assert_chart_error(self.template(*base, "--set", f"monitoring.{removed}"),
                                    f"Additional property {removed.split('=')[0]}")

    def test_management_billing_shadow_defaults_off_and_mounts_only_management(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        config = {"workspaces": ["enterprise/main", "enterprise/research"],
                  "username": "hiroute-management-billing", "existingSecret": "hiroute-redis-billing"}
        enabled_options = ["--set-json", "management.billingShadow=" + json.dumps(config)]
        for phase in ("management", "gateway", "serving"):
            with self.subTest(phase=phase):
                options = base + ["--set", "phase=" + phase]
                default = self.render(*options)
                default_sync = json.loads(default["ConfigMap", "hiroute-management-config"]["data"]["sync.json"])
                self.assertNotIn("billing_shadow", default_sync)
                self.assertNotIn("redis-billing", by_name(pod(default["Deployment", "hiroute-management"])["volumes"]))
                enabled = self.render(*options, *enabled_options)
                sync = json.loads(enabled["ConfigMap", "hiroute-management-config"]["data"]["sync.json"])
                self.assertEqual(sync["billing_shadow"], {
                    "workspaces": config["workspaces"],
                    "redis": {
                        "url": "rediss://redis.example.internal:6379/0",
                        "prefix": "hiroute:enterprise:main:", "username": config["username"],
                        "password_file": "/run/redis-billing/password", "ca_file": "/run/redis-billing/ca.pem",
                        "connection_timeout_ms": 2000, "operation_timeout_ms": 200, "max_in_flight": 32,
                    },
                })
                deployment = enabled["Deployment", "hiroute-management"]
                spec = pod(deployment)
                self.assertEqual(by_name(spec["volumes"])["redis-billing"]["secret"], {
                    "secretName": config["existingSecret"], "defaultMode": 0o440,
                    "items": [{"key": "password", "path": "password"}, {"key": "ca.pem", "path": "ca.pem"}],
                })
                self.assertEqual(by_name(spec["containers"][0]["volumeMounts"])["redis-billing"], {
                    "name": "redis-billing", "mountPath": "/run/redis-billing", "readOnly": True,
                })
                self.assertNotEqual(deployment["spec"]["template"]["metadata"]["annotations"]["checksum/sync-config"],
                                    default["Deployment", "hiroute-management"]["spec"]["template"]["metadata"]["annotations"]["checksum/sync-config"])
                for (kind, name), value in enabled.items():
                    if kind in ("Deployment", "Job") and name != "hiroute-management":
                        self.assertNotIn(config["existingSecret"], json.dumps(pod(value)))
                self.assert_no_secret_documents(enabled)
        bootstrap = self.render(*base, *enabled_options, "--set", "phase=database,bootstrap.enabled=true")
        self.assertNotIn("redis-billing", by_name(pod(bootstrap["Job", "hiroute-bootstrap-r1"])["volumes"]))

    def test_management_billing_shadow_rejects_incomplete_and_shared_credentials(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--set", "phase=management"]
        config = {"workspaces": ["enterprise/main"], "username": "hiroute-management-billing",
                  "existingSecret": "hiroute-redis-billing"}
        for field in config:
            with self.subTest(missing=field):
                incomplete = dict(config)
                incomplete[field] = [] if field == "workspaces" else ""
                self.assert_chart_error(self.template(*base, "--set-json", "management.billingShadow=" + json.dumps(incomplete)),
                                        "management.billingShadow." + field)
        for setting, expected in [
            ("management.billingShadow.username=hiroute-gateway", "billing Redis username must differ"),
            ("management.billingShadow.existingSecret=hiroute-redis-gateway", "billing Redis Secret must differ"),
            ("management.billingShadow.existingSecret=hiroute-pg-runtime", "separate Secret objects"),
            ("redis.deletion.username=hiroute-management-billing,redis.deletion.existingSecret=hiroute-redis-deletion",
             "billing Redis username must differ"),
            ("redis.deletion.username=hiroute-deletion,redis.deletion.existingSecret=hiroute-redis-billing",
             "billing Redis Secret must differ"),
            ("redis.contentEncryption.enabled=true,redis.contentEncryption.existingSecret=hiroute-redis-billing",
             "billing Redis Secret must differ"),
            ("redis.url=", "redis.url"),
            ("redis.prefix=", "redis.prefix"),
        ]:
            with self.subTest(setting=setting):
                self.assert_chart_error(self.template(*base, "--set-json", "management.billingShadow=" + json.dumps(config),
                                                       "--set", setting), expected)
        for changed, expected in [
            ({"workspaces": ["enterprise/main", "enterprise/main"]}, "management.billingShadow.workspaces"),
            ({"workspaces": ["bad workspace"]}, "management.billingShadow.workspaces"),
            ({"workspaces": ["*"]}, "management.billingShadow.workspaces"),
            ({"password": "inline"}, "Additional property password"),
        ]:
            with self.subTest(invalid=changed):
                self.assert_chart_error(self.template(*base, "--set-json", "management.billingShadow=" + json.dumps(config | changed)), expected)
        self.assert_chart_error(self.template(*base, "--set", "gateway.billingShadow=true"),
                                "Additional property billingShadow")
        gateway = [{"name": "research", "workspace": "enterprise/research", "joinTokenSecret": "research-enrollment",
                    "redis": {"username": config["username"], "existingSecret": "research-redis"}}]
        for field, value in [("username", config["username"]), ("existingSecret", config["existingSecret"])]:
            with self.subTest(gateway_override=field):
                gateway[0]["redis"] = {"username": "research-gateway", "existingSecret": "research-redis", field: value}
                self.assert_chart_error(self.template(*base, "--set-json", "management.billingShadow=" + json.dumps(config),
                                                       "--set-json", "gateways=" + json.dumps(gateway)),
                                        "billing Redis " + ("username" if field == "username" else "Secret") + " must differ")

    def test_management_deletion_redis_is_optional_and_uses_a_separate_identity(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        options = ["--set", "redis.deletion.username=hiroute-management-session,"
                   "redis.deletion.existingSecret=hiroute-redis-deletion"]
        for phase in ("management", "gateway", "serving"):
            with self.subTest(phase=phase):
                default = self.render(*base, "--set", f"phase={phase}")
                enabled = self.render(*base, "--set", f"phase={phase}", *options)
                key = ("Deployment", "hiroute-management")
                config = ("ConfigMap", "hiroute-management-config")
                self.assertNotIn("deletion_redis", json.loads(default[config]["data"]["sync.json"]))
                self.assertEqual(default[key]["spec"]["template"]["metadata"]["annotations"]
                                 ["hiroute.io/shared-deletion"], "not-configured")
                self.assertNotIn("redis-deletion", by_name(pod(default[key])["volumes"]))
                sync = json.loads(enabled[config]["data"]["sync.json"])
                self.assertEqual(sync["deletion_redis"], {
                    "url": "rediss://redis.example.internal:6379/0",
                    "prefix": "hiroute:enterprise:main:", "username": "hiroute-management-session",
                    "password_file": "/run/redis-deletion/password", "ca_file": "/run/redis-deletion/ca.pem",
                    "connection_timeout_ms": 2000, "operation_timeout_ms": 5000, "max_in_flight": 8,
                })
                self.assertEqual(enabled[key]["spec"]["template"]["metadata"]["annotations"]
                                 ["hiroute.io/shared-deletion"], "configured")
                spec = pod(enabled[key])
                self.assertEqual(by_name(spec["volumes"])["redis-deletion"]["secret"], {
                    "secretName": "hiroute-redis-deletion", "defaultMode": 0o440,
                    "items": [{"key": "password", "path": "password"}, {"key": "ca.pem", "path": "ca.pem"}],
                })
                self.assertEqual(by_name(spec["containers"][0]["volumeMounts"])["redis-deletion"], {
                    "name": "redis-deletion", "mountPath": "/run/redis-deletion", "readOnly": True,
                })
                self.assert_no_secret_documents(enabled)
                if phase != "management":
                    self.assertEqual(enabled["Deployment", "hiroute-gateway"],
                                     default["Deployment", "hiroute-gateway"])
        # The initialization identity never receives the deletion credential.
        bootstrap = self.render(*base, "--set", "phase=database,bootstrap.enabled=true", *options)
        self.assertNotIn("redis-deletion", by_name(pod(bootstrap["Job", "hiroute-bootstrap-r1"])["volumes"]))
        bundled = self.render(*self.values("bundled", "workloads"), *IMAGES,
                              "--is-upgrade", "--set", "phase=serving", *options)
        for component in ("hiroute-postgres", "hiroute-gateway"):
            self.assertNotIn("hiroute-redis-deletion", json.dumps(pod(bundled["Deployment", component])))
        default = self.render(*base, "--set", "phase=management")
        self.assertEqual(default, self.render(*base, "--set", "phase=management,redis.deletion=null"))


    def test_management_deletion_redis_rejects_incomplete_or_shared_credentials(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=management"]
        for setting, error in [
            ("redis.deletion.username=hiroute-management-session", "redis.deletion.existingSecret"),
            ("redis.deletion.existingSecret=hiroute-redis-deletion", "redis.deletion.username"),
            ("redis.deletion.username=hiroute-gateway,redis.deletion.existingSecret=hiroute-redis-deletion",
             "deletion Redis username must differ"),
            ("redis.deletion.username=hiroute-management-session,redis.deletion.existingSecret=hiroute-redis-gateway",
             "deletion Redis Secret must differ"),
            ("redis.deletion.username=hiroute-management-session,redis.deletion.existingSecret=hiroute-pg-runtime",
             "separate Secret objects"),
            ("redis.deletion.username=hiroute-management-session,redis.deletion.existingSecret=hiroute-redis-deletion,redis.url=",
             "set redis.url"),
            ("redis.deletion.username=hiroute-management-session,redis.deletion.existingSecret=hiroute-redis-deletion,redis.prefix=",
             "set redis.prefix"),
            ("redis.deletion.username=hiroute-management-session,redis.deletion.existingSecret=history-key,"
             "redis.contentEncryption.enabled=true,redis.contentEncryption.existingSecret=history-key",
             "deletion Redis Secret must differ"),
            ("redis.deletion.password=inline", "Additional property password"),
        ]:
            with self.subTest(setting=setting):
                self.assert_chart_error(self.template(*base, "--set", setting), error)

    def test_management_probes_complete_tls_on_loopback(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        for phase in ("management", "gateway", "serving"):
            with self.subTest(phase=phase):
                rendered = self.render(*base, "--set", f"phase={phase}", namespace="probe-lab")
                spec = pod(rendered["Deployment", "hiroute-management"])
                container = by_name(spec["containers"])["management"]
                for kind in ("startupProbe", "readinessProbe", "livenessProbe"):
                    probe = container[kind]
                    self.assertNotIn("tcpSocket", probe)
                    shell, flags, command = probe["exec"]["command"]
                    self.assertEqual((shell, flags), ("/bin/sh", "-ec"))
                    self.assertIn("openssl s_client", command)
                    self.assertIn("-connect 127.0.0.1:7443", command)
                    self.assertIn("-servername management.probe-lab.svc", command)
                    self.assertIn("-alpn h2", command)
                    self.assertIn("</dev/null", command)
                    self.assertEqual(probe["timeoutSeconds"], 2)
                    self.assertEqual("-verify_return_error" in command, kind == "readinessProbe")
                ready = container["readinessProbe"]["exec"]["command"][-1]
                self.assertIn("-verify_hostname management.probe-lab.svc", ready)
                self.assertIn("-CAfile /run/ca/ca.pem", ready)
                mount = by_name(container["volumeMounts"])["management-ca"]
                self.assertTrue(mount["readOnly"])
                self.assertEqual(mount["mountPath"], "/run/ca")
                self.assertEqual(by_name(spec["volumes"])["management-ca"]["configMap"],
                                 {"name": "hiroute-management-ca", "items": [{"key": "ca.pem", "path": "ca.pem"}]})
        self.assert_chart_error(self.template(*base, "--set", "phase=management,management.caConfigMap="),
                                "management.caConfigMap")

    def test_gateway_direct_staging_and_management_authority(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        management = self.render(*base, "--set", "phase=management")
        self.assertNotIn(("Deployment", "hiroute-gateway"), management)
        stage = self.render(*base, "--set", "phase=gateway")
        serving = self.render(*base, "--set", "phase=serving")
        controller = ("Deployment", "hiroute-gateway")
        endpoint = ("Service", "hiroute-gateway")
        for phase, selector in [(stage, "closed"), (serving, "accepted")]:
            self.assertEqual(phase[endpoint]["spec"]["selector"]["hiroute.io/traffic"], selector)
            self.assertEqual(phase[endpoint]["spec"]["type"], "ClusterIP")
            self.assert_no_secret_documents(phase)
            self.assertFalse(any(kind == "StatefulSet" for kind, _ in phase))
            self.assertFalse(any("pods/exec" in json.dumps(item) for item in phase.values()))
        self.assertNotIn("hiroute.io/traffic", stage[controller]["spec"]["template"]["metadata"]["labels"])
        self.assertEqual(serving[controller]["spec"]["template"]["metadata"]["labels"]["hiroute.io/traffic"], "accepted")
        self.assertEqual(serving[controller]["spec"]["replicas"], 2)
        self.assertEqual(serving[controller]["spec"]["strategy"], {"type": "RollingUpdate"})
        self.assertNotIn("volumeClaimTemplates", serving[controller]["spec"])
        self.assertNotIn(("Service", "hiroute-gateway-headless"), serving)
        self.assertEqual(serving["PodDisruptionBudget", "hiroute-gateway"]["spec"]["minAvailable"], 1)

        cfg = ("ConfigMap", "hiroute-management-config")
        deployment = ("Deployment", "hiroute-management")
        self.assertEqual(stage[cfg], serving[cfg])
        sync = json.loads(stage[cfg]["data"]["sync.json"])
        self.assertTrue(sync["tier2"]["managed_capture"])
        for removed in ("direct_usage", "usage_authority_file", "usage_authority_reload"):
            self.assertNotIn(removed, sync)
        self.assertEqual(stage[deployment], serving[deployment])
        self.assertEqual(serving["PersistentVolumeClaim", "hiroute-management-state"]
                         ["metadata"]["annotations"]["helm.sh/resource-policy"], "keep")
        self.assert_hardened(pod(serving[deployment]), 10001)
        self.assertFalse(any("migration" in name for name in by_name(pod(serving[deployment])["volumes"])))

        gateway = pod(serving[controller])
        self.assert_hardened(gateway, 10001)
        self.assertFalse(gateway["automountServiceAccountToken"])
        self.assertNotIn("postgres", json.dumps(gateway))
        self.assertNotIn("hiroute-pg-", json.dumps(gateway))
        self.assertEqual({v["secret"]["secretName"] for v in gateway["volumes"] if "secret" in v},
                         {"hiroute-redis-gateway", "hiroute-gateway-enrollment"})
        self.assertNotIn("--redis-content-key-file", gateway["containers"][0]["args"])
        self.assertNotIn("redis-content-key", by_name(gateway["containers"][0]["volumeMounts"]))
        volumes = by_name(gateway["volumes"])
        self.assertEqual(volumes["replay"]["emptyDir"]["sizeLimit"], "512Mi")
        self.assertEqual(volumes["content"]["emptyDir"]["sizeLimit"], "512Mi")
        self.assertFalse(any("persistentVolumeClaim" in volume for volume in gateway["volumes"]))
        self.assertEqual(volumes["control-ca"]["configMap"], {
            "name": "hiroute-management-ca", "items": [{"key": "ca.pem", "path": "ca.pem"}]})
        self.assertEqual(volumes["join-credential"]["secret"], {
            "secretName": "hiroute-gateway-enrollment", "defaultMode": 0o440,
            "items": [{"key": "join.token", "path": "join.token"}]})
        self.assertIn(f"https://management.{NAMESPACE}.svc:7443", gateway["containers"][0]["args"])
        self.assertEqual(gateway["containers"][0]["readinessProbe"]["httpGet"]["path"], "/_hiroute/ready")
        for objects in [management, stage, serving]:
            self.assertFalse(any(kind in {"ServiceAccount", "ClusterRole", "ClusterRoleBinding"} for kind, _ in objects))
            config = json.loads(objects[cfg]["data"]["sync.json"])
            self.assertEqual(config["node_ca_cert_file"], "/run/node-ca/ca.pem")
            self.assertEqual(config["node_ca_key_file"], "/run/node-ca/ca.key")
            self.assertFalse(any(key.startswith(("kube_", "token_review_", "gateway_namespace", "gateway_service_account")) for key in config))
            management_spec = pod(objects[deployment])
            self.assertFalse(management_spec["automountServiceAccountToken"])
            self.assertNotIn("serviceAccountName", management_spec)
        node_ca = by_name(pod(serving[deployment])["volumes"])["node-ca"]["secret"]
        self.assertEqual(node_ca, {"secretName": "hiroute-node-ca", "defaultMode": 0o440,
            "items": [{"key": "ca.pem", "path": "ca.pem"}, {"key": "ca.key", "path": "ca.key"}]})
        self.assertNotIn("hiroute-node-ca", json.dumps(gateway))
        self.assertNotIn("ca.key", json.dumps(gateway))
        self.assertNotIn("serviceAccountName", gateway)
        self.assertFalse(any("projected" in v for v in gateway["volumes"]))
        self.assertEqual(gateway["containers"][0]["env"], [
            {"name": "HIROUTE_REPLAY_ROOT", "value": "/var/run/hiroute-replay/requests"}])
        for retired in ["--control-plane-token-file", "--pod-namespace", "--pod-name", "--pod-uid", "--service-account"]:
            self.assertNotIn(retired, gateway["containers"][0]["args"])
        self.assertEqual(gateway["containers"][0]["args"][gateway["containers"][0]["args"].index("--join-token-file") + 1],
                         "/var/run/hiroute/join/join.token")

    def test_internal_runtime_settings_are_owned_by_the_binaries(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=gateway"]
        rendered = self.render(*base)
        config = json.loads(rendered["ConfigMap", "hiroute-management-config"]["data"]["sync.json"])
        self.assertNotIn("token_review_cache", config)
        gateway = pod(rendered["Deployment", "hiroute-gateway"])
        self.assertNotIn("--listener-worker-threads", gateway["containers"][0]["args"])
        for volume in ("replay", "content"):
            self.assertEqual(by_name(gateway["volumes"])[volume]["emptyDir"]["sizeLimit"], "512Mi")
        for removed, value in (("gateway.listenerWorkerThreads", "4"),
                               ("gateway.replaySizeLimit", "1Gi"),
                               ("gateway.contentSizeLimit", "1Gi"),
                               ("management.tokenReviewCache.positiveTtlMs", "5000"),
                               ("management.tokenReviewCache", "{}"),
                               ("postgresql.acquireTimeoutMs", "1000"),
                               ("postgresql.connectTimeoutMs", "2000")):
            with self.subTest(removed=removed):
                self.assert_chart_error(self.template(*base, "--set", f"{removed}={value}"),
                                        f"Additional property {removed.split('.')[1]}")
        configured = self.render(*base, "--set", "postgresql.statementTimeoutMs=30000")
        pg = json.loads(configured["ConfigMap", "hiroute-pg-runtime-config"]["data"]["runtime.json"])
        self.assertEqual(pg["statement_timeout_ms"], 30000)
        self.assertEqual(pg["acquire_timeout_ms"], 1000)
        self.assertEqual(pg["connect_timeout_ms"], 2000)

    def test_stateless_direct_usage_deployment(self):
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=serving,gateway.replicas=3,"
            "management.storage.existingClaim=held-management"
        ]
        objects = self.render(*base, namespace=NAMESPACE)
        self.assertIn(("Deployment", "hiroute-gateway"), objects)
        self.assertNotIn(("StatefulSet", "hiroute-gateway"), objects)
        self.assertNotIn(("Service", "hiroute-gateway-headless"), objects)
        self.assertFalse(any(kind == "PersistentVolumeClaim" for kind, _ in objects))
        self.assertFalse(any(name == "hiroute-wal-registrar" for _, name in objects))
        self.assertFalse(any("pods/exec" in json.dumps(item) for item in objects.values()))

        gateway = objects["Deployment", "hiroute-gateway"]
        self.assertEqual(gateway["spec"]["replicas"], 3)
        self.assertEqual(gateway["spec"]["strategy"], {"type": "RollingUpdate"})
        self.assertEqual(gateway["spec"]["template"]["metadata"]["labels"]["hiroute.io/traffic"], "accepted")
        container = pod(gateway)["containers"][0]
        args = container["args"]
        self.assertNotIn("--wal-directory", args)
        self.assertNotIn("HIROUTE_WAL_REGISTRATION_FILE", json.dumps(container))
        for removed in ("--usage-buffer-max-bytes", "--usage-buffer-max-batches", "--usage-metrics-listen"):
            self.assertNotIn(removed, args)
        self.assertEqual(by_name(container["ports"])["usage-metrics"]["containerPort"], 9317)

        sync = json.loads(objects["ConfigMap", "hiroute-management-config"]["data"]["sync.json"])
        self.assertNotIn("direct_usage", sync)
        self.assertTrue(sync["tier2"]["managed_capture"])
        self.assertNotIn("usage_authority_file", sync)
        self.assertNotIn("usage_authority_reload", sync)
        management = pod(objects["Deployment", "hiroute-management"])
        self.assertNotIn("wal-authority", by_name(management["volumes"]))

    def test_independent_app_identity_and_content_encryption(self):
        for mode in ("bundled", "external"):
            base = self.values(mode, "workloads") + list(IMAGES)
            for nonroot in (True, False):
                identity = f"securityContext.runAsNonRoot={str(nonroot).lower()}"
                job = self.render(*base, "--set", f"bootstrap.enabled=true,{identity}")
                bootstrap = pod(job["Job", "hiroute-bootstrap-r1"])
                for encrypted in (False, True):
                    with self.subTest(pg=mode, nonroot=nonroot, encrypted=encrypted):
                        # A Secret name alone does not enable history encryption.
                        args = (f"phase=serving,{identity},"
                                f"redis.contentEncryption.enabled={str(encrypted).lower()},"
                                "redis.contentEncryption.existingSecret=history-key")
                        objects = self.render(*base, "--is-upgrade", "--set", args)
                        gateway = pod(objects["Deployment", "hiroute-gateway"])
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

    def test_maintenance_can_outlast_gateway_lease_and_restore_configured_replicas(self):
        base = self.values("bundled", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=gateway,gateway.replicas=3",
            "--set", "postgresql.bundled.storage.existingClaim=held-db,"
                     "management.storage.existingClaim=held-management",
        ]
        settings = "management.paused=true,management.gatewayDrained=true"
        namespace = "other-namespace"
        closed = self.render(*base, namespace=namespace)
        paused = self.render(*base, "--set", settings, namespace=namespace)
        migration = self.render(*base, "--set", settings,
                                "--set", "bootstrap.enabled=true,bootstrap.activeDeadlineSeconds=900",
                                namespace=namespace)
        restored = self.render(*base, "--set", "management.paused=false,management.gatewayDrained=false",
                               "--set", "bootstrap.enabled=false", namespace=namespace)

        job = ("Job", "hiroute-bootstrap-r1")
        service = ("Service", "hiroute-gateway")
        self.assertEqual(closed[service]["spec"]["selector"]["hiroute.io/traffic"], "closed")
        for stage in (closed, paused, migration, restored):
            self.assertEqual(stage[service], closed[service])
            self.assertFalse(any(kind == "PersistentVolumeClaim" for kind, _ in stage))
            for deploy, volume, claim in [("hiroute-postgres", "data", "held-db"),
                                          ("hiroute-management", "state", "held-management")]:
                volumes = by_name(pod(stage["Deployment", deploy])["volumes"])
                self.assertEqual(volumes[volume]["persistentVolumeClaim"]["claimName"], claim)
            self.assertFalse(any(kind in {"ServiceAccount", "ClusterRole", "ClusterRoleBinding"} for kind, _ in stage))
        for stage in (closed, paused, restored):
            self.assertNotIn(job, stage)

        # Model a successful Job after the manifest lease has expired and all
        # workload Pods are gone. Helm only needs zero Ready traffic replicas
        # during this wait. After the Job, Management can issue a new lease.
        sync = json.loads(migration["ConfigMap", "hiroute-management-config"]["data"]["sync.json"])
        deadline = migration[job]["spec"]["activeDeadlineSeconds"]
        lease = sync["policy"]["manifest_ttl_ms"] // 1000
        self.assertGreater(deadline, lease + 60)
        for component, replicas in (("management", 1), ("gateway", 3)):
            deployment = ("Deployment", "hiroute-" + component)
            self.assertEqual(closed[deployment]["spec"]["replicas"], replicas)
            for stage in (paused, migration):
                self.assertEqual(stage[deployment]["spec"]["replicas"], 0)
                self.assertEqual(stage[deployment]["spec"]["template"], closed[deployment]["spec"]["template"])
            self.assertEqual(restored[deployment], closed[deployment])
        self.assertIn("probe", migration[job]["spec"]["template"]["spec"]["containers"][0]["command"][-1])

    def test_gateway_maintenance_requires_explicit_drain_in_closed_phase(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade", "--set"]
        for settings, error in [
            ("phase=gateway,management.paused=true", "management.gatewayDrained=true"),
            ("phase=gateway,management.gatewayDrained=true", "only during paused Gateway maintenance"),
            ("phase=serving,management.paused=true,management.gatewayDrained=true",
             "serving requires active Management"),
        ]:
            with self.subTest(settings=settings):
                self.assert_chart_error(self.template(*base, settings), error)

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
            ("retired history key setting", base + ["--is-upgrade", "--set",
                                                   "phase=gateway,redis.contentKeySecret=old-key"],
             "Additional property contentKeySecret"),
            ("string content switch", base + ["--set-string", "redis.contentEncryption.enabled=false"],
             "redis.contentEncryption.enabled"),
            ("string security switch", base + ["--set-string", "securityContext.runAsNonRoot=false"],
             "securityContext.runAsNonRoot"),
            ("missing node signer", base + ["--set", "phase=management,management.nodeCaSecret="], "management.nodeCaSecret"),
            ("reused node signer", base + ["--set", "phase=serving,management.nodeCaSecret=hiroute-management-roots"], "separate Secret objects"),
            ("missing enrollment", base + ["--set", "phase=gateway,gateway.joinTokenSecret="], "gateway.joinTokenSecret"),
            ("node signer on gateway", base + ["--set", "phase=gateway,gateway.joinTokenSecret=hiroute-node-ca"], "separate Secret objects"),
            ("missing Gateway image", self.values("external", "workloads") + list(IMAGES[:2]) +
             ["--set", "phase=gateway"], "set gateway.image"),
            ("plaintext Redis", base + ["--set", "phase=gateway,redis.url=redis://redis.example.internal:6379/0"],
             "redis.url"),
            ("credential-bearing endpoint", base + ["--set", "postgresql.external.host=user@postgres.example.internal"],
             "postgresql.external"),
            ("inline password", base + ["--set", "postgresql.password=forbidden-inline-input"],
             "Additional property password"),
            ("bootstrap beside Management", base + ["--set", "phase=management,bootstrap.enabled=true"],
             "paused Management"),
            ("serving on fresh install", base + ["--set", "phase=serving"],
             "upgrade after staged acceptance"),
            ("removed delivery switch", base + ["--set", "gateway.usageDelivery=direct"],
             "Additional property usageDelivery"),
            ("removed authority switch", base + ["--set", "management.walAuthority=direct"],
             "Additional property walAuthority"),
            ("removed registrar", base + ["--set", "walRegistrar.enabled=false"],
             "Additional property walRegistrar"),
            ("removed Gateway storage", base + ["--set", "gateway.wal.size=1Gi"],
             "Additional property wal"),
            ("invalid storage", base + ["--set", "management.storage.size=0Gi"], "management.storage.size"),
        ]
        for description, args, error in cases:
            with self.subTest(case=description):
                result = self.template(*args)
                self.assert_chart_error(result, error)

    def test_multi_workspace_gateways_render_isolated_workloads_and_test_origins(self):
        gateways = json.dumps([
            {
                "name": "main", "joinTokenSecret": "join-main",
                "workspace": "enterprise/main",
                "replicas": 2,
                "redis": {
                    "username": "hiroute-gw-main",
                    "existingSecret": "hiroute-redis-main",
                },
            },
            {
                "name": "support", "joinTokenSecret": "join-support",
                "workspace": "enterprise/support",
                "replicas": 3,
                "traffic": "closed",
                "redis": {
                    "username": "hiroute-gw-support",
                    "existingSecret": "hiroute-redis-support",
                },
            },
            {
                "name": "canary", "joinTokenSecret": "join-canary",
                "workspace": "enterprise/canary",
                "testGatewayOrigin": "",
            },
        ])
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=serving",
            "--set-json", f"gateways={gateways}",
            "--set", "monitoring.enabled=true,monitoring.serviceAccount=prometheus,monitoring.namespace=monitoring",
        ]
        objects = self.render(*base)
        self.assertNotIn(("Deployment", "hiroute-gateway"), objects)
        self.assertNotIn(("Service", "hiroute-gateway"), objects)
        self.assertNotIn(("ServiceAccount", "hiroute-gateway"), objects)

        for name, join_secret, ws, replicas, traffic, redis_user, redis_secret in [
            ("hiroute-gateway-main", "join-main", "enterprise/main", 2, "accepted",
             "hiroute-gw-main", "hiroute-redis-main"),
            ("hiroute-gateway-support", "join-support", "enterprise/support", 3, "closed",
             "hiroute-gw-support", "hiroute-redis-support"),
            ("hiroute-gateway-canary", "join-canary", "enterprise/canary", 2, "accepted",
             "hiroute-gateway", "hiroute-redis-gateway"),
        ]:
            self.assertFalse(any(kind == "ServiceAccount" for kind, _ in objects))
            svc = objects[("Service", name)]
            self.assertEqual(svc["spec"]["selector"], {
                "app.kubernetes.io/name": "hiroute-gateway",
                "app.kubernetes.io/instance": name,
                "hiroute.io/traffic": traffic,
            })
            deploy = objects[("Deployment", name)]
            self.assertEqual(deploy["spec"]["replicas"], replicas)
            self.assertEqual(deploy["spec"]["selector"]["matchLabels"], {
                "app.kubernetes.io/name": "hiroute-gateway",
                "app.kubernetes.io/instance": name,
            })
            labels = deploy["spec"]["template"]["metadata"]["labels"]
            self.assertEqual(labels["app.kubernetes.io/name"], "hiroute-gateway")
            self.assertEqual(labels["app.kubernetes.io/instance"], name)
            self.assertEqual(labels["hiroute.io/gateway"], name.removeprefix("hiroute-gateway-"))
            if traffic == "accepted":
                self.assertEqual(labels.get("hiroute.io/traffic"), "accepted")
            else:
                self.assertNotIn("hiroute.io/traffic", labels)
            spec = pod(deploy)
            self.assertNotIn("serviceAccountName", spec)
            self.assertFalse(spec["automountServiceAccountToken"])
            self.assertEqual(by_name(spec["volumes"])["join-credential"]["secret"]["secretName"], join_secret)
            self.assertNotIn("ca.key", json.dumps(spec))
            args = spec["containers"][0]["args"]
            self.assertEqual(args[args.index("--sync-workspace") + 1], ws)
            self.assertEqual(args[args.index("--redis-username") + 1], redis_user)
            self.assertEqual(args[args.index("--redis-prefix") + 1], "hiroute:enterprise:main:")
            self.assertEqual(by_name(spec["volumes"])["redis-credentials"]["secret"]["secretName"], redis_secret)
            pdb = objects[("PodDisruptionBudget", name)]
            self.assertEqual(pdb["spec"]["selector"]["matchLabels"], {
                "app.kubernetes.io/name": "hiroute-gateway",
                "app.kubernetes.io/instance": name,
            })

        sync = json.loads(objects[("ConfigMap", "hiroute-management-config")]["data"]["sync.json"])
        self.assertNotIn("gateway_service_account", sync)
        self.assertEqual(sync["test_gateway_origins"], {
            "enterprise/main": f"http://hiroute-gateway-main.{NAMESPACE}.svc:8317",
            "enterprise/support": f"http://hiroute-gateway-support.{NAMESPACE}.svc:8317",
        })
        scrape = self.decode_yaml(objects[("ConfigMap", "hiroute-usage-monitor")]["data"]["prometheus.yaml"])
        selectors = {tuple(rule["source_labels"]): rule for rule in scrape["scrape_configs"][0]["relabel_configs"]}
        self.assertEqual(selectors[("__meta_kubernetes_pod_label_hiroute_io_gateway",)]["target_label"], "gateway")

    def test_multi_workspace_maintenance_pauses_every_gateway_during_schema_upgrade(self):
        entries = [
            {"name": "main", "joinTokenSecret": "join-main", "workspace": "enterprise/main", "replicas": 2},
            {"name": "support", "joinTokenSecret": "join-support", "workspace": "enterprise/support", "replicas": 3, "traffic": "closed"},
        ]
        base = self.values("external", "workloads") + list(IMAGES) + [
            "--is-upgrade", "--set", "phase=gateway,management.paused=true,management.gatewayDrained=true",
            "--set-json", f"gateways={json.dumps(entries)}",
        ]
        stopped = self.render(*base, "--set", "bootstrap.enabled=false")
        migrating = self.render(*base, "--set", "bootstrap.enabled=true")
        for objects in [stopped, migrating]:
            self.assertEqual(objects["Deployment", "hiroute-management"]["spec"]["replicas"], 0)
            for entry in entries:
                name = "hiroute-gateway-" + entry["name"]
                self.assertEqual(objects["Deployment", name]["spec"]["replicas"], 0)
                self.assertEqual(objects["Service", name]["spec"]["selector"]["hiroute.io/traffic"], "closed")
        command = pod(migrating["Job", "hiroute-bootstrap-r1"])["containers"][0]["command"][-1]
        self.assertLess(command.index("bootstrap-control"), command.index("bootstrap-observation"))
        self.assertLess(command.index("bootstrap-observation"), command.index("runtime.json probe"))
        self.assertFalse(any(kind == "Job" for kind, _ in stopped))
        resumed = self.render(*base, "--set", "management.paused=false,management.gatewayDrained=false,bootstrap.enabled=false")
        self.assertEqual(resumed["Deployment", "hiroute-management"]["spec"]["replicas"], 1)
        for entry in entries:
            self.assertEqual(resumed["Deployment", "hiroute-gateway-" + entry["name"]]["spec"]["replicas"], entry["replicas"])

    def test_multi_workspace_gateways_validation_fails_closed(self):
        base = self.values("external", "workloads") + list(IMAGES) + ["--is-upgrade"]
        cases = [
            ("duplicate name", "phase=serving", [
                {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev"},
                {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/ops"},
            ], "gateway names must be unique"),
            ("duplicate workspace", "phase=serving", [
                {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev"},
                {"name": "ops", "joinTokenSecret": "join-ops", "workspace": "enterprise/dev"},
            ], "gateway workspaces must be unique"),
            ("retired serviceAccount", "phase=serving", [
                {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev", "serviceAccount": "old-sa"},
            ], "Additional property serviceAccount"),
            ("shared enrollment", "phase=serving", [
                {"name": "dev", "workspace": "enterprise/dev", "joinTokenSecret": "shared-join"},
                {"name": "ops", "workspace": "enterprise/ops", "joinTokenSecret": "shared-join"},
            ], "separate enrollment Secret"),
            ("missing enrollment", "phase=serving", [
                {"name": "dev", "workspace": "enterprise/dev", "joinTokenSecret": ""},
            ], "gateways[].joinTokenSecret"),
            ("signing key leaked as enrollment", "phase=serving", [
                {"name": "dev", "workspace": "enterprise/dev", "joinTokenSecret": "hiroute-node-ca"},
            ], "separate Secret objects"),
            ("accepted traffic in gateway phase", "phase=gateway", [
                {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev", "traffic": "accepted"},
            ], "only in serving phase"),
            ("shared secret with pg runtime", "phase=serving", [
                {"name": "dev", "joinTokenSecret": "join-dev", "workspace": "enterprise/dev",
                 "redis": {"username": "gw-dev", "existingSecret": "hiroute-pg-runtime"}},
            ], "separate Secret objects"),
        ]
        for desc, phase, entries, expected in cases:
            with self.subTest(case=desc):
                result = self.template(*base, "--set", phase, "--set-json", f"gateways={json.dumps(entries)}")
                self.assert_chart_error(result, expected)


if __name__ == "__main__":
    unittest.main(verbosity=2)
