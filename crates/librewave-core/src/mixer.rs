use serde::{Deserialize, Serialize};
use std::fmt;

const MIN_HALF_DECIBEL_STEPS: i16 = -120;
const MAX_HALF_DECIBEL_STEPS: i16 = 24;

pub const MICROPHONE_SOURCE_ID: SourceId = SourceId::new(1);
pub const SYSTEM_SOURCE_ID: SourceId = SourceId::new(2);

#[derive(Clone, Copy)]
struct ProductSource {
    id: SourceId,
    role: SourceRole,
    name: &'static str,
}

const PRODUCT_SOURCES: [ProductSource; 2] = [
    ProductSource { id: MICROPHONE_SOURCE_ID, role: SourceRole::Microphone, name: "Microphone" },
    ProductSource { id: SYSTEM_SOURCE_ID, role: SourceRole::System, name: "System" },
];

pub const MAX_ASSIGNMENTS: usize = 128;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DefaultInput {
    Music,
    Browser,
    VoiceChat,
    Game,
}

fn unique_apps(
    applications: &[(crate::ApplicationId, DefaultInput)],
) -> impl Iterator<Item = &(crate::ApplicationId, DefaultInput)> {
    let mut seen = std::collections::HashSet::new();
    applications.iter().filter(move |(application, _)| seen.insert(*application))
}

impl DefaultInput {
    pub const ALL: [Self; 4] = [Self::Music, Self::Browser, Self::VoiceChat, Self::Game];

    fn source(self, id: SourceId) -> MixerSourceSnapshot {
        let mut input = MixerSourceSnapshot::software(id, self.name());
        input.controls.low_latency = self == Self::Game;
        input
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Music => "Music",
            Self::Browser => "Browser",
            Self::VoiceChat => "Voice Chat",
            Self::Game => "Game",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct SourceId(u16);

impl SourceId {
    #[must_use]
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct FaderGain {
    half_decibel_steps: i16,
}

impl<'de> Deserialize<'de> for FaderGain {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct FaderGainWire {
            half_decibel_steps: i16,
        }

        let wire = FaderGainWire::deserialize(deserializer)?;
        Self::from_half_decibel_steps(wire.half_decibel_steps).map_err(serde::de::Error::custom)
    }
}

impl FaderGain {
    pub const MIN: Self = Self { half_decibel_steps: MIN_HALF_DECIBEL_STEPS };
    pub const UNITY: Self = Self { half_decibel_steps: 0 };
    pub const MAX: Self = Self { half_decibel_steps: MAX_HALF_DECIBEL_STEPS };

    /// # Errors
    /// Returns [`FaderGainError::OutOfRange`] outside -120 through +24 steps.
    pub fn from_half_decibel_steps(steps: i16) -> Result<Self, FaderGainError> {
        if !(MIN_HALF_DECIBEL_STEPS..=MAX_HALF_DECIBEL_STEPS).contains(&steps) {
            return Err(FaderGainError::OutOfRange);
        }
        Ok(Self { half_decibel_steps: steps })
    }

    /// # Errors
    /// Returns an error for `NaN`, infinity, a value outside -60.0 dB through
    /// +12.0 dB, or a value that is not an exact 0.5 dB step.
    #[allow(clippy::cast_possible_truncation)]
    pub fn from_decibels(decibels: f32) -> Result<Self, FaderGainError> {
        if !decibels.is_finite() {
            return Err(FaderGainError::NotFinite);
        }
        if decibels < Self::MIN.decibels() || decibels > Self::MAX.decibels() {
            return Err(FaderGainError::OutOfRange);
        }
        let steps = decibels * 2.0;
        if steps.fract() != 0.0 {
            return Err(FaderGainError::NotHalfDecibelStep);
        }
        Self::from_half_decibel_steps(steps as i16)
    }

    #[must_use]
    pub const fn half_decibel_steps(self) -> i16 {
        self.half_decibel_steps
    }

    #[must_use]
    pub fn decibels(self) -> f32 {
        f32::from(self.half_decibel_steps) * 0.5
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaderGainError {
    NotFinite,
    OutOfRange,
    NotHalfDecibelStep,
}

impl fmt::Display for FaderGainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotFinite => "fader gain must be finite",
            Self::OutOfRange => "fader gain must be between -60.0 dB and +12.0 dB",
            Self::NotHalfDecibelStep => "fader gain must use exact 0.5 dB steps",
        })
    }
}

impl std::error::Error for FaderGainError {}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MixRoute {
    enabled: bool,
    fader: FaderGain,
}

impl MixRoute {
    #[must_use]
    pub const fn new(enabled: bool, fader: FaderGain) -> Self {
        Self { enabled, fader }
    }

    #[must_use]
    pub const fn enabled(self) -> bool {
        self.enabled
    }

