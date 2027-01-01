"""Persistent operator access through an explicitly selected libpq service.

The recovery coordinator owns admission changes and trusted archive selection.
This session retains the migration lock across restore, comparison and handoff.
"""

import json
import os
from pathlib import Path
import re
import secrets
import selectors
import subprocess
import tempfile
import time

MIGRATION_LOCK = 0x48_69_52_6F_75_74_65
CONNECT_TIMEOUT_SECONDS = 10


class NotDrained(RuntimeError):
    """The cut cannot be taken or used."""


def literal(value: str) -> str:
    """Encode text as SQL without exposing psql metacommands or string escapes."""
    if not isinstance(value, str) or "\0" in value:
        raise ValueError("invalid SQL text value")
    encoded = value.encode("utf-8").hex()
    return f"convert_from(decode('{encoded}','hex'),'UTF8')"


def _environment():
    # The selected service owns all connection parameters. Keep only explicit
    # service/password file locations from libpq's ambient override variables.
    retained = ("PGSERVICEFILE", "PGSYSCONFDIR", "PGPASSFILE")
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith("PG") or key in retained}
    environment.update(LC_ALL="C", PGCONNECT_TIMEOUT="4", PGTZ="UTC",
                       PGAPPNAME="t18-recovery-operator")
    return environment


