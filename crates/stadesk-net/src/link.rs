use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BASELINE_SPAN: Duration = Duration::from_secs(5);
const BASELINE_SPANS: usize = 6;
const QUEUE_TARGET: Duration = Duration::from_millis(80);
const UNSENT_BYTES: u64 = 32 * 1024;
const SMALLEST_WINDOW: u64 = 48 * 1024;
const LARGEST_WINDOW: u64 = 256 * 1024;
const SMALLEST_FITTED_WINDOW: u64 = 16 * 1024;
const FITTED_MARGIN: Duration = Duration::from_millis(60);
const FIT_SAMPLES: usize = 13;
const PEAK_DECAY: f64 = 0.99;
pub(crate) const IDLE_WINDOW: u32 = 64 * 1024;
const WIDENING_PER_STEP: f64 = 1.06;
pub const WINDOW_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Baseline {
    spans: VecDeque<(Instant, Duration)>,
}

impl Baseline {
    fn observe(&mut self, now: Instant, round_trip: Duration) -> Duration {
        match self.spans.back_mut() {
            Some((started, lowest)) if now.duration_since(*started) < BASELINE_SPAN => {
                *lowest = (*lowest).min(round_trip);
            }
            _ => {
                self.spans.push_back((now, round_trip));
                if self.spans.len() > BASELINE_SPANS {
                    self.spans.pop_front();
                }
            }
        }
        self.spans
            .iter()
            .map(|(_, lowest)| *lowest)
            .min()
            .unwrap_or(round_trip)
    }
}

pub struct LinkGauge {
    connection: quinn::Connection,
    baseline: Baseline,
    last_sent: Option<Instant>,
}

fn remaining_hold(queued: Duration, since_sent: Duration) -> Duration {
    queued
        .saturating_sub(QUEUE_TARGET)
        .saturating_sub(since_sent)
}

fn window_for(congestion_window: u64) -> u64 {
    congestion_window
        .saturating_add(UNSENT_BYTES)
        .clamp(SMALLEST_WINDOW, LARGEST_WINDOW)
}

#[derive(Default)]
pub struct WriteActivity(AtomicBool);

impl WriteActivity {
    pub async fn during<T>(&self, write: impl Future<Output = T>) -> T {
        self.0.store(true, Ordering::Relaxed);
        let outcome = write.await;
        self.0.store(false, Ordering::Relaxed);
        outcome
    }

    fn is_writing(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy)]
struct FlowSample {
    taken: Instant,
    sent_bytes: u64,
    writing: bool,
}

#[derive(Default)]
struct FlowWindow {
    samples: VecDeque<FlowSample>,
    peak: f64,
}

impl FlowWindow {
    fn observe(&mut self, sample: FlowSample) {
        self.samples.push_back(sample);
        if self.samples.len() > FIT_SAMPLES {
            self.samples.pop_front();
        }
    }

