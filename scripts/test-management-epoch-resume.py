#!/usr/bin/env python3
"""Offline guards for staging checkpoint-owned recovery inputs."""

import json
import unittest

from management_pg_recovery.resume import COMPENSATION_TABLES, prepare_epoch_inputs
from management_pg_recovery.operator import literal


class Database:
    def __init__(self):
        self.statements = []
        self.state = [{"head": "7", "floor": "5"}]
        self.tail = [{"live": "2", "maximum": "7"}]
        self.present = []
        self.destination = []
        self.frontier = [{"head": "12", "maximum": "12"}]
        self.floors = [{"session_id": "session-a", "generation": "8"}]
        self.recovery_present = []
        self.prior_invalid = []
        self.witness_operations = "pending-fixture"

    def query(self, statement):
        self.statements.append(statement)
        if statement.lstrip().startswith(("CREATE TABLE", "DO $acl$")):
            return ""
        if "RETURNING recovery_id" in statement:
            return "recovery-fixture"
        if "RETURNING operation_id" in statement:
            return self.witness_operations
        if statement.startswith("INSERT"):
            return ""
        if statement.startswith("SELECT encode(sha256"):
            return "0" * 64 + "\n" + "1" * 64
        if "SELECT w.deletion_head" in statement:
            result = self.state
        elif "count(*) FILTER" in statement:
            result = self.tail
        elif "SELECT c.relname,c.relkind FROM pg_class" in statement:
            result = (self.recovery_present if literal("deletion_recovery_frontier") in statement
                      else self.present)
        elif "SELECT c.relkind FROM pg_class" in statement:
            result = []
        elif "SELECT count(*)::text AS count" in statement:
            result = [{"count": "1"}]
        elif "LEFT JOIN" in statement and "deletion_recovery_frontier" in statement:
            result = self.prior_invalid
        elif "generation::text AS generation" in statement:
            result = self.floors
        elif "SELECT 1 FROM" in statement:
            result = self.destination
        elif "SELECT h.sequence::text" in statement:
            result = self.frontier
        elif "SELECT coalesce(max(c.sequence)" in statement:
            result = [{"maximum": self.frontier[0]["maximum"], "restored": "0"}]
        elif "SELECT session_id,max(session_generation)" in statement:
            result = self.floors
        else:
            raise AssertionError("unexpected query")
        return json.dumps(result)

    def enable_compensation(self):
        self.present = [{"relname": name, "relkind": "r"} for name in COMPENSATION_TABLES]

    def mutations(self):
        return [statement for statement in self.statements if statement.startswith("INSERT")]


