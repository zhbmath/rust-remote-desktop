use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use tokio::sync::mpsc;

/// A single Opus-encoded audio frame
#[derive(Clone, Debug)]
pub struct OpusFrame {
    pub data: Vec<u8>,
    pub duration_ms: u32,
}

/// Captures system audio and encodes as Opus
pub struct AudioCapture {
    #[cfg(not(target_os = "windows"))]
    _child: std::process::Child,
    #[cfg(target_os = "windows")]
    _wasapi_state: WasapiState,
}

/// OGG container parser: extracts Opus frames from OGG pages
pub struct OggOpusParser {
    buf: Vec<u8>,
    header_pages_seen: u8,
}

impl OggOpusParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            header_pages_seen: 0,
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<OpusFrame> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();

        loop {
            if self.buf.len() < 27 {
                break;
            }

            if &self.buf[0..4] != b"OggS" {
                if let Some(pos) = self.buf.windows(4).position(|w| w == b"OggS") {
                    self.buf.drain(..pos);
                } else {
                    self.buf.clear();
                    break;
                }
                continue;
            }

            let num_segments = self.buf[26] as usize;
            let header_size = 27 + num_segments;

            if self.buf.len() < header_size {
                break;
            }

            let mut total_body_size = 0usize;
            let mut segment_sizes = Vec::with_capacity(num_segments);
            for i in 0..num_segments {
                let seg_size = self.buf[27 + i] as usize;
                segment_sizes.push(seg_size);
                total_body_size += seg_size;
            }

            let page_size = header_size + total_body_size;
            if self.buf.len() < page_size {
                break;
            }

            let body_start = header_size;
            let body = &self.buf[body_start..body_start + total_body_size];

            if body.len() >= 8 && &body[0..8] == b"OpusHead" {
                self.header_pages_seen = 1;
                log!("[audio] OGG Opus ID header page ({} bytes)", total_body_size);
            } else if body.len() >= 8 && &body[0..8] == b"OpusTags" {
                self.header_pages_seen = 2;
                log!("[audio] OGG Opus Comment header page ({} bytes)", total_body_size);
            } else if self.header_pages_seen >= 2 {
                // Group consecutive segments into complete Opus packets.
                // In OGG, a packet larger than 255 bytes spans multiple segments:
                //   - segment size == 255: packet continues in next segment
                //   - segment size < 255: last segment of the packet
                //   - segment size == 0 after 255: packet size is exact multiple of 255
                let mut packet_buf: Vec<u8> = Vec::new();
                let mut offset = 0usize;
                for seg_size in &segment_sizes {
                    let sz = *seg_size;
                    if offset + sz > body.len() {
                        break;
                    }
                    packet_buf.extend_from_slice(&body[offset..offset + sz]);
                    offset += sz;

                    // A segment size < 255 marks the end of a packet
                    if sz < 255 && !packet_buf.is_empty() {
                        frames.push(OpusFrame {
                            data: std::mem::take(&mut packet_buf),
                            duration_ms: 10,
                        });
                    }
                }
                // Handle remaining data if last segment was 255 (packet continues
                // on next page) — emit as-is, browser decoder can handle it
                if !packet_buf.is_empty() {
                    frames.push(OpusFrame {
                        data: packet_buf,
                        duration_ms: 10,
                    });
                }
            }

            self.buf.drain(..page_size);
        }

        frames
    }
}

/// Spawn the OGG Opus parser thread that reads from FFmpeg stdout
fn spawn_ogg_parser_thread(
    mut stdout: std::process::ChildStdout,
) -> mpsc::Receiver<OpusFrame> {
    let (tx, rx) = mpsc::channel::<OpusFrame>(50);

    thread::spawn(move || {
        let mut parser = OggOpusParser::new();
        let mut buf = [0u8; 8192];
        let mut frame_count: u64 = 0;
        let mut last_diag = std::time::Instant::now();
        let mut diag_frames: u64 = 0;

        loop {
            match stdout.read(&mut buf) {
                Ok(0) => {
                    log!("[audio] FFmpeg stdout EOF");
                    break;
                }
                Ok(n) => {
                    let new_frames = parser.feed(&buf[..n]);
                    for frame in new_frames {
                        frame_count += 1;
                        diag_frames += 1;
                        if tx.blocking_send(frame).is_err() {
                            log!("[audio] receiver dropped, stopping");
                            return;
                        }
                    }
                }
                Err(e) => {
                    log!("[audio] FFmpeg stdout read error: {}", e);
                    break;
                }
            }

            if last_diag.elapsed().as_secs() >= 5 {
                log!(
                    "[audio] opus frames: total={}, recent={}/5s",
                    frame_count, diag_frames
                );
                diag_frames = 0;
                last_diag = std::time::Instant::now();
            }
        }

        log!("[audio] capture thread ended, total frames={}", frame_count);
    });

    rx
}

