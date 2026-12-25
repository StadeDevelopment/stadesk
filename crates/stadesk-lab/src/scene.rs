use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use stadesk_desktop::{CapturedFrame, DesktopError, InputEvent};
use stadesk_session::{DesktopProvider, FrameSource, InputSink, OpenedDesktop};

const BYTES: usize = 4;
const CELL: usize = 16;
const BITS_PER_ROW: usize = 16;
const STAMP_BITS: usize = 64;
const CURSOR: usize = 20;
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
pub const STAMP_WIDTH: usize = CELL * BITS_PER_ROW;
pub const STAMP_HEIGHT: usize = CELL * STAMP_BITS / BITS_PER_ROW;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scene {
    Static,
    Mouse,
    Typing,
    Motion,
    Resize,
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

impl Scene {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "static" => Self::Static,
            "mouse" => Self::Mouse,
            "typing" => Self::Typing,
            "motion" => Self::Motion,
            "resize" => Self::Resize,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub sequence: u32,
    pub captured_ms: u32,
}

#[derive(Default)]
pub struct Injected {
    pub events: AtomicU64,
    pub first_ms: AtomicU64,
    pub arrivals: Mutex<Vec<(u32, u32, Instant)>>,
    pointer: Mutex<(u32, u32)>,
}

pub struct SyntheticDesktop {
    pub scene: Scene,
    pub width: u32,
    pub height: u32,
    pub epoch: Instant,
    pub epoch_ms: u32,
    pub injected: Arc<Injected>,
}

struct SyntheticFrames {
    scene: Scene,
    canvas: Vec<u8>,
    width: usize,
    height: usize,
    epoch: Instant,
    epoch_ms: u32,
    started: Instant,
    sequence: u32,
    pointer: (u32, u32),
    last: Option<Instant>,
    injected: Arc<Injected>,
}

fn noise(seed: u64) -> u64 {
    let mut value = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn paint(canvas: &mut [u8], width: usize, x: usize, y: usize, color: [u8; 3]) {
    let offset = (y * width + x) * BYTES;
    if let Some(pixel) = canvas.get_mut(offset..offset + BYTES) {
        pixel.copy_from_slice(&[color[0], color[1], color[2], 255]);
    }
}

fn glyph_row(canvas: &mut [u8], width: usize, height: usize, line: usize, seed: u64, ink: [u8; 3]) {
    let top = STAMP_HEIGHT + 8 + line * 18;
    if top + 12 >= height {
        return;
    }
    let paragraph_gap = line % 5 == 4;
    let length = (width * 3 / 5).saturating_sub(24) / 9;
    for column in 0..length {
        let glyph = noise(seed ^ ((line as u64) << 32) ^ column as u64) % 40;
        let blank = paragraph_gap || glyph < 7;
        let bits = noise(glyph);
        for row in 0..12 {
            for dot in 0..7 {
                let on = !blank && (bits >> (row / 3 * 4 + dot / 2)) & 1 == 1;
                let color = if on { ink } else { [250, 250, 250] };
                paint(canvas, width, 12 + column * 9 + dot, top + row, color);
            }
        }
    }
}

fn desktop_background(width: usize, height: usize) -> Vec<u8> {
    let mut canvas = vec![250u8; width * height * BYTES];
    let bars = [[200, 80, 40], [40, 160, 60], [30, 60, 210], [20, 200, 230]];
    for y in 0..STAMP_HEIGHT.min(height) {
        for x in STAMP_WIDTH..width {
            let bar = (x - STAMP_WIDTH) * bars.len() / (width - STAMP_WIDTH).max(1);
            paint(&mut canvas, width, x, y, bars[bar.min(bars.len() - 1)]);
        }
    }
    for line in 0..height / 18 {
        glyph_row(&mut canvas, width, height, line, 7, [40, 40, 40]);
    }
    canvas
}

fn checksum(value: u64) -> u64 {
    noise(value) & 0xff
}

fn write_stamp(canvas: &mut [u8], width: usize, stamp: Stamp) {
    let body = (u64::from(stamp.sequence & 0x00ff_ffff) << 32) | u64::from(stamp.captured_ms);
    let value = (checksum(body) << 56) | body;
    for bit in 0..STAMP_BITS {
        let on = (value >> bit) & 1 == 1;
        let color = if on { [255; 3] } else { [0; 3] };
        let left = (bit % BITS_PER_ROW) * CELL;
        let top = (bit / BITS_PER_ROW) * CELL;
        for y in top..top + CELL {
            for x in left..left + CELL {
                paint(canvas, width, x, y, color);
            }
        }
    }
}

pub fn read_stamp(luma: &[u8], width: usize) -> Option<Stamp> {
    let mut value = 0u64;
    for bit in 0..STAMP_BITS {
        let x = (bit % BITS_PER_ROW) * CELL + CELL / 2;
        let y = (bit / BITS_PER_ROW) * CELL + CELL / 2;
        let sample = *luma.get(y * width + x)?;
        match sample {
            0..=80 => {}
            170..=255 => value |= 1 << bit,
            _ => return None,
        }
    }
    let body = value & 0x00ff_ffff_ffff_ffff;
    (value >> 56 == checksum(body)).then_some(Stamp {
        sequence: (body >> 32) as u32,
        captured_ms: body as u32,
    })
}

impl SyntheticFrames {
    fn advance(&mut self) -> bool {
        let first = self.last.is_none();
        let tick = self.sequence;
        match self.scene {
            Scene::Static => first,
            Scene::Resize => {
                let small = self.started.elapsed().as_secs() % 4 >= 2;
                let target = if small { (1280, 720) } else { (1366, 768) };
                if (self.width, self.height) != target {
                    (self.width, self.height) = target;
                    self.canvas = desktop_background(self.width, self.height);
                    return true;
                }
                first
            }
            Scene::Mouse => {
                let pointer = *self
                    .injected
                    .pointer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let moved = pointer != self.pointer;
                self.pointer = pointer;
                first || moved
            }
            Scene::Typing => {
                let line = (tick as usize / 30) % (self.height / 18).max(1);
                glyph_row(
                    &mut self.canvas,
                    self.width,
                    self.height,
                    line,
                    u64::from(tick),
                    [40, 40, 40],
                );
                true
            }
            Scene::Motion => {
                let top = STAMP_HEIGHT * self.width * BYTES;
                let step = 18 * self.width * BYTES;
                if self.canvas.len() > top + step {
                    self.canvas.copy_within(top + step.., top);
                    let line = (self.height - STAMP_HEIGHT - 8) / 18 - 1;
                    glyph_row(
                        &mut self.canvas,
                        self.width,
                        self.height,
                        line,
                        u64::from(tick),
                        [40, 40, 40],
                    );
                }
                true
            }
        }
    }

    fn compose(&mut self) -> CapturedFrame {
        self.sequence += 1;
        write_stamp(
            &mut self.canvas,
            self.width,
            Stamp {
                sequence: self.sequence,
                captured_ms: self
                    .epoch_ms
                    .wrapping_add(self.epoch.elapsed().as_millis() as u32),
            },
        );
        let mut bgra = self.canvas.clone();
        if self.scene == Scene::Mouse {
            let (left, top) = if self.pointer == (0, 0) {
                (self.width / 2, self.height / 2)
            } else {
                (self.pointer.0 as usize, self.pointer.1 as usize)
            };
            for y in top..(top + CURSOR).min(self.height) {
                for x in left..(left + CURSOR - (y - top)).min(self.width) {
                    paint(&mut bgra, self.width, x, y, [0, 0, 0]);
                }
            }
        }
        CapturedFrame {
            width: self.width as u32,
            height: self.height as u32,
            bgra,
        }
    }
}

impl FrameSource for SyntheticFrames {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>, DesktopError> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if let Some(last) = self.last
                && last + FRAME_INTERVAL > now
            {
                std::thread::sleep((last + FRAME_INTERVAL - now).min(deadline - now));
                continue;
            }
            if self.advance() {
                self.last = Some(Instant::now());
                return Ok(Some(self.compose()));
            }
            std::thread::sleep(Duration::from_millis(2).min(deadline - now));
        }
    }
}

