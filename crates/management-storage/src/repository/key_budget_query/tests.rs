use super::*;
use hiroute_domain::{KeyBudgetDefinitionV1, KeyBudgetPolicyV1};

struct Authority {
    grant: QuotaProvisionGrant,
    budget: KeySpendingBudgetV1,
    json: String,
    digest: String,
    address: String,
    grant_digest: String,
}

impl Authority {
    fn new() -> Self {
        let definition = KeyBudgetDefinitionV1 {
            budget_id: "budget-1".into(),
            revision: 17,
            display_name: "Budget".into(),
            policy: KeyBudgetPolicyV1 {
                currency: "USD".into(),
                amount_micros: 900,
                renewal: None,
            },
        };
        let budget = KeySpendingBudgetV1 {
            definition,
            budget_epoch: 4,
            period_id: "period-4".into(),
            expires_at_unix_ms: 2_000_000_000_000,
        };
        let grant = QuotaProvisionGrant {
            grant_id: "grant-1".into(),
            workspace_id: WorkspaceId::parse("ws-1").unwrap(),
            control_epoch: "control-1".into(),
            budget_id: budget.definition.budget_id.clone(),
            definition_digest: CanonicalDigest::of(&budget.definition).unwrap(),
            definition_owner_operation_id: "owner-1".into(),
            period_id: budget.period_id.clone(),
            budget_epoch: budget.budget_epoch,
            expires_at_unix_ms: budget.expires_at_unix_ms,
            opening_micros: 0,
            redis_target: "rediss://localhost:6379/0".into(),
            redis_prefix: "budget:".into(),
            import: None,
        };
        Self {
            json: serde_json::to_string(&budget.definition).unwrap(),
            digest: grant.definition_digest.to_string(),
            address: budget.ledger_address(grant.workspace_id.as_str(), &grant.control_epoch),
            grant_digest: CanonicalDigest::of(&grant).unwrap().to_string(),
            grant,
            budget,
        }
    }

    fn check(&self, claimed: bool) -> PortResult<()> {
        verify_authority(
            &self.grant,
            &self.grant_digest,
            claimed,
            "ws-1",
            "rediss://localhost:6379/0",
            "budget:",
            &self.address,
            &WorkspaceId::parse("ws-1").unwrap(),
            "control-1",
            "rediss://localhost:6379/0",
            "budget:",
            &self.budget,
            &self.json,
            &self.digest,
            &self.digest,
            "owner-1",
        )
    }
}

#[test]
fn zero_opening_requires_a_claimed_matching_authority() {
    let value = Authority::new();
    assert!(
        value.check(true).is_ok(),
        "explicit trusted zero is a valid provision"
    );
    assert!(
        value.check(false).is_err(),
        "unclaimed is unknown, never zero"
    );
}

#[test]
fn every_account_and_configuration_binding_is_required() {
    let mutations: &[fn(&mut Authority)] = &[
        |v| v.grant.workspace_id = WorkspaceId::parse("ws-other").unwrap(),
        |v| v.grant.control_epoch = "control-other".into(),
        |v| v.grant.redis_target = "rediss://localhost:6379/1".into(),
        |v| v.grant.redis_prefix = "other:".into(),
        |v| v.grant.definition_owner_operation_id = "other-owner".into(),
        |v| v.grant.budget_epoch += 1,
        |v| v.grant.period_id = "other-period".into(),
        |v| v.grant.expires_at_unix_ms += 1,
        |v| v.grant.budget_id = "other-budget".into(),
        |v| v.budget.definition.revision += 1,
        |v| v.address = "other-address".into(),
    ];
    for mutate in mutations {
        let mut value = Authority::new();
        mutate(&mut value);
        value.grant_digest = CanonicalDigest::of(&value.grant).unwrap().to_string();
        assert!(value.check(true).is_err());
    }
}

#[test]
fn corrupt_grant_and_definition_digests_are_rejected() {
    let mut value = Authority::new();
    value.grant_digest = CanonicalDigest::of(&"wrong").unwrap().to_string();
    assert!(value.check(true).is_err());
    let mut value = Authority::new();
    value.json = value.json.replace("900", "901");
    assert!(value.check(true).is_err());
    let mut value = Authority::new();
    value.digest = CanonicalDigest::of(&"wrong").unwrap().to_string();
    assert!(value.check(true).is_err());
}
