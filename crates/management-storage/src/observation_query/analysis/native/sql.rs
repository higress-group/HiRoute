//! Source and lineage guard used both at capture and when validating a lease.
//! Explicit full cuts require a post-cut child origin. A generic barrier is
//! also compatible with content-only deletion if pre-barrier facts survive.
const USABLE: &str = r#"
EXISTS (SELECT 1 FROM observation_query_request src
    WHERE src.workspace=e.workspace AND src.control_epoch=e.control_epoch
      AND src.request_id=e.request_id AND src.started_at_ms >= $4)
AND EXISTS (SELECT 1 FROM observation_query_request parent
    WHERE parent.workspace=e.workspace AND parent.control_epoch=e.control_epoch
      AND parent.session_id=e.parent_id AND parent.started_at_ms >= $4)
AND NOT EXISTS (
    SELECT 1 FROM (
        SELECT cut.through_ms FROM observation_query_native_cut cut
        WHERE cut.workspace=e.workspace AND cut.control_epoch=e.control_epoch
          AND cut.session_id IN (e.parent_id,e.child_id)
        UNION ALL
        SELECT barrier.through_ms FROM (
            SELECT session_id,through_ms FROM observation_query_session_tombstone
            WHERE workspace=e.workspace AND control_epoch=e.control_epoch
              AND session_id IN (e.parent_id,e.child_id)
            UNION ALL
            SELECT session_id,through_ms FROM observation_query_native_expiry
            WHERE workspace=e.workspace AND control_epoch=e.control_epoch
              AND session_id IN (e.parent_id,e.child_id)
        ) barrier
        WHERE NOT EXISTS (SELECT 1 FROM observation_query_native_cut cut
              WHERE cut.workspace=e.workspace AND cut.control_epoch=e.control_epoch
                AND cut.session_id=barrier.session_id)
          AND NOT EXISTS (SELECT 1 FROM observation_query_request kept
              WHERE kept.workspace=e.workspace AND kept.control_epoch=e.control_epoch
                AND kept.session_id=barrier.session_id AND kept.started_at_ms<=barrier.through_ms)
    ) barrier
    WHERE NOT EXISTS (SELECT 1 FROM observation_query_native_origin origin
        WHERE origin.workspace=e.workspace AND origin.control_epoch=e.control_epoch
          AND origin.session_id=e.child_id AND origin.not_before_ms>barrier.through_ms
          AND origin.not_before_ms<=e.observed_ms-1000
          AND NOT EXISTS (SELECT 1 FROM observation_query_request old
              WHERE old.workspace=e.workspace AND old.control_epoch=e.control_epoch
                AND old.session_id=origin.session_id AND old.started_at_ms<origin.not_before_ms))
)"#;

// Look up only incident pairs. Select the last version at R *before* applying
// active, or a negative version would expose the superseded positive row.
const INCIDENT: &str = r#"
SELECT DISTINCT ON (parent_id,child_id) workspace,control_epoch,parent_id,child_id,
       revision,active,request_id,observed_ms
FROM observation_query_native_edge
WHERE workspace=$1 AND control_epoch=$2 AND revision <= $3
  AND (parent_id=node.id OR child_id=node.id)
ORDER BY parent_id,child_id,revision DESC"#;

pub(super) fn edges() -> String {
    format!(
        r#"
WITH RECURSIVE component(id) AS (
    SELECT unnest($5::text[])
    UNION
    SELECT CASE WHEN e.parent_id=node.id THEN e.child_id ELSE e.parent_id END
    FROM component node CROSS JOIN LATERAL ({INCIDENT}) e
    WHERE e.active AND {USABLE}
)
SELECT DISTINCT e.revision,e.parent_id,e.child_id,({USABLE}) AS usable
FROM component node CROSS JOIN LATERAL ({INCIDENT}) e
WHERE e.active ORDER BY e.revision"#
    )
}

pub(super) const ROOTS: &str = r#"
SELECT presence.session_id, (
    SELECT root.proof_id FROM observation_query_native_root root
    JOIN observation_query_request src USING(workspace,control_epoch,request_id)
    WHERE root.workspace=presence.workspace AND root.control_epoch=presence.control_epoch
      AND root.session_id=presence.session_id AND root.revision <= $3 AND src.started_at_ms >= $4
    ORDER BY root.observed_ms DESC,root.proof_id COLLATE "C" LIMIT 1
) FROM observation_query_native_presence presence
WHERE presence.workspace=$1 AND presence.control_epoch=$2 AND presence.revision <= $3
  AND presence.session_id=ANY($5)"#;

pub(super) fn live_edges() -> String {
    format!(
        r#"
SELECT NOT EXISTS (
    SELECT 1 FROM unnest($3::bigint[]) pinned(revision)
    WHERE NOT EXISTS (SELECT 1 FROM observation_query_native_edge e
        WHERE e.workspace=$1 AND e.control_epoch=$2 AND e.revision=pinned.revision AND e.active
          AND {USABLE}
          AND NOT EXISTS (SELECT 1 FROM observation_query_native_edge withdrawn
              WHERE withdrawn.workspace=e.workspace AND withdrawn.control_epoch=e.control_epoch
                AND withdrawn.parent_id=e.parent_id AND withdrawn.child_id=e.child_id
                AND withdrawn.revision>e.revision AND NOT withdrawn.active))
)"#
    )
}

pub(super) const LIVE_ROOTS: &str = r#"
SELECT NOT EXISTS (
    SELECT 1 FROM unnest($3::text[],$4::text[]) pinned(root,proof)
    WHERE NOT EXISTS (SELECT 1 FROM observation_query_native_root root
        JOIN observation_query_request src USING(workspace,control_epoch,request_id)
        WHERE root.workspace=$1 AND root.control_epoch=$2 AND root.session_id=pinned.root
          AND root.proof_id=pinned.proof AND src.started_at_ms >= $5)
)"#;
