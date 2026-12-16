//! Bounded client-tool batches and Chat callbacks.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use hiroute_gateway_core::runtime::body::Reservation;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::context_hold::fingerprint::FingerprintBudget;
use crate::replay::ReplayStore;
use crate::runtime_fingerprint::{FingerprintMode, FingerprintStamp, RuntimeHash};
use crate::server::core_runtime::model_ir::{
    ContentPart, MessageRole, ModelRequestIRV1, NativeHandoffItem, NativeHistoryItem, ToolKindV1,
};

use super::boundary::{argument_digest, text_digest, tool_digest};

const MAX_CALLS: usize = 64;
const MAX_SUFFIX_MESSAGES: usize = 256;
const MAX_WIRE_ARGUMENT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CallIdentity {
    id: [u8; 32],
    discovery: bool,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    identity: CallIdentity,
    digest: [u8; 32],
}

#[derive(serde::Deserialize)]
pub(crate) struct DeliveredToolBatch(
    Box<[Invocation]>,
    #[serde(deserialize_with = "crate::runtime_fingerprint::deserialize_shared_stamp")]
    Option<FingerprintStamp>,
);

// Refuse Local before writing even the tuple's first byte to a streaming sink.
impl serde::Serialize for DeliveredToolBatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.1
            .filter(|stamp| stamp.input_version == 1)
            .ok_or_else(|| {
                serde::ser::Error::custom(
                    "Local or unsupported fingerprint is not durable evidence",
                )
            })?;
        serde::Serialize::serialize(&(&self.0, self.1), serializer)
    }
}

pub(crate) type ChargedToolBatch = (Arc<DeliveredToolBatch>, Reservation);

/// The accepted encoder prepares the batch before EOS is visible. Only the
/// successful downstream write makes it eligible for the predecessor index.
#[derive(Default)]
pub(crate) struct ToolDeliveryHandoff {
    batch: OnceLock<ChargedToolBatch>,
    delivered: AtomicBool,
    pub(crate) requested: CancellationToken,
    pub(crate) closed: CancellationToken,
}

impl ToolDeliveryHandoff {
    pub(super) const INDEX_BYTES: usize = std::mem::size_of::<Self>() + 512;

    pub(crate) fn prepare(&self, batch: ChargedToolBatch) {
        let _ = self.batch.set(batch);
    }

    pub(super) fn prepared_batch(&self) -> Option<&DeliveredToolBatch> {
        self.batch.get().map(|(batch, _)| batch.as_ref())
    }

    pub(crate) fn confirm(&self) {
        if self.batch.get().is_some() {
            self.delivered.store(true, Ordering::Release);
        }
    }

    pub(crate) fn delivered_batch(&self) -> Option<Arc<DeliveredToolBatch>> {
        if !self.delivered.load(Ordering::Acquire) {
            return None;
        }
        self.batch.get().map(|(batch, _)| Arc::clone(batch))
    }
}

impl DeliveredToolBatch {
    pub(crate) fn fingerprint_stamp(&self) -> Option<FingerprintStamp> {
        self.1
    }

    /// The native projector has already reconciled the terminal snapshot with
    /// each streamed done item, or validated the complete JSON response.
    #[cfg(test)]
    pub(crate) fn from_completed_output(
        output: &[Value],
        has_done: impl Fn(usize) -> bool,
    ) -> Option<Self> {
        Self::from_completed_output_with_mode(output, has_done, &FingerprintMode::Local)
    }

