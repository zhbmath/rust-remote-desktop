use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use xcb::{composite, damage, x, xfixes, Xid};

use super::{Capture, Frame};

pub struct X11Capture {
    stop_flag: Arc<AtomicBool>,
    skip_overlay: bool,
}

impl Capture for X11Capture {
    fn new() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            skip_overlay: false,
        }
    }

    fn start(&self, tx: mpsc::SyncSender<Frame>) -> anyhow::Result<()> {
        self.stop_flag.store(false, Ordering::Relaxed);
        let stop = self.stop_flag.clone();
        let skip_overlay = self.skip_overlay;
        thread::spawn(move || {
            if let Err(e) = capture_loop(tx, stop, skip_overlay) {
                log!("[x11] capture error: {:?}", e);
            }
        });
        Ok(())
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

impl X11Capture {
    /// Create X11 capture that skips Composite Overlay Window and uses
    /// root window directly. Useful on QXL virtual GPUs where the overlay
    /// window returns invalid/uninitialized data.
    pub fn new_root_only() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            skip_overlay: true,
        }
    }
}

// ── Composite Setup ──────────────────────────────────────────────────

/// Capture source: which drawable to read pixels from.
enum CaptureSource {
    /// Capture from root window directly (simple case, no compositor)
    RootWindow,
    /// Capture from the Composite Overlay Window (NVIDIA / compositor case)
    OverlayWindow { overlay: x::Window, subwindows_redirected: bool },
    /// Capture from the named pixmap (redirected offscreen buffer)
    NamedPixmap { pixmap: x::Pixmap },
}

