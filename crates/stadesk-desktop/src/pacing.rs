use std::time::{Duration, Instant};

const REST_PER_GRAB: u32 = 2;
const QUIET_GRABS: u32 = 30;
const QUIET_INTERVAL: Duration = Duration::from_millis(100);
const LONGEST_REST: Duration = Duration::from_millis(250);

pub(crate) struct GrabPacing {
    shortest: Duration,
    next: Option<Instant>,
    unchanged: u32,
}

impl GrabPacing {
    pub(crate) fn new(max_frame_rate: u32) -> Self {
        Self {
            shortest: Duration::from_secs(1) / max_frame_rate.max(1),
            next: None,
            unchanged: 0,
        }
    }

    pub(crate) fn wait(&self, now: Instant) -> Duration {
        self.next
            .map_or(Duration::ZERO, |next| next.saturating_duration_since(now))
    }

    pub(crate) fn grabbed(&mut self, begun: Instant, finished: Instant, changed: bool) {
        self.unchanged = if changed {
            0
        } else {
            self.unchanged.saturating_add(1)
        };
        let cost = finished.saturating_duration_since(begun);
        let mut interval = (cost * REST_PER_GRAB).min(LONGEST_REST).max(self.shortest);
        if self.unchanged >= QUIET_GRABS {
            interval = interval.max(QUIET_INTERVAL);
        }
        self.next = Some(begun + interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn a_cheap_grab_keeps_the_requested_rate() {
        let start = Instant::now();
        let mut pacing = GrabPacing::new(50);
        assert_eq!(pacing.wait(start), Duration::ZERO);
        pacing.grabbed(start, start + ms(3), true);
        assert_eq!(pacing.wait(start + ms(3)), ms(17));
        assert_eq!(pacing.wait(start + ms(40)), Duration::ZERO);
    }

    #[test]
    fn an_expensive_grab_leaves_half_of_the_time_to_the_computer() {
        let start = Instant::now();
        let mut pacing = GrabPacing::new(30);
        pacing.grabbed(start, start + ms(60), true);
        assert_eq!(pacing.wait(start + ms(60)), ms(60));
        pacing.grabbed(start, start + ms(900), true);
        assert_eq!(pacing.wait(start), LONGEST_REST);
    }

    #[test]
    fn a_still_screen_is_polled_slowly_until_it_changes() {
        let start = Instant::now();
        let mut pacing = GrabPacing::new(50);
        for _ in 1..QUIET_GRABS {
            pacing.grabbed(start, start, false);
            assert_eq!(pacing.wait(start), ms(20));
        }
        pacing.grabbed(start, start, false);
        assert_eq!(pacing.wait(start), QUIET_INTERVAL);
        pacing.grabbed(start, start, true);
        assert_eq!(pacing.wait(start), ms(20));
    }
}
