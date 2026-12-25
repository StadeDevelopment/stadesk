use std::time::{Duration, Instant};

const QUICK_SPEED: i32 = 9;
const BALANCED_SPEED: i32 = 8;
const THOROUGH_SPEED: i32 = 7;
const SPEED_HOLD: Duration = Duration::from_secs(3);
const EFFORT_BUDGET: Duration = Duration::from_millis(25);
const SMOOTH_WORK: Duration = Duration::from_millis(6);
const SMOOTH_INTERVAL: Duration = Duration::from_micros(16_600);
const NORMAL_INTERVAL: Duration = Duration::from_micros(33_200);
const WORK_PER_REST: u32 = 4;
const LONGEST_REST: Duration = Duration::from_millis(250);

pub(crate) struct Tempo {
    quick_work: Option<Duration>,
    speed: i32,
    speed_changed: Option<Instant>,
    resume_at: Option<Instant>,
}

fn relative_cost(speed: i32) -> f64 {
    match speed {
        THOROUGH_SPEED => 2.7,
        BALANCED_SPEED => 2.1,
        _ => 1.0,
    }
}

impl Tempo {
    pub(crate) fn new() -> Self {
        Self {
            quick_work: None,
            speed: QUICK_SPEED,
            speed_changed: None,
            resume_at: None,
        }
    }

    pub(crate) fn speed(&self) -> i32 {
        self.speed
    }

    pub(crate) fn pause(&self, now: Instant) -> Duration {
        self.resume_at
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }

    pub(crate) fn finished(&mut self, begun: Instant, finished: Instant, link_limited: bool) {
        let work = finished.saturating_duration_since(begun);
        let quick = work.div_f64(relative_cost(self.speed));
        let smoothed = self
            .quick_work
            .map_or(quick, |previous| (previous * 7 + quick) / 8);
        self.quick_work = Some(smoothed);
        let interval = if smoothed <= SMOOTH_WORK && !link_limited {
            SMOOTH_INTERVAL
        } else {
            NORMAL_INTERVAL
        };
        let rested = finished + (work / WORK_PER_REST).min(LONGEST_REST);
        let scheduled = self
            .resume_at
            .filter(|at| *at <= begun && begun.duration_since(*at) < interval / 2)
            .unwrap_or(begun);
        self.resume_at = Some(rested.max(scheduled + interval));
    }

    pub(crate) fn choose_speed(&mut self, now: Instant, link_limited: bool) -> Option<i32> {
        let settled = self
            .speed_changed
            .is_none_or(|at| now.duration_since(at) >= SPEED_HOLD);
        let work = self.quick_work?;
        if !settled {
            return None;
        }
        let affordable = |speed| work.mul_f64(relative_cost(speed)) <= EFFORT_BUDGET;
        let wanted = if !link_limited {
            QUICK_SPEED
        } else if affordable(THOROUGH_SPEED) {
            THOROUGH_SPEED
        } else if affordable(BALANCED_SPEED) {
            BALANCED_SPEED
        } else {
            QUICK_SPEED
        };
        if wanted == self.speed {
            return None;
        }
        self.speed = wanted;
        self.speed_changed = Some(now);
        Some(wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn after(work: Duration, link_limited: bool) -> (Tempo, Instant) {
        let start = Instant::now();
        let mut tempo = Tempo::new();
        tempo.finished(start, start + work, link_limited);
        (tempo, start)
    }

    #[test]
    fn a_strong_computer_reaches_sixty_frames_only_on_a_free_link() {
        let (free, start) = after(ms(4), false);
        assert_eq!(free.pause(start), SMOOTH_INTERVAL);
        let (limited, start) = after(ms(4), true);
        assert_eq!(limited.pause(start), NORMAL_INTERVAL);
    }

    #[test]
    fn a_middling_computer_keeps_thirty_frames() {
        let (tempo, start) = after(ms(20), false);
        assert_eq!(tempo.pause(start), NORMAL_INTERVAL);
    }

    #[test]
    fn a_late_wake_up_does_not_lower_the_frame_rate() {
        let (mut tempo, start) = after(ms(10), false);
        let mut woke = start;
        for frame in 1..=30u32 {
            woke = start + NORMAL_INTERVAL * frame + ms(8);
            tempo.finished(woke, woke + ms(10), false);
        }
        assert_eq!(tempo.pause(woke), NORMAL_INTERVAL - ms(8));
        let idle = woke + ms(5_000);
        tempo.finished(idle, idle + ms(10), false);
        assert_eq!(tempo.pause(idle), NORMAL_INTERVAL);
    }

    #[test]
    fn a_weak_computer_rests_without_halving_the_frame_rate() {
        let (tempo, start) = after(ms(40), false);
        assert_eq!(tempo.pause(start), ms(50));
        let (stuck, start) = after(ms(5_000), false);
        assert_eq!(stuck.pause(start), ms(5_000) + LONGEST_REST);
    }

    #[test]
    fn a_limited_link_buys_better_compression_when_the_computer_can_afford_it() {
        let (mut strong, start) = after(ms(5), true);
        assert_eq!(strong.choose_speed(start, true), Some(THOROUGH_SPEED));
        let (mut middling, start) = after(ms(11), true);
        assert_eq!(middling.choose_speed(start, true), Some(BALANCED_SPEED));
        let (mut weak, start) = after(ms(20), true);
        assert_eq!(weak.choose_speed(start, true), None);
        assert_eq!(weak.speed(), QUICK_SPEED);
    }

    #[test]
    fn the_speed_does_not_flap() {
        let (mut tempo, start) = after(ms(5), true);
        assert_eq!(tempo.choose_speed(start, true), Some(THOROUGH_SPEED));
        for _ in 0..40 {
            tempo.finished(start, start + ms(5).mul_f64(2.7), true);
        }
        assert_eq!(tempo.choose_speed(start + ms(500), false), None);
        assert_eq!(tempo.choose_speed(start + SPEED_HOLD, true), None);
        assert_eq!(
            tempo.choose_speed(start + SPEED_HOLD, false),
            Some(QUICK_SPEED)
        );
    }
}
