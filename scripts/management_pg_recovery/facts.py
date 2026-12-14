"""Recovery drill data and deterministic, payload-free PostgreSQL comparison.

The caller owns connection selection, transaction fencing and database isolation.
This module never discovers or opens a connection. Demo-only domains remain in
`t17_demo`; `hiroute` is built from the repository's current SQL files.
"""

import json
from pathlib import Path

from .inventory import SETTINGS, database_inventory


def seed_sql(repo: Path) -> str:
    """Create current product tables and recovery vectors in a fresh drill DB."""
    storage = repo / "crates/management-storage/src"
    parts = [
        "BEGIN; CREATE SCHEMA hiroute; SET LOCAL search_path=hiroute,pg_catalog;",
        # Same version marker as management-storage/src/schema.rs bootstrap.
        "CREATE TABLE hiroute.management_bootstrap ("
        "singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),"
        "version integer NOT NULL CHECK(version > 0));"
        "INSERT INTO hiroute.management_bootstrap VALUES(true,1);",
    ]
    for name in ("schema.sql", "plans-schema.sql", "publication-schema.sql", "decisions-schema.sql"):
        parts.append((storage / "repository" / name).read_text().replace("{schema}", '"hiroute"'))
    parts.append("UPDATE hiroute.control_repository_meta SET version=3;")
    parts.append((storage / "backup_gate/schema.sql").read_text()
                 .replace("{schema}", "hiroute").replace("{runtime_role}", "hiroute_runtime"))
    parts.append((storage / "tier1/schema.sql").read_text())
    parts.append(Path(__file__).with_name("demo_seed.sql").read_text())
    parts.append(
        "GRANT USAGE ON SCHEMA hiroute,t17_demo TO drill_writer,hiroute_runtime;"
        "GRANT SELECT,INSERT,UPDATE,DELETE ON ALL TABLES IN SCHEMA hiroute,t17_demo TO drill_writer,hiroute_runtime;"
        "GRANT USAGE,SELECT ON ALL SEQUENCES IN SCHEMA hiroute,t17_demo TO drill_writer,hiroute_runtime;"
        "REVOKE ALL ON hiroute.management_bootstrap,hiroute.control_repository_meta FROM hiroute_runtime;"
        "GRANT SELECT ON hiroute.management_bootstrap,hiroute.control_repository_meta TO hiroute_runtime;"
        "REVOKE ALL ON hiroute.management_backup_gate FROM hiroute_runtime;"
        "GRANT SELECT ON hiroute.management_backup_gate TO hiroute_runtime;"
        "REVOKE ALL ON hiroute.management_backup_participant FROM hiroute_runtime;"
        "GRANT SELECT,INSERT,UPDATE ON hiroute.management_backup_participant TO hiroute_runtime;"
        "REVOKE UPDATE,DELETE ON hiroute.gateway_publications FROM hiroute_runtime;"
        "COMMIT;"
    )
    return "\n".join(parts)


def facts(query) -> dict:
    """Read comparable rows, schema, sequences and required version coordinates.

    `query(sql)` returns stripped psql -XqAt output and raises on SQL failure.
    A closed writer fence must remain held throughout all these queries and dump.
    Each row is hashed within PG, so body and report bytes never enter receipts.
    """
    def read(statement):
        return query(SETTINGS + statement)

    def rows(statement):
        return json.loads(read(
            "SELECT coalesce(jsonb_agg(to_jsonb(result)),'[]'::jsonb) FROM ("
            + statement + ") result;"
        ))

    inventory = database_inventory(query)
    required = {
        "hiroute.management_bootstrap", "hiroute.control_repository_meta",
        "hiroute.decision_services", "hiroute.decision_service_heads",
        "hiroute.decision_source_effects",
        "hiroute.workspace_revision_heads", "hiroute.publication_heads",
        "hiroute.control_effects", "hiroute.tier1_stream", "hiroute.tier1_event",
        "t17_demo.instance_versions", "t17_demo.billing_entries",
        "t17_demo.body_versions", "t17_demo.tombstone_versions",
    }
    names = {f"{table['schema']}.{table['name']}" for table in inventory["schema"]["tables"]}
    if not required.issubset(names):
        raise RuntimeError("recovery facts missing required tables")

    versions = {
        "schema": rows(
            "SELECT 'management_bootstrap' AS marker,version FROM hiroute.management_bootstrap "
            "UNION ALL SELECT 'control_repository_meta',version FROM hiroute.control_repository_meta ORDER BY marker"
        ),
        "configuration": rows("SELECT workspace_id,revision FROM hiroute.workspace_revision_heads ORDER BY workspace_id"),
        "publication": rows("SELECT workspace_id,active_revision,lkg_revision,prepared_revision FROM hiroute.publication_heads ORDER BY workspace_id"),
        "plans": rows("SELECT workspace_id,plan_id,head_revision FROM hiroute.plan_heads ORDER BY workspace_id,plan_id"),
        "compensation": rows("SELECT operation_id,before_revision,after_revision,activated,compensated FROM hiroute.control_effects ORDER BY operation_id"),
        "operations": rows("SELECT operation_id,schema_version,generation,state,finalization_pending FROM hiroute.operations ORDER BY operation_id"),
        "instances_demo": rows("SELECT * FROM t17_demo.instance_versions ORDER BY instance_id"),
        "billing_demo": rows("SELECT event_id,accounting_version,price_version,currency FROM t17_demo.billing_entries ORDER BY event_id"),
        "bodies_demo": rows("SELECT body_id,body_version,octet_length(body) AS bytes FROM t17_demo.body_versions ORDER BY body_id"),
        "tombstones_demo": rows("SELECT identity,tombstone_version,accounting_version FROM t17_demo.tombstone_versions ORDER BY identity"),
    }
    if any(not value for value in versions.values()):
        raise RuntimeError("recovery facts missing required version coordinates")
    ack = rows(
        "SELECT workspace,control_epoch,producer_epoch,stream,through_sequence "
        "FROM hiroute.tier1_stream ORDER BY workspace,control_epoch,producer_epoch,stream"
    )
    if not ack:
        raise RuntimeError("recovery facts missing durable ACK coordinates")
    return {
        **inventory,
        "versions": versions,
        "accounting_demo": rows(
            "SELECT currency,count(*) AS entries,sum(amount_micros) AS amount_micros "
            "FROM t17_demo.billing_entries GROUP BY currency ORDER BY currency"
        ),
        "ack_watermarks": ack,
        "fixture_only_domains": ["instances", "billing", "bodies", "tombstones"],
    }


def verify_demo_cut(observed):
    """Establish that the comparison starts from the intended populated cut."""
    markers = {row["marker"]: row["version"] for row in observed["versions"]["schema"]}
    if markers != {"management_bootstrap": 1, "control_repository_meta": 3}:
        raise RuntimeError("unsupported drill schema markers")
    if {"workspace_id": "enterprise/t17-rollback", "revision": 31} not in observed["versions"]["configuration"]:
        raise RuntimeError("last admitted workspace revision missing")
    if observed["accounting_demo"] != [{"currency": "USD", "entries": 2, "amount_micros": 1000000}]:
        raise RuntimeError("unexpected pre-migration ledger")
    expected_ack = [
        {"workspace": "drill-workspace", "control_epoch": "control-2",
         "producer_epoch": "producer-3", "stream": stream, "through_sequence": through}
        for stream, through in [(1, 2), (2, 1), (3, 1)]
    ]
    if observed["ack_watermarks"] != expected_ack or observed["tables"]["hiroute.tier1_event"]["count"] != 4:
        raise RuntimeError("unexpected pre-migration ACK boundary")
