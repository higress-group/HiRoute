//! Host-only qualification of the production PostgreSQL publication repository.
//! The support vectors are the unchanged T93 repository acceptance vectors.
#[expect(
    clippy::type_complexity,
    reason = "keep the shared acceptance vectors byte-identical"
)]
#[path = "publication_repository/vectors.rs"]
mod vectors;

use hiroute_domain::{
    CanonicalDigest, GatewayPublicationRevision, PortResult, PreparePublicationOutcome,
    PublicationRecordV1, PublicationRepositoryPort, WorkspaceId,
};
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use common::Fixture;
use hiroute_management_storage::repository::PgControlRepository;
use serde_json::json;

// The shared vectors allocate one workspace per case. Select each workspace
// through the production scope selector while retaining an independent pool for
// every opener call, including the concurrent workers.
struct Repository(PgControlRepository);

impl PublicationRepositoryPort for Repository {
    fn prepare_publication(
        &self,
        record: &PublicationRecordV1,
        expected_active_revision: Option<GatewayPublicationRevision>,
    ) -> PortResult<PreparePublicationOutcome> {
        self.0
            .for_workspace(record.workspace_id.clone())
            .prepare_publication(record, expected_active_revision)
    }

    fn prepared_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.0
            .for_workspace(workspace.clone())
            .prepared_publication(workspace)
    }

    fn active_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.0
            .for_workspace(workspace.clone())
            .active_publication(workspace)
    }

    fn last_known_good_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.0
            .for_workspace(workspace.clone())
            .last_known_good_publication(workspace)
    }

    fn mark_publication_active(
        &self,
        workspace: &WorkspaceId,
        publication_revision: GatewayPublicationRevision,
        digest: &CanonicalDigest,
    ) -> PortResult<()> {
        self.0
            .for_workspace(workspace.clone())
            .mark_publication_active(workspace, publication_revision, digest)
    }
}

#[test]
#[ignore = "requires an explicitly owned T91 PostgreSQL fixture on the acceptance host"]
fn t93_postgres_publication_vectors() {
    let fixture = Fixture::load_native();
    let namespace = std::env::var("HIROUTE_T93_NAMESPACE").expect("unique T93 namespace");
    let receipt = std::env::var_os("HIROUTE_T93_RECEIPT").expect("T93 receipt output path");
    let workspace = WorkspaceId::parse(namespace.clone()).unwrap();
    fixture.bootstrap();
    let config = fixture.config("runtime");
    let open = || {
        PgControlRepository::open(config.clone(), workspace.clone())
            .map(Repository)
            .map_err(|error| error.to_string())
    };
    let cases = vectors::run(&open, &namespace).expect("T93 repository vectors");
    std::fs::write(
        receipt,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "backend": "postgres",
            "proof_level": "repository-port",
            "verdict": "pass",
            "cases": cases
        }))
        .unwrap(),
    )
    .unwrap();
}
