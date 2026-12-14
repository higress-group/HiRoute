"""Bind pending outbox work to local deletion witnesses in a verified checkpoint."""
from .deletion_floors import read_only
from .operator import literal


TABLE = "deletion_recovery_job_witness"


def stage(db, schema, workspace, checkpoint, target, rows):
    namespace = '"' + schema + '"'
    work, old, new = map(literal, (workspace, checkpoint, target))
    present = rows(db, "SELECT c.relkind FROM pg_class c JOIN pg_namespace n "
                   "ON n.oid=c.relnamespace "
                   f"WHERE n.nspname={literal(schema)} AND c.relname={literal(TABLE)}")
    if present and (len(present) != 1 or present[0]["relkind"] != "r"):
        raise RuntimeError("invalid deletion recovery witness relation")
    if present and rows(db, "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace,"
                       "LATERAL aclexplode(coalesce(c.relacl,acldefault('r',c.relowner))) a "
                       f"WHERE n.nspname={literal(schema)} AND c.relname={literal(TABLE)} "
                       "AND a.grantee<>c.relowner AND (a.grantee=0 OR a.privilege_type<>'SELECT')"):
        raise RuntimeError("checkpoint deletion witness was not operator-owned and read-only")
    db.query(f"""CREATE TABLE IF NOT EXISTS {namespace}.{TABLE} (
        workspace text NOT NULL, control_epoch text NOT NULL, operation_id text NOT NULL,
        local_control_epoch text NOT NULL,
        job_sha256 text NOT NULL CHECK(job_sha256 ~ '^[0-9a-f]{{64}}$'),
        outcome_sha256 text NOT NULL CHECK(outcome_sha256 ~ '^[0-9a-f]{{64}}$'),
        tombstone_sha256 text NOT NULL CHECK(tombstone_sha256 ~ '^[0-9a-f]{{64}}$'),
        PRIMARY KEY(workspace,control_epoch,operation_id),
        FOREIGN KEY(workspace,control_epoch) REFERENCES {namespace}.deletion_recovery_frontier(workspace,control_epoch),
        FOREIGN KEY(workspace,control_epoch,operation_id) REFERENCES {namespace}.deletion_compensation(workspace,control_epoch,operation_id),
        FOREIGN KEY(workspace,local_control_epoch) REFERENCES {namespace}.gateway_control_epochs(workspace_id,control_epoch)
    )""")
    read_only(db, schema, (TABLE,))
    # A direct same-checkpoint witness wins. Otherwise follow only this
    # checkpoint's already bound prior proof, preserving its original local epoch.
    expected = rows(db, f"SELECT count(*)::text AS count FROM {namespace}.deletion_compensation "
                    f"WHERE workspace={work} AND control_epoch={new}")[0]["count"]
    installed = db.query(f"""INSERT INTO {namespace}.{TABLE}
        (workspace,control_epoch,operation_id,local_control_epoch,job_sha256,outcome_sha256,tombstone_sha256)
        SELECT c.workspace,c.control_epoch,c.operation_id,d.control_epoch,
               encode(sha256(convert_to((to_jsonb(c)-'control_epoch'-'barrier_generation')::text,'UTF8')),'hex'),
               encode(sha256(convert_to(to_jsonb(d)::text,'UTF8')),'hex'),
               encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex')
        FROM {namespace}.deletion_compensation c
        JOIN {namespace}.deletion_compensation original
          ON original.workspace=c.workspace AND original.control_epoch={old}
         AND original.operation_id=c.operation_id
         AND to_jsonb(original)-'control_epoch'-'barrier_generation'=to_jsonb(c)-'control_epoch'-'barrier_generation'
        JOIN {namespace}.gateway_deletion_barriers b
          ON b.workspace_id=original.workspace AND b.control_epoch=original.control_epoch
         AND b.operation_id=original.operation_id AND b.sequence=original.sequence
         AND b.session_id=original.session_id AND b.session_generation=original.session_generation
        JOIN {namespace}.gateway_control_epochs e
          ON e.workspace_id=original.workspace AND e.control_epoch=original.control_epoch
        LEFT JOIN {namespace}.{TABLE} p
          ON p.workspace=original.workspace AND p.control_epoch=original.control_epoch
         AND p.operation_id=original.operation_id
        LEFT JOIN {namespace}.deletion_recovery_frontier f
          ON f.workspace=p.workspace AND f.control_epoch=p.control_epoch AND f.recovery_id=e.recovery_id
        JOIN {namespace}.observation_query_delete_job d
          ON d.workspace=c.workspace AND d.change_digest=c.accepted_change_digest
         AND d.control_epoch=CASE WHEN EXISTS(SELECT 1 FROM {namespace}.observation_query_delete_job direct
             WHERE direct.workspace=c.workspace AND direct.control_epoch={old}
               AND direct.change_digest=c.accepted_change_digest) THEN {old} ELSE p.local_control_epoch END
        JOIN {namespace}.observation_query_session_tombstone t
          ON t.workspace=d.workspace AND t.control_epoch=d.control_epoch AND t.session_id=c.session_id
         AND t.through_ms>=c.through_ms AND (NOT t.content_only OR c.content_only)
         AND (NOT c.delete_rollups OR t.delete_rollups)
        WHERE c.workspace={work} AND c.control_epoch={new}
          AND c.accepted_change_digest='sha256:'||c.operation_id
          AND (d.control_epoch={old} OR (f.recovery_id IS NOT NULL
            AND p.job_sha256=encode(sha256(convert_to((to_jsonb(original)-'control_epoch'-'barrier_generation')::text,'UTF8')),'hex')
            AND p.outcome_sha256=encode(sha256(convert_to(to_jsonb(d)::text,'UTF8')),'hex')
            AND p.tombstone_sha256=encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex')))
        RETURNING operation_id""").splitlines()
    if len(installed) != int(expected):
        raise RuntimeError("checkpoint pending deletion lacks original outcome/tombstone closure")
    # This is an explicitly verified recovery projection, not a second local
    # deletion or an outcome relabel. New-epoch late WAL/content needs the same
    # through/policy fence before the recovered consumer can become ready.
    db.query(f"""INSERT INTO {namespace}.observation_query_session_tombstone
        (workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
        SELECT t.workspace,{new},t.session_id,bool_and(t.content_only),bool_or(t.delete_rollups),
               max(t.deleted_at_ms),max(t.through_ms)
        FROM {namespace}.{TABLE} p
        JOIN {namespace}.deletion_compensation c
          ON c.workspace=p.workspace AND c.control_epoch=p.control_epoch AND c.operation_id=p.operation_id
        JOIN {namespace}.observation_query_session_tombstone t
          ON t.workspace=p.workspace AND t.control_epoch=p.local_control_epoch AND t.session_id=c.session_id
        WHERE p.workspace={work} AND p.control_epoch={new}
        GROUP BY t.workspace,t.session_id""")
    return {"count": len(installed)}