// ─── Windows: WASAPI loopback + FFmpeg Opus encoder ────────────────────

#[cfg(target_os = "windows")]
struct WasapiState {
    _ffmpeg_child: std::process::Child,
    _stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

// SAFETY: WASAPI COM objects are thread-safe when initialized with MTA (COINIT_MULTITHREADED).
// We call initialize_mta() before using any WASAPI objects, so sending them across threads is safe.
#[cfg(target_os = "windows")]
struct SendAudioClient(wasapi::AudioClient);
#[cfg(target_os = "windows")]
unsafe impl Send for SendAudioClient {}

#[cfg(target_os = "windows")]
struct SendHandle(wasapi::Handle);
#[cfg(target_os = "windows")]
unsafe impl Send for SendHandle {}

#[cfg(target_os = "windows")]
struct SendCaptureClient(wasapi::AudioCaptureClient);
#[cfg(target_os = "windows")]
unsafe impl Send for SendCaptureClient {}

#[cfg(target_os = "windows")]
impl AudioCapture {
    pub fn new() -> anyhow::Result<(Self, mpsc::Receiver<OpusFrame>)> {
        Self::new_wasapi_loopback()
    }

    /// Capture system audio using WASAPI loopback mode.
    /// Gets the default render endpoint (speakers), opens it in loopback mode
    /// to capture whatever is being played, then pipes PCM to FFmpeg for Opus encoding.
    fn new_wasapi_loopback() -> anyhow::Result<(Self, mpsc::Receiver<OpusFrame>)> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // 1. Initialize COM (MTA)
        let hr = wasapi::initialize_mta();
        if hr.is_err() {
            return Err(anyhow::anyhow!("COM init failed: HRESULT {:?}", hr));
        }

        // 2. Get default render device (speakers/output)
        let enumerator = wasapi::DeviceEnumerator::new()
            .map_err(|e| anyhow::anyhow!("Failed to create device enumerator: {:?}", e))?;
        let device = enumerator.get_default_device(&wasapi::Direction::Render)
            .map_err(|e| anyhow::anyhow!("Failed to get default render device: {:?}", e))?;
        let dev_name = device.get_friendlyname().unwrap_or_else(|_| "unknown".to_string());
        log!("[audio] WASAPI loopback device: {}", dev_name);

        // 3. Get AudioClient
        let mut audio_client = device.get_iaudioclient()
            .map_err(|e| anyhow::anyhow!("Failed to get IAudioClient: {:?}", e))?;

        // 4. Try to use the device's mix format first (most compatible)
        let format = match audio_client.get_mixformat() {
            Ok(mix_fmt) => {
                let rate = mix_fmt.get_samplespersec();
                let channels = mix_fmt.get_nchannels() as usize;
                let bits = mix_fmt.get_bitspersample();
                log!("[audio] device mix format: {}Hz, {}ch, {}bit", rate, channels, bits);
                mix_fmt
            }
            Err(e) => {
                log!("[audio] cannot get mix format ({:?}), using 48kHz/16bit/2ch", e);
                wasapi::WaveFormat::new(
                    16, 16,
                    &wasapi::SampleType::Int,
                    48000, 2, None,
                )
            }
        };

        let sample_rate = format.get_samplespersec();
        let channels = format.get_nchannels() as usize;
        let bits_per_sample = format.get_bitspersample() as usize;
        let block_align = format.get_blockalign() as usize;
        let is_float = format.get_subformat()
            .map(|t| t == wasapi::SampleType::Float)
            .unwrap_or(false);
        log!("[audio] using format: {}Hz, {}ch, {}bit, block_align={}, float={}",
            sample_rate, channels, bits_per_sample, block_align, is_float);

        // 5. Initialize AudioClient in loopback mode
        //    Direction::Capture on a Render device triggers AUDCLNT_STREAMFLAGS_LOOPBACK
        let buffer_duration_hns = 200_000i64; // 20ms in 100ns units
        let stream_mode = wasapi::StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns,
        };

        audio_client.initialize_client(&format, &wasapi::Direction::Capture, &stream_mode)
            .map_err(|e| anyhow::anyhow!("AudioClient initialize failed (loopback): {:?}", e))?;
        log!("[audio] WASAPI loopback client initialized");

