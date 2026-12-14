#!/usr/bin/env python3
"""Prepared offline guards for the operator-owned historical observation scope."""
import unittest

from management_pg_recovery.operator import literal
from management_pg_recovery.read_lineage import stage


class Database:
    def __init__(self):
        self.statements = []
        self.present = []
        self.writable = []
        self.recovery = None
        self.prior = []
        self.inserted = "restore-id"

    def query(self, sql):
        self.statements.append(sql)
        if "RETURNING recovery_id" in sql:
            return self.inserted
        return ""

    def rows(self, _, sql):
        self.statements.append(sql)
        if "SELECT c.relkind" in sql:
            return self.present
        if "aclexplode" in sql:
            return self.writable
        if "SELECT recovery_id FROM" in sql:
            return [{"recovery_id": self.recovery}]
        if "SELECT read_epochs FROM" in sql:
            return self.prior
        raise AssertionError(sql)


class ReadLineageTests(unittest.TestCase):
    def setUp(self):
        self.db = Database()

    def stage(self, **overrides):
        args = dict(schema="hiroute", workspace="enterprise/test", checkpoint="old",
                    target="new", recovery_id="restore-id", inventory_sha256="a" * 64,
                    read_epochs=["old", "new"], rows=self.db.rows)
        args.update(overrides)
        return stage(self.db, **args)

    def test_fresh_checkpoint_installs_exact_scope_only_while_fenced(self):
        self.stage()
        insert = next(sql for sql in self.db.statements if "RETURNING recovery_id" in sql)
        self.assertIn(f"ARRAY[{literal('old')},{literal('new')}]::text[]", insert)
        self.assertIn("AND NOT e.recovery_ready", insert)
        self.assertIn(f"e.recovery_id={literal('restore-id')}", insert)
        acl = next(sql for sql in self.db.statements if "DO $acl$" in sql)
        self.assertIn("REVOKE ALL", acl)
        self.assertIn("gateway_sync_meta", acl)
        self.assertIn("GRANT SELECT", acl)

    def test_predecessor_proof_must_cover_the_exact_checkpoint_chain(self):
        self.db.present = [{"relkind": "r"}]
        self.db.recovery = "prior-restore"
        self.db.prior = [{"read_epochs": ["first", "old"]}]
        self.stage(read_epochs=["first", "old", "new"])
        self.db.prior = [{"read_epochs": ["unrelated", "old"]}]
        with self.assertRaisesRegex(RuntimeError, "differs"):
            self.stage(read_epochs=["first", "old", "new"])

    def test_missing_or_writable_predecessor_is_rejected(self):
        self.db.recovery = "prior-restore"
        with self.assertRaisesRegex(RuntimeError, "unavailable"):
            self.stage()
        self.db.present = [{"relkind": "r"}]
        self.db.writable = [{"unexpected": 1}]
        with self.assertRaisesRegex(RuntimeError, "read-only"):
            self.stage()

    def test_fresh_checkpoint_cannot_assert_unproven_older_epochs(self):
        with self.assertRaisesRegex(RuntimeError, "inherited"):
            self.stage(read_epochs=["unrelated", "old", "new"])

    def test_duplicate_unbound_or_missing_epoch_is_rejected_before_mutation(self):
        for epochs in (["new"], ["old", "new", "new"], ["old", "other"],
                       ["other", "new"], ["", "old", "new"]):
            with self.subTest(epochs=epochs):
                with self.assertRaises(ValueError):
                    self.stage(read_epochs=epochs)
        self.assertEqual([], self.db.statements)

    def test_unfenced_insert_cannot_succeed_silently(self):
        self.db.inserted = ""
        with self.assertRaisesRegex(RuntimeError, "fenced"):
            self.stage()


if __name__ == "__main__":
    unittest.main()
