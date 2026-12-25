use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stadesk_codec::{EncoderSettings, I420Frame, Vp9Encoder};
use stadesk_desktop::InputEvent;
use stadesk_session::{DesktopProvider, bitrate_for};

use crate::options::Options;
use stadesk_lab::meter::{percentile, usage};
use stadesk_lab::scene::SyntheticDesktop;

pub fn run(options: &Options) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let desktop = SyntheticDesktop {
        scene: options.scene,
        width: options.width,
        height: options.height,
        epoch: Instant::now(),
        epoch_ms: 0,
        injected: Arc::default(),
    };
    let opened = desktop.open()?;
    let mut frames = opened.frames;
    let mut input = opened.input?;
    let stop = Arc::new(AtomicBool::new(false));
    let mover_stop = Arc::clone(&stop);
    let mover = std::thread::spawn(move || {
        let mut step = 0u32;
        while !mover_stop.load(Ordering::Relaxed) {
            step += 1;
            let _ = input.inject(InputEvent::PointerMove {
                x: 100 + step * 7 % 900,
                y: 100 + step * 3 % 500,
            });
            std::thread::sleep(Duration::from_millis(8));
        }
    });
    let mut settings = EncoderSettings::new(
        options.width,
        options.height,
        bitrate_for(options.width, options.height),
    );
    if let Some(threads) = options.threads {
        settings.threads = threads;
    }
    let mut encoder = Vp9Encoder::new(settings)?;
    let mut convert_ms = Vec::new();
    let mut encode_ms = Vec::new();
    let mut keyframes = Vec::new();
    let mut bytes = 0usize;
    let mut first_keyframe_bytes = 0usize;
    let before = usage();
    let started = Instant::now();
    let mut count = 0u32;
    while started.elapsed() < options.duration {
        let Some(frame) = frames.next_frame(Duration::from_millis(100))? else {
            continue;
        };
        if (frame.width, frame.height) != (options.width, options.height) {
            continue;
        }
        let begun = Instant::now();
        let image = I420Frame::from_bgra(frame.width, frame.height, &frame.bgra, frame.stride())?;
        convert_ms.push(begun.elapsed().as_secs_f64() * 1000.0);
        let begun = Instant::now();
        for packet in encoder.encode(&image, started.elapsed().as_millis() as i64, false)? {
            if packet.keyframe {
                keyframes.push(count);
                first_keyframe_bytes = first_keyframe_bytes.max(packet.data.len());
            }
            bytes += packet.data.len();
        }
        encode_ms.push(begun.elapsed().as_secs_f64() * 1000.0);
        count += 1;
    }
    let elapsed = started.elapsed().as_secs_f64();
    let after = usage();
    stop.store(true, Ordering::Relaxed);
    let _ = mover.join();
    Ok(json!({
        "command": "host",
        "scene": format!("{:?}", options.scene),
        "size": format!("{}x{}", options.width, options.height),
        "threads": settings.threads,
        "frames": count,
        "fps": count as f64 / elapsed,
        "convert_ms_p50": percentile(&convert_ms, 0.5),
        "convert_ms_p95": percentile(&convert_ms, 0.95),
        "encode_ms_p50": percentile(&encode_ms, 0.5),
        "encode_ms_p95": percentile(&encode_ms, 0.95),
        "cpu_percent_of_one_core": (after.cpu - before.cpu).as_secs_f64() / elapsed * 100.0,
        "kbps": bytes as f64 * 8.0 / 1000.0 / elapsed,
        "largest_keyframe_bytes": first_keyframe_bytes,
        "keyframe_positions": keyframes,
    }))
}
