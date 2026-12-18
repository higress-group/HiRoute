//! Exact saved configuration bounds every diagnostic credential lease.
use hiroute_application::control::ControlReadError;
use hiroute_domain::*;
use hiroute_gateway::ports::{CredentialLease, ExecutionScope, HeaderSecretLeaseRequest};
use hiroute_gateway::server::composition::{CredentialResolver, PortError};
use hiroute_gateway::server::remote::bundle::{BundleClock, SystemBundleClock};
use hiroute_management_storage::snapshot::{PgGatewaySnapshots, ProtectedCredentialMaterial};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

mod lease;

struct HeaderBinding {
    header: ClassifierAuthHeaderV1,
    reference: CredentialRefV1,
    fingerprint: CanonicalDigest,
}

pub(super) struct SavedCredentials {
    store: PgGatewaySnapshots,
    record: DecisionServiceRecord,
    digest: CanonicalDigest,
    binding: Option<DecisionCredentialBindingV1>,
    header: Option<HeaderBinding>,
    expires_at_ms: u64,
    deadline: Instant,
}

impl SavedCredentials {
    pub(super) fn prepare(
        store: PgGatewaySnapshots,
        record: DecisionServiceRecord,
        ttl_ms: u64,
    ) -> Result<Self, ControlReadError> {
        let binding = record
            .credential_binding()
            .map_err(|_| ControlReadError::Corrupt)?;
        let header = match &record {
            DecisionServiceRecord::V1(service) => service.connection.transport().2,
            DecisionServiceRecord::V2(service) => service.connection.transport().2,
            DecisionServiceRecord::V3(service) => service.connection.transport().2,
        };
        let header = header
            .map(|header| {
                let material = store
                    .header_material(&header.value_secret_ref)
                    .map_err(super::read_error)?;
                Ok::<_, ControlReadError>(HeaderBinding {
                    header: header.clone(),
                    reference: material.reference,
                    fingerprint: material.fingerprint,
                })
            })
            .transpose()?;
        let digest = CanonicalDigest::of(&record).map_err(|_| ControlReadError::Corrupt)?;
        let now = SystemBundleClock.sample();
        let expires_at_ms = now
            .unix_ms
            .checked_add(ttl_ms)
            .ok_or(ControlReadError::Unavailable)?;
        let deadline = now
            .monotonic
            .checked_add(Duration::from_millis(ttl_ms))
            .ok_or(ControlReadError::Unavailable)?;
        Ok(Self {
            store,
            record,
            digest,
            binding,
            header,
            expires_at_ms,
            deadline,
        })
    }

    pub(super) fn network(
        &self,
        environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
    ) -> Result<Option<Arc<NativeNetworkRegistryV1>>, ControlReadError> {
        let Some(binding) = &self.binding else {
            return Ok(None);
        };
        let source = self.source(binding).map_err(|_| ControlReadError::Denied)?;
        let network = self
            .store
            .control_repository()
            .native_source_network(&source.source_id)
            .map_err(super::read_error)?
            .ok_or(ControlReadError::Unavailable)?;
        network
            .validate_for(&source)
            .map_err(|_| ControlReadError::Corrupt)?;
        let entry = NativeNetworkRegistryEntryV1::from_projection(
            network,
            vec![binding.consumer_binding_id.clone()],
        )
        .map_err(|_| ControlReadError::Corrupt)?;
        let registry = Arc::new(NativeNetworkRegistryV1::new(environment));
        registry
            .initialize([entry])
            .map_err(|_| ControlReadError::Corrupt)?;
        Ok(Some(registry))
    }

    fn current(&self) -> Result<(), PortError> {
        let repository = self.store.control_repository();
        let digest = super::current_digest(repository, self.record.id(), self.record.revision())
            .map_err(|_| PortError::Unavailable("saved diagnostic authority"))?;
        if digest.as_ref() != Some(&self.digest)
            || SystemBundleClock.sample().unix_ms >= self.expires_at_ms
            || Instant::now() >= self.deadline
        {
            return Err(PortError::Rejected);
        }
        Ok(())
    }

    fn source(
        &self,
        binding: &DecisionCredentialBindingV1,
    ) -> Result<ComputeManagementSourceV2, PortError> {
        self.current()?;
        if self.binding.as_ref() != Some(binding) {
            return Err(PortError::Rejected);
        }
        let source = self
            .store
            .control_repository()
            .compute_management_source(&binding.source_id)
            .map_err(|_| PortError::Unavailable("saved diagnostic source"))?
            .ok_or(PortError::Rejected)?;
        validate_source(&source, binding)?;
        Ok(source)
    }