struct SyntheticInput(Arc<Injected>);

impl InputSink for SyntheticInput {
    fn inject(&mut self, event: InputEvent) -> Result<(), DesktopError> {
        if self.0.events.fetch_add(1, Ordering::Relaxed) == 0 {
            self.0.first_ms.store(unix_ms(), Ordering::Relaxed);
        }
        if let InputEvent::PointerMove { x, y } = event {
            *self
                .0
                .pointer
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = (x, y);
            self.0
                .arrivals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((x, y, Instant::now()));
        }
        Ok(())
    }

    fn resize(&mut self, _width: u32, _height: u32) {}
}

impl SyntheticDesktop {
    pub fn frames(&self) -> Box<dyn FrameSource> {
        let (width, height) = (self.width as usize, self.height as usize);
        Box::new(SyntheticFrames {
            scene: self.scene,
            canvas: desktop_background(width, height),
            width,
            height,
            epoch: self.epoch,
            epoch_ms: self.epoch_ms,
            started: Instant::now(),
            sequence: 0,
            pointer: (0, 0),
            last: None,
            injected: Arc::clone(&self.injected),
        })
    }
}

impl DesktopProvider for SyntheticDesktop {
    fn open(&self) -> Result<OpenedDesktop, DesktopError> {
        Ok(OpenedDesktop {
            frames: self.frames(),
            input: Ok(Box::new(SyntheticInput(Arc::clone(&self.injected)))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stadesk_codec::{EncoderSettings, I420Frame, Vp9Decoder, Vp9Encoder};

    #[test]
    fn stamp_survives_a_vp9_round_trip() {
        let desktop = SyntheticDesktop {
            scene: Scene::Motion,
            width: 1280,
            height: 720,
            epoch: Instant::now(),
            epoch_ms: 0,
            injected: Arc::default(),
        };
        let mut frames = desktop.frames();
        let mut encoder = Vp9Encoder::new(EncoderSettings::new(1280, 720, 2_000)).unwrap();
        let mut decoder = Vp9Decoder::new(2).unwrap();
        for expected in 1..=10u32 {
            let frame = frames.next_frame(Duration::from_secs(1)).unwrap().unwrap();
            let image = I420Frame::from_bgra(1280, 720, &frame.bgra, frame.stride()).unwrap();
            let packets = encoder
                .encode(&image, i64::from(expected) * 33, false)
                .unwrap();
            let decoded = decoder.decode(&packets[0].data).unwrap();
            let stamp = read_stamp(decoded[0].y(), 1280).unwrap();
            assert_eq!(stamp.sequence, expected);
        }
    }

    #[test]
    fn static_scene_produces_exactly_one_frame() {
        let desktop = SyntheticDesktop {
            scene: Scene::Static,
            width: 640,
            height: 360,
            epoch: Instant::now(),
            epoch_ms: 0,
            injected: Arc::default(),
        };
        let mut frames = desktop.frames();
        assert!(
            frames
                .next_frame(Duration::from_millis(50))
                .unwrap()
                .is_some()
        );
        assert!(
            frames
                .next_frame(Duration::from_millis(80))
                .unwrap()
                .is_none()
        );
    }
}