class ResumeTest(unittest.TestCase):
    def setUp(self):
        self.db = Database()

    def prepare(self, **kwargs):
        values = dict(schema="hiroute", workspace="workspace", checkpoint_epoch="checkpoint",
                      next_epoch="recovered", recovery_id="recovery-fixture",
                      checkpoint_inventory_sha256="a" * 64)
        values.update(kwargs)
        return prepare_epoch_inputs(self.db, **values)

    def test_invalid_scope_is_rejected_before_query(self):
        for override in ({"schema": "public"}, {"schema": "pg_private"},
                         {"schema": "hiroute;DROP"}, {"workspace": ""},
                         {"next_epoch": "checkpoint"}):
            with self.subTest(override=override):
                with self.assertRaises(ValueError):
                    self.prepare(**override)
        self.assertEqual(self.db.statements, [])

    def test_unready_target_and_checkpoint_source_are_required(self):
        self.db.state = []
        with self.assertRaisesRegex(RuntimeError, "not fenced"):
            self.prepare()
        self.assertFalse(self.db.mutations())

    def test_missing_retained_deletion_tail_keeps_stage_closed(self):
        self.db.tail[0]["live"] = "1"
        with self.assertRaisesRegex(RuntimeError, "missing barriers"):
            self.prepare()
        self.assertFalse(self.db.mutations())

    def test_partial_compensation_schema_never_stages(self):
        self.db.present = [{"relname": "deletion_compensation"}]
        with self.assertRaisesRegex(RuntimeError, "partial T34"):
            self.prepare()
        self.assertFalse(self.db.mutations())

    def test_partial_deletion_recovery_floors_remain_rejected(self):
        self.db.enable_compensation()
        self.db.recovery_present = [
            {"relname": "deletion_recovery_frontier", "relkind": "r"}]
        with self.assertRaisesRegex(RuntimeError, "partial deletion recovery floors"):
            self.prepare()
        self.assertFalse(any("RETURNING recovery_id" in sql for sql in self.db.statements))

    def test_existing_new_epoch_inputs_are_preserved_and_rejected(self):
        self.db.destination = [{"exists": 1}]
        with self.assertRaisesRegex(RuntimeError, "already contains"):
            self.prepare()
        self.assertFalse(self.db.mutations())

    def test_absent_t34_is_explicit_and_shared_readiness_stays_closed(self):
        result = self.prepare()
        self.assertEqual(result["compensation"]["status"], "absent")
        self.assertEqual((result["deletion_head"], result["deletion_floor"]), (7, 5))
        self.assertFalse(result["shared_state_ready"])
        self.assertEqual(result["deletion_barriers"]["count"], 2)
        self.assertEqual(len(result["budget_periods"]["sha256"]), 64)
        self.assertEqual(len(self.db.mutations()), 2)
        self.assertFalse(any("tier1" in sql or "billing" in sql for sql in self.db.mutations()))

    def test_t34_frontier_loss_refuses_pending_job_promotion(self):
        self.db.enable_compensation()
        self.db.frontier[0]["head"] = "11"
        with self.assertRaisesRegex(RuntimeError, "T34 frontier"):
            self.prepare()
        self.assertFalse(self.db.mutations())

    def test_pending_shared_or_replica_work_retains_checkpoint_identity(self):
        self.db.enable_compensation()
        result = self.prepare()
        compensation = result["compensation"]
        self.assertEqual(compensation["status"], "staged")
        self.assertEqual(compensation["head"], 12)
        self.assertEqual(compensation["generation_floors"], self.db.floors)
        self.assertFalse(compensation["shared_barriers_ready"])
        jobs = next(sql for sql in self.db.mutations()
                    if sql.startswith('INSERT INTO "hiroute".deletion_compensation '))
        self.assertIn("c.barrier_generation IS NULL OR EXISTS", jobs)
        self.assertIn("r.cleared_through IS NULL", jobs)
        self.assertIn("c.accepted_change_digest,c.sequence,c.session_generation,NULL", jobs)
        replicas = next(sql for sql in self.db.mutations()
                        if sql.startswith('INSERT INTO "hiroute".deletion_compensation_replica '))
        self.assertIn("r.pod_uid,r.process_epoch,NULL", replicas)
        self.assertIn("r.cleared_through IS NULL", replicas)
        self.assertTrue(any("deletion_recovery_frontier" in sql
                            and "NOT e.recovery_ready" in sql for sql in self.db.statements))
        self.assertTrue(any("REVOKE ALL" in sql and "GRANT SELECT" in sql
                            for sql in self.db.statements))

    def test_repeated_restore_preserves_bound_completed_job_floor(self):
        self.db.enable_compensation()
        self.db.recovery_present = [
            {"relname": name, "relkind": "r"} for name in (
                "deletion_recovery_frontier", "deletion_recovery_generation_floor")]
        self.prepare()
        self.assertTrue(any("UNION ALL SELECT session_id,generation" in sql
                            and f"control_epoch={literal('checkpoint')}" in sql
                            for sql in self.db.statements))

    def test_unwitnessed_checkpoint_head_does_not_become_trusted_frontier(self):
        self.db.enable_compensation()
        self.db.frontier[0]["head"] = "13"
        with self.assertRaisesRegex(RuntimeError, "no committed or restored witness"):
            self.prepare()
        self.assertFalse(any("RETURNING recovery_id" in sql for sql in self.db.statements))

    def test_unbound_prior_recovery_cannot_install_new_floor_proof(self):
        self.db.enable_compensation()
        self.db.recovery_present = [
            {"relname": name, "relkind": "r"} for name in (
                "deletion_recovery_frontier", "deletion_recovery_generation_floor")]
        self.db.prior_invalid = [{"unbound": 1}]
        with self.assertRaisesRegex(RuntimeError, "bound deletion recovery floors"):
            self.prepare()
        self.assertFalse(any("RETURNING recovery_id" in sql for sql in self.db.statements))

    def test_pending_jobs_without_original_local_closure_fail_prepare(self):
        self.db.enable_compensation()
        self.db.witness_operations = ""
        with self.assertRaisesRegex(RuntimeError, "original outcome/tombstone closure"):
            self.prepare()

    def test_witness_proof_preserves_original_rows_instead_of_relabeling(self):
        self.db.enable_compensation()
        result = self.prepare()
        self.assertEqual(result["compensation"]["local_witnesses"], {"count": 1})
        statement = next(sql for sql in self.db.statements if "RETURNING operation_id" in sql)
        self.assertIn("p.local_control_epoch", statement)
        self.assertIn("p.outcome_sha256=encode(sha256", statement)
        self.assertIn("p.tombstone_sha256=encode(sha256", statement)
        self.assertIn("b.session_generation=original.session_generation", statement)
        self.assertFalse(any(sql.lstrip().startswith(
            'INSERT INTO "hiroute".observation_query_delete_job ')
            for sql in self.db.statements))
        self.assertTrue(any(sql.lstrip().startswith(
            'INSERT INTO "hiroute".observation_query_session_tombstone')
            for sql in self.db.statements))


if __name__ == "__main__":
    unittest.main()
