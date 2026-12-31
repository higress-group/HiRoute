CREATE OR REPLACE FUNCTION {schema}.mw_legacy_direct_claim() RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER SET search_path=pg_catalog AS $$
BEGIN
    IF NEW.authorization_id LIKE 'direct:%' THEN
        NEW.claim_uid := NEW.authorization_id;
    ELSIF NEW.revoked AND NEW.authorization_id LIKE 'retired-direct:%' THEN
        SELECT g.claim_uid INTO STRICT NEW.claim_uid
        FROM {schema}.observation_tier2_grant g
        WHERE g.workspace=NEW.workspace AND g.control_epoch=NEW.control_epoch
          AND g.channel=NEW.channel AND g.grant_digest=NEW.grant_digest
          AND g.namespace=NEW.namespace AND g.service_account=NEW.service_account
          AND g.pod_name=NEW.pod_name AND g.pod_uid=NEW.pod_uid
          AND g.authorization_id LIKE 'direct:%' AND NOT g.revoked;
    END IF;
    RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION {schema}.mw_legacy_direct_claim() FROM PUBLIC;
DROP TRIGGER IF EXISTS mw_legacy_direct_claim ON {schema}.observation_tier2_grant;
CREATE TRIGGER mw_legacy_direct_claim BEFORE INSERT ON {schema}.observation_tier2_grant
FOR EACH ROW WHEN (NEW.claim_uid IS NULL)
EXECUTE FUNCTION {schema}.mw_legacy_direct_claim();