/// Set up XComposite for screen capture.
///
/// Strategy (in order of preference):
/// 1. Try Composite Overlay Window — this is the correct way to capture
///    the composited output on NVIDIA and other drivers.
///    Do a test capture to verify the overlay has valid content.
/// 2. If overlay returns green/uninitialized data (QXL virtual GPU issue),
///    try NameWindowPixmap for the redirected offscreen buffer.
/// 3. If overlay is the root window (no compositor running), try
///    RedirectSubwindows + NameWindowPixmap for the redirected root pixmap.
/// 4. Fall back to direct root window capture.
fn init_composite(
    conn: &xcb::Connection,
    root: x::Window,
    width: u32,
    height: u32,
    root_depth: u8,
) -> anyhow::Result<CaptureSource> {
    // Query Composite extension version (need >= 0.3 for GetOverlayWindow)
    let cookie = conn.send_request(&composite::QueryVersion {
        client_major_version: 0,
        client_minor_version: 4,
    });
    let reply = conn.wait_for_reply(cookie)?;
    log!(
        "[x11] Composite extension version: {}.{}",
        reply.major_version(),
        reply.minor_version()
    );

    // Try to get the Composite Overlay Window
    // This window is maintained by the compositor and contains the
    // final composited output — the same pixels visible on screen.
    let overlay_cookie = conn.send_request(&composite::GetOverlayWindow { window: root });
    match conn.wait_for_reply(overlay_cookie) {
        Ok(overlay_reply) => {
            let overlay = overlay_reply.overlay_win();

            // Check if the overlay window is the same as root
            // (means no compositor is managing the overlay)
            if overlay == root {
                log!("[x11] Overlay window is root — no compositor managing overlay");

                // Try RedirectSubwindows + NameWindowPixmap
                return try_name_pixmap(conn, root);
            }

            // Query overlay geometry for diagnostics
            let overlay_depth = if let Ok(geom) = query_window_geometry(conn, overlay) {
                log!(
                    "[x11] Composite Overlay Window: {:?}, {}x{}, depth={}",
                    overlay,
                    geom.width,
                    geom.height,
                    geom.depth
                );
                geom.depth
            } else {
                root_depth
            };

            // Map the overlay window to ensure it's visible
            // (some compositors unmap it when nothing is drawn on it)
            conn.send_request(&x::MapWindow { window: overlay });
            conn.flush()?;

            // Select event mask on overlay so we receive
            // ConfigureNotify when its size changes
            conn.send_request(&x::ChangeWindowAttributes {
                window: overlay,
                value_list: &[x::Cw::EventMask(
                    x::EventMask::SUBSTRUCTURE_NOTIFY
                    | x::EventMask::STRUCTURE_NOTIFY
                )],
            });
            conn.flush()?;

            // Also redirect subwindows on root so compositing is active
            conn.send_request(&composite::RedirectSubwindows {
                window: root,
                update: composite::Redirect::Automatic,
            });
            conn.flush()?;

            // Test capture from overlay to check if it has valid content.
            // On QXL virtual GPUs, the overlay window may return
            // green/uninitialized data instead of the composited output.
            // Use a large enough test area (full width, at least 64 rows)
            // to reliably detect green/uninitialized data. A small test
            // area (like 64x4) can miss periodic stripe patterns where
            // only some rows are green, causing false negatives.
            log!("[x11] Testing overlay window capture...");
            thread::sleep(Duration::from_millis(100)); // Wait for compositor to paint
            let test_height = height.min(64); // At least 64 rows for reliable detection
            if let Ok(test_data) = capture_getimage(
                conn,
                x::Drawable::Window(overlay),
                width,
                test_height,
                overlay_depth,
                true, // verbose for test capture
            ) {
                if is_frame_mostly_green(&test_data) {
                    log!("[x11] Overlay window returns green/uninitialized data (QXL driver issue)");
                    log!("[x11] Trying NameWindowPixmap fallback...");

                    // Unredirect our redirect (compositor may still have its own)
                    conn.send_request(&composite::UnredirectSubwindows {
                        window: root,
                        update: composite::Redirect::Automatic,
                    });
                    conn.flush()?;

                    // Try named pixmap capture
                    match try_name_pixmap(conn, root) {
                        Ok(src) => return Ok(src),
                        Err(e) => {
                            log!("[x11] NameWindowPixmap also failed: {:?}", e);
                            log!("[x11] Falling back to root window capture");
                            return Ok(CaptureSource::RootWindow);
                        }
                    }
                }
                log!("[x11] Overlay window test capture OK, using overlay");
            } else {
                log!("[x11] Overlay window test capture failed, trying alternatives");
                return try_name_pixmap(conn, root);
            }

            log!("[x11] Using Composite Overlay Window for capture");
            Ok(CaptureSource::OverlayWindow {
                overlay,
                subwindows_redirected: true,
            })
        }
        Err(e) => {
            log!(
                "[x11] GetOverlayWindow failed: {:?}, trying NameWindowPixmap",
                e
            );
            try_name_pixmap(conn, root)
        }
    }
}

struct WindowGeometry {
    width: u16,
    height: u16,
    depth: u8,
}

fn query_window_geometry(conn: &xcb::Connection, window: x::Window) -> anyhow::Result<WindowGeometry> {
    let cookie = conn.send_request(&x::GetGeometry {
        drawable: x::Drawable::Window(window),
    });
    let reply = conn.wait_for_reply(cookie)?;
    Ok(WindowGeometry {
        width: reply.width(),
        height: reply.height(),
        depth: reply.depth(),
    })
}

fn query_window_geometry_pixmap(conn: &xcb::Connection, pixmap: x::Pixmap) -> anyhow::Result<WindowGeometry> {
    let cookie = conn.send_request(&x::GetGeometry {
        drawable: x::Drawable::Pixmap(pixmap),
    });
    let reply = conn.wait_for_reply(cookie)?;
    Ok(WindowGeometry {
        width: reply.width(),
        height: reply.height(),
        depth: reply.depth(),
    })
}

