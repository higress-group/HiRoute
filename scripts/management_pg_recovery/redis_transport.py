"""Official Redis CLI, TLS and private mounted credentials for operator recovery."""

import hashlib
import json
import os
import stat
import subprocess
import time
from pathlib import Path
from urllib.parse import urlsplit

from .redis_ledger import normalized, require


def private_json(path):
    return json.loads(private_bytes(path))


def private_bytes(path):
    path = Path(path).resolve(strict=True)
    with path.open("rb") as stream:
        info = os.fstat(stream.fileno())
        require(
            stat.S_ISREG(info.st_mode) and info.st_mode & 0o077 == 0,
            "configuration_not_private",
        )
        return stream.read()


class RedisClient:
    def __init__(self, config, evidence=None):
        self.config = config
        self.evidence = Path(evidence) if evidence else None
        self.serial = 0
        url = urlsplit(config["endpoint"])
        self.prefix = config["prefix"]
        require(
            url.scheme == "rediss"
            and url.hostname
            and url.username is None
            and url.password is None
            and not url.query
            and not url.fragment
            and (url.path in ("", "/") or url.path[1:].isdigit()),
            "invalid_Redis_endpoint",
        )
        require(
            self.prefix
            and self.prefix.endswith(":")
            and not any(c in self.prefix for c in "*?[]\0\n\r"),
            "invalid_Redis_prefix",
        )
        for field in ("redis_cli", "password_file", "ca_file"):
            require(Path(config[field]).is_absolute(), "Redis_mount_path_not_absolute")
        require(
            hashlib.sha256(Path(config["redis_cli"]).read_bytes()).hexdigest()
            == config["redis_cli_sha256"],
            "Redis_CLI_binary_hash",
        )
        require(
            config["username"] and not any(c.isspace() for c in config["username"]),
            "invalid_Redis_username",
        )
        self.connection_ms = config.get("connection_timeout_ms", 2000)
        self.operation_ms = config.get("operation_timeout_ms", 5000)
        require(
            type(self.connection_ms) is int
            and type(self.operation_ms) is int
            and self.connection_ms > 0
            and self.operation_ms > 0,
            "invalid_Redis_timeouts",
        )

    def public_binding(self):
        return {
            key: self.config[key]
            for key in ("endpoint", "prefix", "username", "redis_cli_sha256")
        }

    def command(self, *arguments, payload=None):
        password = Path(self.config["password_file"]).resolve(strict=True)
        with password.open() as stream:
            info = os.fstat(stream.fileno())
            require(
                stat.S_ISREG(info.st_mode) and info.st_mode & 0o077 == 0,
                "Redis_password_not_private",
            )
            secret = stream.read().strip()
        require(
            secret and "\0" not in secret and "\n" not in secret,
            "invalid_Redis_password",
        )
        env = {
            key: value for key, value in os.environ.items() if key != "REDISCLI_AUTH"
        }
        env["REDISCLI_AUTH"] = secret
        argv = [
            self.config["redis_cli"],
            "-u",
            self.config["endpoint"],
            "--tls",
            "--cacert",
            self.config["ca_file"],
            "--user",
            self.config["username"],
            "--json",
            "-e",
            "--no-auth-warning",
            "-t",
            str(self.connection_ms / 1000),
        ]
        if payload is not None:
            argv.append("-x")
        argv.extend(arguments)
        self.serial += 1
        started = time.time_ns()
        try:
            result = subprocess.run(
                argv,
                input=payload,
                capture_output=True,
                env=env,
                check=False,
                timeout=(self.connection_ms + self.operation_ms) / 1000,
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            self.record(
                arguments,
                payload,
                started,
                None,
                getattr(error, "stdout", None) or b"",
                getattr(error, "stderr", None) or b"",
            )
            raise RuntimeError("Redis_outcome_unavailable") from error
        self.record(
            arguments, payload, started, result.returncode, result.stdout, result.stderr
        )
        require(result.returncode == 0, "Redis_command_rejected_or_unavailable")
        try:
            return json.loads(result.stdout)
        except (ValueError, UnicodeError) as error:
            raise RuntimeError("Redis_reply_invalid") from error

    def record(self, arguments, payload, started, returncode, stdout, stderr):
        if self.evidence:
            self.evidence.mkdir(mode=0o700, parents=True, exist_ok=True)
            command = list(arguments)
            if command and command[0] == "EVAL":
                command[1] = {
                    "script_sha256": hashlib.sha256(command[1].encode()).hexdigest()
                }
            receipt = {
                "started_at_ns": started,
                "finished_at_ns": time.time_ns(),
                "redis": self.public_binding(),
                "command": command,
                "stdin_sha256": hashlib.sha256(payload).hexdigest()
                if payload is not None
                else None,
                "returncode": returncode,
                "outcome_confirmed": returncode == 0,
                "stdout_sha256": hashlib.sha256(stdout).hexdigest(),
                "stderr_sha256": hashlib.sha256(stderr).hexdigest(),
            }
            for suffix, data in [
                ("stdout", stdout),
                ("stderr", stderr),
                ("json", json.dumps(receipt, sort_keys=True, indent=2).encode()),
            ]:
                path = self.evidence / f"{self.serial:06d}.{suffix}"
                descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                with os.fdopen(descriptor, "wb") as stream:
                    stream.write(data)

    def eval(self, name, value):
        script = Path(__file__).with_name(name).read_text()
        reply = self.command(
            "EVAL",
            script,
            "0",
            payload=json.dumps(
                value, separators=(",", ":"), ensure_ascii=False
            ).encode(),
        )
        require(isinstance(reply, str), "Redis_script_reply_invalid")
        try:
            return json.loads(reply)
        except ValueError as error:
            raise RuntimeError("Redis_script_document_invalid") from error

    def scan(self, prefix):
        require(
            prefix.startswith(self.prefix) and not any(c in prefix for c in "*?[]\0"),
            "invalid_Redis_scan_scope",
        )
        cursor = "0"
        keys = set()
        while True:
            page = self.command("SCAN", cursor, "MATCH", prefix + "*", "COUNT", "256")
            require(
                isinstance(page, list) and len(page) == 2, "Redis_scan_reply_invalid"
            )
            cursor = str(page[0])
            require(
                cursor.isdigit() and isinstance(page[1], list),
                "Redis_scan_cursor_invalid",
            )
            require(
                all(isinstance(key, str) and key.startswith(prefix) for key in page[1]),
                "Redis_scan_scope_invalid",
            )
            keys.update(page[1])
            if cursor == "0":
                return sorted(keys)

    def snapshot(self, base):
        require(
            base.startswith(
                (self.prefix + "quota:", self.prefix + "recovery:financial:")
            )
            and len(base.rsplit(":", 1)[-1]) == 64,
            "invalid_ledger_base",
        )
        keys = sorted(
            {base, base + ":pending", base + ":reservations", *self.scan(base + ":")}
        )
        return normalized(self.eval("redis_capture.lua", keys))
