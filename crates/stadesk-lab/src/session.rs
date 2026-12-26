use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stadesk_codec::Vp9Decoder;
use stadesk_core::{AccessGate, AccessMethods, Identity, PermanentPassword, PublicIdentity};
use stadesk_desktop::InputEvent;
use stadesk_net::{ServerAddress, ServerCertificate, bind_controller_endpoint, bind_host_endpoint};
use stadesk_server::RunningServer;
use stadesk_session::{
    Approval, Delivery, HostDelegate, HostService, HostSettings, HostStatus, StreamEvent,
    ViewerSession, connect_pinned,
};

use crate::options::{Options, ViewerModel};
use stadesk_lab::link::{self, Conditions};
use stadesk_lab::meter::{percentile, usage};
use stadesk_lab::scene::{Injected, Scene, SyntheticDesktop, read_stamp};

const PASSWORD: &str = "synthetic lab password";
const ONLINE_TIMEOUT: Duration = Duration::from_secs(15);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(8);
const STALL_MS: f64 = 500.0;
const MOVE_INTERVAL: Duration = Duration::from_millis(16);

#[cfg(feature = "unbounded-delivery")]
macro_rules! packet_channel {
    () => {
        tokio::sync::mpsc::unbounded_channel()
    };
}

#[cfg(not(feature = "unbounded-delivery"))]
macro_rules! packet_channel {
    () => {
        tokio::sync::mpsc::channel(stadesk_session::STREAM_BACKLOG)
    };
}

struct Unattended;

impl HostDelegate for Unattended {
    fn approve(&self, _peer: &PublicIdentity) -> Approval {
        Box::pin(async { false })
    }
}

#[derive(Default)]
struct Observed {
    first_packet_ms: Option<f64>,
    first_decoded_ms: Option<f64>,
    decoded: u32,
    dropped_packets: u32,
    keyframes: u32,
    keyframe_requests: u32,
    decoder_errors: u32,
    unreadable_stamps: u32,
    out_of_order: u32,
    refreshed: u32,
    video_bytes: u64,
    latency_ms: Vec<f64>,
    longest_gap_ms: f64,
    stalls: Vec<(f64, f64)>,
    sizes: Vec<(u32, u32)>,
}

fn record(file: &mut Option<std::fs::File>, event: &StreamEvent) -> std::io::Result<()> {
    let Some(file) = file else {
        return Ok(());
    };
    let body = match event {
        StreamEvent::Start { width, height } => {
            let mut body = vec![0u8];
            body.extend_from_slice(&width.to_be_bytes());
            body.extend_from_slice(&height.to_be_bytes());
            body
        }
        StreamEvent::Packet {
            timestamp_ms,
            keyframe,
            data,
        } => {
            let mut body = vec![1u8, u8::from(*keyframe)];
            body.extend_from_slice(&timestamp_ms.to_be_bytes());
            body.extend_from_slice(data);
            body
        }
    };
    file.write_all(&(body.len() as u32).to_be_bytes())?;
    file.write_all(&body)
}

