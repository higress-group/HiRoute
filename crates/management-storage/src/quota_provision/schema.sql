CREATE TABLE {schema}.quota_provision_meta (
    singleton boolean PRIMARY KEY CHECK(singleton),
    version integer NOT NULL CHECK(version=1),
    control_schema text NOT NULL,
    provisioner_role text NOT NULL,
    authorizer_role text NOT NULL
);
CREATE TABLE {schema}.quota_provision_grants (
    grant_id text PRIMARY KEY,
    workspace_id text NOT NULL,
    redis_target text NOT NULL,
    redis_prefix text NOT NULL,
    -- A Redis endpoint alias, new prefix, or failover cannot reissue the same period.
    ledger_address text NOT NULL UNIQUE,
    grant_json text NOT NULL,
    grant_digest text NOT NULL,
    claimed boolean NOT NULL DEFAULT false
);
CREATE FUNCTION {schema}.quota_provision_immutable() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog AS $function$
BEGIN
    IF TG_OP='DELETE' THEN
        RAISE EXCEPTION 'quota provision grants are durable';
    END IF;
    IF (NEW.grant_id,NEW.workspace_id,NEW.redis_target,NEW.redis_prefix,
        NEW.ledger_address,NEW.grant_json,NEW.grant_digest)
        IS DISTINCT FROM
        (OLD.grant_id,OLD.workspace_id,OLD.redis_target,OLD.redis_prefix,
        OLD.ledger_address,OLD.grant_json,OLD.grant_digest)
        OR (OLD.claimed AND NOT NEW.claimed) THEN
        RAISE EXCEPTION 'quota provision grants are immutable';
    END IF;
    RETURN NEW;
END
$function$;
CREATE TRIGGER quota_provision_immutable BEFORE UPDATE OR DELETE
    ON {schema}.quota_provision_grants
    FOR EACH ROW EXECUTE FUNCTION {schema}.quota_provision_immutable();
CREATE FUNCTION {schema}.quota_lock_workspace(workspace text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $function$
BEGIN
    PERFORM 1 FROM {control_schema}.workspace_revision_heads
        WHERE workspace_id=workspace FOR UPDATE;
    RETURN FOUND;
END
$function$;
