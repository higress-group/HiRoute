"""Complete PostgreSQL inventory shared by backup and recovery admission.

The caller keeps database admission closed and the same recovery transaction or
writer fence held throughout every query. Query results contain row hashes and
schema metadata, without plaintext bodies or credentials.
"""

import hashlib
import json
import re

from .operator import literal


USER_SCHEMAS = "n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname !~ '^pg_toast'"
SETTINGS = "SET TIME ZONE 'UTC'; SET bytea_output='hex'; SET extra_float_digits=3; SET search_path=pg_catalog;\n"


def identifier(value: str) -> str:
    return '"' + value.replace('"', '""') + '"'


def database_inventory(query, *, pre_ready_epoch=None) -> dict:
    """Return the original T17 table, schema and sequence fingerprints.

    `query(sql)` returns stripped psql -XqAt output and raises on SQL failure.
    """
    def read(statement):
        return query(SETTINGS + statement)

    def rows(statement):
        return json.loads(read(
            "SELECT coalesce(jsonb_agg(to_jsonb(result)),'[]'::jsonb) FROM ("
            + statement + ") result;"
        ))

    tables = rows(
        "SELECT n.nspname AS schema,c.relname AS name,c.relkind AS kind "
        "FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace "
        f"WHERE {USER_SCHEMAS} AND c.relkind IN ('r','p') "
        "ORDER BY n.nspname COLLATE \"C\",c.relname COLLATE \"C\""
    )
    table_facts = {}
    for table in tables:
        name = f"{table['schema']}.{table['name']}"
        qualified = identifier(table["schema"]) + "." + identifier(table["name"])
        row_json = "to_jsonb(t)"
        if pre_ready_epoch is not None:
            schema, workspace, epoch, recovery_id = pre_ready_epoch
            if (table["schema"], table["name"]) == (schema, "gateway_control_epochs"):
                # Compare the released target to the prepared checkpoint. Only this
                # recovery's readiness boolean changed as part of the ready transaction.
                row_json = (
                    f"(CASE WHEN t.workspace_id={literal(workspace)} "
                    f"AND t.control_epoch={literal(epoch)} AND t.recovery_id={literal(recovery_id)} "
                    "THEN jsonb_set(to_jsonb(t),'{recovery_ready}','false'::jsonb,false) "
                    "ELSE to_jsonb(t) END)"
                )
        hashes = read(
            f"SELECT encode(sha256(convert_to({row_json}::text,'UTF8')),'hex') AS hash "
            f"FROM {qualified} t ORDER BY 1;"
        ).splitlines()
        table_facts[name] = {
            "count": len(hashes),
            "sha256": hashlib.sha256("\n".join(hashes).encode()).hexdigest(),
        }

    schema = {
        "tables": tables,
        # Grants affect whether the retained application can use its recovered data.
        "relations": rows(
            "SELECT n.nspname AS schema,c.relname AS name,pg_get_userbyid(c.relowner) AS owner,"
            "ARRAY(SELECT item::text FROM unnest(c.relacl) item ORDER BY item::text) AS grants "
            "FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace "
            f"WHERE {USER_SCHEMAS} AND c.relkind IN ('r','p','S','v','m') ORDER BY n.nspname,c.relname"
        ),
        "columns": rows(
            "SELECT n.nspname AS schema,c.relname AS table_name,a.attname AS name,"
            "a.attnum AS position,format_type(a.atttypid,a.atttypmod) AS type,"
            "a.attnotnull AS not_null,a.attidentity AS identity,a.attgenerated AS generated,"
            "pg_get_expr(d.adbin,d.adrelid) AS default_expression "
            "FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid "
            "JOIN pg_namespace n ON n.oid=c.relnamespace "
            "LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum "
            f"WHERE {USER_SCHEMAS} AND c.relkind IN ('r','p') AND a.attnum>0 AND NOT a.attisdropped "
            "ORDER BY n.nspname,c.relname,a.attnum"
        ),
        "constraints": rows(
            "SELECT n.nspname AS schema,c.relname AS table_name,k.conname AS name,"
            "pg_get_constraintdef(k.oid,true) AS definition "
            "FROM pg_constraint k JOIN pg_class c ON c.oid=k.conrelid "
            "JOIN pg_namespace n ON n.oid=c.relnamespace "
            f"WHERE {USER_SCHEMAS} ORDER BY n.nspname,c.relname,k.conname"
        ),
        "indexes": rows(
            "SELECT schemaname AS schema,tablename AS table_name,indexname AS name,indexdef AS definition "
            "FROM pg_indexes WHERE schemaname NOT IN ('pg_catalog','information_schema') "
            "AND schemaname !~ '^pg_toast' ORDER BY schemaname,tablename,indexname"
        ),
        "views": rows(
            "SELECT n.nspname AS schema,c.relname AS name,pg_get_viewdef(c.oid,true) AS definition "
            "FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace "
            f"WHERE {USER_SCHEMAS} AND c.relkind IN ('v','m') ORDER BY n.nspname,c.relname"
        ),
    }
    sequence_facts = {}
    for sequence in rows(
        "SELECT n.nspname AS schema,c.relname AS name,s.seqstart,s.seqincrement,"
        "s.seqmax,s.seqmin,s.seqcache,s.seqcycle FROM pg_sequence s "
        "JOIN pg_class c ON c.oid=s.seqrelid JOIN pg_namespace n ON n.oid=c.relnamespace "
        f"WHERE {USER_SCHEMAS} ORDER BY n.nspname,c.relname"
    ):
        qualified = identifier(sequence["schema"]) + "." + identifier(sequence["name"])
        state = rows(f"SELECT last_value,is_called FROM {qualified}")
        sequence_facts[f"{sequence['schema']}.{sequence['name']}"] = {
            "definition": sequence, "state": state,
        }
    return {
        "tables": table_facts,
        "schema": schema,
        "schema_sha256": hashlib.sha256(json.dumps(schema, sort_keys=True).encode()).hexdigest(),
        "sequences": sequence_facts,
    }


