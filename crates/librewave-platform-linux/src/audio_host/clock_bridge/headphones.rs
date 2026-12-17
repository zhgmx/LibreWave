use super::{
    BridgeBuildError, BridgeClockDomain, BridgeError, Consumer, RateMatcher, RateMatcherConfig,
    WAVE3_PLAYBACK_CHANNELS, allocate_zeroed, map_peek,
};

pub(super) const HEADPHONE_CHANNELS: usize = WAVE3_PLAYBACK_CHANNELS * 2;
const PLAYBACK: BridgeClockDomain = BridgeClockDomain::WavePlayback;
const FILL_CORRECTION: f64 = 0.04;
const MAX_RATIO_STEP: f64 = 0.0003;

impl Consumer<HEADPHONE_CHANNELS> {
    pub(super) fn peek_regular(
        &mut self,
        skip: usize,
        output: &mut [f32],
    ) -> Result<super::spsc::PreparedRead<'_, HEADPHONE_CHANNELS>, super::RingPeekError> {
        self.peek_frames(skip, output, |[l, r, _, _]| [l, r])
    }

    fn read_early(&mut self, skip: usize, output: &mut [f32]) -> Result<(), BridgeError> {
        let _ = self
            .peek_frames(skip, output, |[_, _, l, r]| [l, r])
            .map_err(|error| map_peek(error, PLAYBACK))?;
        Ok(())
    }

    fn silent_prefix(
        &mut self,
        start: usize,
        frames: usize,
        scratch: &mut [f32],
    ) -> Result<usize, BridgeError> {
        let mut silent = 0;
        while silent < frames {
            let n = (frames - silent).min(scratch.len() / WAVE3_PLAYBACK_CHANNELS);
            let block = &mut scratch[..n * WAVE3_PLAYBACK_CHANNELS];
            self.read_early(start + silent, block)?;
            if let Some(offset) = block.iter().position(|&sample| sample != 0.0) {
                return Ok(silent + offset / WAVE3_PLAYBACK_CHANNELS);
            }
            silent += n;
        }
        Ok(silent)
    }
}

pub(super) struct PlaybackWindow {
    pub fill: usize,
    pub skip_frames: usize,
    pub input_frames: usize,
    pub period_frames: usize,
    pub quantum: usize,
    pub measured: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct HeadphoneCursor {
    lead: usize,
    concealed: usize,
    tail: usize,
    ratio: f64,
}

pub(super) struct HeadphonePlayback {
    matcher: RateMatcher,
    output: Vec<f32>,
    pub(super) cursor: HeadphoneCursor,
}

impl HeadphonePlayback {
    pub(super) fn new(
        config: RateMatcherConfig,
        output_samples: usize,
    ) -> Result<Self, BridgeBuildError> {
        let fault = |error| BridgeBuildError::RateMatcher { domain: PLAYBACK, error };
        let mut matcher = RateMatcher::new(config).map_err(fault)?;
        matcher.warm().map_err(fault)?;
        let cursor = HeadphoneCursor { lead: 0, concealed: 0, tail: 0, ratio: 1.0 };
        Ok(Self { matcher, output: allocate_zeroed(output_samples)?, cursor })
    }

    pub(super) fn prepare(
        &mut self,
        queue: &mut Consumer<HEADPHONE_CHANNELS>,
        scratch: &mut [f32],
        window: &PlaybackWindow,
    ) -> Result<HeadphoneCursor, BridgeError> {
        let period = window.period_frames;
        let target = period * 2 + period.max(window.quantum);
        let queued = window.fill - window.skip_frames;
        let mut next = self.cursor;
        let pending = queued.saturating_sub(next.lead);
        let idle = next.tail == 0;
        let due = if idle {
            pending
                .saturating_sub(target - period)
                .max(window.input_frames.saturating_sub(next.lead))
        } else {
            next.concealed.min(pending)
        };
        let silent = queue.silent_prefix(window.skip_frames + next.lead, due, scratch)?;
        if idle && silent == due {
            next.lead = (next.lead + silent).saturating_sub(window.input_frames);
            next.concealed = 0;
            next.ratio = window.measured.unwrap_or(1.0);
            return Ok(next);
        }
        next.lead += if idle { silent.min(pending.saturating_sub(target)) } else { silent };
        let lead = next.lead;
        let available = queued.saturating_sub(lead);
        let ratio = self.playback_ratio(available, target, window.measured);
        let asrc = |error| BridgeError::Asrc { domain: PLAYBACK, error };
        let tail = self.matcher.output_delay_frames() * 2 + period;
        let cycle = self.matcher.prepare(period, ratio, &mut self.output).map_err(asrc)?;
        let frames = cycle.input_frames();
        let valid = available.min(frames);
        let samples = &mut scratch[..frames * WAVE3_PLAYBACK_CHANNELS];
        let (audio, silence) = samples.split_at_mut(valid * WAVE3_PLAYBACK_CHANNELS);
        if valid != 0 {
            queue.read_early(window.skip_frames + lead, audio)?;
        }
        silence.fill(0.0);
        cycle.process(samples).map_err(asrc)?;
        next.tail =
            if samples.iter().any(|&s| s != 0.0) { tail } else { next.tail.saturating_sub(period) };
        next.lead = (lead + valid).saturating_sub(window.input_frames);
        next.concealed = if silent == pending { next.concealed.saturating_sub(silent) } else { 0 };
        next.concealed += frames - valid;
        next.ratio = ratio;
        Ok(next)
    }

    #[allow(clippy::cast_precision_loss)]
    fn playback_ratio(&self, available: usize, target: usize, measured: Option<f64>) -> f64 {
        let Some(clock) = measured else {
            return 1.0;
        };
        let bounds = self.matcher.config().ratio_bounds();
        let error = 1.0 - available as f64 / target as f64;
        let goal =
            (clock * (1.0 + FILL_CORRECTION * error)).clamp(bounds.minimum(), bounds.maximum());
        self.cursor.ratio + (goal - self.cursor.ratio).clamp(-MAX_RATIO_STEP, MAX_RATIO_STEP)
    }

    pub(super) fn combine(&self, next: HeadphoneCursor, normal: &mut [f32]) {
        if self.cursor.tail != 0 || next.tail != 0 {
            for (sample, quick) in normal.iter_mut().zip(&self.output) {
                *sample += quick;
            }
        }
    }
}
