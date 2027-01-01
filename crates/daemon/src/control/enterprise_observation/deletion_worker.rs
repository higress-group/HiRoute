//! One bounded outbox page per maintenance iteration; failed jobs remain durable.
use hiroute_domain::ObservationPrincipalV1;
use hiroute_gateway::{ports::ExecutionScope, shared_state::SessionTarget};
use hiroute_management_storage::observation_query::PgObservationStore;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Sweep {
    after: i64,
    through: Option<i64>,
}
impl Sweep {
    fn page(&mut self, head: i64, empty: bool) {
        self.through = Some(head);
        if empty {
            self.reset();
        }
    }
    fn advance(&mut self, sequence: i64) {
        self.after = sequence;
    }
    fn finish_page(&mut self) {
        if self.through.is_some_and(|head| self.after >= head) {
            self.reset();
        }
    }
    fn reset(&mut self) {
        self.after = 0;
        self.through = None;
    }
}

pub(super) fn step(
    runtime: &tokio::runtime::Handle,
    store: &PgObservationStore,
    principal: &ObservationPrincipalV1,
    shared: &crate::management::deletion::SharedDeletion,
    cancellation: &CancellationToken,
    sweep: &mut Sweep,
) -> bool {
    let (head, jobs) =
        match store.pending_shared_deletions_in_sweep(principal, sweep.after, sweep.through, 32) {
            Ok(page) => page,
            Err(_) => return false,
        };
    sweep.page(head, jobs.is_empty());
    if jobs.is_empty() {
        return true;
    }
    let mut complete = true;
    for job in jobs {
        if cancellation.is_cancelled() {
            return false;
        }
        sweep.advance(job.sequence);
        // This is the retained scoped observation identity used by the native
        // Gateway publisher and T33 SessionKeys, never a raw client session ID.
        let target = match SessionTarget::new(&job.workspace, &job.control_epoch, &job.session_id) {
            Ok(target) => target,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let Some(deadline) = std::time::Instant::now().checked_add(shared.call_budget) else {
            return false;
        };
        let scope = ExecutionScope::new(deadline, cancellation.clone());
        match runtime.block_on(
            shared
                .governance
                .invalidate(&target, &job.operation_id, &scope),
        ) {
            Ok(receipt) => {
                if store
                    .confirm_shared_deletion(principal, &job, &receipt.deletion_generation)
                    .is_err()
                {
                    complete = false;
                }
            }
            Err(_) => complete = false,
        }
    }
    sweep.finish_page();
    complete
}

#[cfg(test)]
mod tests {
    use super::Sweep;

    #[test]
    fn continuous_new_jobs_do_not_extend_the_failed_jobs_sweep() {
        let mut sweep = Sweep::default();
        sweep.page(64, false);
        // The first job fails; advancing still lets the rest of this fixed sweep run.
        for sequence in 1..=32 {
            sweep.advance(sequence);
        }
        sweep.finish_page();
        assert_eq!((sweep.after, sweep.through), (32, Some(64)));
        // New work can grow beyond 64, but the next read remains bound to 64.
        for sequence in 33..=64 {
            sweep.advance(sequence);
        }
        sweep.finish_page();
        assert_eq!((sweep.after, sweep.through), (0, None));
        sweep.page(96, false);
        sweep.advance(1); // the failed old operation is eligible on the very next pass
        assert_eq!(sweep.after, 1);
    }

    #[test]
    fn other_consumers_completion_resets_a_partially_scanned_sweep() {
        let mut sweep = Sweep {
            after: 17,
            through: Some(64),
        };
        sweep.page(64, true);
        assert_eq!((sweep.after, sweep.through), (0, None));
    }
}

#[cfg(test)]
mod redis_pg_tests;
