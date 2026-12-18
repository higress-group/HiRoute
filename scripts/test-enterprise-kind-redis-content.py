#!/usr/bin/env python3
"""Offline regressions for the local kind content-key cutover."""

import contextlib
import copy
import hashlib
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import enterprise_kind_redis_content as cut


PROFILE = {"workspace": "enterprise/main", "context": "example-kind", "namespace": "example"}
ENDPOINT = "rediss://redis.example.invalid:6380/2"
PREFIX = "example:"
ACCESS = {"endpoint": ENDPOINT, "prefix": PREFIX}
KEY = PREFIX + "session:" + "a" * 64 + ":demo:ah:" + "b" * 64
IMAGE_ID = "sha256:" + "1" * 64
EXECUTABLE = "/usr/local/bin/hirouted"
TIER2_ARGS = ["--tier2-content-directory", "/run/hiroute-content/spill",
              "--tier2-timeout-ms=5000", "--tier2-managed-content"]


def pod_spec():
    return {
        "securityContext": {"runAsUser": 10001, "runAsNonRoot": True, "fsGroup": 10001},
        "serviceAccountName": "hiroute-gateway",
        "containers": [{
            "name": "gateway", "command": ["/usr/local/bin/hirouted"], "image": "fixture-gateway",
            "args": ["--role", "gateway", "--redis-url", "$(REDIS_URL)",
                     "--redis-prefix=" + PREFIX, "--sync-workspace", PROFILE["workspace"],
                     "--wal-directory", "/var/lib/hiroute/wal/records",
                     "--pod-name", "$(POD_NAME)", "--pod-uid=$(POD_UID)",
                     "--pod-namespace", "$(POD_NAMESPACE)", "--service-account", "$(SERVICE_ACCOUNT)"],
            "env": [
                {"name": "REDIS_URL", "valueFrom": {"configMapKeyRef": {"name": "gateway-settings", "key": "url"}}},
                {"name": "HIROUTE_WAL_REGISTRATION_FILE", "value": "/var/lib/hiroute/wal/current-producer.json"},
                *({"name": name, "valueFrom": {"fieldRef": {"fieldPath": field}}}
                  for name, field in (("POD_NAME", "metadata.name"), ("POD_UID", "metadata.uid"),
                                      ("POD_NAMESPACE", "metadata.namespace"),
                                      ("SERVICE_ACCOUNT", "spec.serviceAccountName"))),
            ],
            "volumeMounts": [{"name": "wal", "mountPath": "/var/lib/hiroute/wal"},
                             {"name": "redis", "mountPath": "/run/redis", "readOnly": True}],
        }],
        "volumes": [{"name": "redis", "secret": {"secretName": "existing-redis"}}, {
            "name": "control", "projected": {"sources": [{"configMap": {"name": "existing-ca"}}]},
        }],
    }


