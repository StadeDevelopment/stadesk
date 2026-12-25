use std::error::Error;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stadesk_core::{Identity, PublicIdentity};
use stadesk_lab::meter::usage;
use stadesk_lab::scene::{Injected, Scene, SyntheticDesktop, unix_ms};
use tauri::{AppHandle, Manager};

use crate::config::{Store, decode_hex};
use crate::state::{AppState, HostStatusView, lock};

const IDENTITY_SEED_LEN: usize = 64;
const PROBE: &str = include_str!("lab_probe.js");
const PROBE_INTERVAL: Duration = Duration::from_millis(200);

fn directory() -> std::io::Result<PathBuf> {
    std::env::var_os("STADESK_LAB_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::other("STADESK_LAB_DIR is not set"))
}

fn write_line(value: &Value) {
    let Ok(directory) = directory() else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("report.jsonl"))
    {
        let _ = writeln!(file, "{value}");
    }
}

pub fn open_store() -> std::io::Result<(Store, Identity)> {
    let directory = directory()?;
    let bytes = std::fs::read(directory.join("lab-seeds"))?;
    let seeds: &[u8; IDENTITY_SEED_LEN] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| std::io::Error::other("the lab identity is damaged"))?;
    Ok((Store::new(directory)?, Identity::from_secret_seeds(seeds)))
}

fn injected() -> Arc<Injected> {
    static INJECTED: OnceLock<Arc<Injected>> = OnceLock::new();
    Arc::clone(INJECTED.get_or_init(Arc::default))
}

pub fn desktop() -> Arc<SyntheticDesktop> {
    let scene = std::env::var("STADESK_LAB_SCENE")
        .ok()
        .and_then(|name| Scene::parse(&name))
        .unwrap_or(Scene::Static);
    let (width, height) = std::env::var("STADESK_LAB_SIZE")
        .ok()
        .and_then(|size| {
            let (width, height) = size.split_once('x')?;
            Some((width.parse().ok()?, height.parse().ok()?))
        })
        .unwrap_or((1920, 1080));
    Arc::new(SyntheticDesktop {
        scene,
        width,
        height,
        epoch: Instant::now(),
        epoch_ms: unix_ms() as u32,
        capture_rate: 60,
        injected: injected(),
    })
}

pub fn watch(app: &AppHandle) -> Result<(), Box<dyn Error>> {
    let peer = directory()?.join("peer.hex");
    if peer.exists() {
        let bytes = decode_hex(std::fs::read_to_string(peer)?.trim()).ok_or("invalid lab peer")?;
        let public = PublicIdentity::decode(&bytes)?;
        app.state::<AppState>()
            .save_viewer_pin(&public)
            .map_err(|error| error.code)?;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let mut online = false;
        loop {
            std::thread::sleep(PROBE_INTERVAL);
            let state = app.state::<AppState>();
            let now_online = matches!(*lock(&state.host_status), HostStatusView::Online { .. });
            if now_online && !online {
                write_line(&json!({ "event": "online", "unix_ms": unix_ms() }));
            }
            online = now_online;
            let used = usage();
            let counters = injected();
            write_line(&json!({
                "event": "process",
                "unix_ms": unix_ms(),
                "cpu_ms": used.cpu.as_millis() as u64,
                "peak_memory_mb": used.peak_memory_bytes / 1_048_576,
                "injected": counters.events.load(Ordering::Relaxed),
                "first_injected_ms": counters.first_ms.load(Ordering::Relaxed),
            }));
            for (label, window) in app.webview_windows() {
                if label.starts_with("viewer-") {
                    let _ = window.eval(PROBE);
                }
            }
        }
    });
    Ok(())
}

#[tauri::command]
pub fn lab_report(report: Value) {
    write_line(&json!({ "event": "viewer", "unix_ms": unix_ms(), "report": report }));
}