    pub(crate) fn from_completed_output_with_mode(
        output: &[Value],
        has_done: impl Fn(usize) -> bool,
        mode: &FingerprintMode,
    ) -> Option<Self> {
        if output.len() > MAX_SUFFIX_MESSAGES {
            return None;
        }
        let mut calls = Vec::new();
        let mut remaining = MAX_WIRE_ARGUMENT_BYTES;
        let mut budget = FingerprintBudget::default();
        for (index, item) in output.iter().enumerate() {
            match item.get("type")?.as_str()? {
                "message" | "reasoning" | "web_search_call" => continue,
                "tool_search_call" if has_done(index) && calls.len() < MAX_CALLS => {
                    if item.get("execution")?.as_str()? != "client"
                        || item.get("status").is_some_and(|s| s != "completed")
                        || item.as_object()?.keys().any(|key| {
                            !matches!(
                                key.as_str(),
                                "type"
                                    | "execution"
                                    | "call_id"
                                    | "id"
                                    | "status"
                                    | "arguments"
                                    | "internal_chat_message_metadata_passthrough"
                            )
                        })
                    {
                        return None;
                    }
                    calls.push(discovery_call(item, None, &mut budget, mode)?);
                    continue;
                }
                "function_call" if has_done(index) && calls.len() < MAX_CALLS => {}
                // Other types could be a client tool whose result is also due.
                _ => return None,
            }
            if item
                .get("status")
                .is_some_and(|status| status != "completed")
                || item.get("encrypted_function_args").is_some_and(|args| {
                    !args.is_null() && !args.as_array().is_some_and(Vec::is_empty)
                })
            {
                return None;
            }
            let namespace = match item.get("namespace") {
                None | Some(Value::Null) => None,
                Some(value) => Some(value.as_str()?),
            };
            let raw = item.get("arguments")?.as_str()?;
            remaining = remaining.checked_sub(raw.len())?;
            let arguments = serde_json::from_str(raw).ok()?;
            calls.push(invocation(
                item.get("call_id")?.as_str()?,
                namespace,
                item.get("name")?.as_str()?,
                &arguments,
                None,
                &mut budget,
                mode,
            )?);
        }
        calls.sort_unstable();
        if calls.is_empty()
            || calls
                .windows(2)
                .any(|pair| pair[0].identity.id == pair[1].identity.id)
        {
            return None;
        }
        Some(Self(calls.into_boxed_slice(), mode.stamp()))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.0)
    }

    pub(super) fn matches(&self, suffix: &ToolResultSuffix) -> bool {
        self.1 == suffix.stamp
            && self
                .0
                .iter()
                .map(|call| call.identity)
                .eq(suffix.results.iter().copied())
            && suffix
                .calls
                .iter()
                .all(|call| self.0.binary_search(call).is_ok())
    }
}

/// Match only the trailing result set. The caller must independently verify the
/// entire accepted assistant message, including argument and reasoning digests.
/// Result content is new input and says nothing about successful execution.
pub(super) fn chat_tool_response(
    request: &ModelRequestIRV1,
    budget: &mut FingerprintBudget,
) -> Option<usize> {
    let (start, assistant) = request
        .messages
        .iter()
        .enumerate()
        .rev()
        .take(MAX_CALLS + 1)
        .find(|(_, message)| message.role == MessageRole::Assistant)?;
    let results = &request.messages[start + 1..];
    if results.is_empty() {
        return None;
    }
    budget.items(assistant.content.len() + results.len())?;
    let mut outstanding = BTreeMap::new();
    for part in &assistant.content {
        match part {
            ContentPart::ToolCall {
                logical_id,
                name,
                tool_kind: ToolKindV1::Function,
                raw_arguments: None,
                ..
            } => {
                budget.bytes(logical_id.len())?;
                if outstanding.len() == MAX_CALLS
                    || logical_id.trim().is_empty()
                    || outstanding.insert(logical_id, name).is_some()
                {
                    return None;
                }
            }
            ContentPart::Text { .. } | ContentPart::ProviderState { .. } => {}
            _ => return None,
        }
    }
    if outstanding.len() != results.len() {
        return None;
    }
    for message in results {
        let [
            ContentPart::ToolResult {
                logical_id,
                tool_kind: ToolKindV1::Function,
                ..
            },
        ] = message.content.as_slice()
        else {
            return None;
        };
        budget.bytes(logical_id.len())?;
        let name = outstanding.remove(logical_id)?;
        if message.role != MessageRole::User || message.name.as_ref().is_some_and(|n| n != name) {
            return None;
        }
    }
    Some(start)
}

pub(super) struct ToolResultSuffix {
    stamp: Option<FingerprintStamp>,
    calls: Vec<Invocation>,
    results: Vec<CallIdentity>,
}

impl ToolResultSuffix {
    #[cfg(test)]
    pub(super) fn measure(
        request: &ModelRequestIRV1,
        layout: &[NativeHistoryItem],
        start: usize,
        replay: &ReplayStore,
        budget: &mut FingerprintBudget,
    ) -> Option<Self> {
        Self::measure_with_mode(
            request,
            layout,
            start,
            replay,
            budget,
            &FingerprintMode::Local,
        )
    }

