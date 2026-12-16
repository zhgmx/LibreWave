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

#[derive(Debug)]
pub struct MixerEngine {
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
        Ok((Self { config, controls, control_consumer }, stager))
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
        let sample_count = actual_frames
            .checked_mul(CHANNELS)
            .ok_or(ProcessError::FrameSampleCountOverflow { actual_frames })?;
        if actual_frames > self.config.max_frames() {
            return Err(ProcessError::FrameCountExceedsMaximum {
                maximum: self.config.max_frames(),
                actual: actual_frames,
            });
        }

        let inputs = validate_inputs(&self.config, inputs, sample_count)?;
        let output_indices = validate_outputs(outputs, sample_count)?;
        if actual_frames == 0 {
            return Ok(ProcessReport {
                control_update_applied: false,
                meters: BlockMeters::zero(&self.config),
            });
        }

        let control_update_applied = if let Some(controls) = self.control_consumer.take() {
            self.controls = controls;
            true
        } else {
            false
        };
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
        for (batch, mic_frames) in microphone.chunks(FRAMES_PER_BATCH).enumerate() {
            let start = batch * FRAMES_PER_BATCH;
            let end = start + mic_frames.len();
            let mut monitor = [[0.0_f64; CHANNELS]; FRAMES_PER_BATCH];
            let mut stream = [[0.0_f64; CHANNELS]; FRAMES_PER_BATCH];
            for (source, input) in inputs.iter().enumerate() {
                if !input.active {
                    continue;
                }
                let to_monitor = f64::from(self.controls.monitor[source].coefficient);
                let to_stream = f64::from(self.controls.stream[source].coefficient);
                let meter = &mut source_meters[source];
                let frames = &input.samples.as_chunks::<CHANNELS>().0[start..end];
                for (offset, frame) in frames.iter().enumerate() {
                    for (channel, &sample) in frame.iter().enumerate() {
                        meter.observe(channel, sample);
                        monitor[offset][channel] += f64::from(sample) * to_monitor;
                        stream[offset][channel] += f64::from(sample) * to_stream;
                    }
                }
            }
            for (offset, frame) in mic_frames.iter().enumerate() {
                for (channel, &sample) in frame.iter().enumerate() {
                    let index = (start + offset) * CHANNELS + channel;
                    let mic = sample.clamp(-1.0, 1.0);
                    let monitored = clip_mix(monitor[offset][channel] * monitor_gain);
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
