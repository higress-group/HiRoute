#!/usr/bin/env python3
"""Offline image preparation regressions with synthetic Docker responses."""
import hashlib
import json
from pathlib import Path
from subprocess import CompletedProcess
import tempfile
import unittest
from unittest.mock import Mock, patch

import enterprise_kind_images as images


REVISION = "a" * 40
PLATFORM = "linux/arm64"
MANAGEMENT_ID = "sha256:" + "b" * 64
GATEWAY_ID = "sha256:" + "c" * 64
OTHER_ID = "sha256:" + "d" * 64
BINARY_DIGEST = "e" * 64
LAUNCHER_DIGEST = "f" * 64
MANAGEMENT_IMAGE = "example.invalid/management:candidate"
GATEWAY_IMAGE = "example.invalid/gateway:candidate"


def response(stdout="", stderr="", code=0):
    return CompletedProcess([], code, stdout, stderr)


def inspect(image_id, entrypoint=images.DAEMON):
    return {
        "Id": image_id,
        "Os": "linux",
        "Architecture": "arm64",
        "Config": {
            "Entrypoint": [entrypoint],
            "User": "10001:10001",
            "Labels": {
                "org.opencontainers.image.revision": REVISION,
                "org.hiroute.console.revision": REVISION,
            },
        },
    }


class ConsoleTests(unittest.TestCase):
    INDEX = (b'<link rel="stylesheet" href="./assets/main.css?v=1">\r\n'
             b'<link rel="modulepreload" href="/assets/shared.js">\n'
             b'<script type="module" src="/assets/main.js#app"></script>')
    DIGESTS = {
        "index.html": hashlib.sha256(INDEX).hexdigest(),
        "assets/main.css": BINARY_DIGEST,
        "assets/shared.js": BINARY_DIGEST,
        "assets/main.js": BINARY_DIGEST,
    }

    def test_every_referenced_asset_must_be_in_the_readable_inventory(self):
        images.verify_console(self.INDEX, self.DIGESTS)
        for path in ("assets/main.css", "assets/shared.js", "assets/main.js"):
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, "missing asset"):
                images.verify_console(self.INDEX, {k: v for k, v in self.DIGESTS.items() if k != path})

    def test_index_bytes_must_match_and_references_cannot_escape(self):
        with self.assertRaisesRegex(ValueError, "differs"):
            images.verify_console(self.INDEX.replace(b"\r\n", b"\n"), self.DIGESTS)
        for url in (b"../out.js", b"/%2e%2e/out.js", b"//example.invalid/out.js", b""):
            index = b'<script src="' + url + b'"></script>'
            digests = {"index.html": hashlib.sha256(index).hexdigest()}
            with self.subTest(url=url), self.assertRaisesRegex(ValueError, "unsupported asset"):
                images.verify_console(index, digests)

    def test_unreadable_console_check_fails_in_a_mount_free_nonroot_container(self):
        with patch.object(images.subprocess, "run", return_value=response(code=1)) as run:
            with self.assertRaisesRegex(ValueError, "Console file access"):
                images.docker_run(MANAGEMENT_ID, PLATFORM, "Console file access",
                                  ["-ec", images.READ_CONSOLE], entrypoint="/bin/sh")
        argv = run.call_args.args[0]
        self.assertEqual(argv[argv.index("--user") + 1], "10001:10001")
        self.assertEqual(argv[argv.index("--network") + 1], "none")
        self.assertEqual(argv[argv.index("--cap-drop") + 1], "ALL")
        self.assertIn("--read-only", argv)
        self.assertIn("--init=false", argv)
        self.assertNotIn("--volume", argv)
        self.assertNotIn("--mount", argv)
        self.assertIn(MANAGEMENT_ID, argv)


