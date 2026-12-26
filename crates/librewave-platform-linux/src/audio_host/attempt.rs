use super::alsa::{RealAlsaFacade, SelectedPcmCard};
use super::clock_bridge::observation::{CopySlotReader, copy_slot};
use super::clock_bridge::{
    BridgeControlError, BridgeError, BridgeState, ClockBridgeControl, ClockBridgeParts,
    GraphClockProcessor, PlaybackEgress,
};
use super::graph_bridge::ClockBridgeGraphProcessor;
use super::input_layout::InputLayout;
use super::pipewire::RealPipeWireFacade;
use super::pipewire_filter_ffi::ProcessFault;
use super::pipewire_graph::{ActiveGraph, AdapterPortMode, InactiveGraph};
use super::worker::{
    CaptureWorker, ParkedPlaybackWorker, PcmIoError, PlaybackWorker, WorkerIoPolicy, WorkerPhase,
};
use super::{
    AlsaFacade, AudioResourceState, EndpointPlan, LinuxAudioError, PcmDirection, PipeWireFacade,
    ResourceActivity, Wave3PhysicalIoConfig, endpoint_plans,
};
use crate::UsbDeviceCandidate;
use crate::audio_lifecycle::{
    AudioHost, CaptureConsumption, CaptureObservation, HIDDEN_PHYSICAL_NODES, HiddenPhysicalNode,
};
use librewave_core::{DELIBERATE_ENDPOINTS, EndpointId, MixerProfile};
use librewave_engine::{
    ClockAttemptEpoch, ClockDeltaBounds, ClockRateEstimatorConfig, MeterReader,
    RateMatchControllerConfig, RateMatchRatioBounds, RateMatcherConfig,
};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

const CONTROL_HANDOFF_TIMEOUT: Duration = Duration::from_millis(50);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[allow(clippy::needless_pass_by_value, reason = "keeps error conversion at the attempt boundary")]
fn attempt_error(phase: &'static str, reason: impl ToString) -> LinuxAudioError {
    LinuxAudioError::AudioAttempt { phase, reason: reason.to_string() }
}

fn wave3_rate_estimator(
    delta: ClockDeltaBounds,
    bounds: RateMatchRatioBounds,
) -> ClockRateEstimatorConfig {
    ClockRateEstimatorConfig::new(delta, delta, 2_000_000_000, bounds).with_history_weight(3)
}

fn wave3_capture_rate_estimator(
    bounds: RateMatchRatioBounds,
) -> Result<ClockRateEstimatorConfig, LinuxAudioError> {
    let delta = ClockDeltaBounds::try_new(8_192, 1_000_000_000, 160_000_000, 60_000_000_000)
        .map_err(|error| attempt_error("policy", error))?;
    Ok(wave3_rate_estimator(delta, bounds).with_running_minimum(640_000_000))
}

trait GraphFactory {
    fn activate(
        &mut self,
        remote: &str,
        plans: &[EndpointPlan],
        quantum: NonZeroU32,
        processor: ClockBridgeGraphProcessor,
        layout: &InputLayout,
    ) -> Result<Box<GraphRuntime>, LinuxAudioError>;
}

struct RealGraphFactory;
type GraphRuntime = ActiveGraph<ClockBridgeGraphProcessor>;

impl GraphFactory for RealGraphFactory {
    fn activate(
        &mut self,
        remote: &str,
        plans: &[EndpointPlan],
        quantum: NonZeroU32,
        processor: ClockBridgeGraphProcessor,
        layout: &InputLayout,
    ) -> Result<Box<GraphRuntime>, LinuxAudioError> {
        let graph = InactiveGraph::construct_with_layout(
            remote,
            plans,
            quantum,
            AdapterPortMode::WirePlumber,
            processor,
            Some(layout.clone()),
        )
        .map_err(|error| attempt_error("graph construction", error))?
        .activate()
        .map_err(|error| attempt_error("graph activation", error))?;
        Ok(Box::new(graph))
    }
}

impl GraphRuntime {
    fn fault(&self, phase: &'static str) -> Option<LinuxAudioError> {
        let diagnostics = self.diagnostics();
        if !diagnostics.failed {
            return None;
        }
        let Some(record) = diagnostics.faults.into_iter().flatten().next() else {
            return Some(attempt_error(phase, "PipeWire callback faulted without a record"));
        };
        if matches!(record.fault, ProcessFault::Pause | ProcessFault::InvalidQuantum)
            && let Some((previous, requested)) = self.changed_quantum()
        {
            return Some(LinuxAudioError::PipeWireQuantumChanged { previous, requested });
        }
        Some(attempt_error(
            phase,
            format!(
                "PipeWire callback fault: {record:?}; complete cycles {}, observed System link generation {}",
                diagnostics.process_cycles, diagnostics.system_link_word
            ),
        ))
    }
    fn startup_note(&self) -> Option<String> {
        let diagnostics = self.diagnostics();
        (diagnostics.process_cycles == 0 && diagnostics.startup_incomplete_cycles != 0).then(|| {
            format!(
                "{} incomplete graph cycles; last missing mask {:#x}, quantum {}, driver {}",
                diagnostics.startup_incomplete_cycles,
                diagnostics.startup_missing_mask,
                diagnostics.startup_quantum,
                diagnostics.startup_driver,
            )
        })
    }
}

#[derive(Clone, Debug)]
pub struct AudioAttemptPolicy {
    physical: Wave3PhysicalIoConfig,
    bridge: super::ClockBridgeConfig,
    worker: WorkerIoPolicy,
    quantum: NonZeroU32,
    startup_timeout: Duration,
    progress_timeout: Duration,
    remote_name: String,
}

impl AudioAttemptPolicy {
    /// # Errors
    /// Returns a construction error if any checked resource contract changes.
    pub fn conservative(epoch: ClockAttemptEpoch) -> Result<Self, LinuxAudioError> {
        const CAPTURE_CAPACITY: usize = 16_384;
        const MONITOR_CAPACITY: usize = CAPTURE_CAPACITY + 2 * MAX_QUANTUM;
        const STARTUP_TARGET: usize = 8_192;
        const MONITOR_TARGET: usize = 6_144;
        const GUARD: usize = 4_096;
        const INTEGRAL_LIMIT: f64 = 10_000.0;
        const MAX_INTEGRAL_TRIM: f64 = 0.000_5;
        const MAX_QUANTUM: usize = super::pipewire_graph::MAX_GRAPH_QUANTUM as usize;
        let physical = Wave3PhysicalIoConfig::try_new(1_024, 8_192, 256, 2_048)
            .map_err(|error| attempt_error("policy", error))?;
        let bounds = RateMatchRatioBounds::try_new(2.0, 0.98, 1.02)
            .map_err(|error| attempt_error("policy", error))?;
        let capture_estimator = wave3_capture_rate_estimator(bounds)?;
        let playback_delta =
            ClockDeltaBounds::try_new(32_768, 1_000_000_000, 640_000_000, 60_000_000_000)
                .map_err(|error| attempt_error("policy", error))?;
        let playback_estimator = wave3_rate_estimator(playback_delta, bounds);
        let direction = |channels, output, estimator, target, capacity| {
            let matcher = RateMatcherConfig::try_new(output, channels, bounds)
                .map_err(|error| attempt_error("policy", error))?;
            let controller = RateMatchControllerConfig::try_new(
                target,
                0.002,
                MAX_INTEGRAL_TRIM / INTEGRAL_LIMIT,
                INTEGRAL_LIMIT,
                0.000_05,
                bounds,
            )
            .map_err(|error| attempt_error("policy", error))?;
            super::DirectionBridgeConfig::try_with_startup_target(
                capacity,
                STARTUP_TARGET,
                GUARD,
                matcher,
                controller,
                estimator,
            )
            .map_err(|error| attempt_error("policy", error))
        };
        let bridge = super::ClockBridgeConfig::try_new(
            epoch,
            MAX_QUANTUM,
            direction(1, MAX_QUANTUM, capture_estimator, STARTUP_TARGET, CAPTURE_CAPACITY)?,
            direction(2, 256, playback_estimator, MONITOR_TARGET, MONITOR_CAPACITY)?,
        )
        .map_err(|error| attempt_error("policy", error))?;
        let worker =
            WorkerIoPolicy::try_new(10, 4).map_err(|error| attempt_error("policy", error))?;
        Ok(Self {
            physical,
            bridge,
            worker,
            quantum: NonZeroU32::new(256).ok_or_else(|| attempt_error("policy", "zero quantum"))?,
            startup_timeout: Duration::from_secs(8),
            progress_timeout: Duration::from_secs(1),
            remote_name: "pipewire-0".to_owned(),
        })
    }
}