/// Attempt RedirectSubwindows + NameWindowPixmap approach.
/// This captures from the redirected offscreen buffer, which contains
/// the composited desktop content even when the overlay window is broken
/// (e.g. QXL virtual GPU returning green/uninitialized overlay data).
fn try_name_pixmap(conn: &xcb::Connection, root: x::Window) -> anyhow::Result<CaptureSource> {
    // Redirect root window subwindows
    conn.send_request(&composite::RedirectSubwindows {
        window: root,
        update: composite::Redirect::Automatic,
    });
    conn.flush()?;

    // Wait a moment for the redirect to take effect
    thread::sleep(Duration::from_millis(50));

    // Drain any events generated by the redirect
    while conn.poll_for_event()?.is_some() {}

    // Try NameWindowPixmap
    let pixmap: x::Pixmap = conn.generate_id();
    conn.send_request(&composite::NameWindowPixmap {
        window: root,
        pixmap,
    });
    conn.flush()?;

    // Verify the pixmap is valid by querying its geometry
    let geom_cookie = conn.send_request(&x::GetGeometry {
        drawable: x::Drawable::Pixmap(pixmap),
    });
    match conn.wait_for_reply(geom_cookie) {
        Ok(geom) => {
            log!(
                "[x11] NameWindowPixmap succeeded: {:?}, {}x{}, depth={}",
                pixmap,
                geom.width(),
                geom.height(),
                geom.depth()
            );

            // Test capture from the named pixmap to verify it works
            // (NVIDIA drivers don't support GetImage on named pixmaps)
            let test_depth = geom.depth();
            if let Ok(test_data) = capture_getimage(
                conn,
                x::Drawable::Pixmap(pixmap),
                geom.width() as u32,
                (geom.height() as u32).min(4), // Small test area
                test_depth,
                true, // verbose for test capture
            ) {
                // Check if the pixmap data is valid (not all zeros)
                let is_blank = test_data.iter().take(4096).all(|&b| b == 0);
                if !is_blank {
                    log!("[x11] Using NamedPixmap for capture (bypasses broken overlay)");
                    return Ok(CaptureSource::NamedPixmap { pixmap });
                }
                log!("[x11] NamedPixmap data is blank, trying root window");
            } else {
                log!("[x11] GetImage on NamedPixmap failed (driver limitation)");
            }

            // NamedPixmap capture didn't work, free the pixmap and fall back
            conn.send_request(&x::FreePixmap { pixmap });
            conn.flush()?;
            log!("[x11] Falling back to direct root window capture");
            Ok(CaptureSource::RootWindow)
        }
        Err(e) => {
            log!("[x11] NameWindowPixmap GetGeometry failed: {:?}", e);
            log!("[x11] Falling back to direct root window capture");
            Ok(CaptureSource::RootWindow)
        }
    }
}

// ── XDamage Setup ────────────────────────────────────────────────────

fn init_damage(conn: &xcb::Connection, drawable: x::Drawable) -> anyhow::Result<damage::Damage> {
    let cookie = conn.send_request(&damage::QueryVersion {
        client_major_version: 1,
        client_minor_version: 1,
    });
    let _reply = conn.wait_for_reply(cookie)?;

    let dmg: damage::Damage = conn.generate_id();
    conn.send_request(&damage::Create {
        damage: dmg,
        drawable,
        level: damage::ReportLevel::NonEmpty,
    });
    conn.flush()?;

    log!("[x11] XDamage enabled for change detection");
    Ok(dmg)
}

// ── Frame Capture ────────────────────────────────────────────────────

/// Check if a BGRA frame is predominantly green, indicating an uninitialized
/// Composite Overlay Window (common on QXL virtual GPUs where the overlay
/// contains green GPU memory instead of actual composited content).
fn is_frame_mostly_green(data: &[u8]) -> bool {
    if data.len() < 16 {
        return false;
    }

    // Sample pixels evenly across the BGRA data
    let pixel_count = data.len() / 4;
    let sample_step = (pixel_count / 500).max(1);
    let mut green_count = 0u32;
    let mut total_samples = 0u32;

    for i in (0..pixel_count).step_by(sample_step) {
        let offset = i * 4;
        if offset + 3 >= data.len() {
            break;
        }
        let b = data[offset] as i32;
        let g = data[offset + 1] as i32;
        let r = data[offset + 2] as i32;

        // Green pixel: G channel significantly dominant over R and B
        if g > 80 && g - r > 40 && g - b > 40 {
            green_count += 1;
        }
        total_samples += 1;
    }

    if total_samples == 0 {
        return false;
    }

    let green_ratio = green_count as f32 / total_samples as f32;
    if green_ratio > 0.4 {
        log!(
            "[x11] Green pixel ratio: {:.1}% ({}/{})",
            green_ratio * 100.0,
            green_count,
            total_samples
        );
    }
    green_ratio > 0.4
}

