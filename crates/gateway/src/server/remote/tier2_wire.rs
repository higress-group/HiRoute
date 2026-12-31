//! Optional Tier 2 service over the shared node mTLS channel.
use super::channel::ManagementChannel;
use crate::server::core_runtime::observation::{
    ObservationAckV2, ObservationNackV1,
    direct_usage::ReportGeneration,
    tier2::{Tier2BatchError, Tier2Feedback, Tier2ProducerRun, Tier2ReportPort, Tier2Unavailable},
};
use async_trait::async_trait;
use hiroute_control_protocol::{
    tier2::v1::{
        Tier2Announcement, Tier2Batch, Tier2Record, Tier2Stream,
        gateway_tier2_client::GatewayTier2Client, tier2_feedback::Outcome,
    },
    v1::{BundleVersion, InstanceIdentity},
};

#[async_trait]
impl Tier2ReportPort for ManagementChannel {
    async fn announce(
        &self,
        instance: &InstanceIdentity,
        generation: &ReportGeneration,
        run: &Tier2ProducerRun,
    ) -> Result<(), Tier2Unavailable> {
        if generation.workspace_id != run.anchor.workspace_id
            || generation.control_epoch != run.anchor.control_epoch
        {
            return Err(Tier2Unavailable);
        }
        let message = Tier2Announcement {
            instance: Some(instance.clone()),
            anchor: Some(run.anchor.clone()),
            streams: run
                .streams
                .iter()
                .map(|s| Tier2Stream {
                    channel: s.channel.clone(),
                    producer_id: s.producer_id.clone(),
                    producer_epoch: s.producer_epoch.clone(),
                    stream_id: s.stream_id.clone(),
                })
                .collect(),
            uncertain_tail: run.recovery.possible_tail_gap,
        };
        let (channel, request) = self
            .prepare_rpc(message)
            .await
            .map_err(|_| Tier2Unavailable)?;
        GatewayTier2Client::new(channel)
            .announce(request)
            .await
            .map_err(|status| {
                self.observe_status(&status);
                Tier2Unavailable
            })?;
        Ok(())
    }

    async fn send(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        payload: &[u8],
    ) -> Result<Tier2Feedback, Tier2Unavailable> {
        let mut feedback = self
            .send_batch(instance, source, &[payload])
            .await
            .map_err(|_| Tier2Unavailable)?;
        match feedback.len() {
            1 => Ok(feedback.pop().unwrap()),
            _ => Err(Tier2Unavailable),
        }
    }

    async fn send_batch(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        payloads: &[&[u8]],
    ) -> Result<Vec<Tier2Feedback>, Tier2BatchError> {
        let message = Tier2Batch {
            instance: Some(instance.clone()),
            records: payloads
                .iter()
                .map(|payload| Tier2Record {
                    source: Some(source.clone()),
                    payload: payload.to_vec(),
                })
                .collect(),
        };
        let (channel, request) = self.prepare_rpc(message).await.map_err(|_| {
            eprintln!("gateway Tier2 delivery: stage=prepare_rpc");
            Tier2Unavailable
        })?;
        static RECEIVE_STARTED: std::sync::Once = std::sync::Once::new();
        RECEIVE_STARTED.call_once(|| {
            eprintln!("gateway Tier2 delivery: stage=receive_rpc");
        });
        let receipt = GatewayTier2Client::new(channel)
            .receive(request)
            .await
            .map_err(|status| {
                self.observe_status(&status);
                eprintln!(
                    "gateway Tier2 delivery: stage=receive_rpc code={}",
                    status.code() as i32
                );
                batch_error(&status)
            })?
            .into_inner();
        Ok(receipt
            .feedback
            .into_iter()
            .map(|feedback| decode_feedback(feedback.outcome))
            .collect::<Result<_, _>>()?)
    }
}

fn batch_error(status: &tonic::Status) -> Tier2BatchError {
    match status.code() {
        tonic::Code::ResourceExhausted => match status.message() {
            "invalid Tier2 batch record budget" | "Tier2 batch record budget exceeded" => {
                Tier2BatchError::RecordBudgetExceeded
            }
            "Tier2 batch byte budget exceeded" => Tier2BatchError::ByteBudgetExceeded,
            _ => Tier2Unavailable.into(),
        },
        // Older receivers can reject a small byte budget at the gRPC decode
        // limit before their Tier2 handler sees the request.
        tonic::Code::OutOfRange
            if status
                .message()
                .starts_with("Error, decoded message length too large:") =>
        {
            Tier2BatchError::ByteBudgetExceeded
        }
        _ => Tier2Unavailable.into(),
    }
}

fn decode_feedback(outcome: Option<Outcome>) -> Result<Tier2Feedback, Tier2Unavailable> {
    match outcome {
        Some(Outcome::Ack(bytes)) => {
            let ack: ObservationAckV2 = serde_json::from_slice(&bytes).map_err(|_| {
                eprintln!("gateway Tier2 delivery: stage=ack_decode");
                Tier2Unavailable
            })?;
            if ack.schema_version != "hiroute.observation.ack/v2" {
                eprintln!("gateway Tier2 delivery: stage=ack_schema");
                return Err(Tier2Unavailable);
            }
            Ok(Ok(ack))
        }
        Some(Outcome::Nack(bytes)) => {
            let nack: ObservationNackV1 = serde_json::from_slice(&bytes).map_err(|_| {
                eprintln!("gateway Tier2 delivery: stage=nack_decode");
                Tier2Unavailable
            })?;
            if nack.schema_version != "hiroute.observation.nack/v1" {
                eprintln!("gateway Tier2 delivery: stage=nack_schema");
                return Err(Tier2Unavailable);
            }
            Ok(Err(Box::new(nack)))
        }
        None => {
            eprintln!("gateway Tier2 delivery: stage=missing_outcome");
            Err(Tier2Unavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_error_distinguishes_record_and_byte_budget_rejections() {
        assert!(matches!(
            batch_error(&tonic::Status::resource_exhausted(
                "Tier2 batch record budget exceeded"
            )),
            Tier2BatchError::RecordBudgetExceeded
        ));
        assert!(matches!(
            batch_error(&tonic::Status::resource_exhausted(
                "invalid Tier2 batch record budget"
            )),
            Tier2BatchError::RecordBudgetExceeded
        ));
        assert!(matches!(
            batch_error(&tonic::Status::resource_exhausted(
                "Tier2 batch byte budget exceeded"
            )),
            Tier2BatchError::ByteBudgetExceeded
        ));
        assert!(matches!(
            batch_error(&tonic::Status::out_of_range(
                "Error, decoded message length too large: 5000000 > 4194304"
            )),
            Tier2BatchError::ByteBudgetExceeded
        ));
        assert!(matches!(
            batch_error(&tonic::Status::resource_exhausted("Tier2 receiver busy")),
            Tier2BatchError::Unavailable(_)
        ));
    }
}