struct PreparedProfile {
    profile: MixerProfile,
    layout: InputLayout,
    controls: librewave_engine::PreparedControls,
    input_edit: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttemptCleanup {
    Release,
    Retain,
    DrainThenRelease,
    Failed,
}

impl AttemptCleanup {
    fn blocked(self) -> bool {
        matches!(self, Self::DrainThenRelease | Self::Failed)
    }
}

pub struct ComposedAudioHost {
    pipewire: Box<dyn PipeWireFacade>,
    alsa: Box<dyn AlsaFacade>,
    graph_factory: Box<dyn GraphFactory>,
    layout: InputLayout,
    prepared_profile: Option<PreparedProfile>,
    policy: AudioAttemptPolicy,
    profile: MixerProfile,
    selected: Option<SelectedPcmCard>,
    capture: Option<CaptureWorker>,
    parked_playback: Option<ParkedPlaybackWorker>,
    playback: Option<PlaybackWorker>,
    pending_graph: Option<GraphClockProcessor>,
    pending_playback: Option<PlaybackEgress>,
    graph: Option<Box<GraphRuntime>>,
    graph_fault_reader: Option<CopySlotReader<super::clock_bridge::BridgeError>>,
    control: Option<ClockBridgeControl>,
    meters: Option<MeterReader>,
    capture_frames: u64,
    last_capture: Option<Instant>,
    last_playback: Option<Instant>,
    last_graph: Option<Instant>,
    graph_cycles: u64,
    cleanup: AttemptCleanup,
}

impl ComposedAudioHost {
    pub fn retain_endpoints(&mut self) -> bool {
        if self.cleanup.blocked() {
            return false;
        }
        self.cleanup = if self.prepared_profile.is_none()
            && self.graph.as_ref().is_some_and(|graph| graph.usable())
        {
            AttemptCleanup::Retain
        } else {
            AttemptCleanup::Release
        };
        self.cleanup == AttemptCleanup::Retain
    }

    pub fn endpoints_live(&mut self) -> bool {
        if let Some(graph) = self.graph.as_mut() {
            graph.iterate(Duration::ZERO);
            return self.cleanup == AttemptCleanup::Retain && graph.usable();
        }
        false
    }

    /// # Errors
    /// Returns an error for invalid controls, a changed endpoint layout or a failed rename.
    pub fn prepare_retry(
        &mut self,
        epoch: ClockAttemptEpoch,
        profile: &MixerProfile,
    ) -> Result<(), LinuxAudioError> {
        if self.cleanup != AttemptCleanup::Retain || self.layout.updated(profile) != self.layout {
            return Err(attempt_error("retry", "endpoint layout changed"));
        }
        profile.validate().map_err(|error| attempt_error("retry", error))?;
        self.replace_profile(profile.clone())?;
        self.policy.bridge = self.policy.bridge.with_epoch(epoch);
        Ok(())
    }

    /// # Errors
    /// Reports any unconfirmed cleanup.
    pub fn release_endpoints(&mut self) -> Result<(), LinuxAudioError> {
        if self.cleanup == AttemptCleanup::Retain {
            self.cleanup = AttemptCleanup::Release;
        }
        self.teardown()
    }

    #[must_use]
    pub fn applications(&self) -> librewave_core::ApplicationSnapshot {
        self.graph.as_ref().map_or(
            librewave_core::ApplicationSnapshot::Unavailable {
                reason: librewave_core::MixerInactiveReason::AudioHostEngineNotConnected,
            },
            |g| g.applications(),
        )
    }
    /// # Errors
    /// Returns a stale-observation, policy, or missing-graph error before writing.
    pub fn route_application(
        &mut self,
        revision: u64,
        application: librewave_core::ApplicationId,
        source: librewave_core::SourceId,
    ) -> Result<(), String> {
        self.graph
            .as_mut()
            .ok_or_else(|| "The audio graph is inactive.".to_owned())?
            .route_application(revision, application, source)
    }
    #[must_use]
    pub fn graph_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        Some(self.graph.as_ref()?.loop_fd())
    }
    pub fn take_meters(&mut self) -> Option<librewave_engine::BlockMeters> {
        self.meters.as_mut().and_then(MeterReader::try_take).map(|mut meters| {
            meters.map_sources(|slot| self.layout.source(slot));
            meters
        })
    }

