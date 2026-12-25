use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;

const MAX_DATAGRAM: usize = 65_536;
const QUEUE_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct Conditions {
    pub one_way_delay: Duration,
    pub bandwidth_kbps: Option<u64>,
}

struct Shaper {
    conditions: Conditions,
    free_at: Instant,
}

impl Shaper {
    fn new(conditions: Conditions) -> Self {
        Self {
            conditions,
            free_at: Instant::now(),
        }
    }

    fn admit(&mut self, bytes: usize) -> Option<Instant> {
        let now = Instant::now();
        let Some(kbps) = self.conditions.bandwidth_kbps else {
            return Some(now + self.conditions.one_way_delay);
        };
        let bytes_per_second = kbps * 1000 / 8;
        let backlog = self.free_at.saturating_duration_since(now);
        if backlog.as_secs_f64() * bytes_per_second as f64 > QUEUE_BYTES as f64 {
            return None;
        }
        let spent = Duration::from_secs_f64(bytes as f64 / bytes_per_second as f64);
        self.free_at = self.free_at.max(now) + spent;
        Some(self.free_at + self.conditions.one_way_delay)
    }
}

type Delayed = (Instant, Vec<u8>, SocketAddr);

fn delayed_sender(socket: Arc<UdpSocket>) -> mpsc::UnboundedSender<Delayed> {
    let (sender, mut receiver) = mpsc::unbounded_channel::<Delayed>();
    tokio::spawn(async move {
        while let Some((due, data, target)) = receiver.recv().await {
            tokio::time::sleep_until(due).await;
            let _ = socket.send_to(&data, target).await;
        }
    });
    sender
}

pub struct Link {
    pub address: SocketAddr,
    pub delivered_bytes: Arc<AtomicU64>,
}

pub async fn open(server: SocketAddr, conditions: Conditions) -> std::io::Result<Link> {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let address = front.local_addr()?;
    let delivered_bytes = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&delivered_bytes);
    tokio::spawn(async move {
        let mut clients: HashMap<SocketAddr, (Shaper, mpsc::UnboundedSender<Delayed>)> =
            HashMap::new();
        let mut buffer = vec![0u8; MAX_DATAGRAM];
        while let Ok((length, client)) = front.recv_from(&mut buffer).await {
            if let Entry::Vacant(slot) = clients.entry(client) {
                let Ok(socket) = UdpSocket::bind("127.0.0.1:0").await else {
                    continue;
                };
                let back = Arc::new(socket);
                slot.insert((Shaper::new(conditions), delayed_sender(Arc::clone(&back))));
                let returning = delayed_sender(Arc::clone(&front));
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut shaper = Shaper::new(conditions);
                    let mut buffer = vec![0u8; MAX_DATAGRAM];
                    while let Ok((length, _)) = back.recv_from(&mut buffer).await {
                        if let Some(due) = shaper.admit(length) {
                            counter.fetch_add(length as u64, Ordering::Relaxed);
                            let _ = returning.send((due, buffer[..length].to_vec(), client));
                        }
                    }
                });
            }
            if let Some((shaper, forward)) = clients.get_mut(&client)
                && let Some(due) = shaper.admit(length)
            {
                let _ = forward.send((due, buffer[..length].to_vec(), server));
            }
        }
    });
    Ok(Link {
        address,
        delivered_bytes,
    })
}