pub async fn run(options: &Options) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let localhost: SocketAddr = "127.0.0.1:0".parse()?;
    let certificate = ServerCertificate::generate()?;
    let server = RunningServer::start(localhost, &certificate)?;
    let impaired = !options.delay.is_zero() || options.bandwidth_kbps.is_some();
    let wire = if impaired {
        let conditions = Conditions {
            one_way_delay: options.delay,
            bandwidth_kbps: options.bandwidth_kbps,
        };
        Some(link::open(server.local_address(), conditions).await?)
    } else {
        None
    };
    let wire_bytes = || {
        wire.as_ref()
            .map(|wire| wire.delivered_bytes.load(Ordering::Relaxed))
    };
    let server_address = ServerAddress {
        address: wire
            .as_ref()
            .map_or(server.local_address(), |wire| wire.address),
        fingerprint: server.fingerprint(),
    };
    let host_server_address = if options.viewer_side_only {
        ServerAddress {
            address: server.local_address(),
            fingerprint: server.fingerprint(),
        }
    } else {
        server_address
    };
    let mut gate = AccessGate::new(AccessMethods {
        accept_prompt: false,
        one_time_password: false,
        permanent_password: true,
        trusted_devices: false,
    })?;
    gate.set_permanent_password(Some(PermanentPassword::from_plaintext(PASSWORD)?));
    let injected = Arc::new(Injected::default());
    let epoch = Instant::now();
    let identity = Arc::new(Identity::generate()?);
    let public = identity.public().clone();
    let host = HostService::start(
        bind_host_endpoint(localhost)?,
        host_server_address,
        identity,
        Arc::new(HostSettings {
            gate: Arc::new(Mutex::new(gate)),
            provider: Arc::new(SyntheticDesktop {
                scene: options.scene,
                width: options.width,
                height: options.height,
                epoch,
                epoch_ms: 0,
                capture_rate: options.capture_rate,
                injected: Arc::clone(&injected),
            }),
            delegate: Arc::new(Unattended),
        }),
    );
    let mut status = host.status();
    tokio::time::timeout(ONLINE_TIMEOUT, async {
        while !matches!(*status.borrow_and_update(), HostStatus::Online { .. }) {
            if status.changed().await.is_err() {
                return;
            }
        }
    })
    .await?;

    let connecting = Instant::now();
    let endpoint = bind_controller_endpoint(localhost)?;
    let controller = Identity::generate()?;
    let (channel, path) = connect_pinned(
        &endpoint,
        &server_address,
        &controller,
        &public,
        options.route,
    )
    .await?;
    let (packets, mut stream) = packet_channel!();
    let viewer =
        ViewerSession::start_with(channel, Some(PASSWORD), || {}, Delivery::Packets(packets))
            .await?;
    let connected_ms = connecting.elapsed().as_secs_f64() * 1000.0;

    let mut file = options
        .record
        .as_ref()
        .map(std::fs::File::create)
        .transpose()?;
    let started = Instant::now();
    let ready_at = started + options.decoder_delay;
    let deadline = started + options.duration;
    let before = usage();
    let wire_before = wire_bytes();
    let mut seen = Observed::default();
    let mut decoder: Option<Vp9Decoder> = None;
    let mut needs_keyframe = true;
    let mut retry_delay = FIRST_RETRY;
    let mut retry_at: Option<Instant> = None;
    let recovers = match options.viewer {
        ViewerModel::Legacy => false,
        ViewerModel::Late => true,
        ViewerModel::Ready => !cfg!(feature = "unbounded-delivery"),
    };
    #[cfg(not(feature = "unbounded-delivery"))]
    if recovers {
        viewer.announce_recovery();
    }
    let mut last_decoded_at: Option<Instant> = None;
    let mut last_sequence = 0u32;
    let mut moves: Vec<(u32, u32, Instant)> = Vec::new();
    let mut ticker = tokio::time::interval(MOVE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut width, mut height) = (options.width, options.height);

    loop {
        let event = tokio::select! {
            () = tokio::time::sleep_until(deadline.into()) => break,
            _ = ticker.tick() => {
                if options.scene == Scene::Mouse {
                    let step = moves.len() as u32 + 1;
                    let position = (step % (width - 32), step / (width - 32) % (height - 200) + 80);
                    if viewer.send_input(InputEvent::PointerMove { x: position.0, y: position.1 }).is_err() {
                        break;
                    }
                    moves.push((position.0, position.1, Instant::now()));
                }
                let now = Instant::now();
                let stalled = recovers
                    && needs_keyframe
                    && now >= ready_at
                    && retry_at.is_some_and(|at| now >= at);
                if stalled {
                    retry_at = Some(now + retry_delay);
                    retry_delay = (retry_delay * 2).min(LAST_RETRY);
                    seen.keyframe_requests += 1;
                    viewer.request_keyframe();
                }
                continue;
            }
            event = stream.recv() => event,
        };
        let Some(event) = event else {
            break;
        };
        record(&mut file, &event)?;
        match event {
            StreamEvent::Start {
                width: next_width,
                height: next_height,
            } => {
                (width, height) = (next_width, next_height);
                seen.sizes.push((width, height));
                decoder = Some(Vp9Decoder::new(4)?);
                needs_keyframe = true;
                retry_delay = FIRST_RETRY;
                retry_at = Some(Instant::now() + FIRST_RETRY);
            }
            StreamEvent::Packet { keyframe, data, .. } => {
                let now = Instant::now();
                let since = now.duration_since(started).as_secs_f64() * 1000.0;
                seen.first_packet_ms.get_or_insert(since);
                seen.keyframes += u32::from(keyframe);
                seen.video_bytes += data.len() as u64;
                let not_ready = options.viewer != ViewerModel::Ready && now < ready_at;
                if not_ready || (needs_keyframe && !keyframe) {
                    seen.dropped_packets += 1;
                    continue;
                }
                needs_keyframe = false;
                let Some(active) = decoder.as_mut() else {
                    continue;
                };
                let Ok(images) = active.decode(&data) else {
                    seen.decoder_errors += 1;
                    needs_keyframe = true;
                    continue;
                };
                for image in images {
                    let shown = Instant::now();
                    seen.decoded += 1;
                    seen.first_decoded_ms
                        .get_or_insert(shown.duration_since(started).as_secs_f64() * 1000.0);
                    if let Some(last) = last_decoded_at.replace(shown) {
                        let gap = shown.duration_since(last).as_secs_f64() * 1000.0;
                        seen.longest_gap_ms = seen.longest_gap_ms.max(gap);
                        if gap > STALL_MS {
                            let at = shown.duration_since(started).as_secs_f64();
                            seen.stalls.push((at.round(), gap.round()));
                        }
                    }
                    match read_stamp(image.y(), image.width() as usize) {
                        Some(stamp) if stamp.sequence == last_sequence => seen.refreshed += 1,
                        Some(stamp) => {
                            seen.out_of_order += u32::from(stamp.sequence < last_sequence);
                            last_sequence = stamp.sequence;
                            let captured = f64::from(stamp.captured_ms);
                            let visible = shown.duration_since(epoch).as_secs_f64() * 1000.0;
                            seen.latency_ms.push(visible - captured);
                        }
                        None => seen.unreadable_stamps += 1,
                    }
                }
            }
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let after = usage();
    let link_bytes = wire_bytes().zip(wire_before).map(|(now, then)| now - then);
    let arrivals = injected
        .arrivals
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default();
    let mut input_ms = Vec::new();
    let mut cursor = 0;
    for (x, y, sent) in &moves {
        if let Some(offset) = arrivals[cursor..]
            .iter()
            .position(|(ax, ay, _)| (ax, ay) == (x, y))
        {
            let arrived = arrivals[cursor + offset].2;
            input_ms.push(arrived.saturating_duration_since(*sent).as_secs_f64() * 1000.0);
            cursor += offset + 1;
        }
    }
    let closing = Instant::now();
    let closed = tokio::time::timeout(Duration::from_secs(10), viewer.close()).await;
    let close_ms = closing.elapsed().as_secs_f64() * 1000.0;
    drop(host);
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .ok();
    let healthy = seen.decoded > 0
        && seen.decoder_errors == 0
        && seen.unreadable_stamps * 10 <= seen.decoded
        && seen.out_of_order == 0
        && matches!(closed, Ok(Ok(_)));
    Ok(json!({
        "command": "session",
        "result": if healthy { "PASS" } else { "FAIL" },
        "scene": format!("{:?}", options.scene),
        "size": format!("{}x{}", options.width, options.height),
        "path": format!("{path:?}"),
        "viewer": format!("{:?}", options.viewer),
        "decoder_delay_ms": options.decoder_delay.as_millis() as u64,
        "delay_ms": options.delay.as_millis() as u64,
        "bandwidth_kbps": options.bandwidth_kbps,
        "slow_side": if options.viewer_side_only { "viewer" } else { "both" },
        "connect_ms": connected_ms,
        "first_packet_ms": seen.first_packet_ms,
        "first_decoded_ms": seen.first_decoded_ms,
        "decoded_frames": seen.decoded,
        "fps": f64::from(seen.decoded) / elapsed,
        "latency_ms_p50": percentile(&seen.latency_ms, 0.5),
        "latency_ms_p95": percentile(&seen.latency_ms, 0.95),
        "stalls_at_seconds_and_ms": seen.stalls,
        "input_matched": input_ms.len(),
        "longest_gap_ms": seen.longest_gap_ms,
        "input_ms_p50": percentile(&input_ms, 0.5),
        "input_ms_p95": percentile(&input_ms, 0.95),
        "input_sent": moves.len(),
        "input_injected": injected.events.load(Ordering::Relaxed),
        "dropped_packets": seen.dropped_packets,
        "keyframes": seen.keyframes,
        "keyframe_requests": seen.keyframe_requests,
        "decoder_errors": seen.decoder_errors,
        "unreadable_stamps": seen.unreadable_stamps,
        "out_of_order": seen.out_of_order,
        "refreshed_frames": seen.refreshed,
        "stream_starts": seen.sizes,
        "video_kbps": seen.video_bytes as f64 * 8.0 / 1000.0 / elapsed,
        "server_link_kbps": link_bytes.map(|bytes| bytes as f64 * 8.0 / 1000.0 / elapsed),
        "cpu_percent_of_one_core": (after.cpu - before.cpu).as_secs_f64() / elapsed * 100.0,
        "peak_memory_mb": after.peak_memory_bytes / 1_048_576,
        "close_ms": close_ms,
    }))
}
