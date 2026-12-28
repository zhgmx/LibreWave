use super::clock_bridge::observation::CopySlotPublisher;
use super::clock_bridge::{
    BridgeError, GraphClockObservation, GraphClockProcessor, GraphInput, GraphInputSignal,
    GraphOutputBuffers,
};
use super::pipewire_filter_ffi::{
    GraphProcessor, ProcessBlock, ProcessFault, ProcessTiming, SystemCycleState,
};
use librewave_engine::{
    ClockAttemptEpoch, ClockFramePosition, ClockObservation, MonotonicNanoseconds,
};

pub(super) struct ClockBridgeGraphProcessor {
    epoch: ClockAttemptEpoch,
    graph: GraphClockProcessor,
    fault_reporter: Option<CopySlotPublisher<BridgeError>>,
}

impl ClockBridgeGraphProcessor {
    pub(super) const fn new(epoch: ClockAttemptEpoch, graph: GraphClockProcessor) -> Self {
        Self { epoch, graph, fault_reporter: None }
    }

    pub(super) fn report_faults(mut self, reporter: CopySlotPublisher<BridgeError>) -> Self {
        self.fault_reporter = Some(reporter);
        self
    }

    pub(super) fn with_retained_endpoints(mut self) -> Self {
        self.graph.resume_software();
        self
    }

    fn bridge_error(&mut self, error: BridgeError) -> ProcessFault {
        if let Some(reporter) = self.fault_reporter.as_mut() {
            let _ = reporter.try_publish(error);
        }
        ProcessFault::Processor
    }
}

impl GraphProcessor for ClockBridgeGraphProcessor {
    fn can_bridge_gap(&self, next: ProcessTiming) -> bool {
        graph_observation(self.epoch, next)
            .is_ok_and(|clock| self.graph.gap_frames(clock).is_some())
    }

    fn process(&mut self, block: ProcessBlock<'_>) -> Result<(), ProcessFault> {
        let observation = graph_observation(self.epoch, block.timing)?;
        let outputs = GraphOutputBuffers {
            microphone_left: block.microphone.left,
            microphone_right: block.microphone.right,
            monitor_left: block.monitor.left,
            monitor_right: block.monitor.right,
            stream_left: block.stream.left,
            stream_right: block.stream.right,
        };
        let system = match block.system_state {
            SystemCycleState::Idle | SystemCycleState::Draining => GraphInputSignal::unconnected(),
            SystemCycleState::Priming | SystemCycleState::Active => {
                GraphInputSignal::connected(block.system.left, block.system.right)
            }
        };
        if block.additional.len() >= super::pipewire_filter_ffi::MAX_SOFTWARE_INPUTS {
            return Err(self.bridge_error(BridgeError::MissingSystemBuffer));
        }
        let mut inputs = [GraphInput {
            source: librewave_core::SourceId::new(0),
            signal: GraphInputSignal::unconnected(),
        }; super::pipewire_filter_ffi::MAX_SOFTWARE_INPUTS];
        inputs[0] = GraphInput { source: librewave_core::SYSTEM_SOURCE_ID, signal: system };
        for (index, input) in block.additional.iter().enumerate() {
            let signal = match input.state {
                SystemCycleState::Idle | SystemCycleState::Draining => {
                    GraphInputSignal::unconnected()
                }
                SystemCycleState::Priming | SystemCycleState::Active => {
                    GraphInputSignal::connected(input.signal.left, input.signal.right)
                }
            };
            inputs[index + 1] = GraphInput { source: input.source, signal };
        }
        let inputs = &inputs[..=block.additional.len()];
        self.graph
            .process_callback(observation, inputs, outputs)
            .map_err(|error| self.bridge_error(error))
    }
}

