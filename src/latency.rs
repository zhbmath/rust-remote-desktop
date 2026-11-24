//! Opt-in pipeline latency instrumentation.
//!
//! Every sample point is guarded by a single relaxed atomic load, so leaving the
//! calls in the hot path costs nothing measurable.  Set `RD_LATENCY=1` to turn
//! it on; a reporter thread then prints P50/P95/Max per stage every 5 seconds.
//!
//! Stages follow the actual data path:
//!   capture timestamp -> ffmpeg stdin write (CAPTURE_AGE)
//!   stdin blocking write                         (STDIN_WRITE)
//!   encoded slice NALU cadence out of ffmpeg     (NAL_INTERVAL)
//!   RTP packetization / write_sample             (SAMPLE_WRITE)
//! In-flight frames (written but not yet emitted) are reported as `depth`,
//! which is the encoder-side latency lower bound in frames.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static ENABLED: AtomicBool = AtomicBool::new(false);
static TIMECODE: AtomicBool = AtomicBool::new(false);

/// Keep memory bounded: a 5 s window at 60 fps is 300 samples.
const MAX_SAMPLES: usize = 8192;

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn init_from_env() -> bool {
    let tc = std::env::var("RD_TIMECODE")
        .map(|v| !(v == "0" || v.is_empty()))
        .unwrap_or(false);
    TIMECODE.store(tc, Ordering::Relaxed);
    let on = tc
        || std::env::var("RD_LATENCY")
            .map(|v| !(v == "0" || v.is_empty()))
            .unwrap_or(false);
    ENABLED.store(on, Ordering::Relaxed);
    on
}

pub fn timecode_enabled() -> bool {
    TIMECODE.load(Ordering::Relaxed)
}

/// Number of 8x8 blocks of the machine-readable strip: 16 data bits + 1 marker.
pub const TC_BLOCKS: usize = 17;
pub const TC_BLOCK: usize = 8;
/// Width/height of the strip in pixels (must match static/index.html).
pub const TC_WIDTH: usize = TC_BLOCKS * TC_BLOCK;
pub const TC_HEIGHT: usize = TC_BLOCK;

/// Paint the low 16 bits of `ts_ms` as black/white 8x8 blocks in the top-left
/// corner of a BGRA frame.  Block 16 is always white so the reader can tell a
/// real strip from ordinary picture content.
pub fn paint_timecode(buf: &mut [u8], width: usize, height: usize, ts_ms: u64) {
    let stride = width * 4;
    if width < TC_WIDTH || height < TC_HEIGHT || buf.len() < stride * TC_HEIGHT {
        return;
    }
    let value = (ts_ms & 0xFFFF) as u16;
    for block in 0..TC_BLOCKS {
        let on = if block < 16 {
            (value >> block) & 1 == 1
        } else {
            true
        };
        let x0 = block * TC_BLOCK;
        let v = if on { 255u8 } else { 0u8 };
        for y in 0..TC_HEIGHT {
            let row = y * stride + x0 * 4;
            for x in 0..TC_BLOCK {
                let o = row + x * 4;
                buf[o] = v;
                buf[o + 1] = v;
                buf[o + 2] = v;
                buf[o + 3] = 255;
            }
        }
    }
}

/// A latency stage: keeps the samples of the current report window.
pub struct Stage {
    name: &'static str,
    unit: &'static str,
    samples: Mutex<Vec<u32>>,
}

impl Stage {
    const fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            samples: Mutex::new(Vec::new()),
        }
    }

    pub fn record(&self, value: u32) {
        if let Ok(mut v) = self.samples.lock() {
            if v.len() < MAX_SAMPLES {
                v.push(value);
            }
        }
    }

    /// Drain the window and return `(count, p50, p95, max)`.
    fn drain(&self) -> Option<(usize, u32, u32, u32)> {
        let mut v: Vec<u32> = {
            let mut guard = self.samples.lock().ok()?;
            guard.drain(..).collect()
        };
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        let last = v.len() - 1;
        let at = |q: f64| v[((last as f64) * q).round() as usize];
        Some((v.len(), at(0.50), at(0.95), v[last]))
    }

    fn report(&self, out: &mut String) {
        if let Some((n, p50, p95, max)) = self.drain() {
            out.push_str(&format!(
                " {} p50={}{} p95={}{} max={}{} n={}",
                self.name, p50, self.unit, p95, self.unit, max, self.unit, n
            ));
        }
    }
}

/// Capture-time stamp -> start of the ffmpeg stdin write, in ms.
pub static CAPTURE_AGE: Stage = Stage::new("cap_age", "ms");
/// Blocking `write_all` of one raw frame into ffmpeg stdin, in us.
pub static STDIN_WRITE: Stage = Stage::new("stdin_w", "us");
/// Interval between two encoded slice NALUs (= frame cadence), in us.
pub static NAL_INTERVAL: Stage = Stage::new("nal_iv", "us");
/// `TrackLocalStaticSample::write_sample`, in us.
pub static SAMPLE_WRITE: Stage = Stage::new("sample_w", "us");

/// Raw frames accepted by the encoder.
pub static FRAMES_IN: AtomicU64 = AtomicU64::new(0);
/// Encoded slice NALUs (one per frame for this baseline/H.264 config).
pub static AUS_OUT: AtomicU64 = AtomicU64::new(0);

/// Start the background reporter.  Call only when instrumentation is enabled.
pub fn spawn_reporter(fps: u32) {
    std::thread::spawn(move || {
        let mut prev_in = 0u64;
        let mut prev_out = 0u64;
        let mut last = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let dt = last.elapsed().as_secs_f32().max(0.001);
            last = Instant::now();

            let frames_in = FRAMES_IN.load(Ordering::Relaxed);
            let aus_out = AUS_OUT.load(Ordering::Relaxed);
            let depth = frames_in.saturating_sub(aus_out);
            let fps_of = |now: u64, prev: u64| (now - prev) as f32 / dt;

            let mut line = format!(
                "[lat] in={:.1}fps out={:.1}fps depth={}f(~{:.0}ms)",
                fps_of(frames_in, prev_in),
                fps_of(aus_out, prev_out),
                depth,
                depth as f32 * 1000.0 / fps.max(1) as f32
            );
            CAPTURE_AGE.report(&mut line);
            STDIN_WRITE.report(&mut line);
            NAL_INTERVAL.report(&mut line);
            SAMPLE_WRITE.report(&mut line);

            prev_in = frames_in;
            prev_out = aus_out;
            tracing::info!("{}", line);
        }
    });
}