/// Capture a frame using regular XCB GetImage.
/// This is the most compatible method — works on NVIDIA drivers
/// when capturing from the Composite Overlay Window.
/// Set `verbose` to true to log format diagnostics (only for test captures).
fn capture_getimage(
    conn: &xcb::Connection,
    drawable: x::Drawable,
    width: u32,
    height: u32,
    depth: u8,
    verbose: bool,
) -> anyhow::Result<Vec<u8>> {
    let plane_mask = if depth >= 32 {
        u32::MAX
    } else {
        (1u32 << depth) - 1
    };

    let cookie = conn.send_request(&x::GetImage {
        format: x::ImageFormat::ZPixmap,
        drawable,
        x: 0,
        y: 0,
        width: width as u16,
        height: height as u16,
        plane_mask,
    });
    let reply = conn.wait_for_reply(cookie)?;

    let reply_depth = reply.depth() as usize;
    let raw_data = reply.data();

    // Query the server's pixmap format to determine actual bytes-per-pixel
    // and scanline padding. Different X11 servers report depth=24 with
    // different bpp:
    //   - Some use 32bpp (4 bytes/pixel, BGRX) — most common
    //   - Some use 24bpp (3 bytes/pixel, BGR) — e.g. QXL driver
    // scanline_pad determines row alignment (typically 32 or 64 bits).
    // Using the wrong stride causes horizontal offset/skew artifacts.
    let setup = conn.get_setup();
    let fmt_info = setup
        .pixmap_formats()
        .iter()
        .find(|fmt| fmt.depth() == reply_depth as u8);
    let bpp = fmt_info
        .map(|fmt| fmt.bits_per_pixel() as usize)
        .unwrap_or(if reply_depth == 32 { 32 } else { 24 });
    let scanline_pad = fmt_info
        .map(|fmt| fmt.scanline_pad() as usize)
        .unwrap_or(32);

    // Calculate expected stride for diagnostics
    let stride = ((width as usize) * bpp + scanline_pad - 1) / scanline_pad
        * (scanline_pad / 8);

    // Log format diagnostics only when verbose (test captures)
    if verbose {
        let expected_total = stride * (height as usize);
        log!(
            "[x11] GetImage: depth={}, bpp={}, scanline_pad={}, stride={}, data_len={}, expected_total={}",
            reply_depth, bpp, scanline_pad, stride, raw_data.len(), expected_total
        );
    }

    convert_to_bgra(raw_data, reply_depth, bpp, scanline_pad, width, height)
}

