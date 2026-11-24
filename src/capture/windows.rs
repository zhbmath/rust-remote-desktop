use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use windows::{
    core::*,
    Win32::Foundation::*,
    Win32::Graphics::Direct3D::*,
    Win32::Graphics::Direct3D11::*,
    Win32::Graphics::Dxgi::*,
    Win32::Graphics::Dxgi::Common::*,
};

use super::{Capture, Frame};

pub struct DxgiCapture {
    stop_flag: Arc<AtomicBool>,
}

impl Capture for DxgiCapture {
    fn new() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn start(&self, tx: mpsc::SyncSender<Frame>) -> anyhow::Result<()> {
        let stop = self.stop_flag.clone();
        thread::spawn(move || {
            if let Err(e) = capture_loop(tx, stop) {
                log!("[dxgi] capture error: {:?}", e);
            }
        });
        Ok(())
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

/// Create DXGI output duplication from existing device
/// Tries all adapters and outputs to find one that supports Desktop Duplication
unsafe fn create_duplication_from_device(
    device: &ID3D11Device,
) -> anyhow::Result<IDXGIOutputDuplication> {
    // First, try the original method (adapter from device)
    let dxgi_device: IDXGIDevice = device.cast()?;
    let adapter: IDXGIAdapter = dxgi_device.GetAdapter()?;
    let adapter_desc = adapter.GetDesc().unwrap_or_default();
    let adapter_name = PCWSTR::from_raw(adapter_desc.Description.as_ptr())
        .to_string().unwrap_or_else(|_| "???".to_string());
    log!("[dxgi] primary adapter: {}", adapter_name);

    match adapter.EnumOutputs(0) {
        Ok(output) => {
            let output1: IDXGIOutput1 = output.cast()?;
            match output1.DuplicateOutput(device) {
                Ok(dupl) => return Ok(dupl),
                Err(e) => {
                    log!("[dxgi] DuplicateOutput failed on primary adapter: {:?}", e);
                }
            }
        }
        Err(e) => {
            log!("[dxgi] EnumOutputs(0) failed on primary adapter: {:?}", e);
        }
    }

    // Fallback: enumerate all adapters and try each output
    log!("[dxgi] trying all adapters as fallback...");
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    for i in 0..10u32 {
        let adapter1 = match factory.EnumAdapters1(i) {
            Ok(a) => a,
            Err(_) => break,
        };
        let desc = adapter1.GetDesc1().unwrap_or_default();
        let name = PCWSTR::from_raw(desc.Description.as_ptr())
            .to_string().unwrap_or_else(|_| "???".to_string());
        log!("[dxgi] adapter {}: {}", i, name);

        for j in 0..10u32 {
            let output = match adapter1.EnumOutputs(j) {
                Ok(o) => o,
                Err(_) => break,
            };
            let output1: IDXGIOutput1 = match output.cast() {
                Ok(o) => o,
                Err(e) => {
                    log!("[dxgi]   cast to IDXGIOutput1 failed: {:?}", e);
                    continue;
                }
            };
            log!("[dxgi]   output {} found", j);

            // Create a new D3D11 device on this adapter
            let mut dev: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            let mut fl = D3D_FEATURE_LEVEL_11_0;
            match D3D11CreateDevice(
                &adapter1,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE(std::ptr::null_mut()),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                Some(&mut fl),
                Some(&mut ctx),
            ) {
                Ok(()) => {
                    if let Some(dev) = dev {
                        match output1.DuplicateOutput(&dev) {
                            Ok(dupl) => {
                                log!("[dxgi]   DuplicateOutput SUCCESS on adapter {} output {}!", i, j);
                                return Ok(dupl);
                            }
                            Err(e) => {
                                log!("[dxgi]   DuplicateOutput failed: {:?}", e);
                            }
                        }
                    }
                }
                Err(e) => {
                    log!("[dxgi]   D3D11CreateDevice failed on this adapter: {:?}", e);
                }
            }
        }
    }

    Err(anyhow::anyhow!("DuplicateOutput failed on all adapters/outputs. The Desktop Duplication API is not available. Possible causes: 1) Running in a remote session without GPU redirection 2) Security software blocking screen capture 3) No active desktop session"))
}

/// Try to recreate the duplication with exponential backoff.
/// Returns Some(new_duplication) on success, None on failure.
unsafe fn recreate_duplication(
    device: &ID3D11Device,
    max_attempts: u32,
) -> Option<IDXGIOutputDuplication> {
    for attempt in 1..=max_attempts {
        thread::sleep(Duration::from_millis(50 * attempt as u64));
        match create_duplication_from_device(device) {
            Ok(new_dup) => {
                log!("[dxgi] duplication recreated on attempt {}", attempt);
                return Some(new_dup);
            }
            Err(re) => {
                log!("[dxgi] recreation attempt {} failed: {:?}", attempt, re);
            }
        }
    }
    None
}

fn capture_loop(tx: mpsc::SyncSender<Frame>, stop: Arc<AtomicBool>) -> anyhow::Result<()> {
    unsafe {
        // --- Create D3D11 device + context (kept alive for entire session) ---
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL_11_0;

        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )?;

        let device = device.ok_or_else(|| anyhow::anyhow!("D3D11 device creation failed"))?;
        let context = context.ok_or_else(|| anyhow::anyhow!("D3D11 context creation failed"))?;

        // --- Create initial duplication ---
        let mut duplication: Option<IDXGIOutputDuplication> = Some(create_duplication_from_device(&device)?);

        let dupl_desc = duplication.as_ref().unwrap().GetDesc();
        let width = dupl_desc.ModeDesc.Width;
        let height = dupl_desc.ModeDesc.Height;
        log!("[dxgi] desktop resolution: {}x{}", width, height);

        // --- Create staging texture (CPU-readable) ---
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };

        let mut staging_opt: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))?;
        let staging = staging_opt.ok_or_else(|| anyhow::anyhow!("staging texture creation failed"))?;

        let mut frame_count = 0u32;
        let mut last_log = std::time::Instant::now();
        let mut last_good_frame: Option<std::sync::Arc<Vec<u8>>> = None;
        let mut access_lost_count = 0u32;

        while !stop.load(Ordering::Relaxed) {
            // Ensure we have a valid duplication
            let dupl = match duplication.as_ref() {
                Some(d) => d,
                None => {
                    // No duplication, try to recreate
                    log!("[dxgi] no duplication, recreating...");
                    match recreate_duplication(&device, 10) {
                        Some(new_dup) => {
                            duplication = Some(new_dup);
                            continue;
                        }
                        None => {
                            thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                    }
                }
            };

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource: Option<IDXGIResource> = None;

            match dupl.AcquireNextFrame(100, &mut frame_info, &mut desktop_resource) {
                Ok(_) => {}
                Err(e) => {
                    let code = e.code();
                    if code == DXGI_ERROR_WAIT_TIMEOUT {
                        continue;
                    }
                    if code == DXGI_ERROR_ACCESS_LOST {
                        access_lost_count += 1;
                        log!(
                            "[dxgi] DXGI_ERROR_ACCESS_LOST (#{}), recreating duplication...",
                            access_lost_count
                        );

                        // Try to release the old frame (may fail)
                        if let Some(d) = duplication.as_ref() {
                            let _ = d.ReleaseFrame();
                        }
                        // Drop old duplication
                        duplication = None;

                        // Recreate with backoff
                        match recreate_duplication(&device, 10) {
                            Some(new_dup) => {
                                duplication = Some(new_dup);
                            }
                            None => {
                                log!("[dxgi] all recreation attempts failed, waiting longer...");
                                thread::sleep(Duration::from_secs(2));
                                match recreate_duplication(&device, 5) {
                                    Some(new_dup) => {
                                        duplication = Some(new_dup);
                                    }
                                    None => {
                                        log!("[dxgi] critical: cannot recreate duplication");
                                    }
                                }
                            }
                        }

                        // Re-send last good frame to avoid client seeing black/garbage
                        if let Some(ref data) = last_good_frame {
                            let timestamp = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            let _ = tx.try_send(Frame {
                                data: data.clone(),
                                width,
                                height,
                                timestamp,
                            });
                        }
                        continue;
                    }
                    // Unknown error - skip
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
            }

            let desktop_resource = match desktop_resource {
                Some(r) => r,
                None => {
                    if let Some(d) = duplication.as_ref() {
                        let _ = d.ReleaseFrame();
                    }
                    continue;
                }
            };

            let texture: ID3D11Texture2D = match desktop_resource.cast() {
                Ok(t) => t,
                Err(_) => {
                    if let Some(d) = duplication.as_ref() {
                        let _ = d.ReleaseFrame();
                    }
                    continue;
                }
            };

            // Copy desktop texture to staging (GPU side)
            context.CopyResource(&staging, &texture);

            // No context.Flush() here: the Map(D3D11_MAP_READ) below blocks until
            // the GPU has finished this copy, so an explicit Flush only adds a
            // driver round-trip to every frame.

            // Release frame ASAP so DXGI can prepare the next one
            if let Some(d) = duplication.as_ref() {
                let _ = d.ReleaseFrame();
            }

            // Map staging texture and copy pixel data
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            match context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) {
                Ok(_) => {}
                Err(e) => {
                    log!("[dxgi] Map failed: {:?}", e);
                    continue;
                }
            }

            let row_pitch = mapped.RowPitch as usize;
            let row_bytes = width as usize * 4;
            let frame_len = row_bytes * height as usize;
            let mut data = vec![0u8; frame_len];
            let src = mapped.pData as *const u8;
            let dst = data.as_mut_ptr();

            if row_pitch == row_bytes {
                // Staging is already tightly packed: one memcpy for the whole frame.
                std::ptr::copy_nonoverlapping(src, dst, frame_len);
            } else {
                for y in 0..height as usize {
                    std::ptr::copy_nonoverlapping(
                        src.add(y * row_pitch),
                        dst.add(y * row_bytes),
                        row_bytes,
                    );
                }
            }

            context.Unmap(&staging, 0);

            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;

            // Diagnostic only (RD_TIMECODE=1): burn the capture time into a
            // 17-block strip at the top-left so the browser can measure
            // glass-to-glass latency by reading it back from the decoded frame.
            if crate::latency::timecode_enabled() {
                crate::latency::paint_timecode(&mut data, width as usize, height as usize, timestamp);
            }

            // Share the buffer with `last_good_frame` instead of cloning it: the
            // retransmit path only needs a reference, so this removes a full
            // framebuffer copy per captured frame.
            let data = std::sync::Arc::new(data);
            last_good_frame = Some(data.clone());

            if tx
                .try_send(Frame {
                    data,
                    width,
                    height,
                    timestamp,
                })
                .is_err()
            {
                // channel full, drop frame
            }

            frame_count += 1;
            if last_log.elapsed().as_secs() >= 5 {
                let fps = frame_count as f32 / last_log.elapsed().as_secs_f32();
                log!(
                    debug,
                    "[dxgi] capture FPS: {:.1} (access_lost: {})",
                    fps, access_lost_count
                );
                frame_count = 0;
                last_log = std::time::Instant::now();
            }
        }

        Ok(())
    }
}
