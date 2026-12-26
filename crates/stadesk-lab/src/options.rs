use std::path::PathBuf;
use std::time::Duration;

use stadesk_session::Route;

use stadesk_lab::scene::Scene;

const DEFAULT_CAPTURE_RATE: u32 = if cfg!(feature = "unbounded-delivery") {
    30
} else {
    60
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerModel {
    Ready,
    Legacy,
    Late,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub command: String,
    pub scene: Scene,
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
    pub route: Route,
    pub delay: Duration,
    pub bandwidth_kbps: Option<u64>,
    pub viewer_side_only: bool,
    pub viewer: ViewerModel,
    pub decoder_delay: Duration,
    pub threads: Option<u32>,
    pub repeat: u32,
    pub speed: Option<i32>,
    pub capture_rate: u32,
    pub record: Option<PathBuf>,
    pub app: Option<PathBuf>,
    pub host_app: Option<PathBuf>,
    pub work: Option<PathBuf>,
}

impl Options {
    pub fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut options = Self {
            command: arguments.next().ok_or("missing command")?,
            scene: Scene::Motion,
            width: 1920,
            height: 1080,
            duration: Duration::from_secs(10),
            route: Route::Automatic,
            delay: Duration::ZERO,
            bandwidth_kbps: None,
            viewer_side_only: false,
            viewer: ViewerModel::Ready,
            decoder_delay: Duration::ZERO,
            threads: None,
            repeat: 1,
            speed: None,
            capture_rate: DEFAULT_CAPTURE_RATE,
            record: None,
            app: None,
            host_app: None,
            work: None,
        };
        while let Some(flag) = arguments.next() {
            let value = arguments
                .next()
                .ok_or_else(|| format!("{flag} needs a value"))?;
            let number = || {
                value
                    .parse::<u64>()
                    .map_err(|_| format!("{flag} needs a number"))
            };
            match flag.as_str() {
                "--scene" => options.scene = Scene::parse(&value).ok_or("unknown scene")?,
                "--size" => {
                    let (width, height) = value.split_once('x').ok_or("size must be WxH")?;
                    options.width = width.parse().map_err(|_| "invalid width")?;
                    options.height = height.parse().map_err(|_| "invalid height")?;
                }
                "--seconds" => options.duration = Duration::from_secs(number()?),
                "--route" => {
                    options.route = match value.as_str() {
                        "direct" => Route::Automatic,
                        "relay" => Route::RelayOnly,
                        _ => return Err("route must be direct or relay".to_owned()),
                    }
                }
                "--delay-ms" => options.delay = Duration::from_millis(number()?),
                "--bandwidth-kbps" => options.bandwidth_kbps = Some(number()?),
                "--slow-side" => {
                    options.viewer_side_only = match value.as_str() {
                        "both" => false,
                        "viewer" => true,
                        _ => return Err("slow side must be both or viewer".to_owned()),
                    }
                }
                "--viewer" => {
                    options.viewer = match value.as_str() {
                        "ready" => ViewerModel::Ready,
                        "legacy" => ViewerModel::Legacy,
                        "late" => ViewerModel::Late,
                        _ => return Err("unknown viewer model".to_owned()),
                    }
                }
                "--decoder-delay-ms" => options.decoder_delay = Duration::from_millis(number()?),
                "--threads" => options.threads = Some(number()? as u32),
                "--repeat" => options.repeat = number()? as u32,
                "--app" => options.app = Some(PathBuf::from(value)),
                "--host-app" => options.host_app = Some(PathBuf::from(value)),
                "--work" => options.work = Some(PathBuf::from(value)),
                "--speed" => options.speed = value.parse().ok(),
                "--capture-fps" => {
                    options.capture_rate = value
                        .parse()
                        .ok()
                        .filter(|rate| *rate > 0)
                        .ok_or("invalid capture rate")?;
                }
                "--record" => options.record = Some(PathBuf::from(value)),
                _ => return Err(format!("unknown option {flag}")),
            }
        }
        Ok(options)
    }
}
