use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const ANNOUNCEMENT_GAP: Duration = Duration::from_millis(20);

pub(crate) struct KeyframeDemand {
    wanted: AtomicBool,
    self_recovering: AtomicBool,
}

impl KeyframeDemand {
    pub(crate) fn new() -> Self {
        Self {
            wanted: AtomicBool::new(true),
            self_recovering: AtomicBool::new(false),
        }
    }

    pub(crate) fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Acquire)
    }

    pub(crate) fn satisfied(&self) {
        self.wanted.store(false, Ordering::Release);
    }

    pub(crate) fn viewer_recovers(&self) -> bool {
        self.self_recovering.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(crate) struct RequestReader {
    messages: u32,
    first_request: Option<Instant>,
}

impl RequestReader {
    pub(crate) fn other_message(&mut self) {
        self.messages = self.messages.saturating_add(1);
    }

    pub(crate) fn request(&mut self, now: Instant, demand: &KeyframeDemand) {
        self.messages = self.messages.saturating_add(1);
        let announced = self.messages == 2
            && self
                .first_request
                .is_some_and(|first| now.duration_since(first) <= ANNOUNCEMENT_GAP);
        if announced {
            demand.self_recovering.store(true, Ordering::Release);
            demand.wanted.store(false, Ordering::Release);
            return;
        }
        if self.messages == 1 {
            self.first_request = Some(now);
        }
        demand.wanted.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> (KeyframeDemand, RequestReader, Instant) {
        let demand = KeyframeDemand::new();
        assert!(demand.wanted());
        demand.satisfied();
        (demand, RequestReader::default(), Instant::now())
    }

    #[test]
    fn two_opening_requests_announce_a_viewer_that_recovers_itself() {
        let (demand, mut reader, now) = started();
        reader.request(now, &demand);
        reader.request(now + Duration::from_millis(1), &demand);
        assert!(demand.viewer_recovers());
        assert!(!demand.wanted());
        reader.request(now + Duration::from_millis(2), &demand);
        assert!(demand.wanted());
    }

    #[test]
    fn an_older_viewer_is_answered_and_never_mistaken() {
        let (demand, mut reader, now) = started();
        reader.request(now, &demand);
        assert!(demand.wanted());
        reader.request(now + Duration::from_millis(33), &demand);
        assert!(demand.wanted());
        assert!(!demand.viewer_recovers());

        let (demand, mut reader, now) = started();
        reader.other_message();
        reader.request(now, &demand);
        reader.request(now, &demand);
        assert!(demand.wanted());
        assert!(!demand.viewer_recovers());
    }
}
