use super::*;
impl EnterpriseMutation {
    fn secrets(
        &self,
    ) -> PortResult<&hiroute_management_storage::provider_secrets::PgProviderSecrets> {
        self.provider
            .as_ref()
            .and_then(|p| p.secrets.as_ref())
            .ok_or_else(unavailable)
    }
}
impl ProtectedInputPort for EnterpriseMutation {
    fn read_secret(&self, id: &str) -> PortResult<ProtectedSecret> {
        self.provider
            .as_ref()
            .ok_or_else(unavailable)?
            .read_secret(id)
    }
    fn validate_discovery_evidence(&self, id: &str, digest: &CanonicalDigest) -> PortResult<()> {
        self.provider
            .as_ref()
            .ok_or_else(unavailable)?
            .validate_discovery_evidence(id, digest)
    }
}
impl SecretStorePort for EnterpriseMutation {
    fn generation(&self, c: &CredentialRefV1) -> PortResult<u64> {
        self.secrets()?.generation(c)
    }
    fn fingerprint(&self, s: &ProtectedSecret) -> PortResult<CanonicalDigest> {
        self.secrets()?.fingerprint(s)
    }
    fn resolve_secret(
        &self,
        s: &VerifiedSecretSubjectV1,
        c: &CredentialRefV1,
        p: &str,
        d: &str,
        g: u64,
    ) -> PortResult<ProtectedSecret> {
        self.secrets()?.resolve_secret(s, c, p, d, g)
    }
    fn apply_secret(
        &self,
        id: &OperationId,
        m: &SecretMutationV1,
        input: Option<&ProtectedSecret>,
    ) -> PortResult<OwnedEffectV1> {
        self.secrets()?.apply_secret(id, m, input)
    }
    fn observe_secret(
        &self,
        id: &OperationId,
        m: &SecretMutationV1,
    ) -> PortResult<EffectReconciliation> {
        self.secrets()?.observe_secret(id, m)
    }
    fn activate_secret(&self, e: &OwnedEffectV1) -> PortResult<OwnedEffectV1> {
        self.secrets()?.activate_secret(e)
    }
    fn compensate_secret(&self, e: &OwnedEffectV1) -> PortResult<CompensationOutcome> {
        self.secrets()?.compensate_secret(e)
    }
    fn compensated_secret_reference(
        &self,
        id: &OperationId,
        m: &SecretMutationV1,
    ) -> PortResult<Option<CredentialRefV1>> {
        self.secrets()?.compensated_secret_reference(id, m)
    }
}