    fn flow(&mut self) -> Option<Flow> {
        if self.samples.len() < FIT_SAMPLES {
            return None;
        }
        let writing = self.samples.iter().filter(|sample| sample.writing).count();
        let (first, last) = (self.samples.front()?, self.samples.back()?);
        let seconds = last.taken.duration_since(first.taken).as_secs_f64();
        let bytes = last.sent_bytes.saturating_sub(first.sent_bytes);
        if seconds <= 0.0 {
            return None;
        }
        let rate = bytes as f64 / seconds;
        let saturated = writing * 2 >= self.samples.len();
        self.peak = if saturated {
            rate
        } else {
            rate.max(self.peak * PEAK_DECAY)
        };
        Some(Flow {
            rate: self.peak,
            saturated,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Flow {
    rate: f64,
    saturated: bool,
}

fn fitted_window(rate: f64, round_trip: Duration) -> u64 {
    (rate * (round_trip + FITTED_MARGIN).as_secs_f64() * 1.25) as u64
}

fn next_window(current: u64, flow: Option<Flow>, round_trip: Duration, widest: u64) -> u64 {
    let Some(flow) = flow else {
        return current;
    };
    let fitted = fitted_window(flow.rate, round_trip);
    if flow.saturated {
        return fitted.clamp(SMALLEST_FITTED_WINDOW, widest);
    }
    let widened = (current as f64 * WIDENING_PER_STEP) as u64;
    widened.min(fitted.clamp(u64::from(IDLE_WINDOW), widest))
}

pub struct SendWindow {
    connection: quinn::Connection,
    window: u64,
    baseline: Baseline,
    flow: FlowWindow,
}

impl SendWindow {
    pub fn new(connection: quinn::Connection) -> Self {
        Self {
            connection,
            window: u64::from(IDLE_WINDOW),
            baseline: Baseline::default(),
            flow: FlowWindow::default(),
        }
    }

    pub fn fit(&mut self, now: Instant, activity: &WriteActivity) -> Option<Flow> {
        let stats = self.connection.stats();
        let round_trip = self.baseline.observe(now, stats.path.rtt);
        self.flow.observe(FlowSample {
            taken: now,
            sent_bytes: stats.udp_tx.bytes,
            writing: activity.is_writing(),
        });
        let flow = self.flow.flow();
        self.window = next_window(self.window, flow, round_trip, LARGEST_WINDOW);
        self.connection
            .set_send_window(self.window.min(window_for(stats.path.cwnd)));
        flow
    }
}

pub struct ReceiveWindow {
    connection: quinn::Connection,
    window: u64,
    baseline: Baseline,
    widest: u64,
}

impl ReceiveWindow {
    pub fn new(connection: quinn::Connection, widest: u64) -> Self {
        Self {
            connection,
            window: u64::from(IDLE_WINDOW),
            baseline: Baseline::default(),
            widest,
        }
    }

    pub fn fit(&mut self, now: Instant, onward: Option<Flow>, shared: Option<u64>) {
        let round_trip = self.baseline.observe(now, self.connection.rtt());
        self.window = next_window(self.window, onward, round_trip, self.widest);
        let window = shared.unwrap_or(self.window);
        self.connection
            .set_receive_window(quinn::VarInt::from_u64(window).unwrap_or(quinn::VarInt::MAX));
    }
}

impl LinkGauge {
    pub fn new(connection: quinn::Connection) -> Self {
        Self {
            connection,
            baseline: Baseline::default(),
            last_sent: None,
        }
    }

    pub fn sent(&mut self, now: Instant) {
        self.last_sent = Some(now);
    }

    pub fn hold(&mut self, now: Instant) -> Duration {
        let round_trip = self.connection.rtt();
        let queued = round_trip.saturating_sub(self.baseline.observe(now, round_trip));
        self.last_sent.map_or(Duration::ZERO, |sent| {
            remaining_hold(queued, now.duration_since(sent))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    #[test]
    fn a_short_queue_never_holds_a_frame() {
        assert_eq!(remaining_hold(ms(0), ms(0)), ms(0));
        assert_eq!(remaining_hold(QUEUE_TARGET, ms(0)), ms(0));
    }

    #[test]
    fn a_long_queue_holds_only_until_it_had_time_to_drain() {
        assert_eq!(remaining_hold(ms(580), ms(0)), ms(500));
        assert_eq!(remaining_hold(ms(580), ms(200)), ms(300));
        assert_eq!(remaining_hold(ms(580), ms(900)), ms(0));
    }

    #[test]
    fn a_permanently_slower_route_becomes_the_new_baseline() {
        let start = Instant::now();
        let mut baseline = Baseline::default();
        assert_eq!(baseline.observe(start, ms(20)), ms(20));
        assert_eq!(baseline.observe(start + ms(100), ms(300)), ms(20));
        let mut now = start;
        for _ in 0..BASELINE_SPANS {
            now += BASELINE_SPAN;
            baseline.observe(now, ms(300));
        }
        assert_eq!(baseline.observe(now, ms(300)), ms(300));
    }

    #[test]
    fn the_send_buffer_follows_the_link_within_bounds() {
        assert_eq!(window_for(0), SMALLEST_WINDOW);
        assert_eq!(window_for(100_000), 100_000 + UNSENT_BYTES);
        assert_eq!(window_for(u64::MAX), LARGEST_WINDOW);
    }

    fn observed(bytes_per_sample: u64, writing: impl Fn(usize) -> bool) -> Flow {
        let start = Instant::now();
        let mut window = FlowWindow::default();
        for index in 0..FIT_SAMPLES {
            window.observe(FlowSample {
                taken: start + WINDOW_INTERVAL * index as u32,
                sent_bytes: bytes_per_sample * index as u64,
                writing: writing(index),
            });
        }
        window.flow().unwrap()
    }

    #[test]
    fn a_link_that_keeps_up_is_not_called_saturated() {
        assert!(!observed(10_000, |_| false).saturated);
        assert!(!observed(10_000, |index| index % 3 == 0).saturated);
        assert_eq!(FlowWindow::default().flow(), None);
    }

    #[test]
    fn a_saturated_link_reports_the_rate_it_really_carries() {
        let flow = observed(2_500, |_| true);
        assert!(flow.saturated);
        assert!((flow.rate - 125_000.0).abs() < 1.0);
    }

    #[test]
    fn a_saturated_window_narrows_at_once() {
        let slow = Flow {
            rate: 125_000.0,
            saturated: true,
        };
        assert_eq!(
            next_window(500_000, Some(slow), ms(0), 512_000),
            SMALLEST_FITTED_WINDOW
        );
    }

    #[test]
    fn an_idle_window_widens_step_by_step_and_only_as_far_as_the_link_was_used() {
        let idle = Flow {
            rate: 125_000.0,
            saturated: false,
        };
        assert_eq!(next_window(20_000, Some(idle), ms(40), 512_000), 21_200);
        assert_eq!(
            next_window(500_000, Some(idle), ms(40), 512_000),
            u64::from(IDLE_WINDOW)
        );
        assert_eq!(next_window(20_000, None, ms(40), 512_000), 20_000);
    }

    #[test]
    fn a_fitted_window_leaves_room_to_discover_a_faster_link() {
        let round_trip = ms(100);
        let rate = 1_000_000.0;
        let window = fitted_window(rate, round_trip) as f64;
        assert!(window / round_trip.as_secs_f64() > rate * 1.25);
    }
}
