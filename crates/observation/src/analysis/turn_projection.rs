//! Storage-independent membership conflict and revision rules.
use hiroute_domain::*;
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProjectedTurnMember {
    pub agent_turn_id: String,
    pub ordinal: u64,
    pub producer_epoch: String,
    pub partial: bool,
    pub membership_conflict: bool,
    pub branch_id: Option<String>,
    pub segment_id: Option<String>,
    pub first_request_id: Option<String>,
    pub last_request_id: Option<String>,
    pub membership_revision: u64,
    pub admission_digest: Option<String>,
}
impl ProjectedTurnMember {
    pub fn admission(e: &ExecutionFactEnvelopeV1) -> Result<Option<Self>, ObservationQueryError> {
        let ExecutionFactV1::AgentTurnAdmitted(a) = &e.fact else {
            return Ok(None);
        };
        Ok(Some(Self {
            agent_turn_id: a.agent_turn_id.clone(),
            ordinal: a.ordinal,
            producer_epoch: e.producer.stream.producer_epoch.to_string(),
            partial: false,
            membership_conflict: false,
            branch_id: Some(a.branch_id.clone()),
            segment_id: None,
            first_request_id: None,
            last_request_id: None,
            membership_revision: 0,
            admission_digest: Some(
                CanonicalDigest::of(a)
                    .map_err(|_| ObservationQueryError::Corrupt)?
                    .to_string(),
            ),
        }))
    }
    pub fn finished(e: &ExecutionFactEnvelopeV1, visible_members: usize) -> Option<Self> {
        let ExecutionFactV1::AgentTurnFinished {
            agent_turn_id,
            ordinal,
            segment_id,
            history_membership,
            history_partial,
            first_request_id: Some(first),
            last_request_id: Some(last),
            ..
        } = &e.fact
        else {
            return None;
        };
        Some(Self {
            agent_turn_id: agent_turn_id.clone(),
            ordinal: *ordinal,
            producer_epoch: e.producer.stream.producer_epoch.to_string(),
            partial: *history_partial
                || history_membership.as_ref().is_some_and(|m| {
                    m.clipped || m.capture_partial || m.request_ids.len() != visible_members
                }),
            membership_conflict: false,
            branch_id: history_membership.as_ref().map(|m| m.branch_id.clone()),
            segment_id: Some(segment_id.clone()),
            first_request_id: Some(first.to_string()),
            last_request_id: Some(last.to_string()),
            membership_revision: history_membership.as_ref().map_or(0, |m| m.revision),
            admission_digest: None,
        })
    }
    pub fn merge(&mut self, new: Self, explicit_history: bool) {
        let differs = |a: &Option<String>, b: &Option<String>| {
            a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| a != b)
        };
        let conflict = self.agent_turn_id != new.agent_turn_id
            || self.ordinal != new.ordinal
            || self.producer_epoch != new.producer_epoch
            || differs(&self.branch_id, &new.branch_id)
            || differs(&self.segment_id, &new.segment_id)
            || differs(&self.admission_digest, &new.admission_digest)
            || ((!explicit_history
                || (self.membership_revision > 0
                    && self.membership_revision == new.membership_revision))
                && (differs(&self.first_request_id, &new.first_request_id)
                    || differs(&self.last_request_id, &new.last_request_id)));
        self.partial |= new.partial || conflict;
        self.membership_conflict |= new.membership_conflict || conflict;
        if self.branch_id.is_none() {
            self.branch_id = new.branch_id;
        }
        if self.segment_id.is_none() {
            self.segment_id = new.segment_id;
        }
        if explicit_history && new.membership_revision >= self.membership_revision {
            self.first_request_id = new.first_request_id;
            self.last_request_id = new.last_request_id;
        } else {
            if self.first_request_id.is_none() {
                self.first_request_id = new.first_request_id;
            }
            if self.last_request_id.is_none() {
                self.last_request_id = new.last_request_id;
            }
        }
        self.membership_revision = self.membership_revision.max(new.membership_revision);
        if self.admission_digest.is_none() {
            self.admission_digest = new.admission_digest;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn member(revision: u64, last: &str) -> ProjectedTurnMember {
        ProjectedTurnMember {
            agent_turn_id: "turn-1".into(),
            ordinal: 1,
            producer_epoch: "producer-1".into(),
            partial: false,
            membership_conflict: false,
            branch_id: Some("branch-1".into()),
            segment_id: Some("segment-1".into()),
            first_request_id: Some("request-1".into()),
            last_request_id: Some(last.into()),
            membership_revision: revision,
            admission_digest: None,
        }
    }
    #[test]
    fn later_membership_revision_extends_endpoints_without_losing_a_prior_conflict() {
        let mut state = member(1, "request-2");
        state.merge(member(2, "request-3"), true);
        assert_eq!(state.last_request_id.as_deref(), Some("request-3"));
        assert!(!state.membership_conflict);
        state.merge(member(2, "request-other"), true);
        assert!(state.membership_conflict && state.partial);
        state.merge(member(3, "request-4"), true);
        assert!(state.membership_conflict && state.partial);
        assert_eq!(state.last_request_id.as_deref(), Some("request-4"));
    }
    #[test]
    fn legacy_endpoint_disagreement_cannot_be_repaired_by_a_newer_number() {
        let mut state = member(1, "request-2");
        state.merge(member(2, "request-3"), false);
        assert!(state.membership_conflict && state.partial);
        assert_eq!(state.last_request_id.as_deref(), Some("request-2"));
    }
}
