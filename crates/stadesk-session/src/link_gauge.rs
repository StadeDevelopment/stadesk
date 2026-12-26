use std::collections::VecDeque;
use std::time::{Duration, Instant};

const BASELINE_SPAN: Duration = Duration::from_secs(5);
const BASELINE_SPANS: usize = 6;
const QUEUE_TARGET: Duration = Duration::from_millis(80);
const UNSENT_BYTES: u64 = 32 * 1024;
const SMALLEST_WINDOW: u64 = 48 * 1024;
const LARGEST_WINDOW: u64 = 256 * 1024;
pub(crate) const WINDOW_INTERVAL: Duration = Duration::from_millis(20);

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

pub(crate) struct LinkGauge {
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

pub(crate) fn fit_send_window(connection: &quinn::Connection) {
    connection.set_send_window(window_for(connection.stats().path.cwnd));
}

impl LinkGauge {
    pub(crate) fn new(connection: quinn::Connection) -> Self {
        Self {
            connection,
            baseline: Baseline {
                spans: VecDeque::new(),
            },
            last_sent: None,
        }
    }

    pub(crate) fn sent(&mut self, now: Instant) {
        self.last_sent = Some(now);
    }

    pub(crate) fn hold(&mut self, now: Instant) -> Duration {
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
        let mut baseline = Baseline {
            spans: VecDeque::new(),
        };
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
}