class IdentityTests(unittest.TestCase):
    def test_pid_one_must_be_the_gateway_and_wrapper_must_match_approved_bytes(self):
        stages = {
            "gateway binary access": response(f"{BINARY_DIGEST}  hirouted\n"),
            "Gateway launcher digest": response(f"{LAUNCHER_DIGEST}  {images.LAUNCHER}\n"),
            "Gateway entrypoint": response(
                "HiRoute standalone gateway listener\n",
                f"         1:\ttransferring control: {images.DAEMON}\n",
            ),
        }
        with (
            patch.object(images, "inspect_image", return_value=inspect(GATEWAY_ID, images.LAUNCHER)),
            patch.object(images, "docker_run",
                         side_effect=lambda _, __, step, *args, **kwargs: stages[step]) as run,
        ):
            record = images.preflight_role(
                "gateway", GATEWAY_IMAGE, GATEWAY_ID, REVISION, PLATFORM, LAUNCHER_DIGEST,
            )
            self.assertEqual(record["launcher_sha256"], LAUNCHER_DIGEST)
            self.assertEqual(record["binary_sha256"], BINARY_DIGEST)
            self.assertIsNone(run.call_args_list[-2].kwargs["entrypoint"])
            self.assertEqual(run.call_args_list[-1].kwargs["entrypoint"], images.DAEMON)

            stages["Gateway launcher digest"] = response(f"{BINARY_DIGEST}  {images.LAUNCHER}\n")
            with self.assertRaisesRegex(ValueError, "approved input"):
                images.preflight_role("gateway", GATEWAY_IMAGE, GATEWAY_ID, REVISION,
                                      PLATFORM, LAUNCHER_DIGEST)
            stages["Gateway launcher digest"] = response(f"{LAUNCHER_DIGEST}  {images.LAUNCHER}\n")
            stages["Gateway entrypoint"].stderr = (
                f"         1:\ttransferring control: /bin/sh\n"
                f"         9:\ttransferring control: {images.DAEMON}\n"
            )
            with self.assertRaisesRegex(ValueError, "PID 1"):
                images.preflight_role("gateway", GATEWAY_IMAGE, GATEWAY_ID, REVISION,
                                      PLATFORM, LAUNCHER_DIGEST)

    def test_wrong_architecture_revision_user_volume_and_entrypoint_fail_before_running(self):
        for changed in ("architecture", "revision", "user", "volume", "entrypoint"):
            info = inspect(GATEWAY_ID)
            config = info["Config"]
            if changed == "architecture":
                info["Architecture"] = "amd64"
            elif changed == "revision":
                config["Labels"]["org.opencontainers.image.revision"] = "0" * 40
            elif changed == "user":
                config["User"] = "0:0"
            elif changed == "volume":
                config["Volumes"] = {"/state": {}}
            else:
                config["Entrypoint"] = [images.LAUNCHER]
            with (
                self.subTest(changed=changed),
                patch.object(images, "inspect_image", return_value=info),
                patch.object(images, "docker_run") as run,
                self.assertRaisesRegex(ValueError, "image ID, revision, platform"),
            ):
                images.preflight_role("gateway", GATEWAY_IMAGE, GATEWAY_ID, REVISION, PLATFORM)
            run.assert_not_called()

    def test_wrong_compiled_daemon_revision_is_rejected(self):
        identity = dict(component="daemon", source_revision="1" * 40, os="linux", arch="aarch64")
        with self.assertRaisesRegex(ValueError, "compiled identity"):
            images.verify_version(identity, "daemon", REVISION, PLATFORM)


class HandoffTests(unittest.TestCase):
    def records(self):
        return {
            "management": dict(image=MANAGEMENT_IMAGE, id=MANAGEMENT_ID, commit=REVISION,
                               arch=PLATFORM, binary_sha256="1" * 64),
            "gateway": dict(image=GATEWAY_IMAGE, id=GATEWAY_ID, commit=REVISION,
                            arch=PLATFORM, binary_sha256="2" * 64),
        }

    def test_builds_and_checks_roles_in_order_before_tagging_either(self):
        events = []
        inspect_by_tag = {}

        def docker(argv, **kwargs):
            if argv[1:3] == ["buildx", "build"]:
                target = argv[argv.index("--target") + 1]
                events.append(("build", target))
                iidfile = Path(argv[argv.index("--iidfile") + 1])
                iidfile.write_text(MANAGEMENT_ID if target == "management" else GATEWAY_ID)
            else:
                self.assertEqual(argv[1:3], ["image", "tag"])
                events.append(("tag", argv[-2]))
                inspect_by_tag[argv[-1]] = {"Id": argv[-2]}

        def checked(role, image, image_id, revision, platform, launcher_digest):
            events.append(("preflight", role))
            self.assertIsNone(launcher_digest)
            return dict(self.records()[role], image=image, id=image_id, commit=revision, arch=platform)

        with (
            patch.object(images, "stage_source", return_value="1.97.1"),
            patch.object(images.subprocess, "run", side_effect=docker),
            patch.object(images, "preflight_role", side_effect=checked),
            patch.object(images, "inspect_image", side_effect=inspect_by_tag.__getitem__),
        ):
            records = images.build_images(REVISION, PLATFORM, None)
        self.assertEqual(events, [
            ("build", "management"), ("preflight", "management"),
            ("build", "gateway"), ("preflight", "gateway"),
            ("tag", MANAGEMENT_ID), ("tag", GATEWAY_ID),
        ])
        self.assertEqual(records.keys(), {"management", "gateway"})

    def test_refuses_same_named_binary_reuse_or_tag_drift(self):
        records = self.records()
        records["gateway"]["binary_sha256"] = records["management"]["binary_sha256"]
        with self.assertRaisesRegex(ValueError, "distinct"):
            images.verify_pair(records)
        with (
            patch.object(images, "inspect_image", return_value={"Id": OTHER_ID}),
            self.assertRaisesRegex(ValueError, "delivery tag"),
        ):
            images.verify_tags(self.records())

    def test_receipt_checks_revision_and_runtime_binary_digest(self):
        records = self.records()
        with patch.object(images, "preflight_role", new_callable=Mock) as preflight:
            with self.assertRaisesRegex(ValueError, "revision or platform"):
                images.verify_receipt(records, "1" * 40, PLATFORM)
            preflight.assert_not_called()
            preflight.return_value = dict(records["management"], binary_sha256="0" * 64)
            with self.assertRaisesRegex(ValueError, "differ from images.json"):
                images.verify_receipt(records, REVISION, PLATFORM)

    def test_receipt_is_complete_and_never_replaced(self):
        with tempfile.TemporaryDirectory() as root:
            receipt = Path(root) / "images.json"
            records = self.records()
            images.write_receipt(receipt, records)
            with self.assertRaises(FileExistsError):
                images.write_receipt(receipt, {})
            self.assertEqual(json.loads(receipt.read_text()), records)


if __name__ == "__main__":
    unittest.main()
