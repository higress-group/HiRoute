use super::*;
use crate::server::core_runtime::model_ir::{FinalMessagePhaseV1, ResponseItemStatus};

impl IncrementalClientSseRenderer {
    pub(super) fn validate_final_message_phase(
        &mut self,
        event: &ModelEvent,
    ) -> Result<(), ProtocolAdapterError> {
        // The text has already streamed. A late commentary label can describe
        // a Chat tool preamble, but must never authorize a normal stop.
        if self.chat_requires_tools {
            match event {
                ModelEvent::ContentBlockStarted { .. }
                | ModelEvent::ToolCallFinished {
                    status: ResponseItemStatus::Incomplete,
                    ..
                } => {
                    return Err(unrepresentable(
                        "expected completed Chat tool calls after commentary",
                    ));
                }
                ModelEvent::ResponseCompleted { .. }
                    if self.finish_reason != Some(FinishReason::ToolCall)
                        || self.tools.is_empty()
                        || self.tools.values().any(|tool| !tool.finished) =>
                {
                    return Err(unrepresentable(
                        "commentary requires a Chat tool-call finish",
                    ));
                }
                _ => {}
            }
        }
        if let ModelEvent::TextFinished {
            index,
            final_phase: Some(phase),
            status: ResponseItemStatus::Completed,
            ..
        } = event
            && phase.value.as_deref() == Some("commentary")
            && self.profile.source_protocol == IngressProtocol::Responses
            && self.profile.protocol == IngressProtocol::ChatCompletions
            && self.tools.is_empty()
            && self.blocks.get(index) == Some(&ResponseBlockKind::Text)
            && self
                .blocks
                .iter()
                .all(|(i, kind)| i == index || *kind == ResponseBlockKind::Reasoning)
        {
            self.chat_requires_tools = true;
            return Ok(());
        }
        let final_phase = match event {
            ModelEvent::TextFinished { final_phase, .. }
            | ModelEvent::RefusalFinished { final_phase, .. } => final_phase,
            _ => return Ok(()),
        };
        if let Some(phase) = final_phase {
            if !client_can_represent_message_phase(self.profile.protocol, phase.value.as_deref()) {
                return Err(unrepresentable("final Responses message phase"));
            }
            if phase
                .value
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.chars().any(char::is_control))
            {
                return Err(invalid("final Responses message phase"));
            }
        }
        Ok(())
    }

    pub(super) fn finalize_message_phase(
        &mut self,
        index: u32,
        final_phase: &Option<FinalMessagePhaseV1>,
    ) -> Result<(), ProtocolAdapterError> {
        if let Some(phase) = final_phase {
            if !matches!(
                self.blocks.get(&index),
                Some(ResponseBlockKind::Text | ResponseBlockKind::Refusal)
            ) {
                return Err(invalid("final phase on non-message block"));
            }
            if let Some(value) = &phase.value {
                self.charge_metadata(value.len())?;
                self.message_phases.insert(index, value.clone());
            } else {
                self.message_phases.remove(&index);
            }
        }
        Ok(())
    }
}
