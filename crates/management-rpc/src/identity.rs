//! Identity derived from a verified node certificate and current PG authorization.
use hiroute_control_protocol::v1::InstanceIdentity;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeIdentity {
    pub node_id: String,
    pub workspace_id: String,
    pub node_generation: u64,
}

pub(crate) enum ProcessEpochValidation {
    Bounded,
    Portable,
}

impl NodeIdentity {
    pub(crate) fn matches_instance(
        &self,
        instance: &InstanceIdentity,
        epoch: ProcessEpochValidation,
    ) -> bool {
        self.node_id == instance.node_id
            && match epoch {
                ProcessEpochValidation::Bounded | ProcessEpochValidation::Portable => {
                    !instance.process_epoch.is_empty()
                        && instance.process_epoch.len() <= 256
                        && (matches!(epoch, ProcessEpochValidation::Bounded)
                            || !instance.process_epoch.chars().any(|character| {
                                character.is_control() || character.is_whitespace()
                            }))
                }
            }
    }
}