        // 6. Get event handle and capture client
        let event_handle = audio_client.set_get_eventhandle()
            .map_err(|e| anyhow::anyhow!("Failed to get event handle: {:?}", e))?;
        let capture_client = audio_client.get_audiocaptureclient()
            .map_err(|e| anyhow::anyhow!("Failed to get capture client: {:?}", e))?;

        // 7. Start FFmpeg as Opus encoder (stdin receives PCM, stdout outputs OGG/Opus)
        let mut ffmpeg_child = Command::new("ffmpeg")
            .args([
                "-f", "s16le",
                "-ar", &sample_rate.to_string(),
                "-ac", &channels.to_string(),
                "-i", "pipe:0",
                "-c:a", "libopus",
                "-b:a", "128k",
                "-ar", "48000",
                "-ac", "2",
                "-frame_duration", "10",
                "-application", "lowdelay",
                // Keep the OGG muxer from batching audio: with the default
                // 1 s pages the browser receives a second of Opus in one burst
                // and Chromium then syncs *video* playback to that late audio
                // clock (measured: video jitter buffer 291 ms with audio on vs
                // 15 ms with audio off).  10 ms packets/pages keep audio
                // arriving at the same cadence it is captured and lower
                // NetEq's target further than 20 ms did.
                "-page_duration", "10000",
                "-fflags", "+nobuffer",
                "-flush_packets", "1",
                "-f", "ogg",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("Failed to start FFmpeg: {}", e))?;

        let mut ffmpeg_stdin = ffmpeg_child.stdin.take().unwrap();
        let stdout = ffmpeg_child.stdout.take().unwrap();

        // Log FFmpeg stderr
        let stderr = ffmpeg_child.stderr.take().unwrap();
        thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 { break; }
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    log!(debug, "[ffmpeg-audio] {}", trimmed);
                }
                line.clear();
            }
        });

        // 8. Spawn WASAPI capture thread
        // Wrap COM objects in Send-safe wrappers (MTA guarantees thread safety)
        let audio_client = SendAudioClient(audio_client);
        let event_handle = SendHandle(event_handle);
        let capture_client = SendCaptureClient(capture_client);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();

        let is_float_already = is_float;
        let needs_conversion = is_float_already || bits_per_sample != 16;

        thread::spawn(move || {
            let audio_client = audio_client;
            let event_handle = event_handle;
            let capture_client = capture_client;

            audio_client.0.start_stream().ok();
            log!("[audio] WASAPI capture thread started");

            let mut pcm_buf = vec![0u8; 16384];

            'outer: loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }

                // Wait for event signal (with 100ms timeout)
                match event_handle.0.wait_for_event(100) {
                    Ok(()) => {}
                    Err(wasapi::WasapiError::EventTimeout) => continue,
                    Err(e) => {
                        log!("[audio] event wait error: {:?}", e);
                        break;
                    }
                }

                // Read all available packets
                loop {
                    match capture_client.0.read_from_device(&mut pcm_buf) {
                        Ok((nbr_frames, _buffer_info)) => {
                            if nbr_frames == 0 {
                                break;
                            }

                            let bytes_read = nbr_frames as usize * block_align;
                            let pcm_data = &pcm_buf[..bytes_read];

                            if needs_conversion {
                                let converted = convert_to_s16le(
                                    pcm_data, bits_per_sample, is_float, channels, nbr_frames as usize
                                );
                                if ffmpeg_stdin.write_all(&converted).is_err() {
                                    log!("[audio] FFmpeg stdin write error (process exited), stopping capture thread");
                                    break 'outer;
                                }
                            } else {
                                if ffmpeg_stdin.write_all(pcm_data).is_err() {
                                    log!("[audio] FFmpeg stdin write error (process exited), stopping capture thread");
                                    break 'outer;
                                }
                            }
                        }
                        Err(e) => {
                            let err_str = format!("{:?}", e);
                            if !err_str.contains("AUDCLNT_E_BUFFER_EMPTY") {
                                log!("[audio] WASAPI read error: {:?}", e);
                            }
                            break;
                        }
                    }
                }
            }

            audio_client.0.stop_stream().ok();
            log!("[audio] WASAPI capture thread stopped");
        });

        // 9. Spawn OGG parser thread
        let rx = spawn_ogg_parser_thread(stdout);

        log!("[audio] WASAPI loopback capture initialized ({}Hz, {}ch, {}bit)",
            sample_rate, channels, bits_per_sample);

        Ok((Self {
            _wasapi_state: WasapiState {
                _ffmpeg_child: ffmpeg_child,
                _stop: stop,
            },
        }, rx))
    }
}

