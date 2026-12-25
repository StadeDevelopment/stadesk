use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use stadesk_desktop::InputEvent;

const CAPACITY: usize = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputCommand {
    Event(InputEvent),
    Resize(u32, u32),
}

#[derive(Default)]
struct State {
    commands: VecDeque<InputCommand>,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct InputQueue {
    state: Mutex<State>,
    ready: Condvar,
}

impl InputQueue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn push(&self, command: InputCommand) -> bool {
        let mut state = self.lock();
        if state.closed {
            return true;
        }
        let is_move = |command: &InputCommand| {
            matches!(command, InputCommand::Event(InputEvent::PointerMove { .. }))
        };
        if is_move(&command)
            && let Some(last) = state.commands.back_mut()
            && is_move(last)
        {
            *last = command;
            return true;
        }
        if state.commands.len() >= CAPACITY {
            return false;
        }
        state.commands.push_back(command);
        self.ready.notify_one();
        true
    }

    pub(crate) fn pop(&self) -> Option<InputCommand> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(command) = state.commands.pop_front() {
                return Some(command);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stadesk_desktop::PointerButton;

    fn moved(x: u32) -> InputCommand {
        InputCommand::Event(InputEvent::PointerMove { x, y: 1 })
    }

    fn press(pressed: bool) -> InputCommand {
        InputCommand::Event(InputEvent::PointerButton {
            button: PointerButton::Left,
            pressed,
        })
    }

    #[test]
    fn waiting_moves_collapse_but_never_cross_a_button() {
        let queue = InputQueue::default();
        for command in [
            moved(1),
            moved(2),
            press(true),
            moved(3),
            moved(4),
            press(false),
        ] {
            assert!(queue.push(command));
        }
        let drained: Vec<_> = (0..4).filter_map(|_| queue.pop()).collect();
        assert_eq!(drained, [moved(2), press(true), moved(4), press(false)]);
    }

    #[test]
    fn a_flood_of_buttons_is_refused_instead_of_growing() {
        let queue = InputQueue::default();
        let accepted = (0..CAPACITY * 2)
            .filter(|index| queue.push(press(index % 2 == 0)))
            .count();
        assert_eq!(accepted, CAPACITY);
    }

    #[test]
    fn closing_wakes_the_consumer() {
        let queue = std::sync::Arc::new(InputQueue::default());
        let consumer = std::sync::Arc::clone(&queue);
        let handle = std::thread::spawn(move || consumer.pop());
        queue.close();
        assert_eq!(handle.join().unwrap(), None);
    }
}
