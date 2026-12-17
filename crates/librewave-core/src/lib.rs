use serde::{Deserialize, Serialize};
use std::fmt;

mod device_generation;
mod input_name;
pub use input_name::{InputName, InputNameError};
mod applications;
mod meters;
pub use applications::*;
mod mixer;
pub use device_generation::{DeviceGeneration, DeviceGenerationError};
pub use meters::{MAX_MIXER_SOURCES, MeterFrame, MeterSnapshot, SourceLevels, StereoLevels};

pub use mixer::{
    DefaultInput, FaderGain, FaderGainError, MAX_ASSIGNMENTS, MICROPHONE_SOURCE_ID,
    MeterAvailability, MixRoute, MixTarget, MixerGeneration, MixerInactiveReason, MixerProfile,
    MixerProfileError, MixerRuntimeState, MixerSnapshot, MixerSourceSnapshot, OutputControls,
    SYSTEM_SOURCE_ID, SourceControls, SourceId, SourceRole,
};

pub use librewave_protocol::ApiVersion;
pub use librewave_protocol::DeviceModel;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum EndpointId {
    System,
    Microphone,
    MonitorMix,
    StreamMix,
    Input { source: SourceId },
}

impl EndpointId {
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Microphone => "Microphone",
            Self::MonitorMix => "Monitor mix",
            Self::StreamMix => "Stream mix",
            Self::Input { .. } => "Software input",
        }
    }

    #[must_use]
    pub const fn flow(self) -> EndpointFlow {
        match self {
            Self::System | Self::Input { .. } => EndpointFlow::PublicSink,
            Self::Microphone | Self::MonitorMix | Self::StreamMix => EndpointFlow::PublicSource,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum EndpointFlow {
    PublicSink,
    PublicSource,
}

pub const DELIBERATE_ENDPOINTS: &[EndpointId] =
    &[EndpointId::System, EndpointId::Microphone, EndpointId::MonitorMix, EndpointId::StreamMix];

pub const MIXER_OUTPUT_ENDPOINTS: &[EndpointId] =
    &[EndpointId::Microphone, EndpointId::MonitorMix, EndpointId::StreamMix];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Origin {
    Client,
    Device,
    OperatingSystem,
    Recovery,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DeviceId(pub u32);

impl fmt::Display for DeviceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DeviceConnection {
    Connected,
    Disconnected,
}

impl fmt::Display for DeviceConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected => formatter.write_str("connected"),
            Self::Disconnected => formatter.write_str("disconnected"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum DeviceAdmissionSnapshot {
    NotInspected,
    Admitted {
        api: ApiVersion,
        generation: DeviceGeneration,
        write_access: DeviceWriteAccess,
        config: Option<Wave3ConfigSnapshot>,
    },
    Failed {
        error: AdmissionError,
    },
}

impl DeviceAdmissionSnapshot {
    #[must_use]
    pub const fn not_inspected() -> Self {
        Self::NotInspected
    }

    #[must_use]
    pub const fn control_access(&self) -> ControlAccessState {
        match self {
            Self::NotInspected => ControlAccessState::NotInspected,
            Self::Admitted { write_access: DeviceWriteAccess::Ready, .. } => {
                ControlAccessState::Writable
            }
            Self::Admitted {
                write_access:
                    DeviceWriteAccess::Locked { reason: DeviceWriteLockReason::NoOwnedConnection },
                ..
            } => ControlAccessState::ReadOnly,
            Self::Admitted { write_access: DeviceWriteAccess::Locked { .. }, .. } => {
                ControlAccessState::WriteLocked
            }
            Self::Failed { error } => match error {
                AdmissionError::PermissionDenied => ControlAccessState::PermissionDenied,
                AdmissionError::UnsupportedApi { .. } | AdmissionError::MalformedResponse => {
                    ControlAccessState::ReadOnly
                }
                AdmissionError::Disconnected
                | AdmissionError::DescriptorMismatch
                | AdmissionError::InterfaceBusy
                | AdmissionError::TimedOut
                | AdmissionError::Transport => ControlAccessState::Unavailable,
            },
        }
    }

    #[must_use]
    pub const fn generation(&self) -> Option<DeviceGeneration> {
        match self {
            Self::Admitted { generation, .. } => Some(*generation),
            Self::NotInspected | Self::Failed { .. } => None,
        }
    }

    #[must_use]
    pub const fn admitted_api(&self) -> Option<ApiVersion> {
        match self {
            Self::Admitted { api, .. } => Some(*api),
            Self::NotInspected | Self::Failed { .. } => None,
        }
    }

    #[must_use]
    pub const fn config(&self) -> Option<&Wave3ConfigSnapshot> {
        match self {
            Self::Admitted { config, .. } => config.as_ref(),
            Self::NotInspected | Self::Failed { .. } => None,
        }
    }

    #[must_use]
    pub const fn error(&self) -> Option<&AdmissionError> {
        match self {
            Self::Failed { error } => Some(error),
            Self::NotInspected | Self::Admitted { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ControlAccessState {
    NotInspected,
    ReadOnly,
    Writable,
    WriteLocked,
    PermissionDenied,
    Unavailable,
}

impl fmt::Display for ControlAccessState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotInspected => "not inspected",
            Self::ReadOnly => "read-only",
            Self::Writable => "writable",
            Self::WriteLocked => "write locked",
            Self::PermissionDenied => "permission denied",
            Self::Unavailable => "unavailable",
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum DeviceWriteAccess {
    Ready,
    Locked { reason: DeviceWriteLockReason },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DeviceWriteLockReason {
    NoOwnedConnection,
    PersistenceAmbiguous,
    RestoreFailed,
    RestorationUnverified,
}

impl fmt::Display for DeviceWriteLockReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoOwnedConnection => "the daemon does not own an active connection",
            Self::PersistenceAmbiguous => "desired-state intent or durability is unresolved",
            Self::RestoreFailed => "desired state could not be restored",
            Self::RestorationUnverified => "transaction restoration could not be verified",
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct Wave3ConfigSnapshot {
    pub input_gain: FixedPointValue,
    pub input_mute: bool,
    pub clipguard_enable: bool,
    pub lowcut_enable: bool,
    pub headphone_volume: FixedPointValue,
    pub headphone_mute: bool,
    pub direct_monitor: FixedPointValue,
    pub volume_select: VolumeSelection,
    pub all_leds_off: bool,
    pub leds_flip: bool,
    pub gain_lock: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FixedPointValue {
    pub raw: i32,
    pub fractional_bits: u8,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum Wave3Control {
    InputGain(FixedPointValue),
    MicrophoneMute(bool),
    Clipguard(bool),
    LowCut(bool),
    HeadphoneLevel(FixedPointValue),
    HeadphoneMute(bool),
    MonitorMix(FixedPointValue),
    KnobTarget(VolumeSelection),
    AllLedsOff(bool),
    LedsFlip(bool),
    GainLock(bool),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum VolumeSelection {
    Microphone,
    Headphone,
    Mix,
}

impl fmt::Display for VolumeSelection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Microphone => "microphone",
            Self::Headphone => "headphone",
            Self::Mix => "mix",
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum AdmissionError {
    PermissionDenied,
    UnsupportedApi { api: ApiVersion },
    Disconnected,
    DescriptorMismatch,
    MalformedResponse,
    InterfaceBusy,
    TimedOut,
    Transport,
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied => formatter.write_str("permission denied"),
            Self::UnsupportedApi { api } => write!(formatter, "unsupported API version {api}"),
            Self::Disconnected => formatter.write_str("device disconnected"),
            Self::DescriptorMismatch => formatter.write_str("USB descriptor mismatch"),
            Self::MalformedResponse => formatter.write_str("malformed device response"),
            Self::InterfaceBusy => formatter.write_str("USB control interface is busy"),
            Self::TimedOut => formatter.write_str("device response timed out"),
            Self::Transport => formatter.write_str("USB transport error"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AudioCardSnapshot {
    pub number: u32,
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSnapshot {
    pub id: DeviceId,
    pub model: DeviceModel,
    pub connection: DeviceConnection,
    pub audio_cards: Vec<AudioCardSnapshot>,
    pub admission: DeviceAdmissionSnapshot,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ServiceState {
    Available,
    Unavailable { reason: ServiceFailureReason },
}

impl ServiceState {
    #[must_use]
    pub const fn status_word(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable { .. } => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ServiceFailureReason {
    NotProbed,
    NotInstalled,
    PermissionDenied,
    NotRunning,
    ProbeFailed,
}

impl fmt::Display for ServiceFailureReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NotProbed => "not probed",
            Self::NotInstalled => "not installed",
            Self::PermissionDenied => "permission denied",
            Self::NotRunning => "not running",
            Self::ProbeFailed => "probe failed",
        };
        formatter.write_str(text)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AudioSnapshot {
    pub pipewire: ServiceState,
    pub wireplumber: ServiceState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub generation: u64,
    pub devices: Vec<DeviceSnapshot>,
    pub audio: AudioSnapshot,
    pub mixer: MixerSnapshot,
}

impl Snapshot {
    #[must_use]
    pub fn empty() -> Self {
        Self {
            generation: 0,
            devices: Vec::new(),
            audio: AudioSnapshot {
                pipewire: ServiceState::Unavailable { reason: ServiceFailureReason::NotRunning },
                wireplumber: ServiceState::Unavailable { reason: ServiceFailureReason::NotRunning },
            },
            mixer: MixerSnapshot::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum Command {
    Refresh,
    GetStatus,
    ListDevices,
    InspectDevice {
        id: DeviceId,
    },
    SetWave3Control {
        id: DeviceId,
        expected_generation: DeviceGeneration,
        control: Wave3Control,
    },
    GetMixer,
    GetMeters,
    GetApplications,
    RouteApplication {
        expected_generation: ApplicationGeneration,
        application: ApplicationId,
        source: SourceId,
    },
    AddMixerInput {
        expected_generation: MixerGeneration,
        name: InputName,
    },
    RemoveMixerInput {
        expected_generation: MixerGeneration,
        source: SourceId,
    },
    RenameMixerInput {
        expected_generation: MixerGeneration,
        source: SourceId,
        name: InputName,
    },
    MoveMixerInput {
        expected_generation: MixerGeneration,
        source: SourceId,
        position: u16,
    },
    ResetMixer {
        expected_generation: MixerGeneration,
    },
    SetApplicationAssignment {
        expected_generation: MixerGeneration,
        application: ApplicationId,
        source: Option<SourceId>,
    },
    StartAudio,
    StopAudio,
    CheckAudioAccess,
    GetDesktopDefaults,
    GetAudioEndpoints,
    CaptureDesktopDefaults,
    SelectDesktopDefaults,
    RestoreDesktopDefaults,
    CompleteDesktopRestore,
    SetMixerRoute {
        expected_generation: MixerGeneration,
        source: SourceId,
        target: MixTarget,
        route: MixRoute,
    },
    SetMixerLowLatency {
        expected_generation: MixerGeneration,
        source: SourceId,
        enabled: bool,
    },
    SetMixerFaders {
        expected_generation: MixerGeneration,
        source: SourceId,
        monitor: FaderGain,
        stream: FaderGain,
    },
    SetMixerOutput {
        expected_generation: MixerGeneration,
        target: MixTarget,
        route: MixRoute,
    },
    PreviewMixer {
        expected_generation: MixerGeneration,
        level: MixerLevel,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum MixerLevel {
    Route { source: SourceId, target: MixTarget, fader: FaderGain },
    Faders { source: SourceId, monitor: FaderGain, stream: FaderGain },
    Output { target: MixTarget, fader: FaderGain },
}

impl MixerLevel {
    /// # Errors
    /// Returns an error for an absent input or an exhausted generation.
    pub fn apply(self, profile: &MixerProfile) -> Result<MixerProfile, MixerProfileError> {
        match self {
            Self::Route { source, target, fader } => {
                let route = profile
                    .source(source)
                    .ok_or(MixerProfileError::UnknownSource(source))?
                    .controls
                    .route(target);
                profile.with_route(source, target, MixRoute::new(route.enabled(), fader))
            }
            Self::Faders { source, monitor, stream } => {
                profile.with_faders(source, monitor, stream)
            }
            Self::Output { target, fader } => {
                let route = profile.outputs.route(target);
                profile.with_output(target, MixRoute::new(route.enabled(), fader))
            }
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopDefaults {
    pub configured_sink: Option<String>,
    pub configured_source: Option<String>,
    pub effective_sink: Option<String>,
    pub effective_source: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Event {
    SnapshotUpdated { origin: Origin, snapshot: Snapshot },
}

#[derive(Clone, Debug)]
pub struct State {
    snapshot: Snapshot,
}

impl Default for State {
    fn default() -> Self {
        Self { snapshot: Snapshot::empty() }
    }
}

impl State {
    #[must_use]
    pub const fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    pub fn replace(&mut self, mut snapshot: Snapshot, origin: Origin) -> Option<Event> {
        if self.snapshot.devices == snapshot.devices
            && self.snapshot.audio == snapshot.audio
            && self.snapshot.mixer == snapshot.mixer
        {
            return None;
        }
        snapshot.generation = self.snapshot.generation;
        self.snapshot = snapshot;
        Some(self.snapshot_updated(origin))
    }

    fn snapshot_updated(&mut self, origin: Origin) -> Event {
        self.snapshot.generation = self.snapshot.generation.saturating_add(1);
        Event::SnapshotUpdated { origin, snapshot: self.snapshot.clone() }
    }

    /// # Errors
    /// Returns [`DeviceUpdateError::DeviceNotFound`] when the logical ID is absent.
    pub fn update_device_inspection(
        &mut self,
        id: DeviceId,
        connection: DeviceConnection,
        admission: DeviceAdmissionSnapshot,
        origin: Origin,
    ) -> Result<Option<Event>, DeviceUpdateError> {
        let device = self
            .snapshot
            .devices
            .iter_mut()
            .find(|device| device.id == id)
            .ok_or(DeviceUpdateError::DeviceNotFound { id })?;
        if device.connection == connection && device.admission == admission {
            return Ok(None);
        }
        device.connection = connection;
        device.admission = admission;
        Ok(Some(self.snapshot_updated(origin)))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceUpdateError {
    DeviceNotFound { id: DeviceId },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_replaces_complete_snapshots_and_advances_generation() {
        let mut state = State::default();
        let mut snapshot = Snapshot::empty();
        snapshot.devices.push(DeviceSnapshot {
            id: DeviceId(1),
            model: DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: vec![AudioCardSnapshot {
                number: 7,
                id: Some("Wave3".to_owned()),
                name: Some("Elgato Wave:3".to_owned()),
            }],
            admission: DeviceAdmissionSnapshot::not_inspected(),
        });

        let event = state.replace(snapshot, Origin::Recovery);
        assert_eq!(state.snapshot().generation, 1);
        assert_eq!(state.snapshot().devices.len(), 1);
        assert_eq!(
            event,
            Some(Event::SnapshotUpdated {
                origin: Origin::Recovery,
                snapshot: state.snapshot().clone(),
            })
        );
    }

    #[test]
    fn unchanged_state_does_not_advance_generation_or_emit_event() {
        let mut state = State::default();
        let snapshot = Snapshot::empty();
        assert_eq!(state.replace(snapshot.clone(), Origin::Recovery), None);
        assert_eq!(state.snapshot().generation, 0);
        assert_eq!(state.replace(snapshot, Origin::Client), None);
        assert_eq!(state.snapshot().generation, 0);
    }

    #[test]
    fn mixer_changes_advance_the_one_overall_snapshot_generation() {
        let mut state = State::default();
        let mut snapshot = state.snapshot().clone();
        snapshot.mixer.profile = snapshot
            .mixer
            .profile
            .with_route(SYSTEM_SOURCE_ID, MixTarget::Stream, MixRoute::new(false, FaderGain::UNITY))
            .expect("known source");
        let event = state.replace(snapshot, Origin::Client);
        assert!(event.is_some());
        assert_eq!(state.snapshot().generation, 1);
        assert_eq!(state.snapshot().mixer.generation(), MixerGeneration(1));

        assert_eq!(state.replace(state.snapshot().clone(), Origin::Client), None);
        assert_eq!(state.snapshot().generation, 1);
    }

    #[test]
    fn admission_changes_advance_generation_without_removing_the_device() {
        let mut state = State::default();
        let mut snapshot = Snapshot::empty();
        snapshot.devices.push(DeviceSnapshot {
            id: DeviceId(1),
            model: DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::not_inspected(),
        });
        state.replace(snapshot, Origin::Recovery);

        let admission = DeviceAdmissionSnapshot::Failed { error: AdmissionError::Disconnected };
        assert!(
            state
                .update_device_inspection(
                    DeviceId(1),
                    DeviceConnection::Disconnected,
                    admission.clone(),
                    Origin::Client,
                )
                .expect("device exists")
                .is_some()
        );
        assert_eq!(state.snapshot().generation, 2);
        assert_eq!(state.snapshot().devices.len(), 1);
        assert_eq!(state.snapshot().devices[0].admission, admission);
        assert_eq!(
            state.snapshot().devices[0].admission.control_access(),
            ControlAccessState::Unavailable
        );
        assert!(
            state
                .update_device_inspection(
                    DeviceId(1),
                    DeviceConnection::Disconnected,
                    admission,
                    Origin::Client,
                )
                .expect("device exists")
                .is_none()
        );
        assert_eq!(state.snapshot().generation, 2);

        let denied = DeviceAdmissionSnapshot::Failed { error: AdmissionError::PermissionDenied };
        state
            .update_device_inspection(
                DeviceId(1),
                DeviceConnection::Connected,
                denied.clone(),
                Origin::Client,
            )
            .expect("device exists");
        assert_eq!(state.snapshot().devices[0].connection, DeviceConnection::Connected);
        assert_eq!(state.snapshot().devices[0].admission, denied);
        assert_eq!(
            state.snapshot().devices[0].admission.control_access(),
            ControlAccessState::PermissionDenied
        );
    }

    #[test]
    fn connection_changes_publish_one_snapshot_and_missing_devices_leave_it_intact() {
        let mut state = State::default();
        let mut expected = Snapshot::empty();
        expected.devices.push(DeviceSnapshot {
            id: DeviceId(7),
            model: DeviceModel::Wave3,
            connection: DeviceConnection::Connected,
            audio_cards: Vec::new(),
            admission: DeviceAdmissionSnapshot::NotInspected,
        });
        state.replace(expected.clone(), Origin::Recovery);
        let update = |state: &mut State, id| {
            state.update_device_inspection(
                id,
                DeviceConnection::Disconnected,
                DeviceAdmissionSnapshot::NotInspected,
                Origin::Device,
            )
        };
        expected.generation = 2;
        expected.devices[0].connection = DeviceConnection::Disconnected;
        assert_eq!(
            update(&mut state, DeviceId(7)),
            Ok(Some(Event::SnapshotUpdated { origin: Origin::Device, snapshot: expected.clone() }))
        );
        assert_eq!(update(&mut state, DeviceId(7)), Ok(None));
        assert_eq!(
            update(&mut state, DeviceId(8)),
            Err(DeviceUpdateError::DeviceNotFound { id: DeviceId(8) })
        );
        assert_eq!(state.snapshot(), &expected);
    }

    #[test]
    fn admission_serde_accepts_only_the_three_state_shape() {
        let old_shape = r#"{
            "control_access":"ReadOnly",
            "admitted_api":{"major":5,"minor":4},
            "config":null,
            "error":null
        }"#;
        assert!(serde_json::from_str::<DeviceAdmissionSnapshot>(old_shape).is_err());

        let unknown_state = r#"{"Paused":{}}"#;
        assert!(serde_json::from_str::<DeviceAdmissionSnapshot>(unknown_state).is_err());

        let unknown_api_field = r#"{
            "Admitted": {
                "api":{"major":5,"minor":4,"extra":true},
                "config":{
                    "input_gain":{"raw":0,"fractional_bits":8},
                    "input_mute":false,
                    "clipguard_enable":false,
                    "lowcut_enable":false,
                    "headphone_volume":{"raw":0,"fractional_bits":8},
                    "headphone_mute":false,
                    "direct_monitor":{"raw":0,"fractional_bits":8},
                    "volume_select":"Microphone",
                    "all_leds_off":false,
                    "leds_flip":false,
                    "gain_lock":false
                }
            }
        }"#;
        assert!(serde_json::from_str::<DeviceAdmissionSnapshot>(unknown_api_field).is_err());
    }
}
