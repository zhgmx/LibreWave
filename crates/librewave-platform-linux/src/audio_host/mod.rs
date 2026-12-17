use self::alsa::SelectedPcmCard;
use self::pipewire::RealPipeWireFacade;
use self::worker::{CapturePcm, PlaybackPcm};
use crate::UsbDeviceCandidate;
use crate::audio_lifecycle::{
    AudioHost, CaptureConsumption, CaptureObservation, HIDDEN_PHYSICAL_NODES, HiddenPhysicalNode,
};
use librewave_core::{DELIBERATE_ENDPOINTS, EndpointFlow, EndpointId};
use std::fmt;

#[allow(
    dead_code,
    reason = "Stage 2 exercises these adapters under fakes; Stage 3 will compose them"
)]
mod alsa;
mod attempt;
mod clock_bridge;
#[allow(dead_code, reason = "the production graph does not yet own the clock bridge")]
mod graph_bridge;
mod input_layout;
mod pcm;
mod pipewire;
#[cfg_attr(not(test), allow(dead_code))]
mod pipewire_filter_ffi;
#[cfg_attr(not(test), allow(dead_code))]
mod pipewire_graph;
#[cfg_attr(not(test), allow(dead_code))]
mod worker;

pub use attempt::{AudioAttemptPolicy, ComposedAudioHost};
pub use clock_bridge::{
    BridgeBuildError, BridgeClockDomain, BridgeControlError, BridgeError, BridgeState,
    CaptureClockObservation, CaptureIngress, CapturePublishReport, CaptureReadBoundary,
    ClockBridgeConfig, ClockBridgeControl, ClockBridgeParts, DirectionBridgeConfig,
    GraphBoundaryDelivery, GraphClockObservation, GraphClockObservationError, GraphClockProcessor,
    GraphInput, GraphInputSignal, GraphOutputBuffers, GraphProcessReport, ObservationPublication,
    PlaybackBoundaryDelivery, PlaybackClockObservation, PlaybackEgress, PlaybackPeriodSubmitter,
    PlaybackProcessReport, PlaybackSubmissionProgress, PlaybackWriteError,
};
pub use pcm::{
    PACKED_S24_SAMPLE_BYTES, PackedS24Error, PcmBufferConfig, PcmConfigError, PcmDirection,
    WAVE3_CAPTURE_CHANNELS, WAVE3_PCM_RATE_HZ, WAVE3_PLAYBACK_CHANNELS, Wave3PhysicalIoConfig,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipeWireEndpointDirection {
    Input,
    Output,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EndpointPlan {
    pub endpoint: EndpointId,
    pub direction: PipeWireEndpointDirection,
    pub node_name: String,
    pub node_description: String,
    pub media_class: &'static str,
    pub node_virtual: bool,
}

/// # Errors
/// Returns an error for a duplicate endpoint or an endpoint outside
/// [`DELIBERATE_ENDPOINTS`].
pub fn endpoint_plans(endpoints: &[EndpointId]) -> Result<Vec<EndpointPlan>, LinuxAudioError> {
    let mut plans = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        if !DELIBERATE_ENDPOINTS.contains(endpoint)
            && !matches!(endpoint, EndpointId::Input { source } if source.get() >= 3)
        {
            return Err(LinuxAudioError::EndpointNotAllowed(*endpoint));
        }
        if plans.iter().any(|plan: &EndpointPlan| plan.endpoint == *endpoint) {
            return Err(LinuxAudioError::DuplicateEndpoint(*endpoint));
        }
        let direction = match endpoint.flow() {
            EndpointFlow::PublicSink => PipeWireEndpointDirection::Input,
            EndpointFlow::PublicSource => PipeWireEndpointDirection::Output,
        };
        let (node_name, node_description) = match endpoint {
            EndpointId::System => ("librewave.system".to_owned(), "LibreWave System".to_owned()),
            EndpointId::Microphone => {
                ("librewave.microphone".to_owned(), "LibreWave Microphone".to_owned())
            }
            EndpointId::MonitorMix => {
                ("librewave.monitor-mix".to_owned(), "LibreWave Monitor Mix".to_owned())
            }
            EndpointId::StreamMix => {
                ("librewave.stream-mix".to_owned(), "LibreWave Stream Mix".to_owned())
            }
            EndpointId::Input { source } => {
                (format!("librewave.input.{source}"), format!("LibreWave Input {source}"))
            }
        };
        plans.push(EndpointPlan {
            endpoint: *endpoint,
            direction,
            node_name,
            node_description,
            media_class: match endpoint.flow() {
                EndpointFlow::PublicSink => "Audio/Sink",
                EndpointFlow::PublicSource => "Audio/Source/Virtual",
            },
            node_virtual: true,
        });
    }
    Ok(plans)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceActivity {
    Closed,
    Starting,
    Active,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphNotReady {
    EndpointStreamTransportUnavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioResourceState {
    pub pipewire_connection_owned: bool,
    pub capture: ResourceActivity,
    pub playback: ResourceActivity,
    pub published_endpoints: Vec<EndpointId>,
    pub not_ready: Option<GraphNotReady>,
}

impl Default for AudioResourceState {
    fn default() -> Self {
        Self {
            pipewire_connection_owned: false,
            capture: ResourceActivity::Closed,
            playback: ResourceActivity::Closed,
            published_endpoints: Vec::new(),
            not_ready: None,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum LinuxAudioError {
    DeviceAdmission(librewave_core::AdmissionError),
    AmbiguousAlsaCard,
    MissingAlsaCardId,
    InvalidAlsaCardId,
    AlsaCardChanged,
    AmbiguousPcmDirection { direction: &'static str },
    Alsa(String),
    UnsupportedPcmFormat { direction: PcmDirection },
    PcmConfigurationAdjusted { direction: PcmDirection },
    PcmTimestampConfigurationAdjusted { direction: PcmDirection },
    PlaybackStartThresholdAdjusted,
    PipeWire(String),
    PipeWireQuantumChanged { previous: u32, requested: u32 },
    PhysicalNodeExposed,
    InvalidHiddenPhysicalNodeContract,
    EndpointNotAllowed(EndpointId),
    DuplicateEndpoint(EndpointId),
    EndpointStreamTransportUnavailable,
    TeardownFailed,
    AudioAttempt { phase: &'static str, reason: String },
}

impl fmt::Display for LinuxAudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceAdmission(error) => write!(formatter, "device admission failed: {error}"),
            Self::AmbiguousAlsaCard => {
                formatter.write_str("the admitted USB device does not identify one ALSA card")
            }
            Self::MissingAlsaCardId => {
                formatter.write_str("the admitted ALSA card has no stable identifier")
            }
            Self::InvalidAlsaCardId => {
                formatter.write_str("the admitted ALSA card identifier is invalid")
            }
            Self::AlsaCardChanged => {
                formatter.write_str("the admitted USB-to-ALSA correlation changed before open")
            }
            Self::AmbiguousPcmDirection { direction } => {
                write!(formatter, "the ALSA card does not have one {direction} PCM")
            }
            Self::Alsa(message) => write!(formatter, "ALSA failed: {message}"),
            Self::UnsupportedPcmFormat { direction } => {
                write!(formatter, "ALSA did not apply S24_3LE for {direction:?}")
            }
            Self::PcmConfigurationAdjusted { direction } => {
                write!(formatter, "ALSA adjusted the required {direction:?} PCM configuration")
            }
            Self::PcmTimestampConfigurationAdjusted { direction } => {
                write!(formatter, "ALSA adjusted the required {direction:?} timestamp mode")
            }
            Self::PlaybackStartThresholdAdjusted => {
                formatter.write_str("ALSA adjusted the playback start threshold")
            }
            Self::PipeWire(message) => write!(formatter, "PipeWire failed: {message}"),
            Self::PipeWireQuantumChanged { previous, requested } => write!(
                formatter,
                "PipeWire block size changed from {previous} to {requested} frames"
            ),
            Self::PhysicalNodeExposed => {
                formatter.write_str("PipeWire exposes the admitted physical Wave card")
            }
            Self::InvalidHiddenPhysicalNodeContract => {
                formatter.write_str("the physical-node ownership contract is invalid")
            }
            Self::EndpointNotAllowed(endpoint) => {
                write!(formatter, "endpoint {endpoint:?} is not in the product allowlist")
            }
            Self::DuplicateEndpoint(endpoint) => {
                write!(formatter, "endpoint {endpoint:?} appears more than once")
            }
            Self::EndpointStreamTransportUnavailable => {
                formatter.write_str("the endpoint stream transport is unavailable")
            }
            Self::TeardownFailed => formatter.write_str("one or more audio resources stayed open"),
            Self::AudioAttempt { phase, reason } => write!(formatter, "audio {phase}: {reason}"),
        }
    }
}

impl std::error::Error for LinuxAudioError {}

#[allow(dead_code, reason = "the production host refuses before ALSA until Stage 3 composition")]
trait AlsaFacade {
    fn select(
        &mut self,
        candidate: &UsbDeviceCandidate,
    ) -> Result<SelectedPcmCard, LinuxAudioError>;
    fn open_capture(
        &mut self,
        candidate: &UsbDeviceCandidate,
        selected: &SelectedPcmCard,
    ) -> Result<Box<dyn CapturePcm>, LinuxAudioError>;
    fn open_playback(
        &mut self,
        candidate: &UsbDeviceCandidate,
        selected: &SelectedPcmCard,
    ) -> Result<Box<dyn PlaybackPcm>, LinuxAudioError>;
}

trait PipeWireFacade {
    fn verify_physical_nodes_hidden(
        &mut self,
        candidate: &UsbDeviceCandidate,
    ) -> Result<(), LinuxAudioError>;
    fn disconnect(&mut self) -> Result<(), LinuxAudioError>;
    fn owns_connection(&self) -> bool;
}

pub struct LinuxAudioHost {
    pipewire: Box<dyn PipeWireFacade>,
    not_ready: Option<GraphNotReady>,
}

impl fmt::Debug for LinuxAudioHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LinuxAudioHost")
            .field("not_ready", &self.not_ready)
            .finish_non_exhaustive()
    }
}

impl LinuxAudioHost {
    #[must_use]
    pub fn new() -> Self {
        Self::with_facade(Box::new(RealPipeWireFacade::default()))
    }

    fn with_facade(pipewire: Box<dyn PipeWireFacade>) -> Self {
        Self { pipewire, not_ready: None }
    }

    #[must_use]
    pub fn resource_state(&self) -> AudioResourceState {
        AudioResourceState {
            pipewire_connection_owned: self.pipewire.owns_connection(),
            capture: ResourceActivity::Closed,
            playback: ResourceActivity::Closed,
            published_endpoints: Vec::new(),
            not_ready: self.not_ready,
        }
    }
}

impl AudioHost for LinuxAudioHost {
    type Error = LinuxAudioError;

    fn verify_physical_nodes_hidden(
        &mut self,
        candidate: &UsbDeviceCandidate,
        hidden_nodes: &[HiddenPhysicalNode],
    ) -> Result<(), Self::Error> {
        if hidden_nodes != HIDDEN_PHYSICAL_NODES.as_slice() {
            return Err(LinuxAudioError::InvalidHiddenPhysicalNodeContract);
        }
        self.not_ready = None;
        self.pipewire.verify_physical_nodes_hidden(candidate)
    }

    fn start_capture(
        &mut self,
        _admission: crate::audio_lifecycle::AudioAdmission<'_>,
    ) -> Result<CaptureConsumption, Self::Error> {
        self.not_ready = Some(GraphNotReady::EndpointStreamTransportUnavailable);
        Err(LinuxAudioError::EndpointStreamTransportUnavailable)
    }

    fn observe_capture(
        &mut self,
        _candidate: &UsbDeviceCandidate,
        _capture: &CaptureConsumption,
    ) -> Result<CaptureObservation, Self::Error> {
        Err(LinuxAudioError::EndpointStreamTransportUnavailable)
    }

    fn prepare_playback(&mut self, _candidate: &UsbDeviceCandidate) -> Result<(), Self::Error> {
        Err(LinuxAudioError::EndpointStreamTransportUnavailable)
    }

    fn publish_endpoints(
        &mut self,
        _candidate: &UsbDeviceCandidate,
        endpoints: &[EndpointId],
    ) -> Result<(), Self::Error> {
        endpoint_plans(endpoints)?;
        self.not_ready = Some(GraphNotReady::EndpointStreamTransportUnavailable);
        Err(LinuxAudioError::EndpointStreamTransportUnavailable)
    }

    fn restore_software_routing(
        &mut self,
        _candidate: &UsbDeviceCandidate,
    ) -> Result<(), Self::Error> {
        Err(LinuxAudioError::EndpointStreamTransportUnavailable)
    }

    fn teardown(&mut self) -> Result<(), Self::Error> {
        self.pipewire.disconnect().map_err(|_| LinuxAudioError::TeardownFailed)
    }
}

impl Default for LinuxAudioHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LinuxAudioHost {
    fn drop(&mut self) {
        let _ = self.teardown();
    }
}
