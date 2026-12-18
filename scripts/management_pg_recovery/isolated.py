"""Operator access to a new T91 fixture. There is no attach-to-existing mode."""
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

FIXTURE = Path(__file__).resolve().parents[1] / "management-pg-fixture.py"
SOURCE = "t17_source"
RESTORED = "t17_restored"
OPERATOR = "hiroute_operator"


class NotDrained(RuntimeError):
    """The cut cannot be taken or used."""


def pg_environment():
    env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
    return dict(env, LC_ALL="C", PGCONNECT_TIMEOUT="4", PGAPPNAME="t17-operator",
                PGTZ="UTC", PGPASSFILE=os.devnull)


@contextmanager
def new_cluster(bin_dir, run):
    # T91 uses a Unix socket. Keep its absolute path below sockaddr_un.sun_path.
    root = Path(tempfile.mkdtemp(prefix="t17-", dir="/tmp")).resolve()
    (run / "fixture-root.txt").write_text(str(root) + "\n")
    spec = importlib.util.spec_from_file_location("t91_fixture", FIXTURE)
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)

    def verify_owner(manifest):
        if (manifest["root"] != str(root) or manifest["data_dir"] != str(root / "data")
                or manifest["socket_dir"] != str(root / "socket")
                or Path(manifest["bin_dir"]) != bin_dir):
            raise RuntimeError("fixture ownership mismatch")

    try:
        manifest = fixture.prepare(fixture.owned(root), bin_dir)
        verify_owner(manifest)
        if not manifest["provisioned"]:
            raise RuntimeError("incomplete drill cluster")
        cluster = IsolatedCluster(root, bin_dir, manifest)
        identity = json.loads(cluster.query("postgres", """
            SELECT json_build_array(current_setting('data_directory'),
                                    current_setting('server_version_num'),current_user)"""))
        if identity != [str(root / "data"), "160016", OPERATOR]:
            raise RuntimeError("server identity mismatch")
        cluster.query("postgres", "CREATE ROLE drill_writer LOGIN")
        yield cluster
    finally:
        if (root / "data/postmaster.pid").exists():
            # Provisioning can fail after start but before provisioned=true.
            manifest = json.loads((root / "manifest.json").read_text())
            verify_owner(manifest)
            fixture.stop(manifest)  # T91 also verifies data directory and live PID


