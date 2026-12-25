use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stadesk_codec::{EncoderSettings, I420Frame, Vp9Decoder, Vp9Encoder};
use stadesk_desktop::InputEvent;
use stadesk_session::{DesktopProvider, bitrate_for};

use crate::options::Options;
use stadesk_lab::meter::{percentile, usage};
use stadesk_lab::scene::SyntheticDesktop;

fn luma_psnr(original: &[u8], shown: &[u8]) -> f64 {
    let squared: u64 = original
        .iter()
        .zip(shown)
        .map(|(left, right)| u64::from(left.abs_diff(*right)).pow(2))
        .sum();
    let mean = squared as f64 / original.len().max(1) as f64;
    if mean == 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 / mean).log10()
    }
}

pub fn run(options: &Options) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let desktop = SyntheticDesktop {
        scene: options.scene,
        width: options.width,
        height: options.height,
        epoch: Instant::now(),
        epoch_ms: 0,
        capture_rate: options.capture_rate,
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
    if let Some(speed) = options.speed {
        settings.speed = speed;
    }
    let mut encoder = Vp9Encoder::new(settings)?;
    let mut decoder = Vp9Decoder::new(1)?;
    let mut encode_cpu_ms = Vec::new();
    let mut quality_db = Vec::new();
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
        let cpu_before = usage().cpu;
        let begun = Instant::now();
        let packets = encoder.encode(&image, started.elapsed().as_millis() as i64, false)?;
        encode_ms.push(begun.elapsed().as_secs_f64() * 1000.0);
        encode_cpu_ms.push((usage().cpu - cpu_before).as_secs_f64() * 1000.0);
        for packet in packets {
            if let Some(shown) = decoder.decode(&packet.data)?.last() {
                quality_db.push(luma_psnr(image.y(), shown.y()));
            }
            if packet.keyframe {
                keyframes.push(count);
                first_keyframe_bytes = first_keyframe_bytes.max(packet.data.len());
            }
            bytes += packet.data.len();
        }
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
        "speed": settings.speed,
        "encode_cpu_ms_mean": encode_cpu_ms.iter().sum::<f64>() / encode_cpu_ms.len().max(1) as f64,
        "luma_psnr_db_p50": percentile(&quality_db, 0.5),
        "luma_psnr_db_p5": percentile(&quality_db, 0.05),
        "largest_keyframe_bytes": first_keyframe_bytes,
        "keyframe_positions": keyframes,
    }))
}