/// Convert WASAPI PCM data to 16-bit signed little-endian PCM for FFmpeg
#[cfg(target_os = "windows")]
fn convert_to_s16le(
    data: &[u8],
    bits_per_sample: usize,
    is_float: bool,
    channels: usize,
    frames: usize,
) -> Vec<u8> {
    let bytes_per_sample = bits_per_sample / 8;
    let frame_size = bytes_per_sample * channels;
    let mut output = Vec::with_capacity(frames * channels * 2);

    for frame in 0..frames {
        for ch in 0..channels {
            let offset = frame * frame_size + ch * bytes_per_sample;
            if offset + bytes_per_sample > data.len() {
                break;
            }

            let sample = if is_float && bits_per_sample == 32 {
                let bits = u32::from_le_bytes([
                    data[offset], data[offset+1], data[offset+2], data[offset+3]
                ]);
                let f = f32::from_bits(bits);
                (f.clamp(-1.0, 1.0) * 32767.0) as i16
            } else if is_float && bits_per_sample == 64 {
                let bits = u64::from_le_bytes([
                    data[offset], data[offset+1], data[offset+2], data[offset+3],
                    data[offset+4], data[offset+5], data[offset+6], data[offset+7],
                ]);
                let f = f64::from_bits(bits);
                (f.clamp(-1.0, 1.0) * 32767.0) as i16
            } else if bits_per_sample == 24 {
                let b0 = data[offset] as i32;
                let b1 = data[offset+1] as i32;
                let b2 = data[offset+2] as i32;
                let val = (b2 << 16) | (b1 << 8) | b0;
                let sign_extend = if val & 0x800000 != 0 { 0xFF000000u32 as i32 } else { 0 };
                let signed_val = (val | sign_extend) >> 8;
                signed_val as i16
            } else if bits_per_sample == 32 {
                let val = i32::from_le_bytes([
                    data[offset], data[offset+1], data[offset+2], data[offset+3]
                ]);
                (val >> 16) as i16
            } else {
                i16::from_le_bytes([data[offset], data[offset+1]])
            };

            output.extend_from_slice(&sample.to_le_bytes());
        }
    }

    output
}

// ─── Linux/macOS: FFmpeg-based capture ─────────────────────────────────

#[cfg(not(target_os = "windows"))]
impl AudioCapture {
    pub fn new() -> anyhow::Result<(Self, mpsc::Receiver<OpusFrame>)> {
        Self::new_ffmpeg_capture()
    }

    fn new_ffmpeg_capture() -> anyhow::Result<(Self, mpsc::Receiver<OpusFrame>)> {
        let input_args = Self::detect_input_args()?;

        let mut args: Vec<String> = Vec::new();
        args.extend(input_args);
        args.extend_from_slice(&[
            "-c:a".to_string(), "libopus".to_string(),
            "-b:a".to_string(), "128k".to_string(),
            "-ar".to_string(), "48000".to_string(),
            "-ac".to_string(), "2".to_string(),
            "-frame_duration".to_string(), "20".to_string(),
            "-application".to_string(), "lowdelay".to_string(),
            "-f".to_string(), "ogg".to_string(),
            "-".to_string(),
        ]);

        log!("[audio] starting FFmpeg: ffmpeg {}", args.join(" "));

        let mut child = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 { break; }
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    log!(debug, "[ffmpeg-audio] {}", trimmed);
                }
                line.clear();
            }
        });

        let rx = spawn_ogg_parser_thread(stdout);

        Ok((Self { _child: child }, rx))
    }

    fn detect_input_args() -> anyhow::Result<Vec<String>> {
        if cfg!(target_os = "linux") {
            Ok(vec!["-f".into(), "pulse".into(), "-i".into(), "default".into()])
        } else if cfg!(target_os = "macos") {
            Ok(vec!["-f".into(), "avfoundation".into(), "-i".into(), ":1".into()])
        } else {
            Err(anyhow::anyhow!("unsupported platform for audio capture"))
        }
    }
}

impl AudioCapture {
    /// Stop capture: signal the capture thread and reap the FFmpeg child process.
    /// Safe to call more than once.
    pub fn stop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            use std::sync::atomic::Ordering;
            self._wasapi_state._stop.store(true, Ordering::Relaxed);
            let _ = self._wasapi_state._ffmpeg_child.kill();
            let _ = self._wasapi_state._ffmpeg_child.wait();
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = self._child.kill();
            let _ = self._child.wait();
        }
    }
}

/// Dropping the capture must not leave an orphan FFmpeg process or a WASAPI
/// capture thread running after the server exits.
impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}
