use crate::OUTPUT_COUNT;
use crate::config::{CHANNELS, MAX_SOURCES, MixerConfig};
use crate::meter::{BlockMeters, StereoAccumulator, finish_block, mixer_output_index};
use crate::transfer::{
    ControlConsumer, ControlMappingError, ControlSnapshot, ControlStager, compile_snapshot,
};
use librewave_core::{EndpointId, OutputControls, SourceControls, SourceId};
use std::fmt;

const FRAMES_PER_BATCH: usize = 32;

#[derive(Clone, Copy, Debug)]
pub struct InputBuffer<'a> {
    source: SourceId,
    samples: &'a [f32],
}

impl<'a> InputBuffer<'a> {
    #[must_use]
    pub const fn new(source: SourceId, samples: &'a [f32]) -> Self {
        Self { source, samples }
    }

    #[must_use]
    pub const fn source(self) -> SourceId {
        self.source
    }

    #[must_use]
    pub const fn samples(self) -> &'a [f32] {
        self.samples
    }
}

#[derive(Debug)]
pub struct OutputBuffer<'a> {
    endpoint: EndpointId,
    samples: &'a mut [f32],
}

impl<'a> OutputBuffer<'a> {
    #[must_use]
    pub const fn new(endpoint: EndpointId, samples: &'a mut [f32]) -> Self {
        Self { endpoint, samples }
    }

    #[must_use]
    pub const fn endpoint(&self) -> EndpointId {
        self.endpoint
    }
}

pub struct HeadphoneBuffer<'a> {
    pub frames: &'a mut [[[f32; CHANNELS]; 2]],
    pub queued_frames: usize,
}

#[derive(Clone, Copy, Debug)]
struct HeadphoneRoute {
    low_latency: bool,
    quiet_frames: usize,
}

impl HeadphoneRoute {
    const IDLE: Self = Self { low_latency: false, quiet_frames: usize::MAX };
}

#[derive(Debug)]
pub struct MixerEngine {
    headphone_routes: [HeadphoneRoute; MAX_SOURCES],
    config: MixerConfig,
    controls: ControlSnapshot,
    control_consumer: ControlConsumer,
}

impl MixerEngine {
    /// # Errors
    /// Returns an error unless the initial controls identify each configured
    /// source exactly once.
    pub fn new(
        config: MixerConfig,
        initial_controls: &[SourceControls],
        initial_outputs: OutputControls,
    ) -> Result<(Self, ControlStager), ControlMappingError> {
        let controls = compile_snapshot(&config, initial_controls, initial_outputs)?;
        let (stager, control_consumer) = ControlConsumer::channel(config);
        Ok((
            Self {
                config,
                controls,
                control_consumer,
                headphone_routes: [HeadphoneRoute::IDLE; MAX_SOURCES],
            },
            stager,
        ))
    }

    fn validate_block_size(
        &self,
        actual_frames: usize,
        headphones: Option<&HeadphoneBuffer<'_>>,
    ) -> Result<usize, ProcessError> {
        let sample_count = actual_frames
            .checked_mul(CHANNELS)
            .ok_or(ProcessError::FrameSampleCountOverflow { actual_frames })?;
        if actual_frames > self.config.max_frames() {
            return Err(ProcessError::FrameCountExceedsMaximum {
                maximum: self.config.max_frames(),
                actual: actual_frames,
            });
        }

        if let Some(output) = headphones
            && output.frames.len() != actual_frames
        {
            return Err(ProcessError::HeadphoneLength {
                expected: actual_frames,
                actual: output.frames.len(),
            });
        }
        Ok(sample_count)
    }

    fn apply_pending_controls(&mut self) -> bool {
        let Some(controls) = self.control_consumer.take() else {
            return false;
        };
        for (route, replaced) in self.headphone_routes.iter_mut().zip(controls.replaced) {
            if replaced {
                *route = HeadphoneRoute::IDLE;
            }
        }
        self.controls = controls;
        true
    }