    pub(super) fn measure_with_mode(
        request: &ModelRequestIRV1,
        layout: &[NativeHistoryItem],
        start: usize,
        replay: &ReplayStore,
        budget: &mut FingerprintBudget,
        mode: &FingerprintMode,
    ) -> Option<Self> {
        let messages = request.messages.get(start..)?;
        if messages.len() > MAX_SUFFIX_MESSAGES {
            return None;
        }
        let mut calls = Vec::new();
        let mut results = Vec::new();
        for (offset, (message, native)) in messages.iter().zip(&layout[start..]).enumerate() {
            match native.handoff {
                NativeHandoffItem::GoalContext
                    if message.role == MessageRole::Assistant
                        && message.name.is_none()
                        && message.content.is_empty() =>
                {
                    continue;
                }
                NativeHandoffItem::ToolSearchCall
                    if results.is_empty() && calls.len() < MAX_CALLS =>
                {
                    calls.push(discovery_call(
                        request.native_history_item(native)?,
                        Some(replay),
                        budget,
                        mode,
                    )?);
                    continue;
                }
                NativeHandoffItem::ToolSearchOutput if results.len() < MAX_CALLS => {
                    let id = request
                        .native_history_item(native)?
                        .get("call_id")?
                        .as_str()?;
                    results.push(CallIdentity {
                        id: text_digest(id, Some(replay), budget, mode)?,
                        discovery: true,
                    });
                    continue;
                }
                NativeHandoffItem::None => {}
                _ => return None,
            }
            if !native.modeled {
                return None;
            }
            let index = start + offset;
            match (&message.role, message.content.as_slice()) {
                (
                    MessageRole::User,
                    [
                        ContentPart::ToolResult {
                            logical_id,
                            tool_kind: ToolKindV1::Function,
                            ..
                        },
                    ],
                ) if results.len() < MAX_CALLS
                    && request
                        .responses_item_statuses
                        .get(&index)
                        .is_none_or(|s| s != "in_progress") =>
                {
                    results.push(CallIdentity {
                        id: call_id(logical_id, budget, mode)?,
                        discovery: false,
                    });
                }
                (
                    MessageRole::Assistant,
                    [
                        ContentPart::ToolCall {
                            logical_id,
                            tool_kind: ToolKindV1::Function,
                            namespace,
                            name,
                            arguments,
                            raw_arguments: None,
                            encrypted_function_args,
                        },
                    ],
                ) if results.is_empty()
                    && calls.len() < MAX_CALLS
                    && encrypted_function_args.as_ref().is_none_or(Vec::is_empty) =>
                {
                    calls.push(invocation(
                        logical_id,
                        namespace.as_deref(),
                        name,
                        arguments,
                        Some(replay),
                        budget,
                        mode,
                    )?);
                }
                (MessageRole::Assistant, _)
                    if results.is_empty()
                        && (request.responses_reasoning_history.contains_key(&index)
                            || request.responses_search_history.contains_key(&index)
                            || message
                                .content
                                .iter()
                                .all(|part| matches!(part, ContentPart::Text { .. }))) => {}
                _ => return None,
            }
        }
        if results.is_empty() {
            return None;
        }
        results.sort_unstable();
        calls.sort_unstable();
        if results.windows(2).any(|pair| pair[0].id == pair[1].id)
            || calls
                .windows(2)
                .any(|pair| pair[0].identity.id == pair[1].identity.id)
        {
            return None;
        }
        Some(Self {
            calls,
            results,
            stamp: mode.stamp(),
        })
    }
}

fn call_id(id: &str, budget: &mut FingerprintBudget, mode: &FingerprintMode) -> Option<[u8; 32]> {
    budget.bytes(id.len())?;
    (!id.trim().is_empty()).then(|| mode.digest(id.as_bytes()))
}

fn invocation(
    id: &str,
    namespace: Option<&str>,
    name: &str,
    arguments: &Value,
    replay: Option<&ReplayStore>,
    budget: &mut FingerprintBudget,
    mode: &FingerprintMode,
) -> Option<Invocation> {
    if name.is_empty() {
        return None;
    }
    Some(Invocation {
        identity: CallIdentity {
            id: call_id(id, budget, mode)?,
            discovery: false,
        },
        digest: tool_digest(
            id,
            ToolKindV1::Function,
            namespace,
            name,
            arguments,
            replay,
            budget,
            mode,
        )?,
    })
}

fn discovery_call(
    item: &Value,
    replay: Option<&ReplayStore>,
    budget: &mut FingerprintBudget,
    mode: &FingerprintMode,
) -> Option<Invocation> {
    let arguments = item.get("arguments")?;
    if !arguments.is_object() {
        return None;
    }
    let id = item.get("call_id")?.as_str()?;
    if id.trim().is_empty() {
        return None;
    }
    Some(Invocation {
        identity: CallIdentity {
            id: text_digest(id, replay, budget, mode)?,
            discovery: true,
        },
        digest: argument_digest(
            RuntimeHash::with_mode_and_prefix(mode, b"client-tool-search/v1"),
            arguments,
            replay,
            budget,
        )?,
    })
}

#[cfg(test)]
#[path = "tool_strong_tests.rs"]
mod strong_tests;
