-- Narrow, read-only epoch capability; the provisioner gains no control-table
-- access. Existing companion installations acquire this on explicit bootstrap.
CREATE OR REPLACE FUNCTION {schema}.quota_retired_workspace(workspace text, expected_epoch text)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $function$
BEGIN
 IF NOT EXISTS(SELECT 1 FROM {schema}.quota_provision_meta
               WHERE singleton AND provisioner_role=session_user::text) THEN RETURN false; END IF;
 RETURN EXISTS(
   SELECT 1 FROM {control_schema}.gateway_sync_workspaces w
   JOIN {control_schema}.gateway_control_epochs e USING(workspace_id,control_epoch)
   WHERE w.workspace_id=workspace AND w.control_epoch=expected_epoch AND e.recovery_ready
 );
END
$function$;
