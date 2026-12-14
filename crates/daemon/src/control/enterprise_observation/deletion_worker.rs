//! One bounded outbox page per maintenance iteration; failed jobs remain durable.
use hiroute_domain::ObservationPrincipalV1;
use hiroute_gateway::{ports::ExecutionScope, shared_state::SessionTarget};
use hiroute_management_storage::observation_query::PgObservationStore;
use tokio_util::sync::CancellationToken;

pub(super) fn step(
    runtime: &tokio::runtime::Runtime,
    store: &PgObservationStore,
    principal: &ObservationPrincipalV1,
    shared: &crate::management::deletion::SharedDeletion,
    cancellation: &CancellationToken,
    after: &mut i64,
) -> bool {
    let jobs = match store.pending_shared_deletions(principal, *after, 32) {
        Ok(jobs) => jobs,
        Err(_) => return false,
    };
    if jobs.is_empty() {
        *after = 0;
        return true;
    }
    let mut complete = true;
    for job in jobs {
        if cancellation.is_cancelled() {
            return false;
        }
        *after = job.sequence;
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
    complete
}
