//! One optional stream pair per installed enterprise accounting scope.
use std::sync::{Arc, Mutex};

use hiroute_control_protocol::v1::BundleVersion;
use hiroute_diagnostics::event::ObservationChannel;
use hiroute_diagnostics::runtime::DiagnosticsPort;

use super::direct_usage::ReportGeneration;
use super::producer::{ChannelProducer, ObservationProducerIdentity};
use super::tier2::LifecycleQueueSnapshot;
use super::{
    ContentResourceSnapshot, GatewayObservation, ObservationFeedbackIdentityV1,
    ObservationRecordSink, PRODUCER_REVISION, stable_id,
};

type StreamPair = (ChannelProducer, ChannelProducer);

struct InstalledScope {
    anchor: BundleVersion,
    streams: StreamPair,
}

struct ScopeState {
    initial: Option<StreamPair>,
    current: Option<InstalledScope>,
    next_rotation: u64,
}

pub(super) struct Tier2Scopes {
    state: Mutex<ScopeState>,
    queue_bytes: usize,
    content_queue_bytes: usize,
    sink: Arc<dyn ObservationRecordSink>,
    diagnostics: Arc<Mutex<DiagnosticsPort>>,
    factory: crate::replay::OverflowFactory,
    key: [u8; 32],
    instance_nonce: [u8; 32],
}

impl Tier2Scopes {
    pub(super) fn drain_channels(&self) -> Option<StreamPair> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state
            .current
            .as_ref()
            .map(|scope| scope.streams.clone())
            .or_else(|| state.initial.clone())
    }

    fn install(&self, source: &BundleVersion) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.current.as_ref().is_some_and(|current| {
            current.anchor.workspace_id == source.workspace_id
                && current.anchor.control_epoch == source.control_epoch
        }) {
            return;
        }
        let streams = state.initial.take().unwrap_or_else(|| {
            let rotation = state.next_rotation.to_be_bytes();
            state.next_rotation = state
                .next_rotation
                .checked_add(1)
                .expect("Tier 2 rotation limit");
            let channel = |name: &'static str, component: &'static str, kind, capacity| {
                let parts = [
                    name.as_bytes(),
                    source.workspace_id.as_bytes(),
                    source.control_epoch.as_bytes(),
                    self.instance_nonce.as_slice(),
                    rotation.as_slice(),
                ];
                ChannelProducer::new_with_content_quota(
                    ObservationProducerIdentity {
                        channel: Arc::from(name),
                        component: Arc::from(component),
                        revision: Arc::from(PRODUCER_REVISION),
                        producer_id: Arc::from(stable_id(
                            &format!("{name}-producer"),
                            &self.key,
                            b"producer-id",
                            &[name.as_bytes()],
                        )),
                        producer_epoch: Arc::from(stable_id(
                            &format!("{name}-epoch"),
                            &self.key,
                            b"tier2-scope-epoch/v1",
                            &parts,
                        )),
                        stream_id: Arc::from(stable_id(
                            &format!("{name}-stream"),
                            &self.key,
                            b"tier2-scope-stream/v1",
                            &parts,
                        )),
                    },
                    capacity,
                    self.sink.clone(),
                    self.diagnostics.clone(),
                    kind,
                    self.factory.quota(),
                    None,
                )
            };
            (
                channel(
                    "lifecycle",
                    "gateway-lifecycle",
                    ObservationChannel::Facts,
                    self.queue_bytes,
                ),
                channel(
                    "conversation_content",
                    "gateway-content",
                    ObservationChannel::Content,
                    self.content_queue_bytes,
                ),
            )
        });
        if !streams
            .0
            .bind_tier2_scope(&source.workspace_id, &source.control_epoch)
            || !streams
                .1
                .bind_tier2_scope(&source.workspace_id, &source.control_epoch)
        {
            state.current = None;
            return;
        }
        state.current = Some(InstalledScope {
            anchor: source.clone(),
            streams,
        });
    }

    pub(super) fn channels_for(&self, source: &BundleVersion) -> Option<StreamPair> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let current = state.current.as_ref()?;
        (current.anchor.workspace_id == source.workspace_id
            && current.anchor.control_epoch == source.control_epoch)
            .then(|| current.streams.clone())
    }

    pub(super) fn identities(&self) -> Vec<ObservationFeedbackIdentityV1> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state
            .current
            .as_ref()
            .map_or_else(Vec::new, |current| identities(&current.streams))
    }

    pub(super) fn content_resource_snapshot(&self) -> Option<ContentResourceSnapshot> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state
            .current
            .as_ref()?
            .streams
            .1
            .content_resource_snapshot()
    }

    fn registration(
        &self,
        generation: &ReportGeneration,
    ) -> Option<(BundleVersion, Vec<ObservationFeedbackIdentityV1>)> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let current = state.current.as_ref()?;
        (current.anchor.workspace_id == generation.workspace_id
            && current.anchor.control_epoch == generation.control_epoch)
            .then(|| (current.anchor.clone(), identities(&current.streams)))
    }
}