/// Convert raw X11 pixel data to BGRA format for FFmpeg.
///
/// `depth` is the X11 visual depth (24 or 32).
/// `bpp` is the actual bits per pixel in the ZPixmap data (24 or 32).
/// `scanline_pad` is the scanline alignment in bits (typically 32 or 64).
/// The stride per row is calculated from width, bpp, and scanline_pad
/// to correctly skip any row-end padding bytes.
fn convert_to_bgra(
    data: &[u8],
    depth: usize,
    bpp: usize,
    scanline_pad: usize,
    width: u32,
    height: u32,
) -> anyhow::Result<Vec<u8>> {
    // Calculate the real stride (bytes per row including padding)
    let stride = ((width as usize) * bpp + scanline_pad - 1) / scanline_pad
        * (scanline_pad / 8);
    let pixel_count = (width as usize) * (height as usize);
    let bgra_len = pixel_count * 4;
    let mut bgra = vec![0u8; bgra_len];

    if (depth == 32 && bpp == 32) || (depth == 24 && bpp == 32) {
        // BGRX → BGRA: bulk copy entire data, then fix alpha in-place
        // For 32bpp with no stride padding, do a single bulk copy
        if stride == (width as usize) * 4 && data.len() >= bgra_len {
            // Fast path: no row padding, bulk copy everything at once
            bgra.copy_from_slice(&data[..bgra_len]);
        } else {
            // Slow path: copy row by row to skip padding
            let src_row_bytes = (width as usize) * 4;
            for y in 0..height as usize {
                let src_start = y * stride;
                let dst_start = y * src_row_bytes;
                if src_start + src_row_bytes > data.len() || dst_start + src_row_bytes > bgra_len {
                    break;
                }
                bgra[dst_start..dst_start + src_row_bytes]
                    .copy_from_slice(&data[src_start..src_start + src_row_bytes]);
            }
        }
        // Fix alpha: set every 4th byte to 0xFF (covers both BGRX and BGRA input)
        for i in (3..bgra_len).step_by(4) {
            bgra[i] = 0xFF;
        }
    } else if depth == 24 && bpp == 24 {
        // BGR → BGRA: 3 bytes/pixel → 4 bytes/pixel
        let src_row_bytes = (width as usize) * 3;
        let dst_row_bytes = (width as usize) * 4;
        for y in 0..height as usize {
            let src_start = y * stride;
            let dst_start = y * dst_row_bytes;
            if src_start + src_row_bytes > data.len() || dst_start + dst_row_bytes > bgra_len {
                break;
            }
            for px in 0..width as usize {
                let si = src_start + px * 3;
                let di = dst_start + px * 4;
                bgra[di] = data[si];     // B
                bgra[di + 1] = data[si + 1]; // G
                bgra[di + 2] = data[si + 2]; // R
                bgra[di + 3] = 0xFF;     // A
            }
        }
    } else {
        return Err(anyhow::anyhow!(
            "unsupported depth/bpp: depth={}, bpp={}",
            depth,
            bpp
        ));
    }

    Ok(bgra)
}

// ── Main Capture Loop ────────────────────────────────────────────────

