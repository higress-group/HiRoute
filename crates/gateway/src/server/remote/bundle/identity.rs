//! Derived identity addresses only. Raw HMAC material remains in the pinned snapshot.
use hmac::{Hmac, Mac};
use serde::{Serialize, ser::SerializeStruct};
use sha2::Sha256;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::RequestSnapshot;
use crate::context_hold::{ContextHoldKey, ContextIdentityFacts, ScopeKind};
use crate::server::request_plan::{AuthorizedRequestPlan, IngressProtocol};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct IdentityKeyVersion {
    workspace_id: String,
    control_epoch: String,
    key_epoch: u64,
}

impl IdentityKeyVersion {
    pub(crate) fn new(workspace_id: &str, control_epoch: &str, key_epoch: u64) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            control_epoch: control_epoch.into(),
            key_epoch,
        }
    }
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }
    pub fn control_epoch(&self) -> &str {
        &self.control_epoch
    }
    pub fn key_epoch(&self) -> u64 {
        self.key_epoch
    }
}

/// A previous generation is readable, but cannot be used as a current write address.
#[derive(Clone, Debug, Serialize)]
pub struct SharedStateIdentityKey {
    #[serde(skip)]
    validity: Arc<IdentityValidity>,
    version: IdentityKeyVersion,
    digest: String,
    writable: bool,
}

