use librewave_core::SourceId;
use std::fmt;

pub const MAX_SOURCES: usize = librewave_core::MAX_MIXER_SOURCES;

pub const SAMPLE_RATE_HZ: u32 = 48_000;

pub const CHANNELS: usize = 2;

pub const MIXER_FORMAT: MixerFormat = MixerFormat {
    sample_representation: SampleRepresentation::Float32,
    sample_rate_hz: SAMPLE_RATE_HZ,
    channels: CHANNELS,
    layout: SampleLayout::Interleaved,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleRepresentation {
    Float32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleLayout {
    Interleaved,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MixerFormat {
    pub sample_representation: SampleRepresentation,
    pub sample_rate_hz: u32,
    pub channels: usize,
    pub layout: SampleLayout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MixerConfig {
    max_frames: usize,
    microphone_source: SourceId,
    microphone_index: usize,
    sources: [SourceId; MAX_SOURCES],
    source_count: usize,
}

impl MixerConfig {
    /// # Errors
    /// Returns an error for a zero or overflowing frame capacity, an empty or
    /// oversized source set, duplicate source identifiers, or a microphone
    /// source that is absent from the set.
    pub fn try_new(
        max_frames: usize,
        microphone_source: SourceId,
        sources: &[SourceId],
    ) -> Result<Self, ConfigError> {
        if max_frames == 0 {
            return Err(ConfigError::ZeroMaxFrames);
        }
        if max_frames.checked_mul(CHANNELS).is_none() {
            return Err(ConfigError::FrameSampleCountOverflow);
        }
        if sources.is_empty() || sources.len() > MAX_SOURCES {
            return Err(ConfigError::SourceCount { actual: sources.len() });
        }

        let mut configured = [SourceId::new(0); MAX_SOURCES];
        for (index, source) in sources.iter().copied().enumerate() {
            if sources[..index].contains(&source) {
                return Err(ConfigError::DuplicateSource(source));
            }
            configured[index] = source;
        }
        let Some(microphone_index) = sources.iter().position(|source| *source == microphone_source)
        else {
            return Err(ConfigError::MicrophoneSourceMissing(microphone_source));
        };

        Ok(Self {
            max_frames,
            microphone_source,
            microphone_index,
            sources: configured,
            source_count: sources.len(),
        })
    }

    #[must_use]
    pub const fn format(&self) -> MixerFormat {
        MIXER_FORMAT
    }

    #[must_use]
    pub const fn max_frames(&self) -> usize {
        self.max_frames
    }

    #[must_use]
    pub const fn microphone_source(&self) -> SourceId {
        self.microphone_source
    }

    #[must_use]
    pub fn sources(&self) -> &[SourceId] {
        &self.sources[..self.source_count]
    }

    pub(crate) fn source_index(&self, source: SourceId) -> Option<usize> {
        self.sources().iter().position(|configured| *configured == source)
    }

    pub(crate) const fn microphone_index(&self) -> usize {
        self.microphone_index
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    ZeroMaxFrames,
    FrameSampleCountOverflow,
    SourceCount { actual: usize },
    DuplicateSource(SourceId),
    MicrophoneSourceMissing(SourceId),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroMaxFrames => formatter.write_str("maximum frame count must be nonzero"),
            Self::FrameSampleCountOverflow => {
                formatter.write_str("maximum interleaved sample count overflows usize")
            }
            Self::SourceCount { actual } => write!(
                formatter,
                "configured source count must be in 1..={MAX_SOURCES}; received {actual}"
            ),
            Self::DuplicateSource(source) => write!(formatter, "duplicate source {source}"),
            Self::MicrophoneSourceMissing(source) => {
                write!(formatter, "microphone source {source} is not configured")
            }
        }
    }
}

impl std::error::Error for ConfigError {}
