//! Optional internal gRPC carrier; every call uses the shared fresh T09 review.
use super::*;
use crate::AuthBoundary;
use hiroute_control_protocol::tier2::v1::{
    Tier2Announcement, Tier2AnnouncementReceipt, Tier2Batch, Tier2BatchReceipt, Tier2Feedback,
    gateway_tier2_server::{GatewayTier2, GatewayTier2Server},
    tier2_feedback::Outcome,
};
use tonic::{Request, Response};

pub struct Tier2Rpc {
    auth: AuthBoundary,
    receiver: Tier2Receiver,
}

pub fn service(auth: AuthBoundary, receiver: Tier2Receiver) -> GatewayTier2Server<Tier2Rpc> {
    // Decode only a bounded optional batch; required configuration snapshots use
    // their existing independent transport budget.
    let maximum = receiver.limits.bytes.saturating_add(64 * 1024);
    GatewayTier2Server::new(Tier2Rpc { auth, receiver })
        .max_decoding_message_size(maximum)
        .max_encoding_message_size(maximum)
}

#[tonic::async_trait]
impl GatewayTier2 for Tier2Rpc {
    async fn announce(
        &self,
        request: Request<Tier2Announcement>,
    ) -> Result<Response<Tier2AnnouncementReceipt>, Status> {
        let deadline =
            crate::auth::review_deadline(&request, self.receiver.limits.timeout)?.into_std();
        let caller = self
            .auth
            .check(&request, request.get_ref().instance.as_ref())
            .await?;
        let value = request.into_inner();
        self.receiver
            .announce_before(
                std::sync::Arc::unwrap_or_clone(caller),
                value
                    .instance
                    .ok_or_else(|| Status::invalid_argument("missing Tier2 instance"))?,
                value
                    .anchor
                    .ok_or_else(|| Status::invalid_argument("missing Tier2 anchor"))?,
                value.streams,
                value.uncertain_tail,
                deadline,
            )
            .await?;
        Ok(Response::new(Tier2AnnouncementReceipt {}))
    }

    async fn receive(
        &self,
        request: Request<Tier2Batch>,
    ) -> Result<Response<Tier2BatchReceipt>, Status> {
        let deadline =
            crate::auth::review_deadline(&request, self.receiver.limits.timeout)?.into_std();
        let caller = self
            .auth
            .check(&request, request.get_ref().instance.as_ref())
            .await
            .inspect_err(|status| {
                eprintln!(
                    "management Tier2 receive: stage=auth code={}",
                    status.code() as i32
                );
            })?;
        let value = request.into_inner();
        if value.records.is_empty() || value.records.len() > self.receiver.limits.records {
            return Err(Status::resource_exhausted(
                "invalid Tier2 batch record budget",
            ));
        }
        let instance = value
            .instance
            .ok_or_else(|| Status::invalid_argument("missing Tier2 instance"))?;
        let mut records = Vec::with_capacity(value.records.len());
        let mut bytes = 0usize;
        for value in value.records {
            check_deadline(deadline)?;
            let record = Tier2Record::from_gateway_payload(
                &value.payload,
                value
                    .source
                    .ok_or_else(|| Status::invalid_argument("missing Tier2 source"))?,
            )
            .map_err(|_| Status::invalid_argument("invalid Tier2 envelope"))?;
            bytes = bytes
                .checked_add(record.encoded_bytes())
                .ok_or_else(batch_bytes_exceeded)?;
            if bytes > self.receiver.limits.bytes {
                return Err(batch_bytes_exceeded());
            }
            records.push(record);
        }
        let outcomes = self
            .receiver
            .receive_before(
                std::sync::Arc::unwrap_or_clone(caller),
                instance,
                records,
                deadline,
            )
            .await?;
        Ok(Response::new(encode_outcomes(outcomes)?))
    }
}

fn encode_outcomes(outcomes: Vec<IngestOutcome>) -> Result<Tier2BatchReceipt, Status> {
    let feedback = outcomes
        .into_iter()
        .map(|outcome| {
            let outcome = match outcome {
                IngestOutcome::Ack(ack) => Outcome::Ack(
                    serde_json::to_vec(&ack)
                        .map_err(|_| Status::internal("Tier2 feedback encoding failed"))?,
                ),
                IngestOutcome::Nack(nack) => Outcome::Nack(
                    serde_json::to_vec(&nack)
                        .map_err(|_| Status::internal("Tier2 feedback encoding failed"))?,
                ),
            };
            Ok::<Tier2Feedback, Status>(Tier2Feedback {
                outcome: Some(outcome),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Tier2BatchReceipt { feedback })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_domain::{
        OBSERVATION_ACK_SCHEMA_V2, OBSERVATION_NACK_SCHEMA_V1, ObservationAckV2,
        ObservationFeedbackIdentityV1, ObservationNackDetailV1, ObservationNackV1,
    };

    #[test]
    fn lifecycle_batch_feedback_preserves_order_and_each_records_watermark() {
        let identity = ObservationFeedbackIdentityV1 {
            channel: "lifecycle".into(),
            producer_id: "gateway-lifecycle".into(),
            producer_epoch: "process-a".into(),
            stream_id: "lifecycle-a".into(),
        };
        let mut outcomes: Vec<_> = (1..=32)
            .map(|sequence| {
                IngestOutcome::Ack(ObservationAckV2 {
                    schema_version: OBSERVATION_ACK_SCHEMA_V2.into(),
                    identity: identity.clone(),
                    highest_contiguous_sequence: sequence,
                    highest_accounted_sequence: sequence,
                    content_acknowledgement: None,
                })
            })
            .collect();
        outcomes.push(IngestOutcome::Nack(ObservationNackV1 {
            schema_version: OBSERVATION_NACK_SCHEMA_V1.into(),
            identity: identity.clone(),
            rejected_sequence: 33,
            expected_sequence: 33,
            retryable: true,
            detail: ObservationNackDetailV1::MissingPrerequisite {
                prerequisite_sequence: 1,
                prerequisite_event_id: None,
            },
        }));
        let receipt = encode_outcomes(outcomes).unwrap();
        assert_eq!(receipt.feedback.len(), 33);
        for (index, feedback) in receipt.feedback[..32].iter().enumerate() {
            let Some(Outcome::Ack(bytes)) = &feedback.outcome else {
                panic!("each committed lifecycle record needs its ordered ACK");
            };
            let ack: ObservationAckV2 = serde_json::from_slice(bytes).unwrap();
            let sequence = index as u64 + 1;
            assert_eq!(ack.identity, identity);
            assert_eq!(ack.highest_contiguous_sequence, sequence);
            assert_eq!(ack.highest_accounted_sequence, sequence);
            assert!(ack.content_acknowledgement.is_none());
        }
        let Some(Outcome::Nack(bytes)) = &receipt.feedback[32].outcome else {
            panic!("the first rejected record follows the committed prefix");
        };
        let nack: ObservationNackV1 = serde_json::from_slice(bytes).unwrap();
        assert_eq!(nack.identity, identity);
        assert_eq!(nack.rejected_sequence, 33);
        assert_eq!(nack.expected_sequence, 33);
        assert!(nack.retryable);
    }
}
