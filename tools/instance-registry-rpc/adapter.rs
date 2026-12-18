//! Include beside the T07 handler after T09 has authenticated the request.
//! The caller commits this fence and T07 session progress in one transaction.

use deadpool_postgres::Transaction;
use hiroute_control_protocol::v1::{InstanceIdentity, SyncConfigRequest};
use hiroute_management_rpc::WorkloadIdentity;
use hiroute_management_storage::repository::PgControlRepository;
use tonic::Status;

pub fn authenticated_identity<'a>(
    caller: &WorkloadIdentity,
    request: &'a SyncConfigRequest,
    workspace: &str,
) -> Result<&'a InstanceIdentity, Status> {
    if request.workspace_id != workspace {
        return Err(Status::permission_denied("sync workspace rejected"));
    }
    let identity = request
        .instance
        .as_ref()
        .ok_or_else(|| Status::unauthenticated("sync identity required"))?;
    if identity.namespace != caller.namespace
        || identity.service_account != caller.service_account
        || identity.pod_name != caller.pod_name
        || identity.pod_uid != caller.pod_uid
    {
        return Err(Status::permission_denied("sync identity rejected"));
    }
    Ok(identity)
}

pub async fn fence_authenticated_sync(
    repository: &PgControlRepository,
    transaction: &Transaction<'_>,
    caller: &WorkloadIdentity,
    request: &SyncConfigRequest,
) -> Result<u64, Status> {
    let identity = authenticated_identity(caller, request, repository.workspace().as_str())?;
    repository
        .fence_sync_instance(transaction, identity, request.confirmed_version.as_ref())
        .await
        .map_err(|error| match error.code {
            hiroute_domain::PortErrorCode::Conflict => {
                Status::failed_precondition("sync instance state conflict")
            }
            hiroute_domain::PortErrorCode::PermissionDenied => {
                Status::permission_denied("sync instance rejected")
            }
            hiroute_domain::PortErrorCode::InvalidData => {
                Status::invalid_argument("sync instance invalid")
            }
            _ => Status::unavailable("sync instance state unavailable"),
        })
}