def require_epoch_inventory(manifest_facts, schema):
    """Reject an incomplete backup before withdrawing the serving generation."""
    if (not isinstance(schema, str) or not re.fullmatch(r"[a-z][a-z0-9_]{0,62}", schema)
            or schema in ("public", "information_schema") or schema.startswith("pg_")):
        raise ValueError("invalid management schema")
    required = {
        f"{schema}.{name}" for name in (
            "management_bootstrap", "control_repository_meta", "workspace_revision_heads",
            "decision_services", "decision_service_heads", "decision_source_effects",
            "publication_heads", "gateway_sync_meta", "gateway_control_epochs",
            "gateway_sync_workspaces", "gateway_protected_materials", "gateway_bundle_versions",
            "gateway_bundle_materials", "gateway_budget_periods", "gateway_native_routes",
            "gateway_deletion_barriers", "gateway_sync_sessions", "tier1_stream", "tier1_event",
        )
    }
    if not isinstance(manifest_facts, dict):
        raise ValueError("missing backup inventory")
    tables = manifest_facts.get("tables")
    if not isinstance(tables, dict) or not required.issubset(tables):
        raise ValueError("backup inventory lacks production Gateway epoch and Tier1 tables")
    for table in ("gateway_sync_workspaces", "gateway_control_epochs"):
        row = tables[f"{schema}.{table}"]
        if (not isinstance(row, dict) or type(row.get("count")) is not int
                or row["count"] < 1):
            raise ValueError("backup inventory lacks initialized Gateway epoch")


def verify_checkpoint(query, manifest_facts, schema) -> dict:
    """Compare the pinned inventory while the management DB remains fenced."""
    require_epoch_inventory(manifest_facts, schema)
    for table, version in (("management_bootstrap", "1"), ("control_repository_meta", "3"),
                           ("gateway_sync_meta", "1")):
        if query(f'SELECT version FROM "{schema}".{table} WHERE singleton') != version:
            raise ValueError("unsupported restored management schema: " + table)
    tables = manifest_facts["tables"]
    actual = database_inventory(query)
    fields = ("tables", "schema", "schema_sha256", "sequences")
    differences = [name for name in fields if name not in manifest_facts
                   or manifest_facts[name] != actual[name]]
    if differences:
        changed = {name: {"expected": tables.get(name), "restored": actual["tables"].get(name)}
                   for name in sorted(tables.keys() | actual["tables"].keys())
                   if tables.get(name) != actual["tables"].get(name)}
        raise RuntimeError("recovery checkpoint mismatch: " + json.dumps(
            {"sections": differences, "tables": changed}, sort_keys=True))
    return actual
