use super::*;
use crate::session::Session;
use crate::web_confirmation::{ConfirmationBroker, WebConfirmationRequest};
use hiroute_application_api::*;
use hiroute_client_core::{Client, ControlDispatch};
use hiroute_diagnostics::context::DiagnosticHandle;
use hiroute_domain::{SessionDeletionPreviewV1, WorkspaceId};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex as SyncMutex, OnceLock, Weak,
    atomic::{AtomicU64, AtomicUsize},
};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

struct Host {
    workspace: Option<WorkspaceId>,
    sessions: Weak<Mutex<Option<Session>>>,
    workspace_reads: AtomicUsize,
    grants: SyncMutex<Vec<(&'static str, CanonicalDigest)>>,
}
impl HostAuthority for Host {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn has_authority(&self) -> bool {
        true
    }
    fn workspace_id(&self) -> WorkspaceId {
        assert!(
            self.sessions.upgrade().unwrap().try_lock().is_err(),
            "derive the workspace only while the current session is fenced"
        );
        self.workspace_reads.fetch_add(1, Ordering::SeqCst);
        self.workspace.clone().unwrap_or_default()
    }
    fn register_operation(
        &self,
        digest: &CanonicalDigest,
        _: &RevisionSetV1,
        operation: &'static str,
    ) -> Result<Zeroizing<String>, String> {
        assert!(matches!(
            operation,
            "PreviewSessionDeletionV2" | "ApplySessionDeletionV2"
        ));
        let mut grants = self.grants.lock().unwrap();
        grants.push((operation, digest.clone()));
        Ok(Zeroizing::new(format!("deletion-grant-{}", grants.len())))
    }
    fn register_input(
        &self,
        _: &ComputeCandidateRefV2,
        _: Zeroizing<String>,
    ) -> Result<(), String> {
        Err("UNEXPECTED_PROTECTED_INPUT".into())
    }
    fn release_model_input(&self, _: &ComputeCandidateRefV2) -> Result<(), String> {
        Err("UNEXPECTED_PROTECTED_INPUT".into())
    }
}

struct Dispatch {
    host: Arc<Host>,
    calls: SyncMutex<Vec<(String, Value)>>,
}
impl ControlDispatch for Dispatch {
    fn dispatch(&self, request: LocalControlWireRequestV2) -> MachineEnvelopeV2<Value> {
        self.calls
            .lock()
            .unwrap()
            .push((request.operation_id.clone(), request.payload.clone()));
        if request.operation_id != "GetClientServiceStatus" {
            let grants = self.host.grants.lock().unwrap();
            let (operation, digest) = grants.last().unwrap();
            assert_eq!(*operation, format!("{}V2", request.operation_id));
            assert_eq!(*digest, CanonicalDigest::of(&request.payload).unwrap());
            let grant = request.protected_grant.as_ref().unwrap();
            assert_eq!(grant.principal_kind, PrincipalKind::Desktop);
            assert_eq!(grant.capability, format!("deletion-grant-{}", grants.len()));
        }
        let value = match request.operation_id.as_str() {
            "GetClientServiceStatus" => json!({
                "schema":"hiroute.client-service-status/v1",
                "daemon_role":if self.host.workspace.is_some() { "management" } else { "all" },
                "recovery_ready":true, "mutation_available":true, "gateway":"ready",
                "active_publication":null, "revisions":{"target":1,"dependencies":{}}
            }),
            "PreviewSessionDeletion" => {
                let query: ObservationDeletePreviewRequestV2 =
                    serde_json::from_value(request.payload).unwrap();
                assert_eq!(
                    query.spec.workspace_id,
                    self.host.workspace.clone().unwrap_or_default()
                );
                assert_eq!(query.spec.session_id.as_str(), "session-delete");
                assert_eq!(query.spec.data_class, DeletionDataClass::ContentOnly);
                assert!(!query.spec.delete_rollups);
                let digest = CanonicalDigest::of(&query).unwrap();
                serde_json::to_value(SessionDeletionPreviewV2 {
                    session: SessionDeletionPreviewV1 {
                        spec: query.spec,
                        store_revision: 1,
                        change_digest: digest.clone(),
                        content_instances: 2,
                        turns: 1,
                        requests: 1,
                        receipts: 1,
                        value_entries: 0,
                        rollup_contributions: 0,
                        tombstones: 0,
                    },
                    through_ms: 1000,
                    managed_scopes: vec![],
                    change_digest: digest,
                })
                .unwrap()
            }
            "ApplySessionDeletion" => {
                let query: ObservationDeleteApplyRequestV2 =
                    serde_json::from_value(request.payload).unwrap();
                assert_eq!(
                    query.preview.session.spec.workspace_id,
                    self.host.workspace.clone().unwrap_or_default()
                );
                assert_eq!(query.accepted_digest, query.preview.change_digest);
                json!({"session":{"new_store_revision":2,"garbage_collected_blobs":0},
                    "managed_native_cleanup_pending":false, "managed_object_cleanup_pending":false,
                    "object_cleanup_pending":false})
            }
            _ => panic!("unexpected deletion command"),
        };
        MachineEnvelopeV2::succeeded(value, Some(request.request_id))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Decision {
    Accept,
    Cancel,
    StaleEpoch,
}

async fn exercise(workspace: Option<WorkspaceId>, decision: Decision) {
    let sessions = Arc::new(Mutex::new(None));
    let host = Arc::new(Host {
        workspace: workspace.clone(),
        sessions: Arc::downgrade(&sessions),
        workspace_reads: AtomicUsize::new(0),
        grants: SyncMutex::new(vec![]),
    });
    let dispatch = Arc::new(Dispatch {
        host: host.clone(),
        calls: SyncMutex::new(vec![]),
    });
    let client = Client::in_process("observation-delete-test", dispatch.clone());
    *sessions.lock().await = Some(Session::new(client, host.clone()));
    let error = OnceLock::new();
    let epoch = AtomicU64::new(0);
    let diagnostics = DiagnosticHandle::noop();
    let state = CommandState(&sessions, &error, &epoch, &diagnostics);
    let broker = ConfirmationBroker::default();
    let prompts = AtomicUsize::new(0);
    let notify = |request: &WebConfirmationRequest| -> Result<(), String> {
        assert!(
            sessions.try_lock().is_ok(),
            "confirmation must not hold the mutable session"
        );
        prompts.fetch_add(1, Ordering::SeqCst);
        if decision == Decision::StaleEpoch {
            epoch.fetch_add(1, Ordering::SeqCst);
        }
        broker
            .resolve(
                "main",
                &request.confirmation_id,
                decision != Decision::Cancel,
            )
            .map_err(|_| "TEST_CONFIRMATION_INVALID".into())
    };
    let context = ClientContext {
        id: "main",
        confirmations: &broker,
        active: &|| true,
        visible: &|| true,
        notify: Some(&notify),
    };
    let result = observation_delete(
        &context,
        &state,
        ObservationDeleteInput {
            session_id: "session-delete".into(),
            data_class: DeletionDataClass::ContentOnly,
            language: Some("en".into()),
        },
    )
    .await;
    match decision {
        Decision::Accept => assert_eq!(result.unwrap()["session"]["new_store_revision"], 2),
        Decision::Cancel => assert_eq!(result.unwrap(), json!({"cancelled":true})),
        Decision::StaleEpoch => assert!(matches!(result,
            Err(DesktopFailure::Native { code }) if code == "CONFIRMATION_STALE")),
    }
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    assert_eq!(host.workspace_reads.load(Ordering::SeqCst), 1);
    assert!(broker.snapshot("main").is_none());
    let calls = dispatch.calls.lock().unwrap();
    let mutations: Vec<_> = calls
        .iter()
        .filter(|(operation, _)| operation != "GetClientServiceStatus")
        .collect();
    assert_eq!(
        mutations.len(),
        if decision == Decision::Accept { 2 } else { 1 }
    );
    assert_eq!(mutations[0].0, "PreviewSessionDeletion");
    assert_eq!(
        mutations[0].1["spec"]["workspace_id"],
        json!(workspace.unwrap_or_default())
    );
    if decision == Decision::Accept {
        assert_eq!(mutations[1].0, "ApplySessionDeletion");
        assert_eq!(
            mutations[1].1["preview"]["session"]["spec"],
            mutations[0].1["spec"]
        );
    }
    assert_eq!(host.grants.lock().unwrap().len(), mutations.len());
}

#[tokio::test]
async fn enterprise_deletion_uses_the_current_trusted_workspace_for_preview_and_apply() {
    exercise(
        Some(WorkspaceId::parse("enterprise/delete-tests").unwrap()),
        Decision::Accept,
    )
    .await;
}

#[tokio::test]
async fn local_deletion_retains_the_default_workspace() {
    exercise(None, Decision::Accept).await;
}

#[tokio::test]
async fn cancelled_or_stale_deletion_never_applies() {
    for decision in [Decision::Cancel, Decision::StaleEpoch] {
        exercise(
            Some(WorkspaceId::parse("enterprise/delete-tests").unwrap()),
            decision,
        )
        .await;
    }
}

#[test]
fn deletion_input_cannot_choose_a_workspace() {
    assert!(
        serde_json::from_value::<ObservationDeleteInput>(json!({
            "session_id":"session-delete", "data_class":"content_only",
            "workspace_id":"caller/chosen"
        }))
        .is_err()
    );
}
