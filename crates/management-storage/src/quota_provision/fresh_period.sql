-- This is a limited deployment capability for the existing trusted provisioner,
-- not a balance issuer. It takes no money, period or success flag from the caller.
CREATE OR REPLACE FUNCTION {schema}.quota_publish_verified_period(id text, expected_digest text)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $function$
DECLARE
 g record; d record; s record; previous record; doc jsonb;
 epoch numeric(20,0); expiry bigint; period text; budget text;
BEGIN
 IF NOT EXISTS(SELECT 1 FROM {schema}.quota_provision_meta
               WHERE singleton AND provisioner_role=session_user::text) THEN RETURN false; END IF;
 SELECT * INTO g FROM {schema}.quota_provision_grants WHERE grant_id=id;
 IF NOT FOUND OR NOT g.claimed OR g.grant_digest IS DISTINCT FROM expected_digest THEN RETURN false; END IF;
 doc:=g.grant_json::jsonb;
 IF coalesce(doc->'import','null'::jsonb)<>'null'::jsonb
    OR doc->>'grant_id' IS DISTINCT FROM g.grant_id
    OR doc->>'workspace_id' IS DISTINCT FROM g.workspace_id
    OR doc->>'redis_target' IS DISTINCT FROM g.redis_target
    OR doc->>'redis_prefix' IS DISTINCT FROM g.redis_prefix THEN RETURN false; END IF;
 IF NOT {schema}.quota_lock_workspace(g.workspace_id) THEN RETURN false; END IF;
 IF EXISTS(SELECT 1 FROM {control_schema}.writer_claim WHERE workspace_id=g.workspace_id)
    OR EXISTS(SELECT 1 FROM {control_schema}.operations WHERE workspace_id=g.workspace_id AND finalization_pending)
    THEN RETURN false; END IF;
 SELECT w.control_epoch,e.recovery_ready INTO s FROM {control_schema}.gateway_sync_workspaces w
 JOIN {control_schema}.gateway_control_epochs e USING(workspace_id,control_epoch)
 WHERE w.workspace_id=g.workspace_id;
 IF NOT FOUND OR NOT s.recovery_ready OR s.control_epoch IS DISTINCT FROM doc->>'control_epoch' THEN RETURN false; END IF;
 budget:=doc->>'budget_id'; period:=doc->>'period_id'; epoch:=(doc->>'budget_epoch')::numeric; expiry:=(doc->>'expires_at_unix_ms')::bigint;
 IF budget IS NULL OR period IS NULL OR period='' OR epoch IS NULL OR epoch<=0
    OR epoch>18446744073709551615 OR expiry IS NULL OR expiry<=floor(extract(epoch FROM clock_timestamp())*1000)::bigint THEN RETURN false; END IF;
 SELECT b.definition_digest,b.owner_operation_id,o.state,o.finalization_pending INTO d
 FROM {control_schema}.key_budget_definitions b JOIN {control_schema}.operations o
 ON o.workspace_id=b.workspace_id AND o.operation_id=b.owner_operation_id
 WHERE b.workspace_id=g.workspace_id AND b.budget_id=budget;
 IF NOT FOUND OR d.definition_digest IS DISTINCT FROM doc->>'definition_digest'
    OR d.owner_operation_id IS DISTINCT FROM doc->>'definition_owner_operation_id'
    OR d.state<>'succeeded' OR d.finalization_pending THEN RETURN false; END IF;
 SELECT budget_epoch,period_id,expires_at_ms,definition_digest INTO previous
 FROM {control_schema}.gateway_budget_periods WHERE workspace_id=g.workspace_id
 AND control_epoch=s.control_epoch AND budget_id=budget ORDER BY budget_epoch DESC LIMIT 1;
 IF FOUND THEN
   IF previous.budget_epoch=epoch AND previous.period_id=period AND previous.expires_at_ms=expiry
      AND previous.definition_digest=d.definition_digest THEN RETURN true; END IF;
   IF previous.budget_epoch>=epoch THEN RETURN false; END IF;
 END IF;
 INSERT INTO {control_schema}.gateway_budget_periods(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms)
 VALUES(g.workspace_id,s.control_epoch,budget,d.definition_digest,epoch,period,expiry);
 UPDATE {control_schema}.gateway_sync_workspaces SET material_revision=material_revision+1 WHERE workspace_id=g.workspace_id;
 RETURN true;
END
$function$;