fn graph_observation(
    epoch: ClockAttemptEpoch,
    timing: ProcessTiming,
) -> Result<GraphClockObservation, ProcessFault> {
    let clock = ClockObservation::new(
        epoch,
        ClockFramePosition::new(timing.position),
        MonotonicNanoseconds::new(timing.monotonic_nsec),
    );
    GraphClockObservation::try_new(clock, timing.quantum as usize)
        .map_err(|_| ProcessFault::InvalidQuantum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_host::clock_bridge::observation::copy_slot;
    use crate::audio_host::clock_bridge::tests::primed_worker_fixture;
    use crate::audio_host::pipewire_filter_ffi::{StereoInput, StereoOutput};

    fn block<'a>(
        timing: ProcessTiming,
        system_state: SystemCycleState,
        input: &'a [f32],
        outputs: &'a mut [[f32; 256]; 6],
    ) -> ProcessBlock<'a> {
        let [mic_l, mic_r, monitor_l, monitor_r, stream_l, stream_r] = outputs;
        ProcessBlock {
            additional: &[],
            timing,
            system_state,
            system: StereoInput { left: input, right: input },
            microphone: StereoOutput { left: mic_l, right: mic_r },
            monitor: StereoOutput { left: monitor_l, right: monitor_r },
            stream: StereoOutput { left: stream_l, right: stream_r },
        }
    }

    #[test]
    fn graph_time_uses_the_pipewire_monotonic_sample() {
        let epoch = ClockAttemptEpoch::try_new(7).expect("nonzero epoch");
        let sample = graph_observation(
            epoch,
            ProcessTiming {
                driver_id: 42,
                rate: 48_000,
                position: 512,
                monotonic_nsec: 10_500_000,
                quantum: 128,
            },
        )
        .expect("valid graph clock");
        assert_eq!(sample.clock().epoch(), epoch);
        assert_eq!(sample.clock().frame_position().get(), 512);
        assert_eq!(sample.clock().monotonic_time().get(), 10_500_000);
        assert_eq!(sample.quantum_frames(), 128);
    }

    #[test]
    fn callback_reports_the_exact_bridge_fault_without_logging() {
        let fixture = primed_worker_fixture();
        let epoch = ClockAttemptEpoch::try_new(7).expect("test epoch");
        let (publisher, mut reader) = copy_slot();
        let mut processor =
            ClockBridgeGraphProcessor::new(epoch, fixture.parts.graph).report_faults(publisher);
        let timing = ProcessTiming {
            driver_id: 42,
            rate: 48_000,
            position: fixture.graph_position,
            monotonic_nsec: fixture.graph_time,
            quantum: 2_048,
        };
        let result = processor.process(block(
            timing,
            SystemCycleState::Idle,
            &[0.0; 256],
            &mut [[0.0; 256]; 6],
        ));
        assert_eq!(result, Err(ProcessFault::Processor));
        assert_eq!(
            reader.try_take(),
            Ok(BridgeError::InvalidQuantum { actual: 2_048, maximum: 1_024 })
        );
    }

    #[test]
    fn detached_system_buffer_is_not_read_during_drain_or_idle() {
        for system_state in [SystemCycleState::Draining, SystemCycleState::Idle] {
            let mut fixture = primed_worker_fixture();
            fixture.parts.control.activate().expect("activate primed bridge");
            let epoch = ClockAttemptEpoch::try_new(7).expect("test epoch");
            let mut processor = ClockBridgeGraphProcessor::new(epoch, fixture.parts.graph);
            let timing = ProcessTiming {
                driver_id: 42,
                rate: 48_000,
                position: fixture.graph_position,
                monotonic_nsec: fixture.graph_time,
                quantum: 256,
            };
            let mut outputs = [[f32::NAN; 256]; 6];
            processor
                .process(block(timing, system_state, &[f32::NAN; 256], &mut outputs))
                .expect("disconnected input ignores stale adapter data");
            assert!(outputs.as_flattened().iter().all(|sample| sample.is_finite()));
        }
    }

    #[test]
    fn pipewire_callback_silences_parked_graph_without_faulting() {
        let mut fixture = primed_worker_fixture();
        let epoch = ClockAttemptEpoch::try_new(7).expect("test epoch");
        let mut processor = ClockBridgeGraphProcessor::new(epoch, fixture.parts.graph);
        let timing = ProcessTiming {
            driver_id: 42,
            rate: 48_000,
            position: fixture.graph_position,
            monotonic_nsec: fixture.graph_time,
            quantum: 256,
        };
        let mut outputs = [[0.5; 256]; 6];
        processor
            .process(block(timing, SystemCycleState::Active, &[0.5; 256], &mut outputs))
            .expect("parked callback");
        assert_eq!(outputs, [[0.0; 256]; 6]);

        fixture.parts.control.begin_teardown();
        outputs.fill([0.5; 256]);
        let next = ProcessTiming {
            position: timing.position + 256,
            monotonic_nsec: timing.monotonic_nsec + 5_333_333,
            ..timing
        };
        processor
            .process(block(next, SystemCycleState::Idle, &[0.5; 256], &mut outputs))
            .expect("quiescing callback");
        assert_eq!(outputs, [[0.0; 256]; 6]);
    }
}