class FakeKube:
    def __init__(self):
        self.sts = {
            "metadata": {"uid": "sts-uid", "resourceVersion": "1", "generation": 1,
                         "annotations": {"existing": "preserve"}},
            "spec": {
                "replicas": 2, "updateStrategy": {"type": "OnDelete"},
                "persistentVolumeClaimRetentionPolicy": {"whenDeleted": "Retain", "whenScaled": "Retain"},
                "volumeClaimTemplates": [{"metadata": {"name": "wal"}}],
                "template": {"metadata": {"labels": {"app": "gateway"}}, "spec": pod_spec()},
            },
        }
        self.claims = {name: {"metadata": {"uid": "claim-" + name}, "status": {"phase": "Bound"}}
                       for name in cut.PODS}
        self.secret = "immutable-secret"
        self.endpoint = ENDPOINT
        self.live_endpoint = ENDPOINT
        self.live_changes = {}
        self.wrapper_args = []
        self.review = self.reviewed_baseline()
        self.pods = {name: self.new_pod(name, "original") for name in cut.PODS}
        self.patches = []
        self.execs = []

    def reviewed_baseline(self):
        template = self.sts["spec"]["template"]
        container = template["spec"]["containers"][0]
        return {
            "controller_uid": self.sts["metadata"]["uid"],
            "template_sha256": cut.digest(template),
            "target_sha256": cut.digest([ENDPOINT, PREFIX, PROFILE["workspace"]]),
            "launch": {"image": container["image"], "image_id": IMAGE_ID,
                       "entrypoint": container.get("command", [cut.WRAPPER]),
                       "executable": EXECUTABLE, "argv0": EXECUTABLE,
                       "tier2_args": self.wrapper_args.copy()},
        }

    def use_wrapper(self, injected=TIER2_ARGS):
        container = self.sts["spec"]["template"]["spec"]["containers"][0]
        container.pop("command")
        container["imagePullPolicy"] = "Never"
        self.wrapper_args = injected.copy()
        if not injected:
            container["args"] += TIER2_ARGS
        self.review = self.reviewed_baseline()
        self.pods = {name: self.new_pod(name, "original") for name in cut.PODS}

    def new_pod(self, name, generation):
        spec = copy.deepcopy(self.sts["spec"]["template"]["spec"])
        spec["nodeName"] = "worker-" + name[-1]
        spec["volumes"].append({"name": "wal", "persistentVolumeClaim": {"claimName": "wal-" + name}})
        return {
            "metadata": {
                "name": name, "uid": generation + "-" + name, "namespace": PROFILE["namespace"],
                "ownerReferences": [{"controller": True, "kind": "StatefulSet",
                                     "uid": "sts-uid", "name": cut.STATEFULSET}],
            },
            "spec": spec,
            "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}],
                       "containerStatuses": [{"name": "gateway", "containerID": generation + "-" + name,
                                              "imageID": IMAGE_ID, "restartCount": 0, "ready": True,
                                              "state": {"running": {"startedAt": "fixture-time"}}}]},
        }

    def get(self, *resource):
        if resource == ("statefulset", cut.STATEFULSET):
            return copy.deepcopy(self.sts)
        if resource == ("pods",):
            return {"items": copy.deepcopy(list(self.pods.values()))}
        if resource[0] == "pvc":
            return copy.deepcopy(self.claims[resource[1].removeprefix("wal-")])
        if resource == ("configmap", "gateway-settings"):
            return {"data": {"url": self.endpoint}}
        raise AssertionError(resource)

    def exec(self, pod, *args):
        self.execs.append((pod, args))
        if args[:3] == ("sh", "-ec", cut.PID1_PROBE):
            _, _, _, _, want_uid, want_exe, key_path = args
            live = self.pods[pod]
            change = self.live_changes.get(pod, {})
            exe = change.get("exe", EXECUTABLE)
            if ((want_exe and exe != want_exe) or exe.split("/")[-1] != "hirouted"
                    or want_uid != str(change.get("uid", 10001))
                    or (key_path and (key_path != cut.KEY_FILE or self.secret is None))):
                raise cut.Refused("fixture PID 1 probe failed")
            values = {"REDIS_URL": self.live_endpoint, "POD_NAME": pod,
                      "POD_UID": live["metadata"]["uid"], "POD_NAMESPACE": PROFILE["namespace"],
                      "SERVICE_ACCOUNT": "hiroute-gateway"}
            values.update(change.get("values", {}))
            container = live["spec"]["containers"][0]
            argv = container.get("command", [exe]).copy()
            for value in container["args"]:
                for key, replacement in values.items():
                    value = value.replace("$(" + key + ")", replacement)
                argv.append(value)
            if change.get("drops_key"):
                start = argv.index(cut.FLAG)
                del argv[start:start + 2]
            argv += change.get("extra", self.wrapper_args)
            argv = change.get("argv", argv)
            return hashlib.sha256(b"\0".join(arg.encode() for arg in argv) + b"\0").hexdigest().encode() + b"  -\n"
        if args[0] == "curl" and args[-1].endswith("/_hiroute/redis"):
            return b'{"status":"healthy"}'
        raise AssertionError(args)

    def secret_uid(self):
        if not self.secret:
            raise cut.Refused("missing immutable Secret")
        return self.secret

    def patch(self, operations):
        self.patches.append(copy.deepcopy(operations))
        template_changed = any(op["path"].startswith("/spec/template") for op in operations)
        for op in operations:
            *parents, key = [part.replace("~1", "/") for part in op["path"].split("/")[1:]]
            parent = self.sts
            for name in parents:
                parent = parent[int(name)] if isinstance(parent, list) else parent[name]
            if op["op"] == "test":
                if parent[key] != op["value"]:
                    raise cut.Refused("stale CAS")
            elif op["op"] == "remove":
                del parent[int(key) if isinstance(parent, list) else key]
            elif key == "-":
                parent.append(copy.deepcopy(op["value"]))
            else:
                parent[key] = copy.deepcopy(op["value"])
        self.sts["metadata"]["resourceVersion"] = str(len(self.patches) + 1)
        self.sts["metadata"]["generation"] += int(template_changed)


