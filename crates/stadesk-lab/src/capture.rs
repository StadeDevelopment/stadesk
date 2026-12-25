use std::error::Error;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stadesk_desktop::{CaptureOptions, ScreenCapturer, displays};
use stadesk_lab::meter::{percentile, usage};

use crate::options::Options;

const POLL: Duration = Duration::from_millis(100);

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

pub fn run(options: &Options) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let list = displays()?;
    let display = list
        .iter()
        .find(|display| display.primary)
        .or_else(|| list.first())
        .ok_or("no display is attached")?;
    let opening = Instant::now();
    let mut capturer = ScreenCapturer::start(display.id, CaptureOptions::default())?;
    let opened_with = capturer.method();
    let open_ms = milliseconds(opening.elapsed());
    let before = usage();
    let started = Instant::now();
    let mut first_frame_ms = None;
    let mut intervals = Vec::new();
    let mut previous: Option<Instant> = None;
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    let mut quiet_polls = 0u32;
    while started.elapsed() < options.duration {
        let Some(frame) = capturer.next_frame(POLL)? else {
            quiet_polls += 1;
            continue;
        };
        let now = Instant::now();
        first_frame_ms.get_or_insert(milliseconds(now.duration_since(started)));
        if let Some(last) = previous.replace(now) {
            intervals.push(milliseconds(now.duration_since(last)));
        }
        if sizes.last() != Some(&(frame.width, frame.height)) {
            sizes.push((frame.width, frame.height));
        }
    }
    let elapsed = started.elapsed();
    let after = usage();
    Ok(json!({
        "command": "capture",
        "result": if first_frame_ms.is_some() { "PASS" } else { "FAIL" },
        "opened_with": opened_with,
        "finished_with": capturer.method(),
        "displays": list.len(),
        "sizes": sizes,
        "open_ms": open_ms,
        "first_frame_ms": first_frame_ms,
        "frames": intervals.len() + usize::from(first_frame_ms.is_some()),
        "quiet_polls": quiet_polls,
        "interval_ms_p50": percentile(&intervals, 0.5),
        "interval_ms_p95": percentile(&intervals, 0.95),
        "cpu_percent_of_one_core": (after.cpu - before.cpu).as_secs_f64() / elapsed.as_secs_f64() * 100.0,
        "peak_memory_mb": after.peak_memory_bytes / 1_048_576,
    }))
}
