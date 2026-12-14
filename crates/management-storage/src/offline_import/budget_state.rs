//! Read frozen source accounting; policy limits never initialize execution money.
use super::rows::{integer, text};
use super::*;
use crate::quota_provision::{ImportedQuotaHold, ImportedQuotaOpening};
use std::collections::BTreeSet;

impl OfflineImportTarget {
    pub(super) fn budget_opening(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        workspace: &str,
        budget: &str,
    ) -> Result<ImportedQuotaOpening, ImportError> {
        let account = m
            .evidence
            .budget_balances
            .iter()
            .find(|a| a.workspace_id == workspace && a.budget_id == budget)
            .ok_or(ImportError::Identity)?;
        let expected = serde_json::to_string(account).map_err(|_| ImportError::Mapping)?;
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT body FROM {}.offline_import_budget_opening WHERE source_id=$1 AND workspace_id=$2 AND budget_id=$3",self.quoted_schema()),&[&m.source_id,&workspace,&budget]))?;
        if row.get::<_, String>(0) != expected {
            return Err(ImportError::Reconciliation);
        }
        let available = i128::from(account.balance_micros) - i128::from(account.reserved_micros);
        let available = i64::try_from(available).map_err(|_| ImportError::Mapping)?;
        let max = hiroute_domain::MAX_KEY_BUDGET_MICROS;
        if available.unsigned_abs() > max
            || account.reserved_micros > max
            || account.spent_micros > max * 2
            || account.lifetime_spent_micros < account.spent_micros
        {
            return Err(ImportError::Mapping);
        }
        let mut held = 0_u64;
        let mut ids = BTreeSet::new();
        let mut holds = Vec::new();
        self.table(
            tx,
            m,
            DatabaseRole::Control,
            "compute_key_spend_reservations",
            |row| {
                if text(&row, "workspace_id")? != workspace || text(&row, "budget_id")? != budget {
                    return Ok(());
                }
                let state = text(&row, "state")?;
                if !matches!(state, "reserved" | "sent" | "pending") {
                    return Ok(());
                }
                let reservation = text(&row, "reservation_id")?;
                let epoch = u64::try_from(integer(&row, "budget_epoch")?)
                    .map_err(|_| ImportError::Mapping)?;
                let amount = u64::try_from(integer(&row, "amount_micros")?)
                    .map_err(|_| ImportError::Mapping)?;
                if amount > max || !ids.insert(reservation.to_owned()) {
                    return Err(ImportError::Mapping);
                }
                let current = epoch == account.budget_epoch;
                if current {
                    held = held.checked_add(amount).ok_or(ImportError::Mapping)?;
                }
                let token = CanonicalDigest::of(&(
                    "hiroute.offline-quota-hold/v1",
                    &m.source_id,
                    workspace,
                    budget,
                    reservation,
                ))
                .map_err(|_| ImportError::Mapping)?
                .as_str()
                .trim_start_matches("sha256:")
                .to_owned();
                holds.push(ImportedQuotaHold {
                    token,
                    reservation_id: reservation.into(),
                    source_budget_epoch: epoch,
                    source_state: state.into(),
                    amount_micros: amount,
                    current_period: current,
                });
                Ok(())
            },
        )?;
        if held != account.reserved_micros {
            return Err(ImportError::Reconciliation);
        }
        holds.sort_by(|a, b| a.token.cmp(&b.token));
        Ok(ImportedQuotaOpening {
            source_id: m.source_id.clone(),
            manifest_digest: CanonicalDigest::of(m).map_err(|_| ImportError::Identity)?,
            available_micros: available,
            occupied_micros: account.reserved_micros,
            spent_micros: account.spent_micros,
            lifetime_spent_micros: account.lifetime_spent_micros,
            renewal_index: account.renewal_index,
            holds,
        })
    }
}
