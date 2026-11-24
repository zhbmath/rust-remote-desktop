//! macOS screen capture using CoreGraphics (CGDisplayCreateImage).
//!
//! Captures the desktop as a BGRA frame and pushes it to the encoder.
//! Multi-display hot-switching is supported via `select_display`.

use crate::capture::{Frame, Capture};
use core_graphics::display::{CGDisplayCreateImage, CGGetActiveDisplayList};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc::SyncSender};
use std::time::Duration;

/// macOS screen capture using CoreGraphics.
pub struct CoreGraphicsCapture {
    running: Arc<AtomicBool>,
    display_id: Arc<AtomicU32>,
}

impl CoreGraphicsCapture {
    pub fn new() -> Self {
        let primary = unsafe { core_graphics::display::CGMainDisplayID() };
        Self {
            running: Arc::new(AtomicBool::new(false)),
            display_id: Arc::new(AtomicU32::new(primary)),
        }
    }
}

/// Enumerate all active displays. Returns (display_id, width, height, is_primary).
fn enumerate_active_displays() -> Vec<(u32, u64, u64, bool)> {
    let max_displays = 16u32;
    let mut display_ids = vec![0u32; max_displays as usize];
    let mut count = 0u32;
    unsafe {
        let err = CGGetActiveDisplayList(max_displays, display_ids.as_mut_ptr(), &mut count);
        if err != 0 {
            return vec![];
        }
    }
    display_ids.truncate(count as usize);

    let primary = unsafe { core_graphics::display::CGMainDisplayID() };
    display_ids
        .into_iter()
        .map(|id| {
            let bounds = unsafe { core_graphics::display::CGDisplayBounds(id) };
            let w = bounds.size.width as u64;
            let h = bounds.size.height as u64;
            (id, w, h, id == primary)
        })
        .collect()
}

impl Capture for CoreGraphicsCapture {
    fn start(&self, frame_tx: SyncSender<Frame>) -> anyhow::Result<()> {
        self.running.store(true, Ordering::Relaxed);
        let running = self.running.clone();
        let display_id = self.display_id.clone();

        std::thread::spawn(move || {
            let initial = display_id.load(Ordering::Relaxed);
            log!("[macos] capture started (display_id={})", initial);
            let target_fps = 60u64;
            let frame_interval = Duration::from_millis(1000 / target_fps);

            while running.load(Ordering::Relaxed) {
                let t0 = std::time::Instant::now();

                // Re-read display_id each iteration to support hot-switching
                let current_display = display_id.load(Ordering::Relaxed);

                let cg_image = match CGDisplayCreateImage(current_display) {
                    Some(img) => img,
                    None => {
                        log!("[macos] CGDisplayCreateImage failed");
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };

                let width = cg_image.width();
                let height = cg_image.height();

                // Get raw pixel data from the CGImage data provider.
                // CGDisplayCreateImage returns 32-bit BGRA on little-endian macOS,
                // which is exactly what the FFmpeg encoder expects.
                let data_provider = cg_image.data_provider();
                let cf_data = data_provider.data();
                let bytes = cf_data.bytes();
                let bgra_data = bytes.to_vec();

                let frame = Frame {
                    data: std::sync::Arc::new(bgra_data),
                    width: width as u32,
                    height: height as u32,
                    timestamp: t0.elapsed().as_millis() as u64,
                };

                if frame_tx.send(frame).is_err() {
                    break;
                }

                let elapsed = t0.elapsed();
                if elapsed < frame_interval {
                    std::thread::sleep(frame_interval - elapsed);
                }
            }

            log!("[macos] capture stopped");
        });

        Ok(())
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }

    fn select_display(&self, display_id: u32) -> anyhow::Result<()> {
        self.display_id.store(display_id, Ordering::Relaxed);
        log!("[macos] selected display: {}", display_id);
        Ok(())
    }

    fn enumerate_displays(&self) -> Vec<(u32, u64, u64, bool)> {
        enumerate_active_displays()
    }
}