class FakeRedis:
    def __init__(self):
        self.cells = {}
        self.pages = None
        self.calls = []

    def command(self, *args):
        self.calls.append(args)
        if args[0] == "SCAN":
            return self.pages[args[1]] if self.pages is not None else ["0", list(self.cells)]
        if args[0] == "PTTL":
            return self.cells.get(args[1], -2)
        raise AssertionError(args)


class CutoverTests(unittest.TestCase):
    def setUp(self):
        self.kube = FakeKube()
        self.redis = FakeRedis()

    def stage(self, stage, apply=False, token=None, fence=False):
        def connect(access, endpoint, prefix):
            self.assertEqual((endpoint, prefix), (ENDPOINT, PREFIX))
            return contextlib.nullcontext(self.redis)

        return cut.inspect(self.kube, PROFILE, ACCESS, stage, apply, token, fence, connect, self.kube.review)

    def apply(self, stage):
        token = self.stage(stage)["confirmation"]
        return self.stage(stage, True, token, True)

    def restart(self, name, generation="replacement"):
        self.kube.pods[name] = self.kube.new_pod(name, generation)

    def test_preflight_counts_main_prepared_gaps_deduplicates_and_reads_no_payload(self):
        expired = KEY[:-1] + "c"
        self.redis.cells = {KEY: 36100, KEY + ":prepared": -1, KEY + ":gap": 800}
        self.redis.pages = {"0": ["2", [KEY, KEY + ":prepared"]],
                            "2": ["0", [KEY, KEY + ":gap", expired]]}
        report = self.stage("preview")
        self.assertEqual(report["history"], {"main": 1, "prepared": 1, "gap": 1,
                                             "unexpected": 0, "no_expiry": 1, "max_ttl_ms": 36100})
        self.assertNotIn(KEY, cut.canonical(report))
        self.assertEqual({row[0] for row in self.redis.calls}, {"SCAN", "PTTL"})
        self.assertEqual(self.stage("enable", True, "old", True)["decision"],
                         "stop_live_history_preserve_current_mode")
        self.assertEqual(self.kube.patches, [])

    def test_live_prepared_alone_stops_enable_and_bad_key_shapes_fail_closed(self):
        self.redis.cells[KEY + ":prepared"] = 100
        self.assertEqual(self.stage("enable")["decision"], "stop_live_history_preserve_current_mode")
        self.redis.cells = {KEY + ":unknown": 100}
        self.assertEqual(self.stage("enable")["decision"], "stop_unrecognized_history_keys")
        self.redis.pages = {"0": ["0", ["wrong:session:fixture:ah:state"]]}
        with self.assertRaises(cut.Refused):
            self.stage("enable")
        self.assertFalse(self.kube.patches)

    def test_enable_changes_only_candidate_fields_and_keeps_ondelete_pods(self):
        before = copy.deepcopy(self.kube.sts["spec"])
        pods = copy.deepcopy(self.kube.pods)
        self.assertEqual(self.stage("enable")["decision"], "preview_only")
        self.assertFalse(self.kube.patches)
        self.apply("enable")
        last = self.kube.patches[-1]
        self.assertEqual([x["path"] for x in last[:2]], ["/metadata/uid", "/metadata/resourceVersion"])
        spec = copy.deepcopy(self.kube.sts["spec"])
        container = spec["template"]["spec"]["containers"][0]
        self.assertEqual(container["args"][-2:], [cut.FLAG, cut.KEY_FILE])
        self.assertEqual(container["volumeMounts"].pop(), cut.MOUNT)
        self.assertEqual(spec["template"]["spec"]["volumes"].pop(), cut.PROJECTION)
        del container["args"][-2:]
        self.assertEqual(spec, before)
        self.assertEqual(self.kube.pods, pods)
        with self.assertRaises(cut.Refused):
            self.stage("verify")
        self.restart(cut.PODS[0])
        with self.assertRaises(cut.Refused):
            self.stage("complete")
        self.restart(cut.PODS[1])
        self.assertEqual(self.stage("verify")["decision"], "both_pods_match_template")
        self.assertTrue(all((pod, cut.KEY_FILE) in
                            {(name, args[-1]) for name, args in self.kube.execs if args[0] == "sh"}
                            for pod in cut.PODS))

    def test_wrapper_keeps_image_entrypoint_and_managed_tier2_across_cutover(self):
        self.kube.use_wrapper()
        self.assertEqual(self.stage("preview")["decision"], "no_payload_cells_seen_requires_fenced_recheck")
        self.apply("enable")
        for name in cut.PODS:
            self.restart(name)
        self.assertEqual(self.stage("verify")["decision"], "both_pods_match_template")
        self.apply("complete")
        container = self.kube.sts["spec"]["template"]["spec"]["containers"][0]
        self.assertNotIn("command", container)
        self.assertEqual(container["image"], "fixture-gateway")
        self.assertFalse(any(op["path"].endswith(("/command", "/image")) for op in self.kube.patches[0]))

    def test_direct_launch_still_allows_read_only_inspection_without_a_review(self):
        self.kube.review = None
        self.assertEqual(self.stage("verify")["decision"], "both_pods_match_template")
        with self.assertRaisesRegex(cut.Refused, "original Redis baseline"):
            self.stage("enable")
        self.assertFalse(self.kube.patches)

    def test_managed_tier2_can_already_be_in_the_wrapped_image_args(self):
        self.kube.use_wrapper(injected=[])
        self.assertEqual(self.stage("enable")["decision"], "preview_only")

    def test_wrapper_name_and_matching_pid_args_cannot_substitute_for_reviewed_image(self):
        self.kube.use_wrapper()
        review = self.kube.review
        self.kube.review = None
        with self.assertRaisesRegex(cut.Refused, "reviewed permissions"):
            self.stage("preview")
        self.kube.review = review
        launch = review["launch"]
        launch["entrypoint"] = ["/unapproved/hiroute-local-launch"]
        with self.assertRaisesRegex(cut.Refused, "entrypoint"):
            self.stage("enable")
        launch["entrypoint"] = [cut.WRAPPER]
        statuses = self.kube.pods[cut.PODS[1]]["status"]["containerStatuses"]
        statuses[0]["imageID"] = "sha256:" + "2" * 64
        with self.assertRaisesRegex(cut.Refused, "runtime image"):
            self.stage("enable")
        self.assertFalse(self.redis.calls)
        self.assertFalse(self.kube.patches)

    def test_wrapper_pid1_must_keep_identity_uid_and_tier2_arguments(self):
        self.kube.use_wrapper()
        name = cut.PODS[0]
        for change, reason in [
            ({"exe": cut.WRAPPER}, "PID 1 executable"),
            ({"uid": 0}, "non-root UID"),
            ({"values": {"POD_UID": "another-holder"}}, "PID 1 arguments"),
            ({"extra": TIER2_ARGS[:-1]}, "PID 1 arguments"),
        ]:
            with self.subTest(change=change):
                self.kube.live_changes[name] = change
                with self.assertRaisesRegex(cut.Refused, reason):
                    self.stage("enable")
        self.assertFalse(self.redis.calls)

    def test_permissions_intermediate_state_and_template_drift_refuse_enable(self):
        self.kube.use_wrapper()
        spec = self.kube.sts["spec"]["template"]["spec"]
        spec["schedulingGates"] = [{"name": "hiroute.io/volume-permissions"}]
        with self.assertRaisesRegex(cut.Refused, "permissions transition"):
            self.stage("enable")
        del spec["schedulingGates"]
        self.kube.pods[cut.PODS[0]]["spec"]["securityContext"]["runAsUser"] = 0
        with self.assertRaisesRegex(cut.Refused, "Pod launch differs"):
            self.stage("enable")
        self.restart(cut.PODS[0])
        spec["containers"][0]["env"].append({"name": "NEW_SETTING", "value": "fixture"})
        with self.assertRaisesRegex(cut.Refused, "reviewed baseline"):
            self.stage("enable")
        self.assertFalse(self.redis.calls)

    def test_wrapper_does_not_scan_a_repointed_cache_even_if_running_pods_agree(self):
        self.kube.use_wrapper()
        endpoint = "rediss://different-redis.example.invalid:6380/2"
        self.kube.endpoint = self.kube.live_endpoint = endpoint
        with self.assertRaisesRegex(cut.Refused, "original Redis binding"):
            cut.inspect(self.kube, PROFILE, dict(ACCESS, endpoint=endpoint), "enable", False, None, False,
                        connect=lambda *_: self.fail("must preserve the previously reviewed cache scope"),
                        review=self.kube.review)
        self.assertFalse(self.kube.patches)

    def test_wrapper_rechecks_same_uid_container_restart_during_probe(self):
        self.kube.use_wrapper()
        original = self.kube.exec

        def racing_exec(name, *args):
            reply = original(name, *args)
            if name == cut.PODS[0] and args[:3] == ("sh", "-ec", cut.PID1_PROBE):
                self.kube.pods[name]["status"]["containerStatuses"][0]["restartCount"] += 1
            return reply

        with patch.object(self.kube, "exec", side_effect=racing_exec):
            with self.assertRaisesRegex(cut.Refused, "process.*changed during"):
                self.stage("enable")
        self.assertFalse(self.kube.patches)

    def test_wrapper_blocks_dropped_key_and_can_roll_back_empty_pending_crash(self):
        self.kube.use_wrapper()
        self.redis.cells[KEY + ":prepared"] = 300
        self.assertEqual(self.stage("enable")["decision"], "stop_live_history_preserve_current_mode")
        self.redis.cells.clear()
        self.apply("enable")
        name = cut.PODS[0]
        self.restart(name)
        self.kube.live_changes[name] = {"drops_key": True}
        with self.assertRaisesRegex(cut.Refused, "PID 1 arguments"):
            self.stage("verify")
        self.kube.secret = None
        pod = self.kube.pods[name]
        pod["status"]["conditions"][0]["status"] = "False"
        pod["status"]["containerStatuses"][0].update(
            ready=False, restartCount=3, state={"waiting": {"reason": "CrashLoopBackOff"}},
        )
        self.apply("rollback")
        self.assertNotIn(cut.MARKER, self.kube.sts["metadata"]["annotations"])
        self.assertNotIn("command", self.kube.sts["spec"]["template"]["spec"]["containers"][0])
        del self.kube.live_changes[name]
        self.restart(name, "rollback")
        self.assertEqual(self.stage("verify")["decision"], "both_pods_match_template")

    def test_fence_and_bound_preview_are_required(self):
        token = self.stage("enable")["confirmation"]
        with self.assertRaisesRegex(cut.Refused, "fenced"):
            self.stage("enable", True, token)
        self.restart(cut.PODS[0])
        with self.assertRaisesRegex(cut.Refused, "preview"):
            self.stage("enable", True, token, True)
        self.assertFalse(self.kube.patches)

    def test_resource_version_conflict_does_not_apply_stale_patch(self):
        token = self.stage("enable")["confirmation"]
        original_patch = self.kube.patch

        def conflicting_patch(operations):
            self.kube.sts["metadata"]["resourceVersion"] = "external-change"
            original_patch(operations)

        with patch.object(self.kube, "patch", side_effect=conflicting_patch):
            with self.assertRaisesRegex(cut.Refused, "stale CAS"):
                self.stage("enable", True, token, True)
        self.assertNotIn(cut.MARKER, self.kube.sts["metadata"]["annotations"])
        self.assertEqual(self.kube.sts["spec"]["template"]["spec"], pod_spec())

    def test_conflicting_mount_nonroot_and_wrong_backend_stop(self):
        spec = self.kube.sts["spec"]["template"]["spec"]
        spec["securityContext"]["fsGroup"] = 0
        with self.assertRaisesRegex(cut.Refused, "non-root"):
            self.stage("enable")
        spec["securityContext"]["fsGroup"] = 10001
        spec["containers"][0]["volumeMounts"].append(dict(cut.MOUNT, name="other"))
        with self.assertRaisesRegex(cut.Refused, "projection"):
            self.stage("enable")
        spec["containers"][0]["volumeMounts"].pop()
        self.kube.live_endpoint = "rediss://different.example.invalid"
        with self.assertRaisesRegex(cut.Refused, "PID 1 arguments"):
            self.stage("enable")
        self.assertFalse(self.kube.patches)

    def test_reversible_pending_rollback_preserves_template_and_claims(self):
        original = copy.deepcopy(self.kube.sts["spec"])
        claims = copy.deepcopy(self.kube.claims)
        self.apply("enable")
        first = cut.PODS[0]
        self.restart(first)
        self.kube.secret = None
        self.kube.pods[first]["status"]["conditions"][0]["status"] = "False"
        report = self.stage("rollback")
        self.assertEqual(report["pods"], {first: "encrypted", cut.PODS[1]: "plain"})
        self.assertEqual(len(self.kube.patches), 1)
        self.stage("rollback", True, report["confirmation"], True)
        self.assertEqual(self.kube.sts["spec"], original)
        self.assertEqual(self.kube.claims, claims)
        self.assertEqual(self.kube.sts["metadata"]["annotations"], {"existing": "preserve"})
        self.restart(first, "rollback")
        self.assertEqual(self.stage("verify")["decision"], "both_pods_match_template")

    def test_secret_replacement_claim_change_and_new_ciphertext_block_handoff(self):
        self.apply("enable")
        for name in cut.PODS:
            self.restart(name)
        self.kube.secret = "different-secret"
        with self.assertRaisesRegex(cut.Refused, "Secret changed"):
            self.stage("complete")
        self.kube.secret = "immutable-secret"
        claim = self.kube.claims[cut.PODS[1]]
        original = claim["metadata"]["uid"]
        claim["metadata"]["uid"] = "new-claim"
        with self.assertRaisesRegex(cut.Refused, "claim identities"):
            self.stage("rollback")
        claim["metadata"]["uid"] = original
        self.redis.cells[KEY + ":prepared"] = 300
        for stage in ("rollback", "complete"):
            self.assertEqual(self.stage(stage)["decision"], "stop_live_history_preserve_current_mode")
        self.assertEqual(len(self.kube.patches), 1)

    def test_old_pending_marker_without_launch_binding_does_not_authorize_rollback(self):
        self.apply("enable")
        annotations = self.kube.sts["metadata"]["annotations"]
        raw = annotations[cut.MARKER]
        self.assertIn('"review":', raw)
        marker = {"phase": "pending", "secret_uid": self.kube.secret,
                  "claims": {name: self.kube.claims[name]["metadata"]["uid"] for name in cut.PODS},
                  "target": self.kube.review["target_sha256"]}
        annotations[cut.MARKER] = cut.canonical(marker)
        with self.assertRaisesRegex(cut.Refused, "cutover marker"):
            self.stage("rollback")
        self.assertEqual(len(self.kube.patches), 1)

    def test_active_marker_disables_automated_downgrade_even_when_cache_empty(self):
        self.apply("enable")
        for name in cut.PODS:
            self.restart(name)
        spec = copy.deepcopy(self.kube.sts["spec"])
        self.apply("complete")
        self.assertEqual(self.kube.sts["spec"], spec)
        self.assertEqual(self.stage("verify")["phase"], "active")
        with self.assertRaisesRegex(cut.Refused, "pending"):
            self.stage("rollback")
        self.assertEqual(len(self.kube.patches), 2)

    def test_pending_cutover_cannot_roll_back_against_a_different_redis_scope(self):
        self.apply("enable")
        endpoint = "rediss://another-redis.example.invalid:6380/2"
        self.kube.endpoint = endpoint
        self.kube.live_endpoint = endpoint
        with self.assertRaisesRegex(cut.Refused, "Redis binding"):
            cut.inspect(self.kube, PROFILE, dict(ACCESS, endpoint=endpoint),
                        "rollback", False, None, False,
                        connect=lambda *_: self.fail("changed Redis binding must stop before connecting"))
        self.assertEqual(len(self.kube.patches), 1)

    def test_another_pod_cannot_hold_either_original_claim(self):
        other = copy.deepcopy(self.kube.pods[cut.PODS[0]])
        other["metadata"] = {"name": "unexpected", "uid": "foreign-pod"}
        self.kube.pods["unexpected"] = other
        with self.assertRaisesRegex(cut.Refused, "unexpected WAL attachment"):
            self.stage("enable")
        self.assertFalse(self.kube.patches)

    def test_subprocess_errors_never_enter_cli_output(self):
        with patch.object(cut, "private_bytes", return_value=b"{}"), patch.object(
            cut, "inspect", side_effect=RuntimeError("PRIVATE_BODY_SAMPLE"),
        ), patch.object(sys, "argv", ["cutover", "--redis-access", "fixture.json", "preview"]), patch(
            "sys.stdout",
        ) as stdout, patch("sys.stderr") as stderr:
            self.assertEqual(cut.main(), 2)
            stdout.write.assert_not_called()
            self.assertNotIn("PRIVATE_BODY_SAMPLE", str(stderr.write.call_args_list))


if __name__ == "__main__":
    unittest.main()