class OperatorDatabase:
    def __init__(self, pg_bin_dir: Path, service: str, schema: str, workspace: str):
        self.pg_bin_dir = Path(pg_bin_dir)
        if not self.pg_bin_dir.is_absolute():
            raise ValueError("PostgreSQL tool directory must be absolute")
        if not isinstance(service, str) or not re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", service):
            raise ValueError("invalid PostgreSQL service name")
        if (not isinstance(schema, str) or not re.fullmatch(r"[a-z][a-z0-9_]{0,62}", schema)
                or schema in ("public", "information_schema") or schema.startswith("pg_")):
            raise ValueError("invalid management schema")
        if not isinstance(workspace, str) or not workspace or "\0" in workspace:
            raise ValueError("invalid management workspace")
        self.service = service
        self.schema = schema
        self.workspace = workspace
        self.username = None
        self._process = None
        self._selector = None
        self._buffer = bytearray()

    def __enter__(self):
        if self._process is not None:
            raise RuntimeError("operator database session already open")
        try:
            self._process = subprocess.Popen(
                [self.pg_bin_dir / "psql", "-XqAt", "--no-password",
                 "--set=ON_ERROR_STOP=1", "--pset=pager=off",
                 "--dbname", f"service={self.service}"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                env=_environment(),
            )
            self._selector = selectors.DefaultSelector()
            self._selector.register(self._process.stdout, selectors.EVENT_READ)
            self.query("SET search_path=pg_catalog; SET standard_conforming_strings=on; "
                       "SET client_encoding='UTF8'; SET client_min_messages=warning; "
                       "SET statement_timeout=0; SET lock_timeout='10s'",
                       timeout=CONNECT_TIMEOUT_SECONDS)
            identity = json.loads(self.query(
                "SELECT json_build_object('username',current_user,"
                "'server_version_num',current_setting('server_version_num')::int)",
                timeout=CONNECT_TIMEOUT_SECONDS,
            ))
            if not 160016 <= identity["server_version_num"] < 170000:
                raise RuntimeError("unsupported operator PostgreSQL server")
            self.username = identity["username"]
            return self
        except (OSError, ValueError, KeyError, TypeError):
            self.close()
            raise RuntimeError("operator database session unavailable") from None
        except BaseException:
            self.close()
            raise

    def __exit__(self, exc_type, exc_value, traceback):
        self.close()

    def close(self):
        process, self._process = self._process, None
        if process is not None:
            if process.poll() is None:
                try:
                    process.stdin.write(b"\\q\n")
                    process.stdin.flush()
                except (OSError, ValueError):
                    pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            for stream in (process.stdin, process.stdout):
                if stream is not None:
                    stream.close()
        if self._selector is not None:
            self._selector.close()
            self._selector = None
        self._buffer.clear()
        self.username = None

    def _readline(self, deadline):
        while True:
            newline = self._buffer.find(b"\n")
            if newline >= 0:
                line = bytes(self._buffer[:newline])
                del self._buffer[:newline + 1]
                return line
            remaining = None if deadline is None else deadline - time.monotonic()
            if (remaining is not None and remaining <= 0) or not self._selector.select(remaining):
                raise RuntimeError("operator database query timed out")
            block = os.read(self._process.stdout.fileno(), 64 * 1024)
            if not block:
                raise RuntimeError("operator database query failed")
            self._buffer.extend(block)

    def query(self, sql: str, *, timeout=None) -> str:
        """Run trusted SQL on the retained backend and return stripped output.

        Values interpolated into SQL must use literal(), and object names must
        use validated or quoted identifiers. Raw driver errors stay private.
        """
        if self._process is None or self._process.poll() is not None:
            raise RuntimeError("operator database session unavailable")
        if not isinstance(sql, str) or not sql.strip() or "\0" in sql:
            raise ValueError("invalid operator SQL")
        marker = "t18_query_" + secrets.token_hex(24)
        # A separate empty terminator also executes callers' unterminated SQL.
        # Use a SELECT result, which psql flushes even with stdout on a pipe.
        request = sql + "\n;\nSELECT '" + marker + "';\n"
        try:
            self._process.stdin.write(request.encode("utf-8"))
            self._process.stdin.flush()
            deadline = None if timeout is None else time.monotonic() + timeout
            lines = []
            while True:
                line = self._readline(deadline)
                if line == marker.encode("ascii"):
                    return b"\n".join(lines).decode("utf-8").strip()
                lines.append(line)
        except (OSError, ValueError, UnicodeError):
            self.close()
            raise RuntimeError("operator database query failed") from None
        except RuntimeError:
            self.close()
            raise

    def cut(self) -> dict:
        # Persistent transactions can retain a statistics snapshot. Refresh it
        # before observing sessions and prepared transactions at each boundary.
        return json.loads(self.query("""
            SELECT pg_stat_clear_snapshot();
            SELECT json_build_object(
                'database',current_database(),'database_oid',d.oid::text,
                'server_version_num',current_setting('server_version_num'),
                'system_identifier',(pg_control_system()).system_identifier::text,
                'connection_limit',d.datconnlimit,
                'other_sessions',(SELECT count(*) FROM pg_stat_activity
                    WHERE datid=d.oid AND pid<>pg_backend_pid()
                    AND backend_type<>'autovacuum worker'),
                'prepared_transactions',(SELECT count(*) FROM pg_prepared_xacts
                    WHERE database=current_database()),
                'superusers',(SELECT array_agg(rolname ORDER BY rolname)
                    FROM pg_roles WHERE rolcanlogin AND rolsuper))
            FROM pg_database d WHERE d.datname=current_database()
        """))

    def require_drained(self) -> dict:
        state = self.cut()
        if (state["connection_limit"] != 0 or state["other_sessions"] != 0
                or state["prepared_transactions"] != 0
                or self.username is None or state["superusers"] != [self.username]):
            raise NotDrained("database admission or transaction drain incomplete")
        return state

    def lock(self):
        if self.query(f"SELECT pg_try_advisory_lock({MIGRATION_LOCK}::bigint)",
                      timeout=CONNECT_TIMEOUT_SECONDS) != "t":
            raise RuntimeError("management migration lock is already owned")

    def restore(self, path: Path):
        """Replay inside the caller's transaction on the locked backend."""
        self.require_drained()
        try:
            with tempfile.TemporaryDirectory(prefix="hiroute-t18-restore-", dir="/tmp") as directory:
                script = Path(directory) / "restore.sql"
                # Generate SQL without opening a second database connection.
                # The private generated path has no psql quoting characters.
                result = subprocess.run(
                    [self.pg_bin_dir / "pg_restore", "--exit-on-error",
                     "--file", script, Path(path)],
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    env=_environment(),
                )
                if result.returncode != 0:
                    raise RuntimeError("operator database restore failed")
                # No --create or transaction commands. The caller commits the
                # archive, its comparison and the unready epoch together.
                self.query("\\i " + str(script))
                self.query("SET search_path=pg_catalog; SET lock_timeout='10s'")
        except OSError:
            raise RuntimeError("operator database restore failed") from None
        self.require_drained()
