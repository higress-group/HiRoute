//! A management budget edit binds policy to a saved Key. The provisioner owns the ledger opening.
use super::*;

impl EnterpriseProvider {
    pub(super) fn check_budget_edit(
        &self,
        request: &ComputeManagementChangeV3,
        edits: &[KeyBudgetEditV1],
    ) -> Result<(), Error> {
        let change = &request.change;
        let ComputeManagementSubjectV2::SavedSource { source_id } = &change.subject else {
            return Err(Error::Invalid);
        };
        if request.schema != COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3
            || request.api_link.is_some()
            || change.edit.is_some()
            || change.validation.is_some()
            || !change.key_edits.is_empty()
            || edits.iter().any(|edit| {
                !matches!(edit.key, KeyBudgetSelectorV1::Saved { .. })
                    || matches!(
                        edit.assignment,
                        KeyBudgetAssignmentV1::Configure {
                            initial_remaining_micros: Some(_),
                            ..
                        }
                    )
            })
        {
            return Err(Error::Invalid);
        }

        let repository = &self.config.repository;
        let source = repository
            .compute_management_source(source_id)
            .map_err(map_port)?
            .ok_or(Error::NotFound)?;
        let same_state = matches!(
            (&source.state, &change.intent),
            (
                MaterializationState::Ready,
                ComputeManagementIntentV2::SaveReady
            ) | (
                MaterializationState::Disabled,
                ComputeManagementIntentV2::SaveDisabled
            )
        );
        if !source.provenance.is_native()
            || !same_state
            || !change
                .selected_model_refs
                .iter()
                .eq(source.models.iter().map(|m| &m.model_ref))
        {
            return Err(Error::Invalid);
        }

        // Apply replays the canonical V3 spec, which may include the source's saved defaults.
        if !request.default_preferences.is_empty() {
            let existing = repository
                .source_default_preferences(source_id)
                .map_err(map_port)?;
            for (binding, fields) in &request.default_preferences {
                let Some(saved) = existing.get(binding) else {
                    return Err(Error::Invalid);
                };
                if fields
                    .iter()
                    .any(|(key, value)| saved.get(key) != Some(value))
                {
                    return Err(Error::Invalid);
                }
            }
        }
        Ok(())
    }
}

impl EnterpriseProvider {
    pub(super) fn read_key_budgets(
        &self,
        query: ComputeKeyBudgetsQueryV1,
    ) -> Result<ComputeKeyBudgetsResultV1, Error> {
        let metadata = || {
            let repository = &self.config.repository;
            match self.budget_read.as_ref() {
                Some(reader) => repository.read_key_budget_metadata(
                    query.source_id.as_deref(),
                    query.cursor.as_deref(),
                    &reader.target,
                    &reader.prefix,
                ),
                None => repository.read_key_budget_metadata_without_redis(
                    query.source_id.as_deref(),
                    query.cursor.as_deref(),
                ),
            }
            .map_err(map_port)
        };
        let before = metadata()?;
        if before.budgets.is_empty() {
            return Ok(ComputeKeyBudgetsResultV1 {
                source_id: query.source_id,
                bindings: before.bindings,
                budgets: Vec::new(),
                next_cursor: before.next_cursor,
            });
        }
        let reader = self.budget_read.as_ref().ok_or(Error::Unavailable)?;
        let deadline = std::time::Instant::now()
            .checked_add(reader.call_budget)
            .ok_or(Error::Unavailable)?;
        let scope = hiroute_gateway::ports::ExecutionScope::new(
            deadline,
            tokio_util::sync::CancellationToken::new(),
        );
        let witness = CanonicalDigest::of(&before).map_err(|_| Error::Corrupt)?;
        let at_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| Error::Unavailable)?
                .as_millis(),
        )
        .map_err(|_| Error::Unavailable)?;
        let budgets = reader.runtime().block_on(async {
            let mut views = Vec::with_capacity(before.budgets.len());
            for entry in &before.budgets {
                let balance = reader
                    .reader
                    .read(
                        self.config.repository.workspace(),
                        &entry.control_epoch,
                        &entry.budget,
                        &entry.grant_digest,
                        entry.opening_micros,
                        &scope,
                    )
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let mut lifetime = entry.lifetime_spent_before_period_micros;
                for period in &entry.historical_periods {
                    let historical = reader
                        .reader
                        .read_historical(
                            self.config.repository.workspace(),
                            &period.control_epoch,
                            &period.budget,
                            &period.grant_digest,
                            period.opening_micros,
                            &scope,
                        )
                        .await
                        .map_err(|_| Error::Unavailable)?;
                    lifetime = lifetime
                        .checked_add(historical.spent_micros)
                        .ok_or(Error::Unavailable)?;
                }
                views.push(budget_view(entry, balance, lifetime, at_ms)?);
            }
            Ok::<_, Error>(views)
        })?;
        // A policy edit, unbind, grant change or recovery during Redis I/O must
        // not publish a mixed PostgreSQL/Redis view under the old authority.
        if CanonicalDigest::of(&metadata()?).map_err(|_| Error::Corrupt)? != witness {
            return Err(Error::Unavailable);
        }
        Ok(ComputeKeyBudgetsResultV1 {
            source_id: query.source_id,
            bindings: before.bindings,
            budgets,
            next_cursor: before.next_cursor,
        })
    }
}