    fn update_headphone_routes(
        &mut self,
        inputs: &[ValidatedInput<'_>; MAX_SOURCES],
        frames: usize,
        queued_frames: usize,
    ) -> bool {
        let mut split = false;
        for (i, route) in self.headphone_routes.iter_mut().enumerate() {
            let monitor = self.controls.monitor[i].coefficient != 0.0;
            let audible =
                monitor && self.controls.outputs[0].coefficient != 0.0 && inputs[i].active;
            if route.quiet_frames >= queued_frames {
                route.low_latency = self.controls.low_latency[i];
            }
            route.quiet_frames =
                if audible { 0 } else { route.quiet_frames.saturating_add(frames) };
            split |= route.low_latency && audible;
        }
        split
    }

    #[must_use]
    pub const fn config(&self) -> &MixerConfig {
        &self.config
    }

    /// # Errors
    /// Returns [`ProcessError`] for an overflowing or excessive frame count,
    /// an incoherent buffer mapping, an inexact buffer length, or a non-finite
    /// input sample.
    pub fn process(
        &mut self,
        actual_frames: usize,
        inputs: &[InputBuffer<'_>],
        outputs: &mut [OutputBuffer<'_>],
    ) -> Result<ProcessReport, ProcessError> {
        self.process_with_headphones(actual_frames, inputs, outputs, None)
    }

    /// # Errors
    /// Returns the same errors as [`Self::process`] and rejects a headphone buffer
    /// whose frame count differs from the block length.
    pub fn process_with_headphones(
        &mut self,
        actual_frames: usize,
        inputs: &[InputBuffer<'_>],
        outputs: &mut [OutputBuffer<'_>],
        mut headphones: Option<HeadphoneBuffer<'_>>,
    ) -> Result<ProcessReport, ProcessError> {
        let sample_count = self.validate_block_size(actual_frames, headphones.as_ref())?;
        let inputs = validate_inputs(&self.config, inputs, sample_count)?;
        let output_indices = validate_outputs(outputs, sample_count)?;
        if actual_frames == 0 {
            return Ok(ProcessReport {
                control_update_applied: false,
                meters: BlockMeters::zero(&self.config),
            });
        }

        let control_update_applied = self.apply_pending_controls();
        let mut source_meters = [StereoAccumulator::default(); MAX_SOURCES];
        let mut endpoint_meters = [StereoAccumulator::default(); OUTPUT_COUNT];
        let microphone_index = self.config.microphone_index();
        let microphone_output = validated_output_index(&output_indices, EndpointId::Microphone);
        let monitor_output = validated_output_index(&output_indices, EndpointId::MonitorMix);
        let stream_output = validated_output_index(&output_indices, EndpointId::StreamMix);
        let microphone_meter = configured_output_index(EndpointId::Microphone);
        let monitor_meter = configured_output_index(EndpointId::MonitorMix);
        let stream_meter = configured_output_index(EndpointId::StreamMix);

        let microphone = inputs[microphone_index].samples.as_chunks::<CHANNELS>().0;
        let monitor_gain = f64::from(self.controls.outputs[0].coefficient);
        let stream_gain = f64::from(self.controls.outputs[1].coefficient);
        let split = headphones.as_ref().is_some_and(|output| {
            self.update_headphone_routes(&inputs, actual_frames, output.queued_frames)
        });
        for (batch, mic_frames) in microphone.chunks(FRAMES_PER_BATCH).enumerate() {
            let start = batch * FRAMES_PER_BATCH;
            let end = start + mic_frames.len();
            let mut monitor = [[0.0_f64; CHANNELS]; FRAMES_PER_BATCH];
            let mut headphone_mix = [[[0.0_f64; CHANNELS]; FRAMES_PER_BATCH]; 2];
            let mut stream = [[0.0_f64; CHANNELS]; FRAMES_PER_BATCH];
            for (source, input) in inputs.iter().enumerate() {
                if !input.active {
                    continue;
                }
                let group = usize::from(self.headphone_routes[source].low_latency);
                let to_monitor = f64::from(self.controls.monitor[source].coefficient);
                let to_stream = f64::from(self.controls.stream[source].coefficient);
                let meter = &mut source_meters[source];
                let frames = &input.samples.as_chunks::<CHANNELS>().0[start..end];
                for (offset, frame) in frames.iter().enumerate() {
                    for (channel, &sample) in frame.iter().enumerate() {
                        meter.observe(channel, sample);
                        let contribution = f64::from(sample) * to_monitor;
                        monitor[offset][channel] += contribution;
                        if split {
                            headphone_mix[group][offset][channel] += contribution;
                        }
                        stream[offset][channel] += f64::from(sample) * to_stream;
                    }
                }
            }
            for (offset, frame) in mic_frames.iter().enumerate() {
                for (channel, &sample) in frame.iter().enumerate() {
                    let index = (start + offset) * CHANNELS + channel;
                    let mic = sample.clamp(-1.0, 1.0);
                    let monitored = clip_mix(monitor[offset][channel] * monitor_gain);
                    if let Some(output) = &mut headphones {
                        let [normal, early] = &mut output.frames[start + offset];
                        if split {
                            normal[channel] =
                                headphone_sample(headphone_mix[0][offset][channel] * monitor_gain);
                            early[channel] =
                                headphone_sample(headphone_mix[1][offset][channel] * monitor_gain);
                        } else {
                            normal[channel] =
                                headphone_sample(monitor[offset][channel] * monitor_gain);
                            early[channel] = 0.0;
                        }
                    }
                    let streamed = clip_mix(stream[offset][channel] * stream_gain);
                    outputs[microphone_output].samples[index] = mic;
                    outputs[monitor_output].samples[index] = monitored;
                    outputs[stream_output].samples[index] = streamed;
                    endpoint_meters[microphone_meter].observe(channel, mic);
                    endpoint_meters[monitor_meter].observe(channel, monitored);
                    endpoint_meters[stream_meter].observe(channel, streamed);
                }
            }
        }

        Ok(ProcessReport {
            control_update_applied,
            meters: finish_block(&self.config, &source_meters, &endpoint_meters, actual_frames),
        })
    }
}

#[allow(clippy::cast_possible_truncation)]
fn headphone_sample(sample: f64) -> f32 {
    let limit = f64::from(f32::MAX).sqrt();
    sample.clamp(-limit, limit) as f32
}

#[allow(clippy::cast_possible_truncation)]
fn clip_mix(sample: f64) -> f32 {
    sample.clamp(-1.0, 1.0) as f32
}

fn validated_output_index(output_indices: &[usize; OUTPUT_COUNT], endpoint: EndpointId) -> usize {
    output_indices[configured_output_index(endpoint)]
}

fn configured_output_index(endpoint: EndpointId) -> usize {
    mixer_output_index(endpoint).expect("engine output is present in MIXER_OUTPUT_ENDPOINTS")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcessReport {
    control_update_applied: bool,
    meters: BlockMeters,
}

impl ProcessReport {
    #[must_use]
    pub const fn control_update_applied(self) -> bool {
        self.control_update_applied
    }

    #[must_use]
    pub const fn meters(self) -> BlockMeters {
        self.meters
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessError {
    FrameSampleCountOverflow { actual_frames: usize },
    FrameCountExceedsMaximum { maximum: usize, actual: usize },
    InputCount { expected: usize, actual: usize },
    OutputCount { expected: usize, actual: usize },
    UnknownInput(SourceId),
    DuplicateInput(SourceId),
    EndpointIsNotMixerOutput(EndpointId),
    DuplicateOutput(EndpointId),
    InputLength { source: SourceId, expected: usize, actual: usize },
    OutputLength { endpoint: EndpointId, expected: usize, actual: usize },
    HeadphoneLength { expected: usize, actual: usize },
    NonFiniteInput { source: SourceId, sample_index: usize },
}

impl fmt::Display for ProcessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameSampleCountOverflow { actual_frames } => {
                write!(formatter, "{actual_frames} frames overflow the interleaved sample count")
            }
            Self::FrameCountExceedsMaximum { maximum, actual } => {
                write!(formatter, "{actual} frames exceed the configured maximum of {maximum}")
            }
            Self::InputCount { expected, actual } => {
                write!(formatter, "expected {expected} input buffers, received {actual}")
            }
            Self::OutputCount { expected, actual } => {
                write!(formatter, "expected {expected} output buffers, received {actual}")
            }
            Self::UnknownInput(source) => write!(formatter, "source {source} is not configured"),
            Self::DuplicateInput(source) => write!(formatter, "duplicate source {source} input"),
            Self::EndpointIsNotMixerOutput(endpoint) => {
                write!(formatter, "{} is not a mixer output", endpoint.display_name())
            }
            Self::DuplicateOutput(endpoint) => {
                write!(formatter, "duplicate {} output", endpoint.display_name())
            }
            Self::InputLength { source, expected, actual } => {
                write!(formatter, "source {source} input has {actual} samples; expected {expected}")
            }
            Self::OutputLength { endpoint, expected, actual } => write!(
                formatter,
                "{} output has {actual} samples; expected {expected}",
                endpoint.display_name()
            ),
            Self::HeadphoneLength { expected, actual } => {
                write!(formatter, "headphone output has {actual} frames, expected {expected}")
            }
            Self::NonFiniteInput { source, sample_index } => {
                write!(formatter, "source {source} sample {sample_index} is not finite")
            }
        }
    }
}

impl std::error::Error for ProcessError {}

#[derive(Clone, Copy, Default)]
struct ValidatedInput<'a> {
    samples: &'a [f32],
    active: bool,
}

fn validate_inputs<'a>(
    config: &MixerConfig,
    inputs: &[InputBuffer<'a>],
    sample_count: usize,
) -> Result<[ValidatedInput<'a>; MAX_SOURCES], ProcessError> {
    if inputs.len() != config.sources().len() {
        return Err(ProcessError::InputCount {
            expected: config.sources().len(),
            actual: inputs.len(),
        });
    }

    let mut validated = [ValidatedInput::default(); MAX_SOURCES];
    let mut present = [false; MAX_SOURCES];
    let mut verified_silence: Option<&[f32]> = None;
    for input in inputs {
        let Some(source_index) = config.source_index(input.source) else {
            return Err(ProcessError::UnknownInput(input.source));
        };
        if present[source_index] {
            return Err(ProcessError::DuplicateInput(input.source));
        }
        if input.samples.len() != sample_count {
            return Err(ProcessError::InputLength {
                source: input.source,
                expected: sample_count,
                actual: input.samples.len(),
            });
        }
        let mut active = false;
        if !verified_silence.is_some_and(|block| std::ptr::eq(block, input.samples)) {
            let mut finite = true;
            for &sample in input.samples {
                finite &= sample.is_finite();
                active |= sample != 0.0;
            }
            if !finite {
                let sample_index =
                    input.samples.iter().position(|v| !v.is_finite()).expect("non-finite input");
                return Err(ProcessError::NonFiniteInput { source: input.source, sample_index });
            }
            if !active {
                verified_silence = Some(input.samples);
            }
        }
        present[source_index] = true;
        validated[source_index] = ValidatedInput { samples: input.samples, active };
    }
    Ok(validated)
}

fn validate_outputs(
    outputs: &[OutputBuffer<'_>],
    sample_count: usize,
) -> Result<[usize; OUTPUT_COUNT], ProcessError> {
    if outputs.len() != OUTPUT_COUNT {
        return Err(ProcessError::OutputCount { expected: OUTPUT_COUNT, actual: outputs.len() });
    }

    let mut indices = [0; OUTPUT_COUNT];
    let mut present = [false; OUTPUT_COUNT];
    for (buffer_index, output) in outputs.iter().enumerate() {
        let Some(endpoint_index) = mixer_output_index(output.endpoint) else {
            return Err(ProcessError::EndpointIsNotMixerOutput(output.endpoint));
        };
        if present[endpoint_index] {
            return Err(ProcessError::DuplicateOutput(output.endpoint));
        }
        if output.samples.len() != sample_count {
            return Err(ProcessError::OutputLength {
                endpoint: output.endpoint,
                expected: sample_count,
                actual: output.samples.len(),
            });
        }
        present[endpoint_index] = true;
        indices[endpoint_index] = buffer_index;
    }
    Ok(indices)
}