    #[must_use]
    pub const fn fader(self) -> FaderGain {
        self.fader
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceControls {
    source: SourceId,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    low_latency: bool,
    monitor: MixRoute,
    stream: MixRoute,
}

impl SourceControls {
    #[must_use]
    pub const fn new(source: SourceId, monitor: MixRoute, stream: MixRoute) -> Self {
        Self { source, monitor, stream, low_latency: false }
    }

    #[must_use]
    pub const fn source(self) -> SourceId {
        self.source
    }

    #[must_use]
    pub const fn low_latency(self) -> bool {
        self.low_latency
    }

    #[must_use]
    pub const fn for_slot(self, source: SourceId) -> Self {
        Self { source, ..self }
    }

    #[must_use]
    pub const fn monitor(self) -> MixRoute {
        self.monitor
    }

    #[must_use]
    pub const fn stream(self) -> MixRoute {
        self.stream
    }

    #[must_use]
    pub const fn route(self, target: MixTarget) -> MixRoute {
        match target {
            MixTarget::Monitor => self.monitor,
            MixTarget::Stream => self.stream,
        }
    }

    #[must_use]
    pub const fn with_route(self, target: MixTarget, route: MixRoute) -> Self {
        match target {
            MixTarget::Monitor => Self { monitor: route, ..self },
            MixTarget::Stream => Self { stream: route, ..self },
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct MixerGeneration(pub u64);

impl fmt::Display for MixerGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum MixTarget {
    Monitor,
    Stream,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OutputControls {
    monitor: MixRoute,
    stream: MixRoute,
}
impl Default for OutputControls {
    fn default() -> Self {
        let unity = MixRoute::new(true, FaderGain::UNITY);
        Self { monitor: unity, stream: unity }
    }
}
impl OutputControls {
    #[must_use]
    pub const fn route(self, target: MixTarget) -> MixRoute {
        match target {
            MixTarget::Monitor => self.monitor,
            MixTarget::Stream => self.stream,
        }
    }
    #[must_use]
    pub const fn with_route(self, target: MixTarget, route: MixRoute) -> Self {
        match target {
            MixTarget::Monitor => Self { monitor: route, ..self },
            MixTarget::Stream => Self { stream: route, ..self },
        }
    }
}

impl fmt::Display for MixTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Monitor => "monitor",
            Self::Stream => "stream",
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SourceRole {
    Microphone,
    System,
    Software,
}

impl fmt::Display for SourceRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Microphone => "microphone",
            Self::System => "system",
            Self::Software => "software",
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MixerSourceSnapshot {
    pub role: SourceRole,
    pub name: String,
    pub controls: SourceControls,
}

impl MixerSourceSnapshot {
    fn software(id: SourceId, name: &str) -> Self {
        let unity = MixRoute::new(true, FaderGain::UNITY);
        Self {
            role: SourceRole::Software,
            name: name.to_owned(),
            controls: SourceControls::new(id, unity, unity),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MixerProfile {
    pub generation: MixerGeneration,
    pub next_source_id: u16,
    pub assignments: Vec<crate::ApplicationAssignment>,
    pub microphone_source: SourceId,
    pub sources: Vec<MixerSourceSnapshot>,
    pub outputs: OutputControls,
}

impl<'de> Deserialize<'de> for MixerProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct MixerProfileWire {
            generation: MixerGeneration,
            next_source_id: u16,
            assignments: Vec<crate::ApplicationAssignment>,
            microphone_source: SourceId,
            sources: Vec<MixerSourceSnapshot>,
            outputs: OutputControls,
        }

        let wire = MixerProfileWire::deserialize(deserializer)?;
        let profile = Self {
            generation: wire.generation,
            next_source_id: wire.next_source_id,
            assignments: wire.assignments,
            microphone_source: wire.microphone_source,
            sources: wire.sources,
            outputs: wire.outputs,
        };
        profile.validate().map_err(serde::de::Error::custom)?;
        Ok(profile)
    }
}

impl Default for MixerProfile {
    fn default() -> Self {
        let unity = MixRoute::new(true, FaderGain::UNITY);
        Self {
            generation: MixerGeneration(0),
            next_source_id: 3,
            assignments: Vec::new(),
            microphone_source: MICROPHONE_SOURCE_ID,
            outputs: OutputControls::default(),
            sources: PRODUCT_SOURCES
                .iter()
                .map(|source| MixerSourceSnapshot {
                    role: source.role,
                    name: source.name.to_owned(),
                    controls: SourceControls::new(source.id, unity, unity),
                })
                .collect(),
        }
    }
}

impl MixerProfile {
    /// # Errors
    /// Returns an error for a missing source or exhausted generation.
    pub fn with_faders(
        &self,
        source: SourceId,
        monitor: FaderGain,
        stream: FaderGain,
    ) -> Result<Self, MixerProfileError> {
        let mut next = self.clone();
        let controls = &mut next
            .sources
            .iter_mut()
            .find(|s| s.controls.source() == source)
            .ok_or(MixerProfileError::UnknownSource(source))?
            .controls;
        controls.monitor.fader = monitor;
        controls.stream.fader = stream;
        next.advance_generation()?;
        Ok(next)
    }

    /// # Errors
    /// Returns an error for the microphone, a missing source or an exhausted generation.
    pub fn with_low_latency(
        &self,
        source: SourceId,
        enabled: bool,
    ) -> Result<Self, MixerProfileError> {
        if source == self.microphone_source {
            return Err(MixerProfileError::MicrophoneLatency);
        }
        let mut next = self.clone();
        let input = next
            .sources
            .iter_mut()
            .find(|s| s.controls.source() == source)
            .ok_or(MixerProfileError::UnknownSource(source))?;
        if input.controls.low_latency == enabled {
            return Ok(next);
        }
        input.controls.low_latency = enabled;
        next.advance_generation()?;
        Ok(next)
    }
    /// # Errors
    /// Returns an error for an exhausted generation.
    pub fn with_output(
        &self,
        target: MixTarget,
        route: MixRoute,
    ) -> Result<Self, MixerProfileError> {
        let mut next = self.clone();
        next.outputs = next.outputs.with_route(target, route);
        next.advance_generation()?;
        Ok(next)
    }
    /// # Errors
    /// Returns an error if any source identity, role, name, or microphone
    /// designation differs from the current schema.
    pub fn validate(&self) -> Result<(), MixerProfileError> {
        if self.microphone_source != MICROPHONE_SOURCE_ID {
            return Err(MixerProfileError::MicrophoneSource);
        }
        if !(PRODUCT_SOURCES.len()..=crate::MAX_MIXER_SOURCES).contains(&self.sources.len()) {
            return Err(MixerProfileError::SourceCount { actual: self.sources.len() });
        }
        for expected in PRODUCT_SOURCES {
            let source =
                self.source(expected.id).ok_or(MixerProfileError::UnknownSource(expected.id))?;
            if source.role != expected.role || source.name != expected.name {
                return Err(MixerProfileError::SourceIdentity { id: expected.id });
            }
        }
        if self.source(self.microphone_source).is_some_and(|mic| mic.controls.low_latency) {
            return Err(MixerProfileError::MicrophoneLatency);
        }
        if self.next_source_id < 3 {
            return Err(MixerProfileError::SourceIdExhausted);
        }
        for (index, source) in self.sources.iter().enumerate() {
            let id = source.controls.source();
            if id.get() == 0
                || id.get() >= self.next_source_id
                || self.sources[..index].iter().any(|prior| prior.controls.source() == id)
                || (id.get() >= 3
                    && (source.role != SourceRole::Software
                        || crate::InputName::try_new(&source.name).is_err()))
            {
                return Err(MixerProfileError::SourceIdentity { id });
            }
        }
        if self.assignments.len() > MAX_ASSIGNMENTS
            || self.assignments.iter().enumerate().any(|(index, rule)| {
                self.source(rule.source).is_none_or(|source| source.role == SourceRole::Microphone)
                    || self.assignments[..index]
                        .iter()
                        .any(|prior| prior.application == rule.application)
            })
        {
            return Err(MixerProfileError::InvalidAssignment);
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error when capacity or the profile generation is exhausted.
    pub fn with_input(&self, name: crate::InputName) -> Result<Self, MixerProfileError> {
        let mut next = self.clone();
        let id = next.allocate_input()?;
        next.sources.push(MixerSourceSnapshot::software(id, name.as_str()));
        next.advance_generation()?;
        Ok(next)
    }

    /// # Errors
    /// Returns an error if no input slots or source identities remain.
    pub fn available_input_id(&self) -> Result<SourceId, MixerProfileError> {
        if self.sources.len() >= crate::MAX_MIXER_SOURCES {
            return Err(MixerProfileError::SourceCount { actual: self.sources.len() + 1 });
        }
        if self.next_source_id == u16::MAX {
            return Err(MixerProfileError::SourceIdExhausted);
        }
        Ok(SourceId::new(self.next_source_id))
    }

    fn allocate_input(&mut self) -> Result<SourceId, MixerProfileError> {
        let id = self.available_input_id()?;
        self.next_source_id += 1;
        Ok(id)
    }

    /// # Errors
    /// Returns an error if more than one input has the preset name.
    pub fn preset_source(
        &self,
        preset: DefaultInput,
    ) -> Result<Option<SourceId>, MixerProfileError> {
        let mut matches = self.sources.iter().filter(|source| {
            source.role == SourceRole::Software && source.name.eq_ignore_ascii_case(preset.name())
        });
        let first = matches.next();
        if matches.next().is_some() {
            return Err(MixerProfileError::AmbiguousPreset(preset));
        }
        Ok(first.map(|source| source.controls.source()))
    }

    /// # Errors
    /// Returns an error for an ambiguous preset, a full mixer or exhausted identities.
    pub fn with_input_preset(
        &self,
        preset: DefaultInput,
        applications: &[(crate::ApplicationId, DefaultInput)],
        include_system: bool,
    ) -> Result<Self, MixerProfileError> {
        let mut next = self.clone();
        let source = if let Some(id) = self.preset_source(preset)? {
            id
        } else {
            let id = next.allocate_input()?;
            next.sources.push(preset.source(id));
            id
        };
        for &(application, input) in unique_apps(applications) {
            if input != preset {
                continue;
            }
            if let Some(rule) = next.assignments.iter_mut().find(|r| r.application == application) {
                if include_system && rule.source == SYSTEM_SOURCE_ID {
                    rule.source = source;
                }
            } else {
                if next.assignments.len() == MAX_ASSIGNMENTS {
                    return Err(MixerProfileError::AssignmentLimit);
                }
                next.assignments.push(crate::ApplicationAssignment { application, source });
            }
        }
        if next != *self {
            next.advance_generation()?;
        }
        Ok(next)
    }

    /// # Errors
    /// Returns an error for a built-in or absent input or exhausted generation.
    pub fn without_input(&self, id: SourceId) -> Result<Self, MixerProfileError> {
        if self.source(id).is_none_or(|source| source.role != SourceRole::Software) {
            return Err(MixerProfileError::UnknownSource(id));
        }
        let mut next = self.clone();
        next.sources.retain(|source| source.controls.source() != id);
        for rule in &mut next.assignments {
            if rule.source == id {
                rule.source = SYSTEM_SOURCE_ID;
            }
        }
        next.advance_generation()?;
        Ok(next)
    }

    #[must_use]
    pub fn first_run(applications: &[(crate::ApplicationId, DefaultInput)]) -> Self {
        Self::defaults(3, applications)
    }

    /// # Errors
    /// Returns an error when source identities or the generation are exhausted.
    pub fn reset(
        &self,
        applications: &[(crate::ApplicationId, DefaultInput)],
    ) -> Result<Self, MixerProfileError> {
        let count = u16::try_from(DefaultInput::ALL.len()).unwrap_or(u16::MAX);
        if self.next_source_id.checked_add(count).is_none() {
            return Err(MixerProfileError::SourceIdExhausted);
        }
        let mut next = Self::defaults(self.next_source_id, applications);
        next.generation = self.generation;
        next.advance_generation()?;
        Ok(next)
    }

    fn defaults(first_id: u16, applications: &[(crate::ApplicationId, DefaultInput)]) -> Self {
        let mut profile = Self::default();
        profile.sources[0].controls = profile.sources[0]
            .controls
            .with_route(MixTarget::Monitor, MixRoute::new(false, FaderGain::UNITY));
        let mut id = first_id;
        let mut inputs = Vec::new();
        for input in DefaultInput::ALL {
            let source = SourceId::new(id);
            id += 1;
            inputs.push((input, source));
            profile.sources.push(input.source(source));
        }
        profile.next_source_id = id;
        for (application, input) in unique_apps(applications).take(MAX_ASSIGNMENTS) {
            if let Some((_, source)) = inputs.iter().find(|(candidate, _)| candidate == input) {
                profile.assignments.push(crate::ApplicationAssignment {
                    application: *application,
                    source: *source,
                });
            }
        }
        profile
    }

    /// # Errors
    /// Returns an error for a missing software input or exhausted generation.
    pub fn renamed(&self, id: SourceId, name: crate::InputName) -> Result<Self, MixerProfileError> {
        let mut next = self.clone();
        let source = next
            .sources
            .iter_mut()
            .find(|s| s.controls.source() == id && s.role == SourceRole::Software)
            .ok_or(MixerProfileError::UnknownSource(id))?;
        name.as_str().clone_into(&mut source.name);
        next.advance_generation()?;
        Ok(next)
    }

    /// # Errors
    /// Returns an error for an invalid position, absent input, or exhausted generation.
    pub fn moved(&self, id: SourceId, position: usize) -> Result<Self, MixerProfileError> {
        if position >= self.sources.len() {
            return Err(MixerProfileError::InvalidOrder);
        }
        let mut next = self.clone();
        let index = next
            .sources
            .iter()
            .position(|s| s.controls.source() == id)
            .ok_or(MixerProfileError::UnknownSource(id))?;
        let source = next.sources.remove(index);
        next.sources.insert(position, source);
        next.advance_generation()?;
        Ok(next)
    }

    /// # Errors
    /// Returns an error for an invalid destination, full rule set, or exhausted generation.
    pub fn assigned(
        &self,
        application: crate::ApplicationId,
        source: Option<SourceId>,
    ) -> Result<Self, MixerProfileError> {
        if source.is_some_and(|id| self.source(id).is_none_or(|s| s.role == SourceRole::Microphone))
        {
            return Err(MixerProfileError::InvalidAssignment);
        }
        let mut next = self.clone();
        next.assignments.retain(|rule| rule.application != application);
        if let Some(source) = source {
            next.assignments.push(crate::ApplicationAssignment { application, source });
        }
        next.validate()?;
        next.advance_generation()?;
        Ok(next)
    }

    fn advance_generation(&mut self) -> Result<(), MixerProfileError> {
        self.generation = MixerGeneration(
            self.generation.0.checked_add(1).ok_or(MixerProfileError::GenerationExhausted)?,
        );
        Ok(())
    }

    #[must_use]
    pub fn source(&self, id: SourceId) -> Option<&MixerSourceSnapshot> {
        self.sources.iter().find(|source| source.controls.source() == id)
    }

    /// # Errors
    /// Returns [`MixerProfileError::UnknownSource`] when the source is absent,
    /// or [`MixerProfileError::GenerationExhausted`] at the generation limit.
    pub fn with_route(
        &self,
        source: SourceId,
        target: MixTarget,
        route: MixRoute,
    ) -> Result<Self, MixerProfileError> {
        let mut next = self.clone();
        let source_snapshot = next
            .sources
            .iter_mut()
            .find(|candidate| candidate.controls.source() == source)
            .ok_or(MixerProfileError::UnknownSource(source))?;
        source_snapshot.controls = source_snapshot.controls.with_route(target, route);
        next.advance_generation()?;
        Ok(next)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MixerProfileError {
    MicrophoneSource,
    MicrophoneLatency,
    SourceIdExhausted,
    InvalidOrder,
    InvalidAssignment,
    AmbiguousPreset(DefaultInput),
    AssignmentLimit,
    SourceCount { actual: usize },
    SourceIdentity { id: SourceId },
    UnknownSource(SourceId),
    GenerationExhausted,
}

impl fmt::Display for MixerProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceIdExhausted => formatter.write_str("input identity space is exhausted"),
            Self::InvalidOrder => formatter.write_str("input position is outside the layout"),
            Self::AmbiguousPreset(preset) => {
                write!(formatter, "Rename duplicate {} inputs before scanning.", preset.name())
            }
            Self::AssignmentLimit => {
                write!(
                    formatter,
                    "This scan exceeds {MAX_ASSIGNMENTS} assignments. Remove old rules or assign apps individually."
                )
            }
            Self::InvalidAssignment => {
                formatter.write_str("application assignment is invalid or exceeds the limit")
            }
            Self::MicrophoneLatency => {
                formatter.write_str("low latency is available only for software audio")
            }
            Self::MicrophoneSource => formatter.write_str("the microphone source must be source 1"),
            Self::SourceCount { actual } => {
                write!(
                    formatter,
                    "the current mixer profile requires {} to {} sources; received {actual}",
                    PRODUCT_SOURCES.len(),
                    crate::MAX_MIXER_SOURCES
                )
            }
            Self::SourceIdentity { id } => {
                write!(formatter, "mixer source {id} does not match the current stable identity")
            }
            Self::UnknownSource(id) => write!(formatter, "mixer source {id} is not configured"),
            Self::GenerationExhausted => formatter.write_str("mixer generation is exhausted"),
        }
    }
}

impl std::error::Error for MixerProfileError {}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum MixerInactiveReason {
    AudioHostEngineNotConnected,
    Starting,
    NoSingleDevice,
    HostServicesUnavailable,
    DeviceAccessDenied,
    DeviceAdmissionFailed,
    PhysicalNodesExposed,
    AudioAttemptFailed,
    CleanupPending,
}

impl fmt::Display for MixerInactiveReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AudioHostEngineNotConnected => {
                formatter.write_str("audio host and mixer engine are not connected")
            }
            Self::Starting => formatter.write_str("audio startup is pending"),
            Self::NoSingleDevice => formatter.write_str("connect exactly one supported device"),
            Self::HostServicesUnavailable => {
                formatter.write_str("PipeWire and WirePlumber must both be available")
            }
            Self::DeviceAccessDenied => formatter.write_str(
                "USB access denied; check the exact Wave:3 access rule with librewavectl doctor",
            ),
            Self::DeviceAdmissionFailed => formatter.write_str("device admission failed"),
            Self::PhysicalNodesExposed => formatter
                .write_str("the physical Wave card is still owned by the desktop audio service"),
            Self::AudioAttemptFailed => {
                formatter.write_str("audio startup or progress failed; recovery is pending")
            }
            Self::CleanupPending => {
                formatter.write_str("audio cleanup failed; ownership remains retained")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum MixerRuntimeState {
    Inactive { reason: MixerInactiveReason },
    Active,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum MeterAvailability {
    Unavailable { reason: MixerInactiveReason },
    Available,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MixerSnapshot {
    pub profile: MixerProfile,
    pub runtime: MixerRuntimeState,
    pub meters: MeterAvailability,
}

impl MixerSnapshot {
    #[must_use]
    pub const fn generation(&self) -> MixerGeneration {
        self.profile.generation
    }

    #[must_use]
    pub fn inactive(profile: MixerProfile) -> Self {
        Self::inactive_for(profile, MixerInactiveReason::AudioHostEngineNotConnected)
    }

    #[must_use]
    pub fn inactive_for(profile: MixerProfile, reason: MixerInactiveReason) -> Self {
        Self {
            profile,
            runtime: MixerRuntimeState::Inactive { reason },
            meters: MeterAvailability::Unavailable { reason },
        }
    }

    #[must_use]
    pub fn active(profile: MixerProfile) -> Self {
        Self { profile, runtime: MixerRuntimeState::Active, meters: MeterAvailability::Available }
    }
}

impl Default for MixerSnapshot {
    fn default() -> Self {
        Self::inactive(MixerProfile::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_runtime_exposes_the_meter_stream_without_inventing_values() {
        let snapshot = MixerSnapshot::active(MixerProfile::default());
        assert_eq!(snapshot.runtime, MixerRuntimeState::Active);
        assert_eq!(snapshot.meters, MeterAvailability::Available);
        let encoded = serde_json::to_value(&snapshot).expect("serialize active mixer");
        assert_eq!(encoded["runtime"], json!("Active"));
        assert_eq!(encoded["meters"], json!("Available"));
    }

    #[test]
    fn fader_serde_is_exact_checked_integer_state() {
        let fader = FaderGain::from_decibels(-59.5).expect("valid fader");
        assert_eq!(
            serde_json::to_value(fader).expect("serialize fader"),
            json!({"half_decibel_steps": -119})
        );
        assert_eq!(
            serde_json::from_value::<FaderGain>(json!({"half_decibel_steps": -119}))
                .expect("deserialize"),
            fader
        );
        assert!(serde_json::from_value::<FaderGain>(json!({"half_decibel_steps": -121})).is_err());
        assert!(serde_json::from_value::<FaderGain>(json!(-59.5)).is_err());
    }

    #[test]
    fn mixer_structures_reject_unknown_and_old_float_shapes() {
        let route = json!({
            "enabled": true,
            "fader": {"half_decibel_steps": 0},
            "old": true
        });
        assert!(serde_json::from_value::<MixRoute>(route).is_err());
        let old_route = json!({"enabled": true, "level_db": 0.0});
        assert!(serde_json::from_value::<MixRoute>(old_route).is_err());

        let mut profile = serde_json::to_value(MixerProfile::default()).expect("serialize profile");
        profile["unexpected"] = json!(true);
        assert!(serde_json::from_value::<MixerProfile>(profile).is_err());

        let mut swapped =
            serde_json::to_value(MixerProfile::default()).expect("serialize current profile");
        swapped["sources"].as_array_mut().expect("sources").swap(0, 1);
        assert!(serde_json::from_value::<MixerProfile>(swapped).is_ok());

        let mut wrong_name =
            serde_json::to_value(MixerProfile::default()).expect("serialize current profile");
        wrong_name["sources"][0]["name"] = json!("Wrong microphone");
        assert!(serde_json::from_value::<MixerProfile>(wrong_name).is_err());
    }

    #[test]
    fn default_profile_has_only_the_two_stable_unity_sources() {
        let profile = MixerProfile::default();
        profile.validate().expect("default profile");
        assert_eq!(profile.microphone_source, MICROPHONE_SOURCE_ID);
        assert_eq!(profile.sources.len(), 2);
        assert_eq!(profile.sources[0].controls.source(), MICROPHONE_SOURCE_ID);
        assert_eq!(profile.sources[1].controls.source(), SYSTEM_SOURCE_ID);
        for source in &profile.sources {
            assert_eq!(source.controls.monitor(), MixRoute::new(true, FaderGain::UNITY));
            assert_eq!(source.controls.stream(), MixRoute::new(true, FaderGain::UNITY));
        }
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;
    use crate::InputName;
    use serde_json::json;

    #[test]
    fn assignments_follow_identity_and_deleted_inputs_fall_back_to_system() {
        let profile = MixerProfile::first_run(&[]);
        let app = crate::ApplicationId::Desktop(
            InputName::try_new("example.player").expect("valid fixture"),
        );
        let source = SourceId::new(3);
        let assigned = profile.assigned(app, Some(source)).expect("valid fixture");
        let edited = assigned
            .renamed(source, InputName::try_new("Games").expect("valid fixture"))
            .expect("valid fixture")
            .moved(source, 0)
            .expect("valid fixture");
        assert_eq!(edited.assignments, assigned.assignments);
        assert_eq!(edited.sources[0].controls.source(), source);
        edited.validate().expect("valid fixture");
        assert!(edited.assigned(app, Some(MICROPHONE_SOURCE_ID)).is_err());
        let removed = edited.without_input(source).expect("valid fixture");
        assert_eq!(removed.assignments[0].source, SYSTEM_SOURCE_ID);
        assert_eq!(
            removed.assigned(app, None).expect("valid fixture").assignments,
            [] as [crate::applications::ApplicationAssignment; 0]
        );
        assert!(
            !profile
                .source(MICROPHONE_SOURCE_ID)
                .expect("valid fixture")
                .controls
                .monitor()
                .enabled()
        );
        assert_eq!(
            profile.sources.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["Microphone", "System", "Music", "Browser", "Voice Chat", "Game"]
        );
    }

    #[test]
    fn only_the_game_preset_starts_with_low_latency_and_edits_follow_identity() {
        let profile = MixerProfile::first_run(&[]);
        let game = SourceId::new(6);
        let enabled = |profile: &MixerProfile| {
            profile
                .sources
                .iter()
                .filter(|source| source.controls.low_latency())
                .map(|source| source.controls.source())
                .collect::<Vec<_>>()
        };
        assert_eq!(enabled(&profile), [game]);
        let profile = profile
            .renamed(game, InputName::try_new("Players").expect("name"))
            .expect("rename")
            .moved(game, 0)
            .expect("move")
            .with_input(InputName::try_new("Game").expect("name"))
            .expect("custom")
            .with_faders(game, FaderGain::MIN, FaderGain::MAX)
            .expect("faders")
            .with_route(game, MixTarget::Stream, MixRoute::new(false, FaderGain::MIN))
            .expect("route");
        assert_eq!(enabled(&profile), [game]);
        let disabled = profile.with_low_latency(game, false).expect("opt out");
        assert_eq!(enabled(&disabled), [] as [SourceId; 0]);
        let restored = disabled.reset(&[]).expect("defaults");
        assert_eq!(enabled(&restored), [SourceId::new(disabled.next_source_id + 3)]);
    }

    #[test]
    fn existing_inputs_keep_normal_latency_and_the_microphone_cannot_opt_in() {
        let profile = MixerProfile::first_run(&[]);
        let mut saved = serde_json::to_value(&profile).expect("serialize");
        let old_game = saved["sources"][5]["controls"].as_object_mut().expect("Game controls");
        assert_eq!(old_game.remove("low_latency"), Some(json!(true)));
        let old: MixerProfile = serde_json::from_value(saved.clone()).expect("existing profile");
        assert!(old.sources.iter().all(|s| !s.controls.low_latency()));
        assert_eq!(serde_json::to_value(old).expect("save"), saved);
        saved["sources"][0]["controls"]["low_latency"] = json!(true);
        assert!(serde_json::from_value::<MixerProfile>(saved).is_err());
    }

    #[test]
    fn first_run_assigns_detected_applications_once_to_their_default_input() {
        let id = |name| crate::ApplicationId::Executable(InputName::try_new(name).expect("name"));
        let profile = MixerProfile::first_run(&[
            (id("spotify"), DefaultInput::Music),
            (id("discord"), DefaultInput::VoiceChat),
            (id("spotify"), DefaultInput::Game),
        ]);
        profile.validate().expect("first-run profile");
        assert_eq!(profile.generation, MixerGeneration(0));
        let source = |name| {
            profile
                .sources
                .iter()
                .find(|s| s.name == name)
                .expect("default input")
                .controls
                .source()
        };
        assert_eq!(
            profile.assignments,
            [
                crate::ApplicationAssignment {
                    application: id("spotify"),
                    source: source("Music")
                },
                crate::ApplicationAssignment {
                    application: id("discord"),
                    source: source("Voice Chat"),
                },
            ]
        );
    }

    #[test]
    fn scanning_a_recreated_input_respects_edits_and_other_routes() {
        let id = |name| crate::ApplicationId::Executable(InputName::try_new(name).expect("name"));
        let game = DefaultInput::Game;
        let saved =
            MixerProfile::first_run(&[(id("old"), game), (id("custom"), DefaultInput::Music)])
                .without_input(SourceId::new(6))
                .expect("delete")
                .with_input(InputName::try_new("GAME").expect("name"))
                .expect("add")
                .with_route(
                    SourceId::new(7),
                    MixTarget::Monitor,
                    MixRoute::new(false, FaderGain::MIN),
                )
                .expect("customize");
        let detected = [
            (id("old"), game),
            (id("custom"), game),
            (id("new"), game),
            (id("new"), game),
            (id("shared"), DefaultInput::Music),
            (id("shared"), game),
        ];
        let added = saved.with_input_preset(game, &detected, false).expect("skip System");
        assert_eq!(added.assignments[..2], saved.assignments);
        let scanned = added.with_input_preset(game, &detected, true).expect("include System");
        assert_eq!(scanned.sources, saved.sources);
        assert_eq!(scanned.outputs, saved.outputs);
        assert_eq!(
            scanned
                .assignments
                .iter()
                .map(|rule| (rule.application, rule.source.get()))
                .collect::<Vec<_>>(),
            [(id("old"), 7), (id("custom"), 3), (id("new"), 7)]
        );
        let duplicate =
            saved.with_input(InputName::try_new("Game").expect("name")).expect("duplicate");
        assert_eq!(
            duplicate.with_input_preset(game, &detected, true),
            Err(MixerProfileError::AmbiguousPreset(game))
        );
    }

    #[test]
    fn a_preset_cannot_silently_truncate_the_app_list() {
        let apps: Vec<_> = (0..=MAX_ASSIGNMENTS)
            .map(|i| {
                (
                    crate::ApplicationId::Desktop(
                        InputName::try_new(&format!("game{i}")).expect("name"),
                    ),
                    DefaultInput::Game,
                )
            })
            .collect();
        let full = &apps[..MAX_ASSIGNMENTS];
        let deleted =
            MixerProfile::first_run(full).without_input(SourceId::new(6)).expect("delete");
        assert_eq!(
            deleted.with_input_preset(DefaultInput::Game, &apps, true),
            Err(MixerProfileError::AssignmentLimit)
        );
        let restored =
            deleted.with_input_preset(DefaultInput::Game, full, true).expect("move only");
        assert_eq!(restored.assignments.len(), MAX_ASSIGNMENTS);
        assert!(restored.assignments.iter().all(|rule| rule.source == SourceId::new(7)));
    }

    #[test]
    fn reset_restores_defaults_with_new_identities_and_the_next_generation() {
        let edited = MixerProfile::first_run(&[])
            .with_input(InputName::try_new("Extra").expect("name"))
            .expect("add");
        let reset = edited.reset(&[]).expect("reset");
        reset.validate().expect("reset profile");
        assert_eq!(reset.generation, MixerGeneration(edited.generation.0 + 1));
        assert_eq!(
            reset.sources.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["Microphone", "System", "Music", "Browser", "Voice Chat", "Game"]
        );
        let software: Vec<u16> =
            reset.sources[2..].iter().map(|s| s.controls.source().get()).collect();
        assert!(software.iter().all(|id| *id >= edited.next_source_id));
        assert_eq!(reset.next_source_id, edited.next_source_id + 4);
    }

    #[test]
    fn software_inputs_are_bounded_and_never_reuse_deleted_identities() {
        let mut profile = MixerProfile::default();
        for number in 3..=12 {
            profile = profile
                .with_input(InputName::try_new(&format!("Input {number}")).expect("name"))
                .expect("add");
            assert_eq!(
                profile.sources.last().expect("source").controls.source(),
                SourceId::new(number)
            );
            profile.validate().expect("layout");
        }
        assert!(profile.with_input(InputName::try_new("Overflow").expect("name")).is_err());
        assert!(matches!(
            profile.with_input_preset(DefaultInput::Game, &[], true),
            Err(MixerProfileError::SourceCount { .. })
        ));
        assert_eq!(
            serde_json::from_str::<MixerProfile>(&serde_json::to_string(&profile).expect("encode"))
                .expect("decode"),
            profile
        );
        assert!(profile.without_input(MICROPHONE_SOURCE_ID).is_err());
        assert!(profile.without_input(SYSTEM_SOURCE_ID).is_err());
        let removed = profile.without_input(SourceId::new(5)).expect("remove");
        assert!(removed.source(SourceId::new(5)).is_none());
        let restored = removed
            .with_input(InputName::try_new("New input").expect("name"))
            .expect("new identity");
        assert_eq!(restored.source(SourceId::new(13)).expect("new source").name, "New input");
        restored.validate().expect("valid new identity");
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;
    #[test]
    fn complete_output_format_is_required_and_paired_edits_preserve_mutes() {
        let profile = MixerProfile::default()
            .with_route(SYSTEM_SOURCE_ID, MixTarget::Stream, MixRoute::new(false, FaderGain::MAX))
            .expect("mute");
        let next =
            profile.with_faders(SYSTEM_SOURCE_ID, FaderGain::MIN, FaderGain::UNITY).expect("pair");
        assert_eq!(next.generation, MixerGeneration(2));
        let controls = next.source(SYSTEM_SOURCE_ID).expect("source").controls;
        assert!(controls.monitor().enabled());
        assert!(!controls.stream().enabled());
        assert_eq!(controls.monitor().fader(), FaderGain::MIN);
        assert_eq!(controls.stream().fader(), FaderGain::UNITY);
        assert_eq!(next.outputs, profile.outputs);
        let value = serde_json::to_value(&next).expect("encode");
        assert_eq!(
            serde_json::from_value::<MixerProfile>(value.clone()).expect("current format"),
            next
        );
        let mut old = value;
        old.as_object_mut().expect("profile object").remove("outputs");
        assert!(serde_json::from_value::<MixerProfile>(old).is_err());
    }
}
