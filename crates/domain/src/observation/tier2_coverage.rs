//! Tier 2 coverage counts stream records; unknown gaps and tails have no loss count.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::WorkspaceId;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier2Channel {
    ConversationContent,
    Lifecycle,
}

impl Tier2Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConversationContent => "conversation_content",
            Self::Lifecycle => "lifecycle",
        }
    }
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier2TailCause {
    ProducerReplaced,
    EphemeralStoreUnavailable,
    ShutdownIncomplete,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier2CoverageViewV1 {
    #[default]
    Tier2Coverage,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2CoverageQueryV1 {
    pub view: Tier2CoverageViewV1,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: u16,
}

fn default_limit() -> u16 {
    100
}

impl Default for Tier2CoverageQueryV1 {
    fn default() -> Self {
        Self {
            view: Tier2CoverageViewV1::Tier2Coverage,
            limit: default_limit(),
        }
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize, Deserialize)]
pub struct Tier2GapRangeV1 {
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub known_loss: bool,
    pub reason: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize, Deserialize)]
pub struct Tier2StreamCoverageV1 {
    pub channel: Tier2Channel,
    pub producer_id: String,
    pub producer_epoch: String,
    pub stream_id: String,
    pub received_records: u64,
    pub declared_lost_records: u64,
    pub highest_contiguous_sequence: u64,
    pub highest_accounted_sequence: u64,
    pub coverage_ratio: Option<f64>,
    pub uncertain_tail: bool,
    pub uncertain_tail_cause: Option<Tier2TailCause>,
    pub state: String,
    pub gaps: Vec<Tier2GapRangeV1>,
    pub gaps_truncated: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize, Deserialize)]
pub struct Tier2CoverageReportV1 {
    pub schema: String,
    pub coverage_scope: String,
    pub workspace_id: WorkspaceId,
    pub control_epoch: String,
    pub streams: Vec<Tier2StreamCoverageV1>,
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn query_requires_its_own_view_and_defaults_only_the_limit() {
        let query: Tier2CoverageQueryV1 =
            serde_json::from_value(json!({"view": "tier2_coverage"})).unwrap();
        assert_eq!(query.view, Tier2CoverageViewV1::Tier2Coverage);
        assert_eq!(query.limit, 100);
        for value in [
            json!({}),
            json!({"view": "tier1_loss_alerts"}),
            json!({"view": "tier2_coverage", "after": {}}),
            json!({"view": "tier2_coverage", "limit": -1}),
            json!({"view": "tier2_coverage", "limit": 65536}),
        ] {
            assert!(serde_json::from_value::<Tier2CoverageQueryV1>(value).is_err());
        }
    }

    #[test]
    fn frozen_report_preserves_null_ratio_and_unknown_tail_without_a_count() {
        let value = json!({
            "schema": "hiroute.observation.tier2-coverage/v1",
            "coverage_scope": "accounted_prefix",
            "workspace_id": "workspace/test",
            "control_epoch": "epoch/test",
            "streams": [{
                "channel": "conversation_content",
                "producer_id": "producer/test",
                "producer_epoch": "producer-epoch/test",
                "stream_id": "stream/test",
                "received_records": 8,
                "declared_lost_records": 0,
                "highest_contiguous_sequence": 8,
                "highest_accounted_sequence": 8,
                "coverage_ratio": null,
                "uncertain_tail": true,
                "uncertain_tail_cause": "producer_replaced",
                "state": "unknown",
                "gaps": [],
                "gaps_truncated": false
            }],
            "truncated": false
        });
        let report: Tier2CoverageReportV1 = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(report).unwrap(), value);
    }
}
