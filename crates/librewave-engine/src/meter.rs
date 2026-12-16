use crate::OUTPUT_COUNT;
use crate::config::{CHANNELS, MAX_SOURCES, MixerConfig};
use librewave_core::{EndpointId, MIXER_OUTPUT_ENDPOINTS, SourceId};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChannelMeter {
    peak: f32,
    rms: f32,
}

impl ChannelMeter {
    #[must_use]
    pub const fn peak(self) -> f32 {
        self.peak
    }

    #[must_use]
    pub const fn rms(self) -> f32 {
        self.rms
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StereoMeter {
    left: ChannelMeter,
    right: ChannelMeter,
}

impl StereoMeter {
    pub const ZERO: Self = Self {
        left: ChannelMeter { peak: 0.0, rms: 0.0 },
        right: ChannelMeter { peak: 0.0, rms: 0.0 },
    };

    #[must_use]
    pub const fn left(self) -> ChannelMeter {
        self.left
    }

    #[must_use]
    pub const fn right(self) -> ChannelMeter {
        self.right
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceMeter {
    source: SourceId,
    meter: StereoMeter,
}

impl SourceMeter {
    const EMPTY: Self = Self { source: SourceId::new(0), meter: StereoMeter::ZERO };

    #[must_use]
    pub const fn source(self) -> SourceId {
        self.source
    }

    #[must_use]
    pub const fn meter(self) -> StereoMeter {
        self.meter
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockMeters {
    sources: [SourceMeter; MAX_SOURCES],
    source_count: usize,
    frames: f64,
    endpoints: [StereoMeter; OUTPUT_COUNT],
}

impl BlockMeters {
    pub(crate) fn zero(config: &MixerConfig) -> Self {
        let mut meters = Self {
            sources: [SourceMeter::EMPTY; MAX_SOURCES],
            source_count: config.sources().len(),
            frames: 0.0,
            endpoints: [StereoMeter::ZERO; OUTPUT_COUNT],
        };
        for (index, source) in config.sources().iter().copied().enumerate() {
            meters.sources[index].source = source;
        }
        meters
    }

    pub(crate) fn include(&mut self, next: &Self) {
        if self.frames == 0.0
            || !self.sources().iter().map(|s| s.source).eq(next.sources().iter().map(|s| s.source))
        {
            *self = *next;
            return;
        }
        let channel = |first: ChannelMeter, second: ChannelMeter| {
            ChannelAccumulator {
                peak: first.peak.max(second.peak),
                sum_squares: f64::from(first.rms).powi(2) * self.frames
                    + f64::from(second.rms).powi(2) * next.frames,
            }
            .finish(self.frames + next.frames)
        };
        let merge = |first: &mut StereoMeter, second: StereoMeter| {
            first.left = channel(first.left, second.left);
            first.right = channel(first.right, second.right);
        };
        for (first, second) in self.sources.iter_mut().zip(next.sources()) {
            merge(&mut first.meter, second.meter);
        }
        for (first, second) in self.endpoints.iter_mut().zip(next.endpoints) {
            merge(first, second);
        }
        self.frames += next.frames;
    }

    pub fn map_sources(&mut self, mut map: impl FnMut(SourceId) -> Option<SourceId>) {
        let mut count = 0;
        for index in 0..self.source_count {
            if let Some(source) = map(self.sources[index].source) {
                self.sources[count] = SourceMeter { source, ..self.sources[index] };
                count += 1;
            }
        }
        self.source_count = count;
    }

    #[must_use]
    pub fn sources(&self) -> &[SourceMeter] {
        &self.sources[..self.source_count]
    }

    #[must_use]
    pub fn source(&self, source: SourceId) -> Option<StereoMeter> {
        self.sources().iter().find(|meter| meter.source == source).map(|meter| meter.meter)
    }

    #[must_use]
    pub fn endpoint(&self, endpoint: EndpointId) -> Option<StereoMeter> {
        let index = mixer_output_index(endpoint)?;
        Some(self.endpoints[index])
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StereoAccumulator {
    channels: [ChannelAccumulator; CHANNELS],
}

impl StereoAccumulator {
    pub(crate) fn observe(&mut self, channel: usize, sample: f32) {
        self.channels[channel].observe(sample);
    }

    fn finish(self, frames: f64) -> StereoMeter {
        StereoMeter {
            left: self.channels[0].finish(frames),
            right: self.channels[1].finish(frames),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ChannelAccumulator {
    peak: f32,
    sum_squares: f64,
}

impl ChannelAccumulator {
    fn observe(&mut self, sample: f32) {
        self.peak = self.peak.max(sample.abs());
        let sample = f64::from(sample);
        self.sum_squares += sample * sample;
    }

    #[allow(clippy::cast_possible_truncation)]
    fn finish(self, frames: f64) -> ChannelMeter {
        let rms = (self.sum_squares / frames).sqrt().min(f64::from(f32::MAX)) as f32;
        ChannelMeter { peak: self.peak, rms }
    }
}

pub(crate) fn finish_block(
    config: &MixerConfig,
    sources: &[StereoAccumulator; MAX_SOURCES],
    endpoints: &[StereoAccumulator; OUTPUT_COUNT],
    frames: usize,
) -> BlockMeters {
    #[allow(clippy::cast_precision_loss)]
    let frames = frames as f64;
    let mut meters = BlockMeters::zero(config);
    meters.frames = frames;
    for (index, source) in config.sources().iter().copied().enumerate() {
        meters.sources[index] = SourceMeter { source, meter: sources[index].finish(frames) };
    }
    meters.endpoints = std::array::from_fn(|index| endpoints[index].finish(frames));
    meters
}

pub(crate) fn mixer_output_index(endpoint: EndpointId) -> Option<usize> {
    MIXER_OUTPUT_ENDPOINTS.iter().position(|candidate| *candidate == endpoint)
}
