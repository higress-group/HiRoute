//! Promotion records a proven local hop completion, never peer consumption.
use super::*;
use hiroute_gateway_core::transport::ResponseWriteCompletion;

const PROMOTION_TIMEOUT: Duration = Duration::from_millis(200);

impl SharedHistoryLease {
    /// Called only after the concrete transport proved this request's write
    /// completion. The independent task never delays output or repeats a model.
    pub(crate) fn confirm_prepared_delivery(&mut self, boundary: ResponseWriteCompletion) {
        if !self.identity.writable_for(&self.version) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(prepared) = self.prepared.take() else {
            return;
        };
        let Some(args) = promotion_arguments(&prepared, boundary) else {
            return;
        };
        let Some(deadline) = Instant::now().checked_add(PROMOTION_TIMEOUT) else {
            return;
        };
        let operation = format!("delivered:{}", prepared.op_id);
        let redis = self.redis.clone();
        let identity = self.identity.clone();
        let version = self.version.clone();
        let mut keys = self.keys.to_vec();
        keys.push(format!("{}:prepared", self.keys[0]));
        runtime.spawn(async move {
            // Move, do not clone, the original payload and its Store reservation.
            // They remain owned until the final unknown-outcome reconciliation ends.
            let _prepared = prepared;
            let scope = ExecutionScope::new(deadline, tokio_util::sync::CancellationToken::new());
            if scope.ensure_active().is_err() || !identity.writable_for(&version) {
                return;
            }
            let script = RedisScript::new(include_str!("delivery.lua"));
            let result = redis.eval(&script, &keys, &args, &operation, &scope).await;
            if result.is_err_and(|error| error.outcome == RedisOutcome::Unknown)
                && scope.ensure_active().is_ok()
                && identity.writable_for(&version)
            {
                // Only the exact stable promotion identity and frozen metadata retry.
                let _ = redis.eval(&script, &keys, &args, &operation, &scope).await;
            }
        });
    }
}

fn promotion_arguments(
    prepared: &prepared::LocalPrepared,
    boundary: ResponseWriteCompletion,
) -> Option<Vec<Vec<u8>>> {
    // Prepare's payload (index 7) stays exclusively in its original owner.
    if prepared.args.len() != 12 || prepared.request_id.as_bytes() != prepared.args[6] {
        return None;
    }
    let mut args = prepared.args[..7].to_vec();
    args.extend([
        prepared.op_id.as_bytes().to_vec(),
        prepared.args[8].clone(),
        prepared.args[11].clone(),
        boundary.label().as_bytes().to_vec(),
    ]);
    Some(args)
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