impl SharedStateIdentityKey {
    pub fn version(&self) -> &IdentityKeyVersion {
        &self.version
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn readable(&self) -> bool {
        self.validity.is_valid()
    }
    pub fn writable_for(&self, current: &IdentityKeyVersion) -> bool {
        self.writable && &self.version == current && self.validity.is_valid()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionIdentity {
    #[serde(skip)]
    validity: Arc<IdentityValidity>,
    version: IdentityKeyVersion,
    observation_session_id: String,
    context_hold: Option<SharedStateIdentityKey>,
    routing_history: Option<SharedStateIdentityKey>,
    reasoning: Option<SharedStateIdentityKey>,
    agent_history: Option<SharedStateIdentityKey>,
}

impl SessionIdentity {
    pub fn version(&self) -> &IdentityKeyVersion {
        &self.version
    }
    pub fn observation_session_id(&self) -> &str {
        &self.observation_session_id
    }
    pub fn context_hold(&self) -> Option<&SharedStateIdentityKey> {
        self.context_hold.as_ref()
    }
    pub fn routing_history(&self) -> Option<&SharedStateIdentityKey> {
        self.routing_history.as_ref()
    }
    pub fn reasoning(&self) -> Option<&SharedStateIdentityKey> {
        self.reasoning.as_ref()
    }
    pub fn agent_history(&self) -> Option<&SharedStateIdentityKey> {
        self.agent_history.as_ref()
    }
}

#[derive(Clone, Debug)]
pub struct SessionIdentityKeys {
    // Current first, then at most one still-valid read-only generation.
    read_candidates: Vec<SessionIdentity>,
}

impl SessionIdentityKeys {
    pub fn current(&self) -> &SessionIdentity {
        &self.read_candidates[0]
    }
    pub fn read_candidates(&self) -> Vec<&SessionIdentity> {
        self.read_candidates
            .iter()
            .filter(|entry| entry.validity.is_valid())
            .collect()
    }

    /// Governance retains relationships already proved when this request was
    /// pinned. Expiring read authority cannot erase a deletion relationship.
    pub(crate) fn governance_candidates(&self) -> &[SessionIdentity] {
        &self.read_candidates
    }

    pub(crate) fn previous_read_grace_remaining(&self) -> Duration {
        self.read_candidates.get(1).map_or(Duration::ZERO, |entry| {
            let validity = &entry.validity;
            validity
                .deadline
                .saturating_duration_since(validity.clock.sample().monotonic)
        })
    }

    pub(crate) fn capture(
        snapshot: &RequestSnapshot,
        authorized: &AuthorizedRequestPlan,
        ingress: IngressProtocol,
        identity: &ContextIdentityFacts,
    ) -> Option<Self> {
        if !snapshot.is_valid() {
            return None;
        }
        let (kind, parts) = identity.reliable_observation_identity()?;
        let receipt = authorized.receipt();
        let route = match &authorized.planner_policy().identity {
            crate::server::core_runtime::profiles::PlannerRouteIdentityV2::Plan {
                plan_id, ..
            } => plan_id.as_str(),
            crate::server::core_runtime::profiles::PlannerRouteIdentityV2::Fixed {
                binding_digest,
            } => binding_digest.as_str(),
        };
        let protocol = match ingress {
            IngressProtocol::Responses => "responses",
            IngressProtocol::ChatCompletions => "chat_completions",
            IngressProtocol::Messages => "messages",
        };
        let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
        let mut read_candidates = Vec::with_capacity(2);
        for (generation, writable) in [
            (Some(&snapshot.write_hmac), true),
            (snapshot.previous_hmac.as_ref(), false),
        ] {
            let Some(generation) =
                generation.filter(|key| key.validity.is_valid(snapshot.clock.as_ref()))
            else {
                continue;
            };
            let version = IdentityKeyVersion::new(
                &snapshot.version.workspace_id,
                &snapshot.version.control_epoch,
                generation.epoch,
            );
            let validity = Arc::new(IdentityValidity {
                deadline: generation.validity.deadline,
                clock: Arc::clone(&snapshot.clock),
            });
            let key = |kind| {
                ContextHoldKey::scoped_key_in_epoch(
                    authorized,
                    ingress,
                    identity,
                    &generation.key,
                    kind,
                    Some(&version),
                )
                .map(|key| SharedStateIdentityKey {
                    validity: Arc::clone(&validity),
                    version: version.clone(),
                    digest: key.scope_id(),
                    writable,
                })
            };
            let routing_history = key(ScopeKind::History);
            let agent_history = routing_history
                .as_ref()
                .map(|history| SharedStateIdentityKey {
                    validity: Arc::clone(&validity),
                    version: version.clone(),
                    digest: hex(&agent_scope(
                        &generation.key,
                        &version,
                        "authorized-context",
                        history.digest(),
                    )),
                    writable,
                });
            read_candidates.push(SessionIdentity {
                validity: Arc::clone(&validity),
                observation_session_id:
                    crate::server::core_runtime::observation::reliable_observation_session_id(
                        &generation.key,
                        receipt.workspace_id.as_ref(),
                        receipt.authority_id.as_ref(),
                        receipt.grant_id.as_ref(),
                        route,
                        receipt.served_model_id.as_ref(),
                        protocol,
                        kind,
                        &parts,
                    ),
                context_hold: key(ScopeKind::Hold),
                reasoning: key(ScopeKind::Reasoning),
                routing_history,
                agent_history,
                version,
            });
        }
        read_candidates
            .first()
            .is_some_and(|entry| entry.version.key_epoch == snapshot.write_hmac.epoch)
            .then_some(Self { read_candidates })
    }
}

impl Serialize for SessionIdentityKeys {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut result = serializer.serialize_struct("SessionIdentityKeys", 1)?;
        result.serialize_field("read_candidates", &self.read_candidates())?;
        result.end()
    }
}

struct IdentityValidity {
    deadline: Instant,
    clock: Arc<dyn super::BundleClock>,
}
impl IdentityValidity {
    fn is_valid(&self) -> bool {
        self.clock.sample().monotonic < self.deadline
    }
}
impl std::fmt::Debug for IdentityValidity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IdentityValidity")
    }
}

impl RequestSnapshot {
    pub(crate) fn identity_epoch(&self) -> IdentityKeyVersion {
        IdentityKeyVersion::new(
            &self.version.workspace_id,
            &self.version.control_epoch,
            self.write_hmac.epoch,
        )
    }
}

pub(crate) fn agent_scope(
    key: &[u8; 32],
    version: &IdentityKeyVersion,
    workspace: &str,
    session: &str,
) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("fixed HMAC key length");
    for part in [
        b"enterprise-agent-scope/v1".as_slice(),
        version.workspace_id.as_bytes(),
        version.control_epoch.as_bytes(),
        &version.key_epoch.to_be_bytes(),
        workspace.as_bytes(),
        session.as_bytes(),
    ] {
        frame(&mut mac, part);
    }
    mac.finalize().into_bytes().into()
}

fn frame(mac: &mut Hmac<Sha256>, bytes: &[u8]) {
    mac.update(&(bytes.len() as u64).to_be_bytes());
    mac.update(bytes);
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