fn capture_loop(tx: mpsc::SyncSender<Frame>, stop: Arc<AtomicBool>, skip_overlay: bool) -> anyhow::Result<()> {
    // 1. Connect to X display
    let (conn, screen_num) = xcb::Connection::connect(None)?;
    let setup = conn.get_setup();
    let screen = setup
        .roots()
        .nth(screen_num as usize)
        .ok_or_else(|| anyhow::anyhow!("X11 screen {} not found", screen_num))?;

    let root = screen.root();
    let width = screen.width_in_pixels() as u32;
    let height = screen.height_in_pixels() as u32;
    let root_depth = screen.root_depth();
    log!("[x11] desktop resolution: {}x{}, depth={}", width, height, root_depth);

    // 2. Init XComposite (or skip overlay if requested)
    let capture_source = if skip_overlay {
        log!("[x11] skip_overlay mode: using root window directly");
        CaptureSource::RootWindow
    } else {
        match init_composite(&conn, root, width, height, root_depth) {
            Ok(src) => src,
            Err(e) => {
                log!("[x11] XComposite not available: {:?}, using root window", e);
                CaptureSource::RootWindow
            }
        }
    };

    // Determine the drawable and depth for capture
    let (capture_drawable, capture_depth) = match &capture_source {
        CaptureSource::RootWindow => (x::Drawable::Window(root), root_depth),
        CaptureSource::OverlayWindow { overlay, .. } => {
            let depth = query_window_geometry(&conn, *overlay)
                .map(|g| g.depth)
                .unwrap_or(root_depth);
            (x::Drawable::Window(*overlay), depth)
        }
        CaptureSource::NamedPixmap { pixmap } => {
            let depth = query_window_geometry_pixmap(&conn, *pixmap)
                .map(|g| g.depth)
                .unwrap_or(root_depth);
            (x::Drawable::Pixmap(*pixmap), depth)
        }
    };

    log!(
        "[x11] capture source: {}, depth={}",
        match &capture_source {
            CaptureSource::RootWindow => "root window",
            CaptureSource::OverlayWindow { .. } => "overlay window",
            CaptureSource::NamedPixmap { .. } => "named pixmap",
        },
        capture_depth
    );

    // 3. Init XDamage — efficient change detection
    let damage_drawable = match &capture_source {
        CaptureSource::RootWindow => x::Drawable::Window(root),
        CaptureSource::OverlayWindow { overlay, .. } => x::Drawable::Window(*overlay),
        CaptureSource::NamedPixmap { .. } => x::Drawable::Window(root), // Damage on root for pixmap
    };
    let damage_obj = init_damage(&conn, damage_drawable).ok();

    // 4. Capture loop
    let mut frame_count = 0u32;
    let mut last_log = std::time::Instant::now();
    let capture_interval = Duration::from_millis(16); // ~60fps target
    let mut damage_works = false; // Track if we've ever received a damage event
    let mut no_damage_count = 0u32; // Count consecutive no-damage cycles

    // Runtime green-screen detection: track consecutive green frames
    // from overlay window to detect QXL driver issues that weren't
    // caught during initialization (e.g. overlay starts valid then
    // becomes green after a few frames).
    let mut green_frame_count: u32 = 0;
    let mut current_drawable = capture_drawable;
    let mut current_depth = capture_depth;
    let mut fell_back_to_root = false;
    // Only warn once when the desktop is resized at runtime (see ConfigureNotify).
    let mut resize_warned = false;

    while !stop.load(Ordering::Relaxed) {
        let frame_start = std::time::Instant::now();

        // Poll for damage events (change detection)
        // Only skip capture if damage is actually working (we've seen at least one event)
        let mut has_damage = false;
        if let Some(dmg) = damage_obj {
            while let Some(event) = conn.poll_for_event()? {
                match event {
                    xcb::Event::Damage(damage::Event::Notify(_)) => {
                        has_damage = true;
                        damage_works = true;
                    }
                    xcb::Event::X(x::Event::ConfigureNotify(ev)) => {
                        // Overlay window size may have changed.  The encoder was
                        // created by `main` for the startup resolution and cannot be
                        // resized at runtime, so switching dimensions here would feed
                        // it frames of the wrong size (corrupted picture).  Keep the
                        // original geometry and tell the user to restart instead.
                        let new_w = ev.width() as u32;
                        let new_h = ev.height() as u32;
                        if (new_w != width || new_h != height) && !resize_warned {
                            log!(
                                "[x11] desktop resized: {}x{} -> {}x{}; keeping {}x{} to match the encoder (restart to apply)",
                                width, height, new_w, new_h, width, height
                            );
                            resize_warned = true;
                        }
                    }
                    _ => {}
                }
            }

            // Acknowledge damage
            let none_region: xfixes::Region = xfixes::Region::none();
            conn.send_request(&damage::Subtract {
                damage: dmg,
                repair: none_region,
                parts: none_region,
            });
            conn.flush()?;
        }

        // Decide whether to capture or skip:
        // - Always capture the first frame
        // - If damage tracking works, skip capture when no changes detected
        // - If damage never triggered, fall back to polling mode
        let should_skip = damage_works && !has_damage && frame_count > 0;
        if should_skip {
            no_damage_count += 1;
            thread::sleep(Duration::from_millis(2));

            // Periodic FPS log
            if last_log.elapsed().as_secs() >= 5 {
                let fps = frame_count as f32 / last_log.elapsed().as_secs_f32();
                log!(debug, "[x11] capture FPS: {:.1} (damage-driven)", fps);
                frame_count = 0;
                last_log = std::time::Instant::now();
            }
            continue;
        }

        // If damage has never worked after many cycles, switch to polling
        if !damage_works && frame_count > 0 {
            no_damage_count += 1;
            if no_damage_count > 100 && no_damage_count % 100 == 0 {
                log!("[x11] XDamage not producing events, using polling mode");
            }
            // Throttle to target FPS via sleep
            let elapsed = frame_start.elapsed();
            if elapsed < capture_interval {
                thread::sleep(capture_interval - elapsed);
            }
        }

        // Capture frame using GetImage
        let data = match capture_getimage(&conn, current_drawable, width, height, current_depth, false) {
            Ok(d) => d,
            Err(e) => {
                log!("[x11] capture failed: {:?}", e);

                // If overlay/pixmap capture fails, try falling back to root window
                if !fell_back_to_root {
                    log!("[x11] trying root window fallback...");
                    match capture_getimage(
                        &conn,
                        x::Drawable::Window(root),
                        width,
                        height,
                        root_depth,
                        false,
                    ) {
                        Ok(d) => {
                            current_drawable = x::Drawable::Window(root);
                            current_depth = root_depth;
                            fell_back_to_root = true;
                            d
                        }
                        Err(e2) => {
                            log!("[x11] root window fallback also failed: {:?}", e2);
                            thread::sleep(Duration::from_millis(100));
                            continue;
                        }
                    }
                } else {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        };

        // Runtime green-screen detection for overlay/pixmap capture.
        // On QXL virtual GPUs, the overlay window may initially return
        // valid data but then switch to green/uninitialized content.
        // Detect this at runtime and fall back to root window capture.
        if !fell_back_to_root
            && matches!(capture_source, CaptureSource::OverlayWindow { .. } | CaptureSource::NamedPixmap { .. })
        {
            if is_frame_mostly_green(&data) {
                green_frame_count += 1;
                if green_frame_count >= 3 {
                    log!("[x11] {} consecutive green frames detected from {:?}, falling back to root window",
                        green_frame_count,
                        match &capture_source {
                            CaptureSource::OverlayWindow { .. } => "overlay",
                            CaptureSource::NamedPixmap { .. } => "pixmap",
                            _ => "unknown",
                        });
                    current_drawable = x::Drawable::Window(root);
                    current_depth = root_depth;
                    fell_back_to_root = true;
                }
            } else {
                green_frame_count = 0;
            }
        }

        // Black screen detection
        let is_black = data.iter().take(4096).all(|&b| b == 0);
        if is_black && frame_count == 0 {
            log!("[x11] WARNING: first captured frame appears all black");
        }

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        if tx
            .try_send(Frame {
                data: std::sync::Arc::new(data),
                width,
                height,
                timestamp,
            })
            .is_err()
        {
            // channel full, drop frame
        }

        frame_count += 1;
        no_damage_count = 0; // Reset since we just captured a frame
        if last_log.elapsed().as_secs() >= 5 {
            let fps = frame_count as f32 / last_log.elapsed().as_secs_f32();
            let mode = if damage_works { "damage" } else { "polling" };
            log!(debug, "[x11] capture FPS: {:.1} ({})", fps, mode);
            frame_count = 0;
            last_log = std::time::Instant::now();
        }

        // Throttle to target FPS (in polling mode or after capture)
        if !damage_works {
            let elapsed = frame_start.elapsed();
            if elapsed < capture_interval {
                thread::sleep(capture_interval - elapsed);
            }
        } else {
            // In damage mode, small sleep to avoid busy-waiting
            thread::sleep(Duration::from_millis(2));
        }
    }

    // Cleanup
    if let Some(dmg) = damage_obj {
        conn.send_request(&damage::Destroy { damage: dmg });
        conn.flush()?;
    }

    // Unredirect subwindows if we redirected them
    match capture_source {
        CaptureSource::OverlayWindow {
            subwindows_redirected: true,
            ..
        } => {
            conn.send_request(&composite::UnredirectSubwindows {
                window: root,
                update: composite::Redirect::Automatic,
            });
            conn.flush()?;
        }
        CaptureSource::NamedPixmap { pixmap } => {
            // Free the named pixmap
            conn.send_request(&x::FreePixmap { pixmap });
            conn.flush()?;
            // Unredirect subwindows
            conn.send_request(&composite::UnredirectSubwindows {
                window: root,
                update: composite::Redirect::Automatic,
            });
            conn.flush()?;
        }
        _ => {}
    }

    Ok(())
}
