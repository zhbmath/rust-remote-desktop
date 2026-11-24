//! PipeWire Portal screen capture with DMA-BUF zero-copy support.
//!
//! This module implements screen capture via XDG Desktop Portal's ScreenCast
//! interface + PipeWire streaming. It provides significantly lower latency
//! than X11 GetImage by using DMA-BUF to read GPU framebuffers directly.
//!
//! Architecture:
//!   Portal (D-Bus) → user authorizes → PipeWire FD → DMA-BUF mmap → Frame
//!
//! PipeWire's Rust bindings use Rc/NonNull internally (not Send), so all
//! PipeWire operations run on a dedicated thread. Frames are sent to the
//! main pipeline via mpsc channel.
//!
//! Note: Uses pipewire-rs 0.6 API (compatible with pipewire C >= 0.3.48).
//! libspa 0.6 does not include the high-level param/format/video API,
//! so format negotiation uses raw spa_sys types.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use super::{Capture, Frame};

pub struct PipeWireCapture {
    stop_flag: Arc<AtomicBool>,
}

impl Capture for PipeWireCapture {
    fn new() -> Self
    where
        Self: Sized,
    {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn start(&self, tx: mpsc::SyncSender<Frame>) -> anyhow::Result<()> {
        self.stop_flag.store(false, Ordering::Relaxed);
        let stop = self.stop_flag.clone();
        thread::spawn(move || {
            if let Err(e) = pipewire_capture_loop(tx, stop) {
                log!("[pipewire] capture error: {:?}", e);
            }
        });
        Ok(())
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

impl PipeWireCapture {
    /// Try to create and validate PipeWire capture availability.
    /// Returns error if portal/pipewire is not available.
    pub fn try_new() -> anyhow::Result<Self> {
        if !is_pipewire_available() {
            return Err(anyhow::anyhow!("PipeWire daemon not running"));
        }
        if !is_portal_available() {
            return Err(anyhow::anyhow!(
                "xdg-desktop-portal not running (install xdg-desktop-portal)"
            ));
        }
        Ok(Self::new())
    }
}

// ── Availability Checks ──────────────────────────────────────────────

fn is_pipewire_available() -> bool {
    // Check system-wide PipeWire socket
    if std::path::Path::new("/run/pipewire/pipewire-0").exists() {
        return true;
    }
    // Check per-user PipeWire sockets under /run/user/<uid>/
    // The socket can be either /run/user/<uid>/pipewire-0 (common)
    // or /run/user/<uid>/pipewire/pipewire-0 (less common)
    if let Ok(entries) = std::path::Path::new("/run/user").read_dir() {
        for entry in entries.flatten() {
            let uid_dir = entry.path();
            if uid_dir.join("pipewire-0").exists() {
                return true;
            }
            if uid_dir.join("pipewire/pipewire-0").exists() {
                return true;
            }
        }
    }
    false
}

fn is_portal_available() -> bool {
    // Check D-Bus session bus under /run/user/<uid>/bus
    // Also check for the portal D-Bus activation file
    if let Ok(entries) = std::path::Path::new("/run/user").read_dir() {
        for entry in entries.flatten() {
            let uid_dir = entry.path();
            if uid_dir.join("bus").exists() {
                return true;
            }
        }
    }
    false
}

// ── Portal Negotiation (async, run on tokio runtime) ─────────────────

/// Perform XDG Desktop Portal ScreenCast negotiation.
/// Returns (pipewire_fd, node_id, width, height).
async fn portal_negotiate() -> anyhow::Result<(std::os::fd::OwnedFd, u32, u32, u32)> {
    use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
    use ashpd::desktop::PersistMode;

    let proxy = Screencast::new().await?;
    let session = proxy.create_session().await?;

    // Select source: monitor, embedded cursor, persist permission
    // ashpd 0.9: types parameter expects BitFlags<SourceType>
    proxy
        .select_sources(
            &session,
            CursorMode::Embedded,
            SourceType::Monitor.into(),
            false,
            None,
            PersistMode::Application,
        )
        .await?;

    // Start session — this triggers the permission dialog
    // ashpd 0.9: second parameter is &WindowIdentifier
    let response = proxy
        .start(&session, &ashpd::WindowIdentifier::default())
        .await?
        .response()?;

    if response.streams().is_empty() {
        return Err(anyhow::anyhow!("no streams returned from portal"));
    }

    let stream = &response.streams()[0];
    let node_id = stream.pipe_wire_node_id();
    // size() returns Option<(i32, i32)> — may be None in some portal implementations
    let (width, height) = stream
        .size()
        .map(|(w, h)| (w as u32, h as u32))
        .unwrap_or((0, 0));

    log!(
        "[pipewire] portal authorized: node_id={}, size={}x{}",
        node_id, width, height
    );

    // Get PipeWire remote FD
    let fd = proxy.open_pipe_wire_remote(&session).await?;

    Ok((fd, node_id, width, height))
}

// ── PipeWire Capture Loop ────────────────────────────────────────────

fn pipewire_capture_loop(
    tx: mpsc::SyncSender<Frame>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    // Step 1: Portal negotiation (needs async runtime)
    let (fd, node_id, width, height) = {
        // Create a minimal tokio runtime for the async portal calls
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(portal_negotiate())?
    };

    log!(
        "[pipewire] starting capture: {}x{}, node_id={}",
        width, height, node_id
    );

    // Step 2: PipeWire main loop + stream (not Send, must stay on this thread)
    pipewire_read_frames(fd, node_id, width, height, tx, stop)
}

// ── PipeWire User Data ───────────────────────────────────────────────

/// Shared state for PipeWire stream callbacks.
///
/// pipewire-rs 0.6's `ListenerBuilderT` trait requires `D: Default`,
/// so we implement Default (the tx field uses Option since SyncSender
/// has no Default impl; the actual sender is set when creating user data).
struct StreamUserData {
    /// Raw stream pointer for calling pw_stream_update_params from param_changed.
    stream_ptr: *mut pipewire::sys::pw_stream,
    /// Negotiated video format (SPA_VIDEO_FORMAT_* raw value)
    video_format: u32,
    frame_count: u64,
    last_fps_log: std::time::Instant,
    width: u32,
    height: u32,
    tx: Option<mpsc::SyncSender<Frame>>,
    stop: Arc<AtomicBool>,
}

impl Default for StreamUserData {
    fn default() -> Self {
        Self {
            stream_ptr: std::ptr::null_mut(),
            video_format: spa_sys::SPA_VIDEO_FORMAT_UNKNOWN,
            frame_count: 0,
            last_fps_log: std::time::Instant::now(),
            width: 0,
            height: 0,
            tx: None,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

// ── SPA Pod Helpers ──────────────────────────────────────────────────

/// Get human-readable name for a SPA_VIDEO_FORMAT value
fn video_format_name(fmt: u32) -> &'static str {
    match fmt {
        v if v == spa_sys::SPA_VIDEO_FORMAT_UNKNOWN => "UNKNOWN",
        v if v == spa_sys::SPA_VIDEO_FORMAT_ENCODED => "ENCODED",
        v if v == spa_sys::SPA_VIDEO_FORMAT_I420 => "I420",
        v if v == spa_sys::SPA_VIDEO_FORMAT_YV12 => "YV12",
        v if v == spa_sys::SPA_VIDEO_FORMAT_YUY2 => "YUY2",
        v if v == spa_sys::SPA_VIDEO_FORMAT_UYVY => "UYVY",
        v if v == spa_sys::SPA_VIDEO_FORMAT_AYUV => "AYUV",
        v if v == spa_sys::SPA_VIDEO_FORMAT_RGBx => "RGBx",
        v if v == spa_sys::SPA_VIDEO_FORMAT_BGRx => "BGRx",
        v if v == spa_sys::SPA_VIDEO_FORMAT_xRGB => "xRGB",
        v if v == spa_sys::SPA_VIDEO_FORMAT_xBGR => "xBGR",
        v if v == spa_sys::SPA_VIDEO_FORMAT_RGBA => "RGBA",
        v if v == spa_sys::SPA_VIDEO_FORMAT_BGRA => "BGRA",
        v if v == spa_sys::SPA_VIDEO_FORMAT_ARGB => "ARGB",
        v if v == spa_sys::SPA_VIDEO_FORMAT_ABGR => "ABGR",
        _ => "OTHER",
    }
}

/// Parse format properties from a SPA format pod object.
///
/// Extracts the video format enum and rectangle size from the pod's properties.
/// Returns (video_format, width, height) or None if parsing fails.
///
/// The pod structure is:
/// ```c
/// spa_pod_object {
///     spa_pod pod;       // type = SPA_TYPE_Object
///     uint32_t type;     // SPA_TYPE_OBJECT_Format
///     uint32_t id;
///     spa_pod_prop properties[];  // variable-length array
/// }
/// ```
unsafe fn parse_format_pod(
    param: *const spa_sys::spa_pod,
) -> Option<(u32, u32, u32)> {
    let pod = &*param;

    // Must be an Object type pod
    if pod.type_ != spa_sys::SPA_TYPE_Object {
        return None;
    }

    let obj = param as *const spa_sys::spa_pod_object;

    // Verify it's a Format object type
    if (*obj).body.type_ != spa_sys::SPA_TYPE_OBJECT_Format {
        return None;
    }

    let mut video_format = spa_sys::SPA_VIDEO_FORMAT_UNKNOWN;
    let mut width: u32 = 0;
    let mut height: u32 = 0;

    // Calculate the start of the properties array.
    // spa_pod_object_body only has {type_: u32, id: u32}.
    // Properties follow immediately after the body struct.
    let body_size = (*obj).pod.size as usize;
    let prop_start = (obj as *const u8)
        .add(std::mem::size_of::<spa_sys::spa_pod>())
        .add(std::mem::size_of::<spa_sys::spa_pod_object_body>())
        as *const spa_sys::spa_pod_prop;
    let obj_end = (param as *const u8).add(std::mem::size_of::<spa_sys::spa_pod>() + body_size);

    let mut prop = prop_start;
    while (prop as *const u8) < obj_end {
        let p = &*prop;

        // Check for end marker
        if p.value.type_ == spa_sys::SPA_TYPE_None || p.value.size == 0 {
            break;
        }

        match p.key {
            // SPA_FORMAT_VIDEO_format — value is an Id pod
            k if k == spa_sys::SPA_FORMAT_VIDEO_format => {
                if p.value.type_ == spa_sys::SPA_TYPE_Id && p.value.size >= 4 {
                    let val_ptr = (&p.value as *const spa_sys::spa_pod as *const u8)
                        .add(std::mem::size_of::<spa_sys::spa_pod>());
                    video_format = std::ptr::read_unaligned(val_ptr as *const u32);
                }
            }
            // SPA_FORMAT_VIDEO_size — value is a Rectangle pod
            k if k == spa_sys::SPA_FORMAT_VIDEO_size => {
                if p.value.type_ == spa_sys::SPA_TYPE_Rectangle && p.value.size >= 8 {
                    let val_ptr = (&p.value as *const spa_sys::spa_pod as *const u8)
                        .add(std::mem::size_of::<spa_sys::spa_pod>());
                    let rect = val_ptr as *const spa_sys::spa_rectangle;
                    width = (*rect).width;
                    height = (*rect).height;
                }
            }
            _ => {}
        }

        // Advance to next property: header (key + flags + spa_pod) + value body, aligned to 8
        let prop_total = std::mem::size_of::<spa_sys::spa_pod_prop>() + p.value.size as usize;
        let prop_aligned = (prop_total + 7) & !7;
        prop = (prop as *const u8).add(prop_aligned) as *const spa_sys::spa_pod_prop;
    }

    Some((video_format, width, height))
}

// ── PipeWire Frame Reader ────────────────────────────────────────────

fn pipewire_read_frames(
    fd: std::os::fd::OwnedFd,
    node_id: u32,
    width: u32,
    height: u32,
    tx: mpsc::SyncSender<Frame>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    use pipewire as pw;
    use pw::stream::{Stream, StreamFlags};
    use std::os::fd::AsRawFd;

    // pipewire 0.6: import prelude for ListenerBuilderT trait methods
    use pw::prelude::*;

    // pipewire 0.6: MainLoop and Context are re-exported at crate root
    // MainLoop::new() automatically calls pw::init()
    let main_loop = pw::MainLoop::new()?;
    let context = pw::Context::new(&main_loop)?;
    // pipewire 0.6: connect_fd takes RawFd, not OwnedFd
    let core = context.connect_fd(fd.as_raw_fd(), None)?;

    // Create stream
    let stream_name = "remote-desktop-capture";
    let props = pw::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
    };

    let mut pw_stream: Stream<StreamUserData> = Stream::new(&core, stream_name, props)?;

    // Get raw stream pointer for update_params in param_changed callback.
    //
    // pipewire 0.6's add_local_listener_with_user_data().param_changed()
    // callback has signature Fn(u32, &mut D, *const spa_pod) — no &Stream.
    // But we need to call pw_stream_update_params() from param_changed.
    //
    // Stream::as_ptr() is private in 0.6, so we extract the raw pointer
    // via unsafe cast. Stream<D> first field is ptr: NonNull<pw_stream>,
    // which is #[repr(transparent)] over *mut pw_stream.
    //
    // Safety: The pointer is valid as long as pw_stream stays alive,
    // which it does for the entire duration of this function.
    let stream_raw_ptr: *mut pw::sys::pw_stream = unsafe {
        let stream_ref: *const Stream<StreamUserData> = &pw_stream;
        let ptr_field = stream_ref.cast::<std::ptr::NonNull<pw::sys::pw_stream>>();
        (*ptr_field).as_ptr()
    };

    // Set up user data for the listener
    let user_data = StreamUserData {
        stream_ptr: stream_raw_ptr,
        video_format: spa_sys::SPA_VIDEO_FORMAT_UNKNOWN,
        frame_count: 0,
        last_fps_log: std::time::Instant::now(),
        width,
        height,
        tx: Some(tx),
        stop: stop.clone(),
    };

    // Register a single listener with all callbacks.
    // pipewire 0.6 listener API differences from 0.7:
    //   - state_changed: |old, new| (2 args, no stream/user_data)
    //   - param_changed: |id, user_data, param| (3 args, no stream)
    //   - process: |stream, user_data| (same as 0.7)
    //
    // ListenerBuilderT trait requires D: Default, which StreamUserData implements.
    let main_loop_weak = main_loop.downgrade();
    let _listener = pw_stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(move |old, new| {
            log!("[pipewire] stream state: {:?} -> {:?}", old, new);
            // If we get an error state, quit the main loop
            if matches!(
                new,
                pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected
            ) {
                if let Some(ml) = main_loop_weak.upgrade() {
                    ml.quit();
                }
            }
        })
        .param_changed(|id, ud, param| {
            // SPA_PARAM_Format = 2
            if id != 2 {
                return;
            }
            if param.is_null() {
                return;
            }

            // Parse format properties from the pod
            if let Some((fmt, w, h)) = unsafe { parse_format_pod(param) } {
                ud.video_format = fmt;
                if w > 0 && h > 0 {
                    ud.width = w;
                    ud.height = h;
                }
                log!(
                    "[pipewire] format: {} {}x{}",
                    video_format_name(fmt),
                    ud.width,
                    ud.height
                );
            }

            // Echo back the format pod to accept it.
            // This is the simplest approach: accept whatever format the portal offers.
            // For screen capture, this is typically BGRA or BGRx, both 4 bytes per pixel.
            let mut params = [param as *const spa_sys::spa_pod];
            if !ud.stream_ptr.is_null() {
                unsafe {
                    pw::sys::pw_stream_update_params(
                        ud.stream_ptr,
                        params.as_mut_ptr(),
                        params.len() as u32,
                    );
                }
            }
        })
        .process(|stream, ud| {
            if ud.stop.load(Ordering::Relaxed) {
                return;
            }

            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };

            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }

            let data = &mut datas[0];
            // Extract chunk info before borrowing data mutably for pixel read.
            // Each .chunk() call returns a temporary reference dropped at semicolon.
            let size = data.chunk().size() as usize;
            let chunk_offset = data.chunk().offset() as usize;
            if size == 0 {
                return;
            }

            let frame_w = ud.width;
            let frame_h = ud.height;

            // Screen capture is always opaque content.
            // For BGRA: alpha is already 0xFF, no change.
            // For BGRx: alpha is undefined, we fix it to 0xFF.
            // For RGBA/RGBx: same treatment, alpha set to 0xFF.
            // This is safe for all 4-byte-per-pixel formats used in screen capture.
            let needs_alpha_fix = ud.video_format == spa_sys::SPA_VIDEO_FORMAT_BGRx
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_RGBx
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_xRGB
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_xBGR;

            // Check if the video format is compatible with BGRA (what FFmpeg expects).
            // YUV formats (I420, NV12, YUY2, etc.) have different data layouts
            // and would produce garbled output if sent directly as BGRA.
            let is_bgra_compatible = ud.video_format == spa_sys::SPA_VIDEO_FORMAT_BGRA
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_BGRx
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_RGBA
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_RGBx
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_ARGB
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_xRGB
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_ABGR
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_xBGR;

            if !is_bgra_compatible && ud.frame_count == 0 {
                log!(
                    "[pipewire] WARNING: video format {} is not BGRA-compatible! \
                     FFmpeg expects BGRA input. The output may appear garbled or green. \
                     Consider using --capture x11 instead.",
                    video_format_name(ud.video_format)
                );
            }

            // Handle RGB-swap formats (RGBx/RGBA/xRGB → need to swap R and B channels)
            let needs_rgb_swap = ud.video_format == spa_sys::SPA_VIDEO_FORMAT_RGBx
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_RGBA
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_ARGB
                || ud.video_format == spa_sys::SPA_VIDEO_FORMAT_xRGB;

            // Read pixel data
            let pixel_data = if let Some(mapped) = data.data() {
                // Shared memory buffer — data is directly accessible
                let slice = &mapped[..size.min(mapped.len())];

                if needs_alpha_fix || needs_rgb_swap {
                    let mut fixed = slice.to_vec();
                    for px in fixed.chunks_exact_mut(4) {
                        if needs_rgb_swap {
                            // Swap R and B channels: RGBx → BGRx
                            px.swap(0, 2);
                        }
                        if needs_alpha_fix {
                            px[3] = 0xFF;
                        }
                    }
                    fixed
                } else {
                    slice.to_vec()
                }
            } else {
                // DMA-BUF — need to mmap the fd
                let raw_data = data.as_raw();
                let fd = raw_data.fd as libc::c_int;
                if fd < 0 {
                    return;
                }
                let map_size = chunk_offset + size;

                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        map_size,
                        libc::PROT_READ,
                        libc::MAP_PRIVATE,
                        fd,
                        0,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    return;
                }

                let slice =
                    unsafe { std::slice::from_raw_parts((ptr as *const u8).add(chunk_offset), size) };

                let result = if needs_alpha_fix || needs_rgb_swap {
                    let mut fixed = slice.to_vec();
                    for px in fixed.chunks_exact_mut(4) {
                        if needs_rgb_swap {
                            px.swap(0, 2);
                        }
                        if needs_alpha_fix {
                            px[3] = 0xFF;
                        }
                    }
                    fixed
                } else {
                    slice.to_vec()
                };

                unsafe {
                    libc::munmap(ptr, map_size);
                }

                result
            };

            // Build frame
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;

            let frame = Frame {
                data: std::sync::Arc::new(pixel_data),
                width: frame_w,
                height: frame_h,
                timestamp,
            };

            if let Some(tx) = &ud.tx {
                if tx.try_send(frame).is_err() {
                    // Channel full, drop frame
                }
            }

            // FPS logging
            ud.frame_count += 1;
            let elapsed = ud.last_fps_log.elapsed();
            if elapsed >= Duration::from_secs(5) {
                let fps = ud.frame_count as f64 / elapsed.as_secs_f64();
                log!(debug, "[pipewire] capture FPS: {:.1}", fps);
                ud.frame_count = 0;
                ud.last_fps_log = std::time::Instant::now();
            }
        })
        .register()?;

    // Connect stream to the portal-provided node
    pw_stream.connect(
        pw::spa::Direction::Input,
        Some(node_id),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut [],
    )?;

    log!("[pipewire] stream connected, waiting for frames...");

    // Set up a timer on the PipeWire main loop to periodically check the stop flag.
    // MainLoop uses Rc internally (not Send), so we can't move it to another thread.
    // Instead, we use PipeWire's own timer mechanism with a WeakMainLoop reference.
    let main_loop_weak_for_timer = main_loop.downgrade();
    let timer = main_loop.as_ref().add_timer(move |_| {
        if stop.load(Ordering::Relaxed) {
            if let Some(ml) = main_loop_weak_for_timer.upgrade() {
                ml.quit();
            }
        }
    });
    timer
        .update_timer(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)))
        .into_result()?;

    main_loop.run();

    log!("[pipewire] capture loop ended");
    Ok(())
}
