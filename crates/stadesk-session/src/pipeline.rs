use std::time::{Duration, Instant};

use stadesk_codec::{CodecError, EncodedFrame, EncoderSettings, I420Frame, Vp9Encoder};
use stadesk_desktop::CapturedFrame;

use crate::source::bitrate_for;
use crate::tempo::Tempo;

const RATE_PERIOD: Duration = Duration::from_millis(500);
const RECOVERY_DELAY: Duration = Duration::from_secs(2);
const MIN_BITRATE_KBPS: u32 = 250;
const CONGESTED_SHARE: f64 = 0.25;
const CLEAR_SHARE: f64 = 0.05;
const LIMITED_SHARE: f64 = 0.6;
const KEYFRAME_SPACING: Duration = Duration::from_millis(500);
const CONGESTED_KEYFRAME_SPACING: Duration = Duration::from_secs(3);
const REFINEMENTS: u32 = 30;
const REFINEMENT_INTERVAL: Duration = Duration::from_millis(40);
const IDLE_INTERVAL: Duration = Duration::from_secs(2);
const CONGESTED_STARTUP_FACTOR: u32 = 4;
const FULL_QUANTIZERS: (u32, u32) = (0, 63);
const COARSE_QUANTIZERS: (u32, u32) = (54, 63);
const SHARPENING_QUANTIZERS: [(u32, u32); 3] = [(42, 50), (32, 40), (0, 30)];
const LINK_PROOF: Duration = Duration::from_millis(70);
const STARTUP_KEYFRAMES: [Duration; 2] = [Duration::from_millis(1_500), Duration::from_secs(5)];

pub(crate) struct RateControl {
    ceiling: u32,
    bitrate: u32,
    period_started: Instant,
    blocked: Duration,
    held: Duration,
    bytes: usize,
    congested_at: Option<Instant>,
}

impl RateControl {
    pub(crate) fn new(ceiling: u32, now: Instant) -> Self {
        Self {
            ceiling,
            bitrate: ceiling,
            period_started: now,
            blocked: Duration::ZERO,
            held: Duration::ZERO,
            bytes: 0,
            congested_at: None,
        }
    }

    pub(crate) fn blocked_for(&mut self, blocked: Duration) {
        self.blocked += blocked;
    }

    pub(crate) fn held_for(&mut self, held: Duration) {
        self.held += held;
    }

    fn congested(&self, now: Instant) -> bool {
        let recently = self
            .congested_at
            .is_some_and(|at| now.duration_since(at) < RECOVERY_DELAY);
        recently || self.blocked >= RATE_PERIOD.mul_f64(CONGESTED_SHARE)
    }

    fn limited(&self) -> bool {
        f64::from(self.bitrate) < f64::from(self.ceiling) * LIMITED_SHARE
    }

    pub(crate) fn sent(&mut self, bytes: usize) {
        self.bytes += bytes;
    }

    pub(crate) fn update(&mut self, now: Instant) -> Option<u32> {
        let period = now.duration_since(self.period_started);
        if period < RATE_PERIOD {
            return None;
        }
        let seconds = period.as_secs_f64();
        let blocked_share = self.blocked.as_secs_f64() / seconds;
        let held_share = self.held.as_secs_f64() / seconds;
        let delivered_kbps = self.bytes as f64 * 8.0 / 1000.0 / seconds;
        self.period_started = now;
        self.blocked = Duration::ZERO;
        self.held = Duration::ZERO;
        self.bytes = 0;
        let current = f64::from(self.bitrate);
        let wanted = if blocked_share > CONGESTED_SHARE {
            self.congested_at = Some(now);
            (current * 0.85).min(delivered_kbps * 0.8)
        } else if held_share > CONGESTED_SHARE {
            self.congested_at = Some(now);
            current * 0.85
        } else if blocked_share + held_share < CLEAR_SHARE
            && self
                .congested_at
                .is_none_or(|at| now.duration_since(at) >= RECOVERY_DELAY)
        {
            current * 1.08
        } else {
            current
        };
        let next = (wanted as u32).clamp(MIN_BITRATE_KBPS.min(self.ceiling), self.ceiling);
        if next == self.bitrate {
            return None;
        }
        self.bitrate = next;
        Some(next)
    }
}