class IsolatedCluster:
    def __init__(self, root, bin_dir, manifest):
        self.root = root
        self.bin_dir = bin_dir
        self.manifest = manifest

    def connection(self, db, user=OPERATOR):
        if db not in ("postgres", SOURCE, RESTORED):
            raise ValueError("unexpected drill database")
        return ["-h", str(self.root / "socket"), "-p", str(self.manifest["port"]),
                "-U", user, "-d", db, "--no-password"]

    def psql(self, db, user=OPERATOR):
        return [self.bin_dir / "psql", "-XqAt", "-v", "ON_ERROR_STOP=1",
                *self.connection(db, user)]

    def query(self, db, sql):
        result = subprocess.run(self.psql(db), input=sql, text=True, capture_output=True,
                                env=pg_environment(), check=True, timeout=60)
        return result.stdout.strip()

    def create_database(self, db):
        if db not in (SOURCE, RESTORED):
            raise ValueError("expected fresh drill database")
        # CREATE fails on collision. Only the owned operator can enter the restore
        # until its fingerprint and business facts have been checked.
        limit = 0 if db == RESTORED else -1
        self.query("postgres", f"CREATE DATABASE {db} TEMPLATE template0 CONNECTION LIMIT {limit}")
        self.query(db, f"""REVOKE ALL ON DATABASE {db} FROM PUBLIC;
            GRANT CONNECT ON DATABASE {db} TO hiroute_runtime, drill_writer;
            REVOKE ALL ON SCHEMA public FROM PUBLIC""")

    def fence_state(self, db):
        # A prepared transaction can survive its session. Idle pooled sessions can
        # start new writes, so the drain requires all other client sessions to exit.
        result = self.query(db, """
            SELECT json_build_object(
                'database', current_database(), 'database_oid', d.oid::text,
                'server_version_num', current_setting('server_version_num'),
                'system_identifier', (pg_control_system()).system_identifier::text,
                'connection_limit', d.datconnlimit,
                'other_sessions', (SELECT count(*) FROM pg_stat_activity
                    WHERE datid=d.oid AND pid<>pg_backend_pid() AND backend_type<>'autovacuum worker'),
                'prepared_transactions', (SELECT count(*) FROM pg_prepared_xacts
                    WHERE database=current_database()),
                'superusers', (SELECT array_agg(rolname ORDER BY rolname)
                    FROM pg_roles WHERE rolcanlogin AND rolsuper))
            FROM pg_database d WHERE d.datname=current_database()""")
        return json.loads(result)

    def require_drained(self, db):
        state = self.fence_state(db)
        if (state["connection_limit"] != 0 or state["other_sessions"] != 0
                or state["prepared_transactions"] != 0 or state["superusers"] != [OPERATOR]):
            raise NotDrained(f"database admission/drain incomplete: {state}")
        return state

    def reject_writer(self):
        result = subprocess.run(self.psql(SOURCE, "drill_writer"),
                                input="UPDATE hiroute.tier1_stream SET through_sequence="
                                      "through_sequence+1 RETURNING through_sequence;",
                                env=pg_environment(), capture_output=True, text=True, timeout=10)
        if (result.returncode != 2 or result.stdout.strip()
                or 'too many connections for database' not in result.stderr):
            raise RuntimeError("writer was not refused by database admission")
        return {"connection_refused": True, "returned_watermarks": []}

    def close_and_drain(self):
        # Admit a real last transaction before closing admission. Verify that the
        # cut stays unavailable until its commit is visible and the client exits.
        writer = subprocess.Popen(self.psql(SOURCE, "drill_writer"), stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                  env=dict(pg_environment(), PGAPPNAME="t17-last-writer"))
        try:
            writer.stdin.write("""BEGIN;
                UPDATE hiroute.workspace_revision_heads SET revision=31
                WHERE workspace_id='enterprise/t17-rollback' AND revision=30;
""")
            writer.stdin.flush()
            deadline = time.monotonic() + 10
            while self.query(SOURCE, """SELECT count(*) FROM pg_stat_activity a
                    WHERE datname=current_database() AND application_name='t17-last-writer'
                    AND state='idle in transaction' AND EXISTS (
                      SELECT FROM pg_locks l WHERE l.pid=a.pid AND l.granted
                        AND l.relation='hiroute.workspace_revision_heads'::regclass
                        AND l.mode='RowExclusiveLock')""") != "1":
                if writer.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("failed to observe last in-flight transaction")
                time.sleep(0.05)
            self.query("postgres", f"ALTER DATABASE {SOURCE} CONNECTION LIMIT 0")
            held = self.fence_state(SOURCE)
            try:
                self.require_drained(SOURCE)
            except NotDrained:
                pass
            else:
                raise RuntimeError("admitted cut with a pending writer")
            rejected = self.reject_writer()
            _, error = writer.communicate("COMMIT;\n", timeout=10)
            if writer.returncode:
                raise RuntimeError("last admitted writer failed: " + error)
        finally:
            if writer.poll() is None:
                writer.kill()
                writer.communicate()
        self.require_drained(SOURCE)
        if self.query(SOURCE, """SELECT count(*) FROM hiroute.workspace_revision_heads
              WHERE workspace_id='enterprise/t17-rollback' AND revision=31""") != "1":
            raise RuntimeError("last admitted transaction missing at cut")
        return {"closed_with_admitted_writer": held, "while_draining": rejected,
                "last_committed_workspace_revision": 31}

    def inject_failed_migration(self):
        before = self.require_drained(SOURCE)
        result = subprocess.run(self.psql(SOURCE), input="""
            BEGIN;
            ALTER TABLE hiroute.control_repository_meta ADD COLUMN t17_failed integer;
            UPDATE hiroute.control_repository_meta SET version=99;
            DO $$ BEGIN RAISE EXCEPTION 't17_migration_fault'; END $$;
            COMMIT;
            """, capture_output=True, text=True, env=pg_environment(), timeout=20)
        if result.returncode != 3 or 'ERROR:  t17_migration_fault' not in result.stderr:
            raise RuntimeError("migration did not reach its injected failure")
        if self.require_drained(SOURCE) != before:
            raise RuntimeError("source fence changed during failed migration")
