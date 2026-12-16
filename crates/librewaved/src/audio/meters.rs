use super::{AudioSupervisor, Duration, Instant, MixerRuntimeState, SupervisedAudioHost};
use librewave_core::{MeterFrame, MeterSnapshot, MixerProfile, SourceLevels, StereoLevels};
use librewave_engine::{BlockMeters, StereoMeter};

const READ_INTERVAL: Duration = Duration::from_millis(100);
const MAX_AGE: Duration = Duration::from_millis(350);

impl<H: SupervisedAudioHost> AudioSupervisor<H> {
    pub(crate) fn poll_meters(&mut self) {
        self.poll_meters_at(Instant::now());
    }

    pub(super) fn poll_meters_at(&mut self, now: Instant) {
        if self.runtime() != MixerRuntimeState::Active {
            self.meter_frame = None;
            return;
        }
        if now < self.next_meter_read {
            return;
        }
        self.next_meter_read = now + READ_INTERVAL;
        if let Some(block) = self.attempt.as_mut().and_then(|attempt| attempt.host.take_meters()) {
            self.meter_sequence = self.meter_sequence.saturating_add(1);
            let sources = self.meter_frame.take().map_or_else(Vec::new, |(frame, _)| frame.sources);
            self.meter_frame = Some((frame(&block, self.meter_sequence, sources), now));
        }
    }

    pub(crate) fn reconcile_meter_sources(&mut self, profile: &MixerProfile) {
        if let Some((frame, _)) = &self.meter_frame
            && (frame.sources.len() != profile.sources.len()
                || frame.sources.iter().any(|reading| profile.source(reading.source).is_none()))
        {
            self.meter_frame = None;
            self.next_meter_read = Instant::now();
        }
    }

    pub(crate) fn meter_snapshot(&self) -> MeterSnapshot {
        self.meter_snapshot_at(Instant::now())
    }

    pub(super) fn meter_snapshot_at(&self, now: Instant) -> MeterSnapshot {
        match self.runtime() {
            MixerRuntimeState::Inactive { reason } => MeterSnapshot::Unavailable { reason },
            MixerRuntimeState::Active => match &self.meter_frame {
                Some((frame, observed)) if now.saturating_duration_since(*observed) <= MAX_AGE => {
                    MeterSnapshot::Live { frame: frame.clone() }
                }
                _ => MeterSnapshot::Waiting,
            },
        }
    }
}

fn frame(block: &BlockMeters, sequence: u64, mut sources: Vec<SourceLevels>) -> MeterFrame {
    sources.clear();
    sources.extend(
        block
            .sources()
            .iter()
            .map(|source| SourceLevels { source: source.source(), levels: levels(source.meter()) }),
    );
    MeterFrame {
        sequence,
        sources,
        outputs: std::array::from_fn(|index| {
            let endpoint = librewave_core::MIXER_OUTPUT_ENDPOINTS[index];
            levels(block.endpoint(endpoint).expect("engine meters cover every output"))
        }),
    }
}

fn levels(meter: StereoMeter) -> StereoLevels {
    StereoLevels {
        peak_left: amplitude(meter.left().peak()),
        peak_right: amplitude(meter.right().peak()),
        rms_left: amplitude(meter.left().rms()),
        rms_right: amplitude(meter.right().rms()),
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn amplitude(value: f32) -> u32 {
    (f64::from(value) * 1_000_000.).round().min(f64::from(u32::MAX)) as u32
}