struct Active {
    encoder: Vp9Encoder,
    image: I420Frame,
    shown: CapturedFrame,
}

pub(crate) struct Encoded {
    pub(crate) resized: Option<(u32, u32)>,
    pub(crate) packets: Vec<EncodedFrame>,
}

#[derive(Clone, Copy)]
struct Sharpening {
    since: Instant,
    step: usize,
}

pub(crate) struct Pipeline {
    active: Option<Active>,
    rate: RateControl,
    last_keyframe: Option<Instant>,
    last_encoded: Option<Instant>,
    refinements: u32,
    tempo: Tempo,
    stream_started: Instant,
    startup_keyframes: usize,
    viewer_recovers: bool,
    sharpening: Option<Sharpening>,
}

impl Pipeline {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            active: None,
            rate: RateControl::new(MIN_BITRATE_KBPS, now),
            last_keyframe: None,
            last_encoded: None,
            refinements: 0,
            tempo: Tempo::new(),
            stream_started: now,
            startup_keyframes: 0,
            viewer_recovers: false,
            sharpening: None,
        }
    }

    pub(crate) fn set_viewer_recovers(&mut self, recovers: bool) {
        self.viewer_recovers = recovers;
    }

    pub(crate) fn blocked_for(&mut self, blocked: Duration) {
        self.rate.blocked_for(blocked);
    }

    pub(crate) fn held_for(&mut self, held: Duration) {
        self.rate.held_for(held);
    }

    pub(crate) fn pause(&self, now: Instant) -> Duration {
        self.tempo.pause(now)
    }

    pub(crate) fn poll_interval(&self, longest: Duration) -> Duration {
        if self.refinements > 0 {
            REFINEMENT_INTERVAL.min(longest)
        } else {
            longest
        }
    }

    fn startup_keyframe_due(&self, now: Instant) -> bool {
        if self.viewer_recovers {
            return false;
        }
        STARTUP_KEYFRAMES
            .get(self.startup_keyframes)
            .is_some_and(|after| {
                let waited = now.duration_since(self.stream_started);
                waited >= *after * CONGESTED_STARTUP_FACTOR
                    || (waited >= *after && !self.rate.congested(now))
            })
    }

    pub(crate) fn declines_keyframe(&self, now: Instant) -> bool {
        self.rate.congested(now) && !self.may_force_keyframe(now)
    }

    fn may_force_keyframe(&self, now: Instant) -> bool {
        let spacing = if self.rate.congested(now) {
            CONGESTED_KEYFRAME_SPACING
        } else {
            KEYFRAME_SPACING
        };
        self.last_keyframe
            .is_none_or(|at| now.duration_since(at) >= spacing)
    }

    pub(crate) fn changed(
        &mut self,
        frame: CapturedFrame,
        timestamp_ms: i64,
        keyframe_wanted: bool,
    ) -> Result<Option<Encoded>, CodecError> {
        let begun = Instant::now();
        let same_size = self.active.as_ref().is_some_and(|active| {
            (active.shown.width, active.shown.height) == (frame.width, frame.height)
        });
        if !same_size {
            let (width, height) = (frame.width, frame.height);
            let bitrate = bitrate_for(width, height);
            let image = I420Frame::from_bgra(width, height, &frame.bgra, frame.stride())?;
            self.active = Some(Active {
                encoder: Vp9Encoder::new(EncoderSettings {
                    speed: self.tempo.speed(),
                    ..EncoderSettings::new(width, height, bitrate)
                })?,
                image,
                shown: frame,
            });
            self.rate = RateControl::new(bitrate, begun);
            self.last_keyframe = None;
            self.stream_started = begun;
            self.startup_keyframes = 0;
            self.refinements = REFINEMENTS;
            return self
                .encode(begun, timestamp_ms, true, Some((width, height)))
                .map(Some);
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(None);
        };
        let stride = frame.stride();
        let updated = active
            .image
            .update_from_bgra(&active.shown.bgra, &frame.bgra, stride)?;
        active.shown = frame;
        if !updated {
            return self.unchanged(timestamp_ms, keyframe_wanted);
        }
        self.refinements = REFINEMENTS;
        self.encode(begun, timestamp_ms, keyframe_wanted, None)
            .map(Some)
    }

    pub(crate) fn unchanged(
        &mut self,
        timestamp_ms: i64,
        keyframe_wanted: bool,
    ) -> Result<Option<Encoded>, CodecError> {
        if self.active.is_none() {
            return Ok(None);
        }
        let now = Instant::now();
        let keyframe_due =
            self.startup_keyframe_due(now) || (keyframe_wanted && self.may_force_keyframe(now));
        let idle = self
            .last_encoded
            .is_none_or(|at| now.duration_since(at) >= IDLE_INTERVAL);
        if !keyframe_due && !idle && self.refinements == 0 {
            return Ok(None);
        }
        self.refinements = self.refinements.saturating_sub(1);
        self.encode(now, timestamp_ms, keyframe_wanted, None)
            .map(Some)
    }

    fn encode(
        &mut self,
        begun: Instant,
        timestamp_ms: i64,
        keyframe_wanted: bool,
        resized: Option<(u32, u32)>,
    ) -> Result<Encoded, CodecError> {
        let startup = resized.is_none() && self.startup_keyframe_due(begun);
        let force = startup || (keyframe_wanted && self.may_force_keyframe(begun));
        let bitrate = self.rate.update(begun);
        let limited = self.rate.limited();
        let strained = limited || self.rate.congested(begun);
        let proven = self
            .sharpening
            .filter(|sharpening| begun.duration_since(sharpening.since) >= LINK_PROOF);
        let speed = self.tempo.choose_speed(begun, limited);
        let Some(active) = self.active.as_mut() else {
            return Ok(Encoded {
                resized,
                packets: Vec::new(),
            });
        };
        if let Some(bitrate) = bitrate {
            active.encoder.set_bitrate(bitrate)?;
        }
        if let Some(speed) = speed {
            active.encoder.set_speed(speed)?;
        }
        let coarse = resized.is_some() || (force && strained);
        let step = proven
            .filter(|_| !coarse && !strained)
            .map(|sharpening| sharpening.step);
        let (finest, coarsest) = if coarse {
            COARSE_QUANTIZERS
        } else {
            step.and_then(|step| SHARPENING_QUANTIZERS.get(step).copied())
                .unwrap_or(FULL_QUANTIZERS)
        };
        active.encoder.set_quantizer_range(finest, coarsest)?;
        let packets = active.encoder.encode(&active.image, timestamp_ms, force)?;
        self.rate
            .sent(packets.iter().map(|packet| packet.data.len()).sum());
        let finished = Instant::now();
        if packets.iter().any(|packet| packet.keyframe) {
            self.last_keyframe = Some(finished);
            self.startup_keyframes += usize::from(startup);
        }
        if coarse {
            self.sharpening = Some(Sharpening {
                since: finished,
                step: 0,
            });
            self.refinements = REFINEMENTS;
        } else if let Some(step) = step {
            self.sharpening = (step + 1 < SHARPENING_QUANTIZERS.len()).then_some(Sharpening {
                since: finished,
                step: step + 1,
            });
            self.refinements = REFINEMENTS;
        } else if strained {
            self.sharpening = None;
        }
        self.last_encoded = Some(finished);
        self.tempo.finished(begun, finished, limited);
        Ok(Encoded { resized, packets })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, shade: u8) -> CapturedFrame {
        CapturedFrame {
            width,
            height,
            bgra: vec![shade; (width * height * 4) as usize],
        }
    }

    fn keyframes(encoded: &Encoded) -> usize {
        encoded
            .packets
            .iter()
            .filter(|packet| packet.keyframe)
            .count()
    }

    #[test]
    fn a_still_desktop_answers_a_keyframe_request() {
        let mut pipeline = Pipeline::new(Instant::now());
        assert!(pipeline.unchanged(0, true).unwrap().is_none());
        let first = pipeline
            .changed(frame(64, 64, 9), 0, false)
            .unwrap()
            .unwrap();
        assert_eq!(first.resized, Some((64, 64)));
        assert_eq!(keyframes(&first), 1);
        std::thread::sleep(KEYFRAME_SPACING);
        let repeated = pipeline.unchanged(600, true).unwrap().unwrap();
        assert_eq!(repeated.resized, None);
        assert_eq!(keyframes(&repeated), 1);
    }

    #[test]
    fn viewers_that_never_ask_still_get_a_second_keyframe() {
        let mut pipeline = Pipeline::new(Instant::now());
        pipeline.changed(frame(64, 64, 1), 0, false).unwrap();
        std::thread::sleep(STARTUP_KEYFRAMES[0]);
        let repeated = pipeline.unchanged(1_500, false).unwrap().unwrap();
        assert_eq!(keyframes(&repeated), 1);
        let following = pipeline.unchanged(1_540, false).unwrap().unwrap();
        assert_eq!(keyframes(&following), 0);
    }

    #[test]
    fn a_viewer_that_recovers_itself_gets_no_unasked_keyframes() {
        let start = Instant::now();
        let mut pipeline = Pipeline::new(start);
        pipeline.set_viewer_recovers(true);
        assert!(!pipeline.startup_keyframe_due(start + Duration::from_secs(60)));
    }

    #[test]
    fn a_congested_link_postpones_but_never_loses_the_second_keyframe() {
        let start = Instant::now();
        let mut pipeline = Pipeline::new(start);
        pipeline.stream_started = start;
        let first = start + STARTUP_KEYFRAMES[0];
        assert!(pipeline.startup_keyframe_due(first));
        pipeline.blocked_for(RATE_PERIOD);
        assert!(!pipeline.startup_keyframe_due(first));
        let latest = start + STARTUP_KEYFRAMES[0] * CONGESTED_STARTUP_FACTOR;
        assert!(pipeline.startup_keyframe_due(latest));
    }

    #[test]
    fn a_congested_link_is_not_filled_with_requested_keyframes() {
        let start = Instant::now();
        let mut pipeline = Pipeline::new(start);
        pipeline.last_keyframe = Some(start);
        assert!(pipeline.may_force_keyframe(start + KEYFRAME_SPACING));
        pipeline.blocked_for(RATE_PERIOD);
        assert!(!pipeline.may_force_keyframe(start + KEYFRAME_SPACING));
        assert!(pipeline.declines_keyframe(start + KEYFRAME_SPACING));
        assert!(!pipeline.declines_keyframe(start + CONGESTED_KEYFRAME_SPACING));
        assert!(pipeline.may_force_keyframe(start + CONGESTED_KEYFRAME_SPACING));
    }

    #[test]
    fn repeated_requests_cannot_force_a_keyframe_storm() {
        let mut pipeline = Pipeline::new(Instant::now());
        pipeline.changed(frame(64, 64, 1), 0, false).unwrap();
        let forced: usize = (1..20u8)
            .filter_map(|shade| {
                pipeline
                    .changed(frame(64, 64, shade), i64::from(shade), true)
                    .unwrap()
            })
            .map(|encoded| keyframes(&encoded))
            .sum();
        assert_eq!(forced, 0);
    }

    #[test]
    fn identical_frames_stop_being_encoded_after_refinement() {
        let mut pipeline = Pipeline::new(Instant::now());
        pipeline.changed(frame(64, 64, 1), 0, false).unwrap();
        let encoded = (1..200)
            .filter(|index| {
                pipeline
                    .changed(frame(64, 64, 1), *index, false)
                    .unwrap()
                    .is_some()
            })
            .count();
        assert_eq!(encoded, REFINEMENTS as usize);
    }

    #[test]
    fn a_new_size_restarts_the_stream_with_a_keyframe() {
        let mut pipeline = Pipeline::new(Instant::now());
        pipeline.changed(frame(64, 64, 1), 0, false).unwrap();
        let resized = pipeline
            .changed(frame(96, 64, 1), 1, false)
            .unwrap()
            .unwrap();
        assert_eq!(resized.resized, Some((96, 64)));
        assert_eq!(keyframes(&resized), 1);
    }

    #[test]
    fn bitrate_drops_under_congestion_and_recovers_slowly() {
        let start = Instant::now();
        let mut rate = RateControl::new(4_000, start);
        rate.sent(100_000);
        assert_eq!(rate.update(start + Duration::from_millis(100)), None);
        rate.blocked_for(Duration::from_millis(300));
        let lowered = rate.update(start + RATE_PERIOD).unwrap();
        assert_eq!(lowered, 1_280);
        assert_eq!(rate.update(start + RATE_PERIOD * 2), None);
        let mut now = start + RATE_PERIOD * 5;
        let raised = rate.update(now).unwrap();
        assert!(raised > lowered && raised < lowered * 6 / 5);
        for _ in 0..40 {
            now += RATE_PERIOD;
            rate.update(now);
        }
        assert_eq!(rate.bitrate, 4_000);
        for _ in 0..20 {
            now += RATE_PERIOD;
            rate.blocked_for(RATE_PERIOD);
            rate.update(now);
        }
        assert_eq!(rate.bitrate, MIN_BITRATE_KBPS);
    }

    fn detailed_frame() -> CapturedFrame {
        let (width, height) = (640u32, 360u32);
        let mut value = 7u32;
        let bgra = (0..width * height)
            .flat_map(|_| {
                value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                [(value >> 24) as u8; 4]
            })
            .collect();
        CapturedFrame {
            width,
            height,
            bgra,
        }
    }

    fn bytes(encoded: &Encoded) -> usize {
        encoded.packets.iter().map(|packet| packet.data.len()).sum()
    }

    #[test]
    fn a_free_link_sharpens_the_coarse_first_picture_at_once() {
        let mut pipeline = Pipeline::new(Instant::now());
        let first = pipeline
            .changed(detailed_frame(), 0, false)
            .unwrap()
            .unwrap();
        let mut sharp = first;
        let first = bytes(&sharp);
        for step in 0..SHARPENING_QUANTIZERS.len() {
            assert_eq!(pipeline.sharpening.map(|state| state.step), Some(step));
            std::thread::sleep(LINK_PROOF);
            sharp = pipeline.unchanged(80, false).unwrap().unwrap();
            assert_eq!(keyframes(&sharp), 0);
        }
        assert!(pipeline.sharpening.is_none());
        assert!(bytes(&sharp) > first, "{} {first}", bytes(&sharp));
        std::thread::sleep(REFINEMENT_INTERVAL);
        let settled = pipeline.unchanged(120, false).unwrap().unwrap();
        assert!(bytes(&settled) < bytes(&sharp) / 4);
    }

    #[test]
    fn a_strained_link_never_receives_the_large_sharpening_frame() {
        let mut pipeline = Pipeline::new(Instant::now());
        let first = pipeline
            .changed(detailed_frame(), 0, false)
            .unwrap()
            .unwrap();
        pipeline.blocked_for(RATE_PERIOD);
        std::thread::sleep(LINK_PROOF);
        let next = pipeline.unchanged(80, false).unwrap().unwrap();
        assert!(pipeline.sharpening.is_none());
        assert!(
            bytes(&next) < bytes(&first),
            "{} {}",
            bytes(&next),
            bytes(&first)
        );
    }

    #[test]
    fn a_held_link_lowers_the_bitrate_step_by_step() {
        let start = Instant::now();
        let mut rate = RateControl::new(4_000, start);
        rate.held_for(Duration::from_millis(400));
        assert_eq!(rate.update(start + RATE_PERIOD), Some(3_400));
        assert!(rate.congested(start + RATE_PERIOD));
        assert_eq!(rate.update(start + RATE_PERIOD * 2), None);
    }
}
