use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use quinn::{Connection, RecvStream, SendStream};
use stadesk_net::{RECEIVE_WINDOW, ReceiveWindow, SendWindow, WINDOW_INTERVAL, WriteActivity};
use tokio::time::sleep;

const CHUNK_BYTES: usize = 8 * 1024;

#[derive(Default)]
pub(crate) struct RelayCount(AtomicU32);

impl RelayCount {
    pub(crate) fn enter(&self) -> RelayPresence<'_> {
        self.0.fetch_add(1, Ordering::Relaxed);
        RelayPresence(self)
    }

    fn shared_window(&self) -> Option<u64> {
        match self.0.load(Ordering::Relaxed) {
            0 | 1 => None,
            relays => Some(u64::from(relays) * u64::from(RECEIVE_WINDOW)),
        }
    }
}

pub(crate) struct RelayPresence<'a>(&'a RelayCount);

impl Drop for RelayPresence<'_> {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) struct Source<'a> {
    pub(crate) connection: Connection,
    pub(crate) stream: RecvStream,
    pub(crate) relays: &'a RelayCount,
}

pub(crate) async fn pipe(from: Source<'_>, connection: Connection, to: SendStream) {
    let activity = WriteActivity::default();
    let source = from.connection.clone();
    tokio::select! {
        () = forward(from.stream, to, &activity) => {}
        () = fit(source, connection, from.relays, &activity) => {}
    }
}

async fn fit(
    source: Connection,
    destination: Connection,
    relays: &RelayCount,
    activity: &WriteActivity,
) {
    let mut send = SendWindow::new(destination);
    let mut receive = ReceiveWindow::new(source, u64::from(RECEIVE_WINDOW));
    loop {
        let now = Instant::now();
        let flow = send.fit(now, activity);
        receive.fit(now, flow, relays.shared_window());
        sleep(WINDOW_INTERVAL).await;
    }
}

async fn forward(mut from: RecvStream, mut to: SendStream, activity: &WriteActivity) {
    while let Ok(Some(chunk)) = from.read_chunk(CHUNK_BYTES, true).await {
        if activity.during(to.write_chunk(chunk.bytes)).await.is_err() {
            return;
        }
    }
    let _ = to.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_carrying_one_relay_may_be_narrowed() {
        let relays = RelayCount::default();
        let _only = relays.enter();
        assert_eq!(relays.shared_window(), None);
    }

    #[test]
    fn relays_sharing_a_connection_never_starve_each_other() {
        let relays = RelayCount::default();
        let first = relays.enter();
        let second = relays.enter();
        assert_eq!(relays.shared_window(), Some(2 * u64::from(RECEIVE_WINDOW)));
        drop(second);
        assert_eq!(relays.shared_window(), None);
        drop(first);
    }
}
