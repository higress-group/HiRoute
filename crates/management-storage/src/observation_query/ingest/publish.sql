WITH written AS (
    INSERT INTO observation_query_request AS r (
        workspace, control_epoch, request_id, session_id, started_at_ms, updated_at_ms,
        plan_id, outcome, native_model, summary, valuation, billing, quality, traffic_kind,
        correlation, session_scope, plan_revision, finished_at_ms, accepted_ordinal,
        timeline_facts, turn_id, receipt_id, receipt, facts_completeness, content_capture_enabled
    ) VALUES (
        $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25
    )
    ON CONFLICT (workspace,control_epoch,request_id) DO UPDATE SET
        receipt_id=coalesce(r.receipt_id,excluded.receipt_id),
        receipt=coalesce(r.receipt,excluded.receipt),
        facts_completeness=excluded.facts_completeness, updated_at_ms=excluded.updated_at_ms,
        outcome=excluded.outcome, native_model=excluded.native_model, summary=excluded.summary,
        valuation=excluded.valuation, billing=excluded.billing, quality=excluded.quality,
        traffic_kind=excluded.traffic_kind, correlation=excluded.correlation,
        session_scope=excluded.session_scope, plan_revision=excluded.plan_revision,
        finished_at_ms=excluded.finished_at_ms, accepted_ordinal=excluded.accepted_ordinal,
        timeline_facts=excluded.timeline_facts,
        content_capture_enabled=coalesce(r.content_capture_enabled,excluded.content_capture_enabled)
    RETURNING workspace,control_epoch
)
INSERT INTO observation_query_legacy_session AS s (
    workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,
    facts_completeness,content_completeness
)
SELECT workspace,control_epoch,$4,'',$15,$5,$6,$24,'unknown' FROM written
ON CONFLICT (workspace,control_epoch,session_id) DO UPDATE SET
    updated_at_ms=greatest(s.updated_at_ms,excluded.updated_at_ms),
    correlation=excluded.correlation,
    content_completeness=CASE WHEN $26 THEN 'unknown' ELSE s.content_completeness END,
    tombstone_reason=CASE WHEN $26 THEN NULL ELSE s.tombstone_reason END
WHERE s.correlation='unproven' OR s.correlation=excluded.correlation
