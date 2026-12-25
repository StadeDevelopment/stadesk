use std::error::Error;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stadesk_core::{Identity, fill_random};
use stadesk_lab::meter::percentile;
use stadesk_lab::scene::Scene;
use stadesk_net::ServerCertificate;
use stadesk_server::RunningServer;

use crate::options::Options;

type Outcome<T> = Result<T, Box<dyn Error + Send + Sync>>;

const IDENTITY_SEED_LEN: usize = 64;
const START_TIMEOUT: Duration = Duration::from_secs(20);

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Seat {
    directory: PathBuf,
    identity: Identity,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn seat(directory: PathBuf) -> Outcome<Seat> {
    std::fs::create_dir_all(&directory)?;
    let mut seeds = [0u8; IDENTITY_SEED_LEN];
    fill_random(&mut seeds)?;
    std::fs::write(directory.join("lab-seeds"), seeds)?;
    Ok(Seat {
        directory,
        identity: Identity::from_secret_seeds(&seeds),
    })
}

fn configure(seat: &Seat, server: &RunningServer, trusted: &[String]) -> Outcome<()> {
    let config = json!({
        "serverAddress": server.local_address().to_string(),
        "serverKey": server.fingerprint().to_string(),
        "methods": {
            "acceptPrompt": false,
            "oneTimePassword": false,
            "permanentPassword": false,
            "trustedDevices": true,
        },
        "permanentPassword": null,
        "trustedDevices": trusted,
        "language": "tr",
    });
    std::fs::write(
        seat.directory.join("config.json"),
        serde_json::to_vec_pretty(&config)?,
    )?;
    Ok(())
}

fn launch(binary: &Path, seat: &Seat, options: &Options, target: Option<&str>) -> Outcome<Process> {
    let log = std::fs::File::create(seat.directory.join("app.log"))?;
    let mut command = Command::new(binary);
    command
        .env("STADESK_LAB_DIR", &seat.directory)
        .env(
            "STADESK_LAB_SCENE",
            format!("{:?}", options.scene).to_lowercase(),
        )
        .env(
            "STADESK_LAB_SIZE",
            format!("{}x{}", options.width, options.height),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    if let Some(target) = target {
        command.args(["--connect", target]);
    }
    Ok(Process(command.spawn()?))
}

fn lines(seat: &Seat, event: &str) -> Vec<Value> {
    std::fs::read_to_string(seat.directory.join("report.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == event)
        .collect()
}

fn cpu_percent(process: &[Value]) -> Option<f64> {
    let (first, last) = (process.first()?, process.last()?);
    let wall = last["unix_ms"].as_f64()? - first["unix_ms"].as_f64()?;
    let used = last["cpu_ms"].as_f64()? - first["cpu_ms"].as_f64()?;
    (wall > 0.0).then_some(used / wall * 100.0)
}

pub async fn run(options: &Options) -> Outcome<Value> {
    let binary = options.app.as_ref().ok_or("--app is required")?;
    let host_binary = options.host_app.as_ref().unwrap_or(binary);
    let work = options.work.as_ref().ok_or("--work is required")?;
    if work.exists() {
        std::fs::remove_dir_all(work)?;
    }
    let localhost: SocketAddr = "127.0.0.1:0".parse()?;
    let server = RunningServer::start(localhost, &ServerCertificate::generate()?)?;
    let host = seat(work.join("host"))?;
    let viewer = seat(work.join("viewer"))?;
    configure(&host, &server, &[hex(viewer.identity.public().encode())])?;
    configure(&viewer, &server, &[])?;
    std::fs::write(
        viewer.directory.join("peer.hex"),
        hex(host.identity.public().encode()),
    )?;

    let host_process = launch(host_binary, &host, options, None)?;
    let waiting = Instant::now();
    while lines(&host, "online").is_empty() {
        if waiting.elapsed() > START_TIMEOUT {
            return Err("the host application did not come online".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let target = host.identity.id().to_string();
    let viewer_process = launch(binary, &viewer, options, Some(&target))?;
    let waiting = Instant::now();
    while lines(&viewer, "viewer").is_empty() && waiting.elapsed() < START_TIMEOUT {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(options.duration).await;
    drop(viewer_process);
    drop(host_process);

    let reports = lines(&viewer, "viewer");
    let last = reports
        .last()
        .map(|line| line["report"].clone())
        .unwrap_or_default();
    let latency: Vec<f64> = reports
        .iter()
        .filter_map(|line| line["report"]["latency"].as_array())
        .flatten()
        .filter_map(Value::as_f64)
        .collect();
    let opened = last["openedMs"].as_f64();
    let drawn = last["firstDrawnMs"].as_f64();
    let host_process = lines(&host, "process");
    let viewer_process = lines(&viewer, "process");
    let host_last = host_process.last().cloned().unwrap_or_default();
    let first_input = host_last["first_injected_ms"]
        .as_f64()
        .filter(|at| *at > 0.0);
    let input_before_picture = match (first_input, drawn) {
        (Some(input), Some(drawn)) => input + 50.0 < drawn,
        (Some(_), None) => true,
        (None, _) => false,
    };
    let moving = !matches!(options.scene, Scene::Static);
    let input = if host_last["injected"].as_u64().unwrap_or_default() > 0 {
        "PASS"
    } else if last["visible"] == false {
        "NOT_TESTED"
    } else {
        "FAIL"
    };
    let updates = match last["frames"].as_u64().unwrap_or_default() {
        _ if !moving => "NOT_TESTED",
        2.. => "PASS",
        _ if input == "NOT_TESTED" && matches!(options.scene, Scene::Mouse) => "NOT_TESTED",
        _ => "FAIL",
    };
    let healthy = input != "FAIL"
        && updates != "FAIL"
        && drawn.is_some()
        && !input_before_picture
        && last["outOfOrder"] == 0;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .ok();
    Ok(json!({
        "command": "app",
        "result": if healthy { "PASS" } else { "FAIL" },
        "scene": format!("{:?}", options.scene),
        "size": last["size"],
        "window_to_picture_ms": opened.zip(drawn).map(|(opened, drawn)| drawn - opened),
        "drawn_frames": last["frames"],
        "drawn_latency_ms_p50": percentile(&latency, 0.5),
        "drawn_latency_ms_p95": percentile(&latency, 0.95),
        "out_of_order": last["outOfOrder"],
        "overlay": last["overlay"],
        "window_visible": last["visible"],
        "input": input,
        "updates": updates,
        "input_injected": host_last["injected"],
        "input_before_picture": input_before_picture,
        "host_cpu_percent": cpu_percent(&host_process),
        "viewer_cpu_percent": cpu_percent(&viewer_process),
        "host_peak_memory_mb": host_last["peak_memory_mb"],
        "viewer_peak_memory_mb": viewer_process.last().map(|line| line["peak_memory_mb"].clone()),
    }))
}