fn budget_view(
    entry: &hiroute_management_storage::repository::key_budget_query::KeyBudgetReadEntry,
    balance: hiroute_gateway::quota_balance::QuotaBalance,
    lifetime_before_period_micros: u64,
    at_ms: i64,
) -> Result<KeyBudgetViewV1, Error> {
    let reserved = i64::try_from(balance.occupied_micros).map_err(|_| Error::Unavailable)?;
    Ok(KeyBudgetViewV1 {
        definition: entry.budget.definition.clone(),
        // Redis available excludes active reservations; the released view's
        // balance includes them. Preserve debt while clamping only availability.
        balance_micros: balance
            .available_micros
            .checked_add(reserved)
            .ok_or(Error::Unavailable)?,
        reserved_micros: balance.occupied_micros,
        available_micros: balance.available_micros.max(0) as u64,
        spent_micros: balance.spent_micros,
        lifetime_spent_micros: lifetime_before_period_micros
            .checked_add(balance.spent_micros)
            .ok_or(Error::Unavailable)?,
        next_renewal_at_ms: entry
            .budget
            .definition
            .policy
            .renewal
            .as_ref()
            .map(|renewal| {
                renewal
                    .elapsed(at_ms)
                    .and_then(|index| renewal.event_at(index))
                    .map_err(|_| Error::Unavailable)
            })
            .transpose()?,
        key_count: entry.key_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_control_protocol::snapshots::KeySpendingBudgetV1;
    use hiroute_gateway::quota_balance::QuotaBalance;
    use hiroute_management_storage::repository::key_budget_query::KeyBudgetReadEntry;

    fn entry() -> KeyBudgetReadEntry {
        KeyBudgetReadEntry {
            budget: KeySpendingBudgetV1 {
                definition: KeyBudgetDefinitionV1 {
                    budget_id: "budget/test".into(),
                    revision: 1,
                    display_name: "Allowance".into(),
                    policy: KeyBudgetPolicyV1 {
                        currency: "USD".into(),
                        amount_micros: 100,
                        renewal: None,
                    },
                },
                budget_epoch: 1,
                period_id: "period/test".into(),
                expires_at_unix_ms: 20_000,
            },
            key_count: 2,
            control_epoch: "epoch/test".into(),
            grant_digest: "digest".into(),
            opening_micros: 100,
            lifetime_spent_before_period_micros: 12,
            historical_periods: Vec::new(),
        }
    }

    #[test]
    fn released_view_preserves_reservations_debt_and_lifetime_baseline() {
        let view = budget_view(
            &entry(),
            QuotaBalance {
                available_micros: 50,
                occupied_micros: 20,
                spent_micros: 30,
            },
            12,
            0,
        )
        .unwrap();
        assert_eq!(
            (
                view.balance_micros,
                view.reserved_micros,
                view.available_micros
            ),
            (70, 20, 50)
        );
        assert_eq!(
            (
                view.spent_micros,
                view.lifetime_spent_micros,
                view.key_count
            ),
            (30, 42, 2)
        );
        assert_eq!(view.next_renewal_at_ms, None);
        let view = budget_view(
            &entry(),
            QuotaBalance {
                available_micros: -30,
                occupied_micros: 20,
                spent_micros: 110,
            },
            12,
            0,
        )
        .unwrap();
        assert_eq!((view.balance_micros, view.available_micros), (-10, 0));
        let mut baseline = entry();
        baseline.lifetime_spent_before_period_micros = u64::MAX;
        assert!(
            budget_view(
                &baseline,
                QuotaBalance {
                    available_micros: 99,
                    occupied_micros: 0,
                    spent_micros: 1,
                },
                u64::MAX,
                0,
            )
            .is_err()
        );
    }
    #[test]
    fn renewal_uses_policy_calendar_instead_of_execution_expiry() {
        let mut current = entry();
        current.budget.definition.policy.renewal = Some(KeyBudgetRenewalV1 {
            period: KeyBudgetPeriodV1::Daily,
            mode: KeyBudgetRenewalModeV1::Reset,
            anchor_local: "2026-01-01T00:00:00".into(),
            timezone: "UTC".into(),
            balance_cap_micros: None,
        });
        let renewal = current.budget.definition.policy.renewal.as_ref().unwrap();
        let at = renewal.event_at(1).unwrap();
        let expected = renewal.event_at(2).unwrap();
        let view = budget_view(
            &current,
            QuotaBalance {
                available_micros: 90,
                occupied_micros: 0,
                spent_micros: 10,
            },
            25,
            at,
        )
        .unwrap();
        assert_eq!(view.next_renewal_at_ms, Some(expected));
        assert_ne!(expected, current.budget.expires_at_unix_ms as i64);
        assert_eq!(view.lifetime_spent_micros, 35);
    }
}