    #[must_use]
    #[allow(
        clippy::large_types_passed_by_value,
        reason = "the host takes ownership of one checked attempt policy"
    )]
    pub fn new(policy: AudioAttemptPolicy, profile: MixerProfile) -> Self {
        let physical = policy.physical;
        Self::with_adapters(
            policy,
            profile,
            Box::new(RealPipeWireFacade::default()),
            Box::new(RealAlsaFacade::new(physical)),
            Box::new(RealGraphFactory),
        )
    }

    #[allow(
        clippy::large_types_passed_by_value,
        reason = "the host takes ownership of one checked attempt policy"
    )]
    fn with_adapters(
        policy: AudioAttemptPolicy,
        profile: MixerProfile,
        pipewire: Box<dyn PipeWireFacade>,
        alsa: Box<dyn AlsaFacade>,
        graph_factory: Box<dyn GraphFactory>,
    ) -> Self {
        Self {
            pipewire,
            alsa,
            graph_factory,
            layout: InputLayout::new(&profile),
            prepared_profile: None,
            policy,
            profile,
            selected: None,
            capture: None,
            parked_playback: None,
            playback: None,
            pending_graph: None,
            pending_playback: None,
            graph: None,
            graph_fault_reader: None,
            control: None,
            meters: None,
            capture_frames: 0,
            last_capture: None,
            last_playback: None,
            last_graph: None,
            graph_cycles: 0,
            cleanup: AttemptCleanup::Release,
        }
    }

    #[must_use]
    pub fn resource_state(&self) -> AudioResourceState {
        AudioResourceState {
            pipewire_connection_owned: self.pipewire.owns_connection(),
            capture: if self.capture.is_some() {
                ResourceActivity::Active
            } else {
                ResourceActivity::Closed
            },
            playback: if self.playback.is_some() {
                ResourceActivity::Active
            } else if self.parked_playback.is_some() {
                ResourceActivity::Starting
            } else {
                ResourceActivity::Closed
            },
            published_endpoints: if self.graph.is_some() {
                profile_endpoints(&self.profile)
            } else {
                Vec::new()
            },
            not_ready: None,
        }
    }

    fn graph_step(
        &mut self,
        phase: &'static str,
        timeout: Duration,
    ) -> Result<BridgeState, LinuxAudioError> {
        let graph = self.graph.as_mut().ok_or_else(|| attempt_error(phase, "graph is absent"))?;
        graph.iterate(timeout);
        if let Some(mut fault) = graph.fault(phase) {
            if let LinuxAudioError::AudioAttempt { reason, .. } = &mut fault
                && let Some(error) =
                    self.graph_fault_reader.as_mut().and_then(|reader| reader.try_take().ok())
            {
                *reason = format!("{reason}; bridge: {error:?}");
            }
            return Err(fault);
        }
        let state = self
            .control
            .as_mut()
            .ok_or_else(|| attempt_error(phase, "bridge control is absent"))?
            .progress_priming_check()
            .map_err(|error| attempt_error(phase, error))?;
        if state == BridgeState::Faulted {
            let startup =
                graph.startup_note().unwrap_or_else(|| "startup mapping unavailable".to_owned());
            let deadline = Instant::now() + POLL_INTERVAL;
            loop {
                if let Some(terminal) = self.capture.as_mut().and_then(CaptureWorker::try_terminal)
                {
                    return Err(attempt_error(
                        phase,
                        format!("capture worker: {terminal:?}; {startup}"),
                    ));
                }
                if let Some(terminal) =
                    self.playback.as_mut().and_then(PlaybackWorker::try_terminal)
                {
                    return Err(attempt_error(
                        phase,
                        format!("playback worker: {terminal:?}; {startup}"),
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(attempt_error(
                        phase,
                        format!("clock bridge faulted without worker cause; {startup}"),
                    ));
                }
                std::thread::yield_now();
            }
        }
        if self.capture.as_ref().is_some_and(CaptureWorker::is_finished) {
            return Err(attempt_error(phase, "capture worker stopped"));
        }
        if self.playback.as_ref().is_some_and(PlaybackWorker::is_finished) {
            return Err(attempt_error(phase, "playback worker stopped"));
        }
        Ok(state)
    }

    fn wait_for_graph_state(
        &mut self,
        phase: &'static str,
        ready: impl Fn(BridgeState) -> bool,
    ) -> Result<(), LinuxAudioError> {
        let deadline = Instant::now() + self.policy.startup_timeout;
        loop {
            let state = self.graph_step(phase, POLL_INTERVAL)?;
            if ready(state) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(attempt_error(phase, format!("startup timed out in {state:?}")));
            }
        }
    }

    /// # Errors
    /// Returns the first stopped worker, callback fault, bridge fault, or
    /// progress timeout.
    pub fn poll(&mut self) -> Result<(), LinuxAudioError> {
        if let Some(graph) = self.graph.as_mut() {
            graph.reconcile_assignments(&self.profile.assignments);
        }
        let state = self.graph_step("progress", Duration::ZERO)?;
        if state != BridgeState::Active {
            return Err(attempt_error("progress", format!("attempt is in {state:?}")));
        }
        let now = Instant::now();
        if let Some(capture) = self.capture.as_mut()
            && let Some(progress) = capture.try_progress()
        {
            self.capture_frames = progress.report.application_end_frame;
            self.last_capture = Some(now);
        }
        if let Some(playback) = self.playback.as_mut()
            && playback.try_boundary().is_some()
        {
            self.last_playback = Some(now);
        }
        let cycles = self
            .graph
            .as_ref()
            .ok_or_else(|| attempt_error("progress", "graph is absent"))?
            .diagnostics()
            .process_cycles;
        if cycles != self.graph_cycles {
            self.graph_cycles = cycles;
            self.last_graph = Some(now);
        }
        for (name, last) in [
            ("capture", self.last_capture),
            ("playback", self.last_playback),
            ("graph", self.last_graph),
        ] {
            if last.is_none_or(|sample| now.duration_since(sample) > self.policy.progress_timeout) {
                return Err(attempt_error("progress", format!("{name} made no progress")));
            }
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error if another update is pending or graph preparation fails.
    pub fn prepare_profile(&mut self, profile: &MixerProfile) -> Result<(), LinuxAudioError> {
        if self.cleanup.blocked() {
            return Err(LinuxAudioError::TeardownFailed);
        }
        if self.prepared_profile.is_some() {
            return Err(attempt_error("profile", "another update is prepared"));
        }
        profile.validate().map_err(|e| attempt_error("profile", e))?;
        let layout = self.layout.updated(profile);
        let control = self
            .control
            .as_mut()
            .ok_or_else(|| attempt_error("profile", "bridge control is absent"))?;
        let dsp = layout.controls(profile);
        let deadline = Instant::now() + CONTROL_HANDOFF_TIMEOUT;
        let controls = loop {
            match control.try_prepare_controls(&dsp, profile.outputs, |slot| {
                self.layout.source(slot) != layout.source(slot)
            }) {
                Ok(prepared) => break prepared,
                Err(BridgeControlError::Stage(librewave_engine::StageError::Full))
                    if control.state() == BridgeState::Active && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(attempt_error("profile", error)),
            }
        };
        let input_edit = layout != self.layout;
        if input_edit {
            let plans = profile_plans(profile)?;
            self.graph
                .as_mut()
                .ok_or_else(|| attempt_error("profile", "graph is absent"))?
                .prepare_inputs(&plans, &layout)
                .map_err(|e| attempt_error("prepare inputs", e))?;
        }
        self.prepared_profile =
            Some(PreparedProfile { profile: profile.clone(), layout, controls, input_edit });
        Ok(())
    }

    /// # Errors
    /// Returns an error if the graph cannot confirm resource cleanup.
    pub fn cancel_profile(&mut self) -> Result<(), LinuxAudioError> {
        if self.prepared_profile.take().is_some_and(|pending| pending.input_edit) {
            self.graph
                .as_mut()
                .ok_or_else(|| attempt_error("profile", "graph is absent"))?
                .cancel_inputs()
                .map_err(|e| attempt_error("cancel inputs", e))?;
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error if the graph cannot publish an input or acknowledge the edit.
    pub fn commit_profile(&mut self) -> Result<(), LinuxAudioError> {
        let pending = self
            .prepared_profile
            .take()
            .ok_or_else(|| attempt_error("profile", "no prepared update"))?;
        if pending.input_edit {
            self.graph
                .as_mut()
                .ok_or_else(|| attempt_error("profile", "graph is absent"))?
                .commit_inputs(|| pending.controls.commit())
                .map_err(|e| attempt_error("commit inputs", e))?;
            let _ = self.meters.as_mut().and_then(MeterReader::try_take);
        } else {
            pending.controls.commit();
        }
        self.layout = pending.layout;
        self.replace_profile(pending.profile)
    }

    fn stop_graph(&mut self) -> Result<(), LinuxAudioError> {
        let Some(graph) = self.graph.as_mut() else {
            return Ok(());
        };
        if matches!(self.cleanup, AttemptCleanup::Retain | AttemptCleanup::DrainThenRelease) {
            if let Err(error) = graph.park() {
                self.cleanup = AttemptCleanup::DrainThenRelease;
                return Err(attempt_error("park graph", error));
            }
            if self.cleanup == AttemptCleanup::Retain {
                return Ok(());
            }
            self.cleanup = AttemptCleanup::Release;
        }
        graph.teardown().map_err(|error| attempt_error("graph teardown", error))?;
        self.graph = None;
        Ok(())
    }

    fn replace_profile(&mut self, profile: MixerProfile) -> Result<(), LinuxAudioError> {
        if let Some(graph) = self.graph.as_mut() {
            for input in
                profile.sources.iter().filter(|s| s.role == librewave_core::SourceRole::Software)
            {
                let id = input.controls.source();
                if self.profile.source(id).is_some_and(|previous| previous.name != input.name) {
                    graph
                        .rename_input(id, input_description(&input.name))
                        .map_err(|error| attempt_error("rename input", error))?;
                }
            }
            if self.profile.assignments != profile.assignments {
                graph.assignments_changed(&profile.assignments);
            }
        }
        self.profile = profile;
        Ok(())
    }
}

fn input_description(name: &str) -> String {
    format!("LibreWave {name}")
}

pub(super) fn profile_plans(profile: &MixerProfile) -> Result<Vec<EndpointPlan>, LinuxAudioError> {
    let mut plans = endpoint_plans(&profile_endpoints(profile))?;
    for plan in &mut plans {
        if let EndpointId::Input { source } = plan.endpoint {
            let input = profile
                .source(source)
                .ok_or_else(|| attempt_error("input plan", "source is absent"))?;
            plan.node_description = input_description(&input.name);
        }
    }
    Ok(plans)
}

fn profile_endpoints(profile: &MixerProfile) -> Vec<EndpointId> {
    DELIBERATE_ENDPOINTS
        .iter()
        .copied()
        .chain(
            profile
                .sources
                .iter()
                .filter(|source| source.role == librewave_core::SourceRole::Software)
                .map(|source| EndpointId::Input { source: source.controls.source() }),
        )
        .collect()
}

impl AudioHost for ComposedAudioHost {
    type Error = LinuxAudioError;

    fn verify_physical_nodes_hidden(
        &mut self,
        candidate: &UsbDeviceCandidate,
        hidden_nodes: &[HiddenPhysicalNode],
    ) -> Result<(), Self::Error> {
        if hidden_nodes != HIDDEN_PHYSICAL_NODES.as_slice() {
            return Err(LinuxAudioError::InvalidHiddenPhysicalNodeContract);
        }
        self.pipewire.verify_physical_nodes_hidden(candidate)
    }

    fn start_capture(
        &mut self,
        admission: crate::audio_lifecycle::AudioAdmission<'_>,
    ) -> Result<CaptureConsumption, Self::Error> {
        if self.cleanup.blocked() {
            return Err(LinuxAudioError::TeardownFailed);
        }
        let candidate = admission.candidate();
        self.profile.validate().map_err(|error| attempt_error("profile", error))?;
        let parts = ClockBridgeParts::with_controls(
            self.policy.physical,
            &self.layout.controls(&self.profile),
            self.profile.outputs,
            &self.policy.bridge,
        )
        .map_err(|error| attempt_error("bridge construction", error))?;
        let selected = self.alsa.select(candidate)?;
        let pcm = self.alsa.open_capture(candidate, &selected)?;
        let ClockBridgeParts { capture_ingress, graph, playback, mut control, meters } = parts;
        control.warm_up_capture().map_err(|error| attempt_error("capture warmup", error))?;
        let worker = CaptureWorker::start(
            pcm,
            capture_ingress,
            self.policy.physical.parameters(PcmDirection::Capture),
            self.policy.worker,
        )
        .map_err(|error| attempt_error("capture start", error))?;
        self.selected = Some(selected);
        self.capture = Some(worker);
        self.pending_graph = Some(graph);
        self.pending_playback = Some(playback);
        self.control = Some(control);
        self.meters = Some(meters);
        Ok(CaptureConsumption::new())
    }

    fn observe_capture(
        &mut self,
        _candidate: &UsbDeviceCandidate,
        _capture: &CaptureConsumption,
    ) -> Result<CaptureObservation, Self::Error> {
        let deadline = Instant::now() + self.policy.startup_timeout;
        loop {
            let capture = self
                .capture
                .as_mut()
                .ok_or_else(|| attempt_error("capture observation", "worker is absent"))?;
            if let Some(progress) = capture.try_progress() {
                self.capture_frames = progress.report.application_end_frame;
                self.last_capture = Some(Instant::now());
            }
            if capture.is_finished() {
                return Err(attempt_error("capture observation", "worker stopped"));
            }
            let state = self
                .control
                .as_ref()
                .ok_or_else(|| attempt_error("capture observation", "bridge is absent"))?
                .state();
            if state == BridgeState::CaptureWarmup && self.capture_frames > 0 {
                return Ok(CaptureObservation {
                    active: true,
                    frames_consumed: self.capture_frames,
                });
            }
            if state == BridgeState::Faulted || Instant::now() >= deadline {
                return Err(attempt_error(
                    "capture observation",
                    format!("capture did not prime: {state:?}"),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn prepare_playback(&mut self, candidate: &UsbDeviceCandidate) -> Result<(), Self::Error> {
        if self.capture_frames == 0 {
            return Err(attempt_error("playback preparation", "capture was not confirmed"));
        }
        let selected = self
            .selected
            .as_ref()
            .ok_or_else(|| attempt_error("playback preparation", "card is absent"))?;
        let pcm = self.alsa.open_playback(candidate, selected)?;
        let egress = self
            .pending_playback
            .take()
            .ok_or_else(|| attempt_error("playback preparation", "bridge egress is absent"))?;
        self.parked_playback = Some(
            ParkedPlaybackWorker::new(
                pcm,
                egress,
                self.policy.physical.parameters(PcmDirection::Playback),
                self.policy.worker,
            )
            .map_err(|error| attempt_error("playback preparation", error))?,
        );
        Ok(())
    }

    fn publish_endpoints(
        &mut self,
        _candidate: &UsbDeviceCandidate,
        endpoints: &[EndpointId],
    ) -> Result<(), Self::Error> {
        let plans = profile_plans(&self.profile)?;
        if endpoints != DELIBERATE_ENDPOINTS {
            return Err(attempt_error("graph publication", "endpoint order or count is invalid"));
        }
        let graph = self
            .pending_graph
            .take()
            .ok_or_else(|| attempt_error("graph publication", "bridge processor is absent"))?;
        let (fault_reporter, fault_reader) = copy_slot();
        self.graph_fault_reader = Some(fault_reader);
        let processor = ClockBridgeGraphProcessor::new(self.policy.bridge.attempt_epoch(), graph)
            .report_faults(fault_reporter);
        if let Some(graph) = self.graph.as_mut() {
            graph
                .resume(processor.with_retained_endpoints())
                .map_err(|e| attempt_error("resume graph", e))?;
        } else {
            self.graph = Some(self.graph_factory.activate(
                &self.policy.remote_name,
                &plans,
                self.policy.quantum,
                processor,
                &self.layout,
            )?);
        }
        self.control
            .as_mut()
            .ok_or_else(|| attempt_error("capture priming", "control is absent"))?
            .start_capture()
            .map_err(|error| attempt_error("capture priming", error))?;
        self.wait_for_graph_state("monitor mix queue", |state| {
            state == BridgeState::PlaybackFilterDelay
        })?;
        let parked = self
            .parked_playback
            .take()
            .ok_or_else(|| attempt_error("playback activation", "parked worker is absent"))?;
        self.playback = Some(
            parked
                .activate_thread_after_monitor_mix_queued()
                .map_err(|error| attempt_error("playback activation", error))?,
        );
        self.wait_for_graph_state("bridge priming", |state| state == BridgeState::Primed)?;
        let deadline = Instant::now() + self.policy.startup_timeout;
        while self.capture.as_ref().is_none_or(|worker| worker.phase() != WorkerPhase::PrimedParked)
            || self
                .playback
                .as_ref()
                .is_none_or(|worker| worker.phase() != WorkerPhase::PrimedParked)
        {
            self.graph_step("worker parking", POLL_INTERVAL)?;
            if Instant::now() >= deadline {
                return Err(attempt_error("worker parking", "workers did not park"));
            }
        }
        let deadline = Instant::now() + self.policy.startup_timeout;
        loop {
            let result = self
                .control
                .as_mut()
                .ok_or_else(|| attempt_error("bridge activation", "control is absent"))?
                .activate();
            match result {
                Ok(()) => break,
                Err(BridgeError::ActivationNotQuiescent { .. }) if Instant::now() < deadline => {
                    self.graph_step("bridge activation", POLL_INTERVAL)?;
                }
                Err(error) => return Err(attempt_error("bridge activation", error)),
            }
        }
        let control = self
            .control
            .as_ref()
            .ok_or_else(|| attempt_error("bridge activation", "control is absent"))?;
        self.capture
            .as_ref()
            .ok_or_else(|| attempt_error("capture resume", "worker is absent"))?
            .resume_after_activation(control)
            .map_err(|error| attempt_error("capture resume", error))?;
        self.playback
            .as_ref()
            .ok_or_else(|| attempt_error("playback resume", "worker is absent"))?
            .resume_after_activation(control)
            .map_err(|error| attempt_error("playback resume", error))?;
        let now = Instant::now();
        self.last_capture = Some(now);
        self.last_playback = Some(now);
        self.last_graph = Some(now);
        self.graph_cycles = self
            .graph
            .as_ref()
            .ok_or_else(|| attempt_error("graph activation", "graph is absent"))?
            .diagnostics()
            .process_cycles;
        self.cleanup = AttemptCleanup::Release;
        Ok(())
    }

    fn restore_software_routing(
        &mut self,
        _candidate: &UsbDeviceCandidate,
    ) -> Result<(), Self::Error> {
        if self.control.as_ref().is_some_and(|control| control.state() == BridgeState::Active) {
            Ok(())
        } else {
            Err(attempt_error("routing restore", "bridge is not active"))
        }
    }

    fn teardown(&mut self) -> Result<(), Self::Error> {
        if self.cleanup == AttemptCleanup::Failed {
            return Err(LinuxAudioError::TeardownFailed);
        }
        if self.prepared_profile.take().is_some_and(|pending| pending.input_edit) {
            self.cleanup = AttemptCleanup::Release;
        }
        if let Some(control) = self.control.as_mut() {
            control.begin_teardown();
        }
        if let Some(worker) = self.capture.as_ref() {
            worker.request_stop();
        }
        if let Some(worker) = self.playback.as_ref() {
            worker.request_stop();
        }
        let graph_error = self.stop_graph().err();
        let mut first = None;
        if let Some(worker) = self.playback.take() {
            match worker.park_and_join() {
                Ok(result) => {
                    if let Err(error) = released(result.drop_stream_result) {
                        first.get_or_insert(attempt_error("playback drop", format!("{error:?}")));
                    }
                }
                Err(error) => {
                    first.get_or_insert(attempt_error("playback join", format!("{error:?}")));
                }
            }
        }
        if let Some(worker) = self.parked_playback.take()
            && let Err(error) = released(worker.park_and_drop_stream().drop_stream_result)
        {
            first.get_or_insert(attempt_error("parked playback drop", format!("{error:?}")));
        }
        if let Some(worker) = self.capture.take() {
            match worker.park_and_join() {
                Ok(result) => {
                    if let Err(error) = released(result.drop_stream_result) {
                        first.get_or_insert(attempt_error("capture drop", format!("{error:?}")));
                    }
                }
                Err(error) => {
                    first.get_or_insert(attempt_error("capture join", format!("{error:?}")));
                }
            }
        }
        if self.cleanup != AttemptCleanup::DrainThenRelease
            && let Some(mut control) = self.control.take()
            && let Err(error) = control.finish_teardown()
        {
            first.get_or_insert(attempt_error("bridge teardown", error));
        }
        self.pending_graph = None;
        self.graph_fault_reader = None;
        self.pending_playback = None;
        self.selected = None;
        self.meters = None;
        self.capture_frames = 0;
        self.last_capture = None;
        self.last_playback = None;
        self.last_graph = None;
        self.graph_cycles = 0;
        if let Err(error) = self.pipewire.disconnect() {
            first.get_or_insert(error);
        }
        if first.is_some()
            || (graph_error.is_some() && self.cleanup != AttemptCleanup::DrainThenRelease)
        {
            self.cleanup = AttemptCleanup::Failed;
        }
        first.or(graph_error).map_or(Ok(()), Err)
    }
}

fn released(result: Result<(), PcmIoError>) -> Result<(), PcmIoError> {
    match result {
        Err(PcmIoError::Disconnected) => Ok(()),
        other => other,
    }
}

#[cfg(test)]
pub(in crate::audio_host) mod tests {
    use super::super::tests::candidate;
    use super::super::worker::{CapturePcm, PcmIoError, PcmStatusSnapshot, PcmWait, PlaybackPcm};
    use super::*;
    use ::alsa::pcm::State;
    use librewave_engine::{
        ClockFramePosition, ClockObservation, ClockRateEstimate, ClockRateEstimator,
        ClockRateEstimatorError, MonotonicNanoseconds,
    };
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<&'static str>>>;

    fn record(calls: &Calls, event: &'static str) {
        calls.lock().expect("call log").push(event);
    }

    struct FakePipeWire(Calls);

    fn admit(calls: &Calls) -> impl FnMut(&UsbDeviceCandidate) -> Result<(), LinuxAudioError> + '_ {
        |_| {
            record(calls, "read-only admission");
            Ok(())
        }
    }

    impl PipeWireFacade for FakePipeWire {
        fn verify_physical_nodes_hidden(
            &mut self,
            _candidate: &UsbDeviceCandidate,
        ) -> Result<(), LinuxAudioError> {
            record(&self.0, "verify hidden");
            Ok(())
        }
        fn disconnect(&mut self) -> Result<(), LinuxAudioError> {
            record(&self.0, "disconnect PipeWire");
            Ok(())
        }
        fn owns_connection(&self) -> bool {
            true
        }
    }

    #[derive(Clone, Copy)]
    enum CaptureMode {
        ImmediateFault,
        DropFault,
        PrimeThenWait,
        Nominal,
    }

    fn monotonic_nanoseconds() -> u64 {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `time` is a valid writable timespec for CLOCK_MONOTONIC.
        assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) }, 0);
        u64::try_from(time.tv_sec).expect("positive seconds") * 1_000_000_000
            + u64::try_from(time.tv_nsec).expect("positive nanoseconds")
    }

    struct FakeAlsa {
        calls: Calls,
        physical: Wave3PhysicalIoConfig,
        mode: CaptureMode,
    }

    impl AlsaFacade for FakeAlsa {
        fn select(
            &mut self,
            candidate: &UsbDeviceCandidate,
        ) -> Result<SelectedPcmCard, LinuxAudioError> {
            record(&self.calls, "select card");
            Ok(SelectedPcmCard {
                identity: candidate.identity,
                topology: candidate.topology.clone(),
                card_number: 7,
                card_id: "Wave3".to_owned(),
                capture_device: 0,
                playback_device: 0,
            })
        }
        fn open_capture(
            &mut self,
            _candidate: &UsbDeviceCandidate,
            _selected: &SelectedPcmCard,
        ) -> Result<Box<dyn CapturePcm>, LinuxAudioError> {
            record(&self.calls, "open capture");
            Ok(Box::new(FakeCapture {
                calls: Arc::clone(&self.calls),
                geometry: self.physical.parameters(PcmDirection::Capture),
                mode: self.mode,
                reads: 0,
                base_time: monotonic_nanoseconds(),
            }))
        }
        fn open_playback(
            &mut self,
            _candidate: &UsbDeviceCandidate,
            _selected: &SelectedPcmCard,
        ) -> Result<Box<dyn PlaybackPcm>, LinuxAudioError> {
            record(&self.calls, "open playback");
            Ok(Box::new(FakePlayback {
                calls: Arc::clone(&self.calls),
                geometry: self.physical.parameters(PcmDirection::Playback),
                mode: self.mode,
                status_count: 0,
                started: false,
                base_time: monotonic_nanoseconds(),
            }))
        }
    }

    struct FakeCapture {
        calls: Calls,
        geometry: super::super::pcm::PhysicalPcmParameters,
        mode: CaptureMode,
        reads: u32,
        base_time: u64,
    }

    impl CapturePcm for FakeCapture {
        fn start_pcm(&mut self) -> Result<(), PcmIoError> {
            record(&self.calls, "start capture");
            Ok(())
        }
        fn wait(&mut self, _timeout_millis: u32) -> Result<PcmWait, PcmIoError> {
            if matches!(self.mode, CaptureMode::ImmediateFault | CaptureMode::DropFault) {
                return Err(PcmIoError::Disconnected);
            }
            std::thread::sleep(if matches!(self.mode, CaptureMode::Nominal) {
                let next =
                    self.base_time + (u64::from(self.reads) + 1) * 1_024 * 1_000_000_000 / 48_000;
                Duration::from_nanos(next.saturating_sub(monotonic_nanoseconds()))
            } else {
                Duration::from_millis(1)
            });
            if self.reads < 8 || matches!(self.mode, CaptureMode::Nominal) {
                Ok(PcmWait::Ready)
            } else {
                Ok(PcmWait::TimedOut)
            }
        }
        fn read_frames(&mut self, bytes: &mut [u8]) -> Result<usize, PcmIoError> {
            bytes.fill(0);
            self.reads += 1;
            Ok(1_024)
        }
        fn status(&mut self) -> Result<PcmStatusSnapshot, PcmIoError> {
            let elapsed = self.base_time + u64::from(self.reads) * 1_024 * 1_000_000_000 / 48_000;
            Ok(PcmStatusSnapshot {
                timestamp_seconds: i64::try_from(elapsed / 1_000_000_000).expect("test seconds"),
                timestamp_nanoseconds: i64::try_from(elapsed % 1_000_000_000).expect("test nanos"),
                available_frames: 0,
                delay_frames: 0,
                state_raw: State::Running as i32,
                geometry: self.geometry,
            })
        }
        fn drop_stream(&mut self) -> Result<(), PcmIoError> {
            record(&self.calls, "drop capture");
            if matches!(self.mode, CaptureMode::DropFault) {
                return Err(PcmIoError::Failed { errno: libc::EIO });
            }
            if matches!(self.mode, CaptureMode::ImmediateFault) {
                return Err(PcmIoError::Disconnected);
            }
            Ok(())
        }
    }

    struct FakePlayback {
        calls: Calls,
        geometry: super::super::pcm::PhysicalPcmParameters,
        mode: CaptureMode,
        status_count: u64,
        started: bool,
        base_time: u64,
    }

    impl PlaybackPcm for FakePlayback {
        fn wait(&mut self, _timeout_millis: u32) -> Result<PcmWait, PcmIoError> {
            assert!(matches!(self.mode, CaptureMode::Nominal), "playback must not run");
            Ok(PcmWait::Ready)
        }
        fn write_frames(&mut self, bytes: &[u8]) -> Result<usize, PcmIoError> {
            assert!(matches!(self.mode, CaptureMode::Nominal), "playback must not write");
            Ok(bytes.len() / 6)
        }
        fn status(&mut self) -> Result<PcmStatusSnapshot, PcmIoError> {
            assert!(matches!(self.mode, CaptureMode::Nominal), "playback must not run");
            if self.status_count == 0 {
                self.base_time = monotonic_nanoseconds();
            }
            self.status_count += 1;
            let time = self.base_time + self.status_count * 256 * 1_000_000_000 / 48_000;
            std::thread::sleep(Duration::from_nanos(time.saturating_sub(monotonic_nanoseconds())));
            Ok(PcmStatusSnapshot {
                timestamp_seconds: i64::try_from(time / 1_000_000_000).expect("test seconds"),
                timestamp_nanoseconds: i64::try_from(time % 1_000_000_000).expect("test nanos"),
                available_frames: i64::from(self.geometry.buffer_frames),
                delay_frames: 0,
                state_raw: if self.started {
                    State::Running as i32
                } else {
                    State::Prepared as i32
                },
                geometry: self.geometry,
            })
        }
        fn start_pcm(&mut self) -> Result<(), PcmIoError> {
            assert!(matches!(self.mode, CaptureMode::Nominal), "playback must not start");
            self.started = true;
            record(&self.calls, "start playback");
            Ok(())
        }
        fn drop_stream(&mut self) -> Result<(), PcmIoError> {
            record(&self.calls, "drop playback");
            if matches!(self.mode, CaptureMode::PrimeThenWait) {
                return Err(PcmIoError::Disconnected);
            }
            Ok(())
        }
    }

    struct FailingGraph(Calls);

    impl GraphFactory for FailingGraph {
        fn activate(
            &mut self,
            _remote: &str,
            _plans: &[EndpointPlan],
            _quantum: NonZeroU32,
            _processor: ClockBridgeGraphProcessor,
            _layout: &InputLayout,
        ) -> Result<Box<GraphRuntime>, LinuxAudioError> {
            record(&self.0, "activate graph");
            Err(attempt_error("graph activation", "injected failure"))
        }
    }

    fn host(mode: CaptureMode, calls: &Calls) -> ComposedAudioHost {
        let policy =
            AudioAttemptPolicy::conservative(ClockAttemptEpoch::try_new(5).expect("epoch"))
                .expect("checked policy");
        let physical = policy.physical;
        ComposedAudioHost::with_adapters(
            policy,
            MixerProfile::default(),
            Box::new(FakePipeWire(Arc::clone(calls))),
            Box::new(FakeAlsa { calls: Arc::clone(calls), physical, mode }),
            Box::new(FailingGraph(Arc::clone(calls))),
        )
    }

    fn next_meters(host: &mut ComposedAudioHost) -> librewave_engine::BlockMeters {
        let deadline = Instant::now() + host.policy.progress_timeout;
        loop {
            host.poll().expect("live graph progress");
            if let Some(meters) = host.take_meters() {
                return meters;
            }
            assert!(Instant::now() < deadline, "no new processed block");
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn assert_published(host: &ComposedAudioHost, endpoints: &[EndpointId]) {
        assert_eq!(host.resource_state().published_endpoints, endpoints);
        host.graph.as_ref().expect("live graph").assert_published_nodes(endpoints);
    }

    fn rename_live_input(host: &mut ComposedAudioHost, profile: &MixerProfile) -> MixerProfile {
        let input = librewave_core::SourceId::new(3);
        let renamed = profile
            .renamed(input, librewave_core::InputName::try_new("Game voice").expect("name"))
            .expect("rename");
        let inspect = |host: &ComposedAudioHost, label: &str| {
            host.graph.as_ref().expect("graph").check_input_name("librewave.input.3", label)
        };
        let original = inspect(host, "LibreWave Private test");
        host.prepare_profile(&renamed).expect("stage rename");
        host.cancel_profile().expect("cancel rename");
        assert_eq!(inspect(host, "LibreWave Private test"), original);
        host.prepare_profile(&renamed).expect("stage again");
        host.commit_profile().expect("publish name");
        assert_eq!(inspect(host, "LibreWave Game voice"), original);
        assert!(next_meters(host).source(input).is_some());
        renamed
    }

    fn reuse_endpoints(
        host: &mut ComposedAudioHost,
        lifecycle: &mut crate::audio_lifecycle::AudioLifecycle,
        calls: &Calls,
        profile: &MixerProfile,
    ) {
        let ids = host.graph.as_ref().expect("graph").node_ids().expect("published nodes");
        for epoch in [24, 25] {
            assert!(host.retain_endpoints());
            lifecycle.teardown(host).expect("park");
            assert!(host.endpoints_live());
            assert_eq!(
                host.graph.as_ref().expect("parked").node_ids().expect("published nodes"),
                ids
            );
            host.prepare_retry(ClockAttemptEpoch::try_new(epoch).expect("epoch"), profile)
                .expect("retry");
            lifecycle.start(host, Some(&candidate()), &mut admit(calls)).expect("resume");
            host.poll().expect("progress");
            assert_eq!(
                host.graph.as_ref().expect("resumed").node_ids().expect("published nodes"),
                ids
            );
        }
    }

    fn retry_after_late_callback(
        host: &mut ComposedAudioHost,
        lifecycle: &mut crate::audio_lifecycle::AudioLifecycle,
        calls: &Calls,
    ) {
        use std::sync::atomic::Ordering;
        assert!(host.retain_endpoints());
        host.graph.as_ref().expect("graph").callback_counter().fetch_add(1, Ordering::SeqCst);
        let result = lifecycle.teardown(host);
        host.graph
            .as_ref()
            .expect("graph still owned")
            .callback_counter()
            .fetch_sub(1, Ordering::Release);
        assert!(matches!(
            result,
            Err(crate::audio_lifecycle::LifecycleError::Cleanup {
                teardown: LinuxAudioError::AudioAttempt { phase: "park graph", .. },
                ..
            })
        ));
        assert!(!host.retain_endpoints());
        assert!(!host.endpoints_live());
        assert_eq!(host.resource_state().capture, ResourceActivity::Closed);
        assert_eq!(host.resource_state().playback, ResourceActivity::Closed);
        assert!(matches!(
            lifecycle.start(host, Some(&candidate()), &mut admit(calls)),
            Err(crate::audio_lifecycle::LifecycleError::AlreadyActive)
        ));
        lifecycle.teardown(host).expect("finish after the last callback left");
        assert!(host.graph_fd().is_none());
        lifecycle.start(host, Some(&candidate()), &mut admit(calls)).expect("start after retry");
        assert_eq!(next_meters(host).sources().len(), 2);
        assert_published(host, DELIBERATE_ENDPOINTS);
    }

    pub(in crate::audio_host) fn private_composed_attempt(remote: &str) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut policy =
            AudioAttemptPolicy::conservative(ClockAttemptEpoch::try_new(23).expect("epoch"))
                .expect("checked policy");
        policy.remote_name = remote.to_owned();
        let physical = policy.physical;
        let mut host = ComposedAudioHost::with_adapters(
            policy,
            MixerProfile::default(),
            Box::new(FakePipeWire(Arc::clone(&calls))),
            Box::new(FakeAlsa { calls: Arc::clone(&calls), physical, mode: CaptureMode::Nominal }),
            Box::new(RealGraphFactory),
        );
        let mut lifecycle = crate::audio_lifecycle::AudioLifecycle::new();
        let result = lifecycle.start(&mut host, Some(&candidate()), &mut admit(&calls));
        assert!(result.is_ok(), "private composition startup failed: {result:?}");
        assert_eq!(lifecycle.state(), crate::audio_lifecycle::LifecycleState::Ready);
        let _ = host.take_meters();
        assert_eq!(next_meters(&mut host).sources().len(), 2);
        assert_published(&host, DELIBERATE_ENDPOINTS);
        assert!(calls.lock().expect("calls").contains(&"start playback"));
        let saved = host.profile.clone();
        let preview = saved
            .with_output(
                librewave_core::MixTarget::Monitor,
                librewave_core::MixRoute::new(false, librewave_core::FaderGain::UNITY),
            )
            .expect("monitor preview");
        for _ in 0..8 {
            host.prepare_profile(&preview).expect("preview");
            host.commit_profile().expect("publish preview");
            host.prepare_profile(&saved).expect("release before the next block");
            host.commit_profile().expect("restore monitor");
        }
        let next = host
            .profile
            .with_input(librewave_core::InputName::try_new("Private test").expect("name"))
            .expect("new input");
        host.prepare_profile(&next).expect("prepare input with running workers");
        host.cancel_profile().expect("cancel with running workers");
        host.prepare_profile(&next).expect("prepare again");
        host.commit_profile().expect("commit with running workers");
        let mut published = DELIBERATE_ENDPOINTS.to_vec();
        published.push(EndpointId::Input { source: librewave_core::SourceId::new(3) });
        assert_published(&host, &published);
        let meters = next_meters(&mut host);
        assert_eq!(meters.sources().len(), 3);
        assert!(meters.source(librewave_core::SourceId::new(3)).is_some());
        let next = rename_live_input(&mut host, &next);
        let removed = next.without_input(librewave_core::SourceId::new(3)).expect("remove");
        host.prepare_profile(&removed).expect("prepare remove");
        host.commit_profile().expect("commit remove");
        assert_published(&host, DELIBERATE_ENDPOINTS);
        let meters = next_meters(&mut host);
        assert_eq!(meters.sources().len(), 2);
        assert!(meters.source(librewave_core::SourceId::new(3)).is_none());
        assert_eq!(
            calls.lock().expect("calls").iter().filter(|call| **call == "start capture").count(),
            1
        );
        assert_eq!(
            calls.lock().expect("calls").iter().filter(|call| **call == "start playback").count(),
            1
        );

        host.prepare_profile(&next).expect("pending input at restart");
        lifecycle
            .recover_after_host_restart(&mut host, Some(&candidate()), &mut admit(&calls))
            .expect("rebuild composed attempt after host restart");
        assert!(host.commit_profile().is_err());
        assert_published(&host, DELIBERATE_ENDPOINTS);
        host.prepare_profile(&preview).expect("fresh control slot");
        host.cancel_profile().expect("cancel control update");
        let _ = host.take_meters();
        assert_eq!(next_meters(&mut host).sources().len(), 2);
        let recorded = calls.lock().expect("calls");
        assert_eq!(recorded.iter().filter(|call| **call == "start capture").count(), 2);
        assert_eq!(recorded.iter().filter(|call| **call == "start playback").count(), 2);
        drop(recorded);
        reuse_endpoints(&mut host, &mut lifecycle, &calls, &removed);
        retry_after_late_callback(&mut host, &mut lifecycle, &calls);
        host.prepare_profile(&preview).expect("pending control at disconnect");
        lifecycle.handle_device_disconnect(&mut host).expect("device removal teardown");
        assert!(host.commit_profile().is_err());
        assert_eq!(host.profile, removed);
        assert_eq!(
            host.resource_state().published_endpoints,
            [] as [librewave_core::EndpointId; 0]
        );
    }

    pub(in crate::audio_host) fn wave3_bridge(epoch: ClockAttemptEpoch) -> ClockBridgeParts {
        let policy = AudioAttemptPolicy::conservative(epoch).expect("policy");
        ClockBridgeParts::new(policy.physical, &MixerProfile::default(), policy.bridge)
            .expect("bridge policy fits physical geometry")
    }

    #[test]
    fn wave3_rate_policy_defers_short_capture_status_jitter_but_rejects_sustained_drift() {
        let epoch = ClockAttemptEpoch::try_new(7).expect("epoch");
        let bounds = RateMatchRatioBounds::try_new(2.0, 0.98, 1.02).expect("ratio bounds");
        let observation = |frames: u64, nanoseconds: u64| {
            ClockObservation::new(
                epoch,
                ClockFramePosition::new(frames),
                MonotonicNanoseconds::new(1_000_000_000 + nanoseconds),
            )
        };
        let origin = observation(0, 0);
        let capture_jitter = observation(1_056, 22_967_766);
        let graph_period = observation(1_024, 21_333_332);
        let short_delta = ClockDeltaBounds::try_new(1, 1_000_000_000, 1, 60_000_000_000)
            .expect("old short evidence span");
        let mut short = ClockRateEstimator::new(ClockRateEstimatorConfig::new(
            short_delta,
            short_delta,
            2_000_000_000,
            bounds,
        ));
        short.preview(origin, origin).expect("anchor").commit();
        assert!(matches!(
            short.preview(capture_jitter, graph_period),
            Err(ClockRateEstimatorError::RatioOutsideBounds { .. })
        ));

        let mut measured = ClockRateEstimator::new(
            wave3_capture_rate_estimator(bounds).expect("Wave:3 capture estimator policy"),
        );
        measured.preview(origin, origin).expect("anchor").commit();
        let step = measured.preview(capture_jitter, graph_period).expect("short status interval");
        assert_eq!(step.estimate(), ClockRateEstimate::Priming);
        step.commit();
        let step = measured
            .preview(observation(8_192, 170_666_667), observation(8_192, 170_666_667))
            .expect("running-clock evidence");
        assert_eq!(step.estimate(), ClockRateEstimate::Measured { ratio: 1.0, updated: true });

        step.commit();
        let delayed = measured
            .preview(
                observation(8192 + 9216, 170_666_667 + 203_007_957),
                observation(8192 + 9728, 170_666_667 + 202_666_654),
            )
            .expect("one delayed USB observation");
        assert_eq!(delayed.estimate(), ClockRateEstimate::Measured { ratio: 1.0, updated: false });
        delayed.commit();
        let recovered = measured
            .preview(observation(40960, 853_333_334), observation(40960, 853_333_334))
            .expect("caught up");
        assert_eq!(recovered.estimate(), ClockRateEstimate::Measured { ratio: 1.0, updated: true });
        recovered.commit();
        assert!(matches!(
            measured.preview(observation(73728, 1_570_000_000), observation(73728, 1_536_000_001)),
            Err(ClockRateEstimatorError::RatioOutsideBounds { .. })
        ));

        let mut sustained = ClockRateEstimator::new(
            wave3_capture_rate_estimator(bounds).expect("Wave:3 capture estimator policy"),
        );
        sustained.preview(origin, origin).expect("anchor").commit();
        assert!(matches!(
            sustained.preview(observation(8_192, 178_000_000), observation(8_192, 170_666_667)),
            Err(ClockRateEstimatorError::RatioOutsideBounds { .. })
        ));
    }

    #[test]
    fn capture_failure_rolls_back_before_playback_open() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut host = host(CaptureMode::ImmediateFault, &calls);
        let mut lifecycle = crate::audio_lifecycle::AudioLifecycle::new();
        assert!(lifecycle.start(&mut host, Some(&candidate()), &mut admit(&calls)).is_err());
        assert_eq!(
            *calls.lock().expect("calls"),
            [
                "verify hidden",
                "read-only admission",
                "select card",
                "open capture",
                "start capture",
                "drop capture",
                "disconnect PipeWire",
            ]
        );
        assert_eq!(
            host.resource_state().published_endpoints,
            [] as [librewave_core::EndpointId; 0]
        );
        assert_ne!(
            lifecycle.state(),
            crate::audio_lifecycle::LifecycleState::Degraded(
                crate::audio_lifecycle::DegradedState::TeardownFailed
            ),
            "a removed device's stream counts as released"
        );
    }

    #[test]
    fn a_failed_pcm_drop_remains_terminal_after_cleanup_retries() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut host = host(CaptureMode::DropFault, &calls);
        let mut lifecycle = crate::audio_lifecycle::AudioLifecycle::new();
        assert!(matches!(
            lifecycle.start(&mut host, Some(&candidate()), &mut admit(&calls)),
            Err(crate::audio_lifecycle::LifecycleError::Cleanup {
                teardown: LinuxAudioError::AudioAttempt { phase: "capture drop", .. },
                ..
            })
        ));
        assert_eq!(host.release_endpoints(), Err(LinuxAudioError::TeardownFailed));
        assert!(lifecycle.teardown(&mut host).is_err());
        assert_eq!(
            calls.lock().expect("calls").iter().filter(|&&call| call == "drop capture").count(),
            1
        );
    }

    #[test]
    fn admission_failure_keeps_its_category_and_stops_before_any_alsa_open() {
        for error in [
            librewave_core::AdmissionError::UnsupportedApi {
                api: librewave_core::ApiVersion::new(5, 2),
            },
            librewave_core::AdmissionError::PermissionDenied,
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let mut host = host(CaptureMode::Nominal, &calls);
            let mut lifecycle = crate::audio_lifecycle::AudioLifecycle::new();
            let mut rejected = |_: &UsbDeviceCandidate| {
                record(&calls, "read-only admission rejected");
                Err(LinuxAudioError::DeviceAdmission(error.clone()))
            };
            assert!(matches!(lifecycle.start(&mut host, Some(&candidate()), &mut rejected),
            Err(crate::audio_lifecycle::LifecycleError::Host { state: crate::audio_lifecycle::DegradedState::DeviceAdmissionFailed, source: LinuxAudioError::DeviceAdmission(observed) }) if observed == error));
            assert_eq!(
                *calls.lock().expect("calls"),
                ["verify hidden", "read-only admission rejected", "disconnect PipeWire",]
            );
        }
    }

    #[test]
    fn graph_failure_drops_prepared_playback_and_capture() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut host = host(CaptureMode::PrimeThenWait, &calls);
        let mut lifecycle = crate::audio_lifecycle::AudioLifecycle::new();
        assert!(lifecycle.start(&mut host, Some(&candidate()), &mut admit(&calls)).is_err());
        assert_eq!(
            *calls.lock().expect("calls"),
            [
                "verify hidden",
                "read-only admission",
                "select card",
                "open capture",
                "start capture",
                "open playback",
                "activate graph",
                "drop playback",
                "drop capture",
                "disconnect PipeWire",
            ]
        );
        assert_eq!(
            host.resource_state().published_endpoints,
            [] as [librewave_core::EndpointId; 0]
        );
        assert_ne!(
            lifecycle.state(),
            crate::audio_lifecycle::LifecycleState::Degraded(
                crate::audio_lifecycle::DegradedState::TeardownFailed
            ),
            "a removed device's playback stream counts as released"
        );
    }
}
