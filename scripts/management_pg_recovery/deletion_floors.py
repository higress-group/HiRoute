"""Operator-only checkpoint floors, installed inside the fenced restore tx."""
import re

from .operator import literal


TABLES = ("deletion_recovery_frontier", "deletion_recovery_generation_floor")


def stage(db, schema, workspace, checkpoint, target, recovery_id, inventory_sha256, head, rows):
    # All values originate in verify_checkpoint/prepare_target, not runtime or
    # Gateway input. Keep the source checkpoint identity on every floor set.
    if (not re.fullmatch(r"[0-9a-f]{64}", inventory_sha256)
            or not recovery_id or head < 0):
        raise ValueError("invalid verified deletion recovery binding")
    namespace = '"' + schema + '"'
    work, old, new, recovery = map(literal, (workspace, checkpoint, target, recovery_id))
    present = rows(db, "SELECT c.relname,c.relkind FROM pg_class c JOIN pg_namespace n "
                   "ON n.oid=c.relnamespace "
                   f"WHERE n.nspname={literal(schema)} AND c.relname IN ("
                   + ",".join(map(literal, TABLES)) + ")")
    if present and (len(present) != 2 or any(row["relkind"] != "r" for row in present)):
        raise RuntimeError("partial deletion recovery floors")
    prior = ""
    prior_head = "0"
    if present:
        # A second restore must retain the first restore's completed-job floor.
        # Bind that prior floor to the checkpoint's actual recovery identity.
        invalid = rows(db, f"SELECT 1 FROM {namespace}.gateway_control_epochs e "
                       f"LEFT JOIN {namespace}.deletion_recovery_frontier f "
                       "ON f.workspace=e.workspace_id AND f.control_epoch=e.control_epoch "
                       "AND f.recovery_id=e.recovery_id "
                       f"WHERE e.workspace_id={work} AND e.control_epoch={old} "
                       "AND ((e.recovery_id IS NOT NULL AND f.recovery_id IS NULL) "
                       "OR (e.recovery_id IS NULL AND EXISTS(SELECT 1 "
                       f"FROM {namespace}.deletion_recovery_frontier other "
                       "WHERE other.workspace=e.workspace_id AND other.control_epoch=e.control_epoch)) "
                       f"OR f.component_head>{head})")
        if invalid:
            raise RuntimeError("checkpoint lacks bound deletion recovery floors")
        prior = (f" UNION ALL SELECT session_id,generation FROM {namespace}."
                 f"deletion_recovery_generation_floor WHERE workspace={work} AND control_epoch={old}")
        prior_head = (f"coalesce((SELECT component_head FROM {namespace}.deletion_recovery_frontier "
                      f"WHERE workspace={work} AND control_epoch={old}),0)")
    elif rows(db, f"SELECT 1 FROM {namespace}.gateway_control_epochs "
              f"WHERE workspace_id={work} AND control_epoch={old} AND recovery_id IS NOT NULL"):
        raise RuntimeError("checkpoint lacks deletion recovery floors")
    source_head = rows(db, "SELECT coalesce(max(c.sequence),0)::text AS maximum,"
                       f"({prior_head})::text AS restored FROM {namespace}.deletion_compensation c "
                       f"WHERE c.workspace={work} AND c.control_epoch={old}")[0]
    if head != max(int(source_head["maximum"]), int(source_head["restored"])):
        raise RuntimeError("checkpoint deletion head has no committed or restored witness")
    db.query(f"""
        CREATE TABLE IF NOT EXISTS {namespace}.deletion_recovery_frontier (
            workspace text NOT NULL, control_epoch text NOT NULL,
            recovery_id text NOT NULL, checkpoint_control_epoch text NOT NULL,
            checkpoint_inventory_sha256 text NOT NULL CHECK(checkpoint_inventory_sha256 ~ '^[0-9a-f]{{64}}$'),
            component_head bigint NOT NULL CHECK(component_head>=0),
            PRIMARY KEY(workspace,control_epoch),
            FOREIGN KEY(workspace,control_epoch) REFERENCES {namespace}.gateway_control_epochs(workspace_id,control_epoch),
            FOREIGN KEY(workspace,checkpoint_control_epoch) REFERENCES {namespace}.gateway_control_epochs(workspace_id,control_epoch)
        );
        CREATE TABLE IF NOT EXISTS {namespace}.deletion_recovery_generation_floor (
            workspace text NOT NULL, control_epoch text NOT NULL, session_id text NOT NULL,
            generation numeric(20,0) NOT NULL CHECK(generation>0),
            PRIMARY KEY(workspace,control_epoch,session_id),
            FOREIGN KEY(workspace,control_epoch) REFERENCES {namespace}.deletion_recovery_frontier(workspace,control_epoch)
        );
    """)
    read_only(db, schema, TABLES)
    inserted = db.query(f"""INSERT INTO {namespace}.deletion_recovery_frontier
        (workspace,control_epoch,recovery_id,checkpoint_control_epoch,checkpoint_inventory_sha256,component_head)
        SELECT {work},{new},{recovery},{old},{literal(inventory_sha256)},{head}
        FROM {namespace}.gateway_control_epochs e
        WHERE e.workspace_id={work} AND e.control_epoch={new}
          AND e.recovery_id={recovery} AND NOT e.recovery_ready RETURNING recovery_id""")
    if inserted != recovery_id:
        raise RuntimeError("deletion recovery floors are not bound to fenced target")
    db.query(f"""INSERT INTO {namespace}.deletion_recovery_generation_floor
        (workspace,control_epoch,session_id,generation)
        SELECT {work},{new},session_id,max(generation) FROM (
            SELECT session_id,session_generation AS generation FROM {namespace}.deletion_compensation
            WHERE workspace={work} AND control_epoch={old}
            UNION ALL SELECT session_id,session_generation FROM {namespace}.gateway_deletion_barriers
            WHERE workspace_id={work} AND control_epoch={old}
            {prior}
        ) source_rows GROUP BY session_id""")
    return rows(db, "SELECT session_id,generation::text AS generation "
                f"FROM {namespace}.deletion_recovery_generation_floor "
                f"WHERE workspace={work} AND control_epoch={new} ORDER BY session_id")


def read_only(db, schema, tables):
    """Only operator-owned proof tables may use this trusted identifier list."""
    namespace = '"' + schema + '"'
    # Inherited default table DML must never make recovery proofs writable by
    # the service. Copy explicit readers of the existing read-only marker only.
    for table in tables:
        db.query(f"""DO $acl$ DECLARE role_name text; BEGIN
            FOR role_name IN SELECT DISTINCT pg_get_userbyid(a.grantee)
                FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace,
                     LATERAL aclexplode(coalesce(c.relacl,acldefault('r',c.relowner))) a
                WHERE n.nspname={literal(schema)} AND c.relname={literal(table)}
                  AND a.grantee<>0 AND a.grantee<>c.relowner
            LOOP EXECUTE format('REVOKE ALL ON {namespace}.{table} FROM %I',role_name); END LOOP;
            REVOKE ALL ON {namespace}.{table} FROM PUBLIC;
            FOR role_name IN SELECT DISTINCT pg_get_userbyid(a.grantee)
                FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace,
                     LATERAL aclexplode(coalesce(c.relacl,acldefault('r',c.relowner))) a
                WHERE n.nspname={literal(schema)} AND c.relname='gateway_sync_meta'
                  AND a.grantee<>0 AND a.grantee<>c.relowner AND a.privilege_type='SELECT'
            LOOP EXECUTE format('GRANT SELECT ON {namespace}.{table} TO %I',role_name); END LOOP;
        END $acl$;""")
