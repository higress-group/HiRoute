"""Install checkpoint-bound observation read scope in the fenced restore tx."""
import re

from .deletion_floors import read_only
from .operator import literal


TABLE = "observation_recovery_lineage"


def stage(db, schema, workspace, checkpoint, target, recovery_id, inventory_sha256,
          read_epochs, rows):
    if (not isinstance(read_epochs, list) or len(read_epochs) < 2
            or read_epochs[-1] != target or read_epochs[-2] != checkpoint
            or any(not isinstance(epoch, str) or not epoch or len(epoch) > 256
                   or any(ord(char) < 32 or 127 <= ord(char) <= 159 for char in epoch)
                   for epoch in read_epochs)
            or len(set(read_epochs)) != len(read_epochs)
            or not re.fullmatch(r"[0-9a-f]{64}", inventory_sha256)):
        raise ValueError("invalid verified observation read lineage")
    namespace = '"' + schema + '"'
    work, old, new, recovery = map(literal, (workspace, checkpoint, target, recovery_id))
    present = rows(db, "SELECT c.relkind FROM pg_class c JOIN pg_namespace n "
                   "ON n.oid=c.relnamespace "
                   f"WHERE n.nspname={literal(schema)} AND c.relname={literal(TABLE)}")
    if present and (len(present) != 1 or present[0]["relkind"] != "r"):
        raise RuntimeError("invalid observation recovery lineage relation")
    if present and rows(db, "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace,"
                       "LATERAL aclexplode(coalesce(c.relacl,acldefault('r',c.relowner))) a "
                       f"WHERE n.nspname={literal(schema)} AND c.relname={literal(TABLE)} "
                       "AND a.grantee<>c.relowner AND (a.grantee=0 OR a.privilege_type<>'SELECT')"):
        raise RuntimeError("checkpoint observation lineage was not operator-owned and read-only")
    previous = rows(db, f"SELECT recovery_id FROM {namespace}.gateway_control_epochs "
                    f"WHERE workspace_id={work} AND control_epoch={old}")
    if len(previous) != 1:
        raise RuntimeError("observation checkpoint epoch unavailable")
    if previous[0]["recovery_id"] is not None:
        if not present:
            raise RuntimeError("checkpoint observation read lineage unavailable")
        prior = rows(db, f"SELECT read_epochs FROM {namespace}.{TABLE} "
                     f"WHERE workspace={work} AND control_epoch={old} "
                     f"AND recovery_id={literal(previous[0]['recovery_id'])}")
        if len(prior) != 1 or prior[0]["read_epochs"] != read_epochs[:-1]:
            raise RuntimeError("checkpoint observation read lineage differs")
    elif read_epochs[:-1] != [checkpoint]:
        raise RuntimeError("fresh checkpoint has inherited observation epochs")
    db.query(f"""CREATE TABLE IF NOT EXISTS {namespace}.{TABLE} (
        workspace text NOT NULL, control_epoch text NOT NULL,
        recovery_id text NOT NULL, checkpoint_control_epoch text NOT NULL,
        checkpoint_inventory_sha256 text NOT NULL CHECK(checkpoint_inventory_sha256 ~ '^[0-9a-f]{{64}}$'),
        read_epochs text[] NOT NULL CHECK(cardinality(read_epochs)>=2),
        PRIMARY KEY(workspace,control_epoch),
        FOREIGN KEY(workspace,control_epoch) REFERENCES {namespace}.gateway_control_epochs(workspace_id,control_epoch),
        FOREIGN KEY(workspace,checkpoint_control_epoch) REFERENCES {namespace}.gateway_control_epochs(workspace_id,control_epoch)
    )""")
    read_only(db, schema, (TABLE,))
    epoch_array = "ARRAY[" + ",".join(map(literal, read_epochs)) + "]::text[]"
    result = db.query(f"""INSERT INTO {namespace}.{TABLE}
        (workspace,control_epoch,recovery_id,checkpoint_control_epoch,checkpoint_inventory_sha256,read_epochs)
        SELECT {work},{new},{recovery},{old},{literal(inventory_sha256)},{epoch_array}
        FROM {namespace}.gateway_control_epochs e
        WHERE e.workspace_id={work} AND e.control_epoch={new}
          AND e.recovery_id={recovery} AND NOT e.recovery_ready
        RETURNING recovery_id""")
    if result != recovery_id:
        raise RuntimeError("observation lineage is not bound to fenced target")