    fn material(
        &self,
        request: &DecisionCredentialLeaseRequestV1,
    ) -> Result<Option<ProtectedCredentialMaterial>, PortError> {
        request.validate().map_err(|_| PortError::Rejected)?;
        let source = self.source(&request.binding)?;
        if source.state != MaterializationState::Ready {
            return Ok(None);
        }
        let generation = request
            .admitted_keys
            .iter()
            .find(|key| key.key_id == request.key_id)
            .ok_or(PortError::Rejected)?
            .generation;
        let Some(key) = source.credentials.iter().find(|key| {
            key.enabled && key.key_id == request.key_id && key.credential.generation() == generation
        }) else {
            return Ok(None);
        };
        self.store
            .configured_credential_material(&key.credential, &key.fingerprint)
            .map(Some)
            .map_err(|_| PortError::Unavailable("saved diagnostic material"))
    }
}

fn validate_source(
    source: &ComputeManagementSourceV2,
    binding: &DecisionCredentialBindingV1,
) -> Result<(), PortError> {
    source.validate().map_err(|_| PortError::Rejected)?;
    binding.validate().map_err(|_| PortError::Rejected)?;
    if source.source_id != binding.source_id
        || source.lineage_digest != binding.source_lineage_digest
        || !source.decision_targets.iter().any(|target| {
            target.destination_id == binding.destination_id
                && target.endpoint == binding.endpoint
                && target.wire_protocol == binding.wire_protocol
                && target.authentication == binding.authentication
                && target.consumers.iter().any(|consumer| {
                    consumer.consumer_binding_id == binding.consumer_binding_id
                        && consumer.service_id == binding.service_id
                        && consumer.revision == binding.service_revision
                        && consumer.model == binding.model
                })
        })
    {
        return Err(PortError::Rejected);
    }
    Ok(())
}

fn admission(
    source: &ComputeManagementSourceV2,
    binding: &DecisionCredentialBindingV1,
) -> Result<DecisionCredentialAdmissionV1, PortError> {
    validate_source(source, binding)?;
    let keys = source
        .credentials
        .iter()
        .filter(|key| key.enabled && source.state == MaterializationState::Ready)
        .map(|key| DecisionCredentialKeyV1 {
            key_id: key.key_id.clone(),
            generation: key.credential.generation(),
        })
        .collect();
    let state_keys = source
        .credentials
        .iter()
        .map(|key| {
            (
                &key.key_id,
                key.credential.generation(),
                key.ordinal,
                key.enabled,
            )
        })
        .collect::<Vec<_>>();
    Ok(DecisionCredentialAdmissionV1 {
        state: source.state,
        keys,
        credential_state_revision: CanonicalDigest::of(&(
            "hiroute.decision-source-state/v1",
            &source.source_id,
            &source.lineage_digest,
            source.state,
            state_keys,
        ))
        .map_err(|_| PortError::Rejected)?,
    })
}

#[async_trait::async_trait]
impl CredentialResolver for SavedCredentials {
    fn acquire(
        &self,
        _: &str,
    ) -> Result<hiroute_gateway::server::composition::CredentialLease, PortError> {
        Err(PortError::Rejected)
    }

    fn admit_decision_credentials(
        &self,
        binding: &DecisionCredentialBindingV1,
    ) -> Result<DecisionCredentialAdmissionV1, PortError> {
        admission(&self.source(binding)?, binding)
    }

    async fn lease_decision_credential(
        &self,
        request: &DecisionCredentialLeaseRequestV1,
        scope: &ExecutionScope,
    ) -> Result<Option<CredentialLease>, PortError> {
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        let Some(material) = self.material(request)? else {
            return Ok(None);
        };
        let result = lease::build(
            &request.key_id,
            material,
            "authorization",
            true,
            (self.expires_at_ms, self.deadline),
        )?;
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        Ok(Some(result))
    }

    async fn lease_header_secret(
        &self,
        request: HeaderSecretLeaseRequest<'_>,
        scope: &ExecutionScope,
    ) -> Result<Option<CredentialLease>, PortError> {
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        self.current()?;
        let header = self
            .header
            .as_ref()
            .filter(|header| {
                header.header.value_secret_ref == request.secret_ref
                    && header.header.name.eq_ignore_ascii_case(request.header_name)
            })
            .ok_or(PortError::Rejected)?;
        let material = self
            .store
            .configured_credential_material(&header.reference, &header.fingerprint)
            .map_err(|_| PortError::Unavailable("saved diagnostic header"))?;
        let result = lease::build(
            request.secret_ref,
            material,
            &header.header.name,
            false,
            (self.expires_at_ms, self.deadline),
        )?;
        scope.ensure_active().map_err(|_| PortError::Rejected)?;
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests;