fn identities(streams: &StreamPair) -> Vec<ObservationFeedbackIdentityV1> {
    [&streams.0, &streams.1]
        .into_iter()
        .filter_map(ChannelProducer::identity)
        .collect()
}

impl GatewayObservation {
    pub(crate) fn with_direct_usage_and_tier2(
        buffer: Arc<super::direct_usage::DirectUsageBuffer>,
        sink: Arc<dyn super::ObservationRecordSink>,
        spill: super::tier2::spill::Tier2ContentSpill,
    ) -> Self {
        let queue_bytes = 512 * 1024;
        let content_queue_bytes = 128 * 1024 * 1024;
        let mut sinks = buffer.sinks();
        sinks.lifecycle = sink.clone();
        sinks.conversation_content = sink.clone();
        let mut observation = Self::build_with_capacities(
            true,
            super::ObservationQueueCapacities {
                facts_and_projection: queue_bytes,
                content: content_queue_bytes,
                canonical_capture: 32 * 1024 * 1024,
            },
            sinks,
            super::OtelContentPolicy::Disabled,
            super::crypto::random_key(),
            Some(spill.factory()),
            Some(&buffer.metrics()),
        );
        observation.report_tier1_capture = true;
        observation.prepare_content_worker();
        observation.with_tier2_scopes(queue_bytes, content_queue_bytes, sink)
    }

    pub(crate) fn lifecycle_queue_snapshot(&self) -> Option<LifecycleQueueSnapshot> {
        let scopes = self.tier2_scopes.as_ref()?;
        let state = scopes
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.current.as_ref()?.streams.0.lifecycle_queue_snapshot()
    }

    pub(super) fn with_tier2_scopes(
        mut self,
        queue_bytes: usize,
        content_queue_bytes: usize,
        sink: Arc<dyn ObservationRecordSink>,
    ) -> Self {
        let lifecycle = std::mem::replace(
            &mut self.channels.lifecycle,
            ChannelProducer::disabled("gateway-lifecycle", PRODUCER_REVISION),
        );
        let content = std::mem::replace(
            &mut self.channels.content,
            ChannelProducer::disabled("gateway-content", PRODUCER_REVISION),
        );
        self.tier2_scopes = Some(Tier2Scopes {
            state: Mutex::new(ScopeState {
                initial: Some((lifecycle, content)),
                current: None,
                next_rotation: 1,
            }),
            queue_bytes,
            content_queue_bytes,
            sink,
            diagnostics: self.diagnostics.clone(),
            factory: self
                .channels
                .content_overflow
                .clone()
                .expect("enterprise Content backing"),
            key: self.key,
            instance_nonce: self.instance_nonce,
        });
        self
    }

    /// Called before the verified snapshot becomes visible to request admission.
    pub(crate) fn install_tier2_scope(&self, source: &BundleVersion) {
        if let Some(scopes) = &self.tier2_scopes {
            scopes.install(source);
        }
    }

    pub(crate) fn tier2_registration(
        &self,
        generation: &ReportGeneration,
    ) -> Option<(BundleVersion, Vec<ObservationFeedbackIdentityV1>)> {
        self.tier2_scopes.as_ref()?.registration(generation)
    }
}
