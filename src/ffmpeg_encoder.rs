use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;
use tokio::sync::mpsc;

use crate::latency;

/// A single H.264 NAL unit extracted from Annex-B stream.
/// `data` is `Bytes` (reference counted) so a single NALU can be shared with
/// every client without copying it.
#[derive(Clone, Debug)]
pub struct NalUnit {
    pub nal_type: u8,
    pub data: bytes::Bytes,
}

pub struct FfmpegEncoder {
    stdin: std::process::ChildStdin,
    _child: std::process::Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderType {
    Nvenc,
    Amf,
    Qsv,
    Vaapi,
    Videotoolbox,
    X264,
}

impl EncoderType {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "nvenc" | "nvidia" => Some(EncoderType::Nvenc),
            "amf" | "amd" => Some(EncoderType::Amf),
            "qsv" | "intel" => Some(EncoderType::Qsv),
            "vaapi" => Some(EncoderType::Vaapi),
            "videotoolbox" | "vt" => Some(EncoderType::Videotoolbox),
            "x264" | "software" | "sw" => Some(EncoderType::X264),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            EncoderType::Nvenc => "h264_nvenc",
            EncoderType::Amf => "h264_amf",
            EncoderType::Qsv => "h264_qsv",
            EncoderType::Vaapi => "h264_vaapi",
            EncoderType::Videotoolbox => "h264_videotoolbox",
            EncoderType::X264 => "libx264",
        }
    }

    /// Short token understood by `from_str`, used for the probe cache file.
    fn cache_key(&self) -> &'static str {
        match self {
            EncoderType::Nvenc => "nvenc",
            EncoderType::Amf => "amf",
            EncoderType::Qsv => "qsv",
            EncoderType::Vaapi => "vaapi",
            EncoderType::Videotoolbox => "videotoolbox",
            EncoderType::X264 => "x264",
        }
    }

    fn extra_args(&self) -> Vec<&'static str> {
        match self {
            EncoderType::Nvenc => vec!["-preset", "p1", "-tune", "ll", "-delay", "0"],
            EncoderType::Amf => vec!["-quality", "speed", "-usage", "ultralowlatency"],
            EncoderType::Qsv => vec!["-preset", "veryfast", "-async_depth", "1", "-look_ahead", "0", "-b_strategy", "0"],
            EncoderType::Vaapi => vec!["-preset", "ultrafast", "-deadline", "realtime"],
            EncoderType::Videotoolbox => vec!["-realtime", "1", "-allow_sw", "1"],
            EncoderType::X264 => vec!["-preset", "ultrafast", "-tune", "zerolatency"],
        }
    }
}

/// Location of the encoder-probe cache (per-user OS cache dir, never the config
/// file).
fn encoder_cache_path() -> Option<std::path::PathBuf> {
    dirs::cache_dir().map(|d| d.join("remote-desktop").join("encoder.cache"))
}

/// Read the last encoder that probed successfully, if the entry is still fresh
/// (older entries are ignored so a GPU/driver change triggers a fresh probe).
fn read_cached_encoder() -> Option<EncoderType> {
    let path = encoder_cache_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let mut lines = text.lines();
    let name = lines.next()?.trim();
    let ts: u64 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    if now.saturating_sub(ts) > 2 * 24 * 3600 {
        return None;
    }
    EncoderType::from_str(name)
}

/// Remember an encoder that probed successfully.
fn write_cached_encoder(enc: EncoderType) {
    if let Some(path) = encoder_cache_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = std::fs::write(&path, format!("{}\n{}\n", enc.cache_key(), now));
    }
}

/// Diagnostic-only override helper for the latency knobs.
fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// `payload` is a slice NALU without the start code: `payload[0]` is the NAL
/// header and the slice header (`first_mb_in_slice` as ue(v)) begins at
/// `payload[1]`.  A value of 0 is encoded as a single `1` bit, so the top bit
/// tells us whether this slice starts a new picture.  x264 with sliced threads
/// emits several slices per picture, QSV emits one.
pub fn starts_new_picture(payload: &[u8]) -> bool {
    match payload.get(1) {
        Some(&b) => b & 0x80 != 0,
        None => true,
    }
}

/// Annex-B stream parser: splits continuous H.264 byte stream into individual NALUs.
///
/// Only the incomplete trailing NALU is carried between calls (`carry`), so the
/// old "copy the whole remainder on every feed" behaviour is gone: each emitted
/// NALU is a zero-copy `Bytes` slice of the chunk it was read from.
pub struct AnnexBParser {
    carry: bytes::Bytes,
}

impl AnnexBParser {
    pub fn new() -> Self {
        Self {
            carry: bytes::Bytes::new(),
        }
    }

    /// Feed new data and extract complete NALUs.
    /// Returns a list of complete NALUs. Incomplete trailing data is kept internally.
    pub fn feed(&mut self, data: bytes::Bytes) -> Vec<NalUnit> {
        // Only merge when the previous feed ended in the middle of a NALU.
        let data = if self.carry.is_empty() {
            data
        } else {
            let mut merged = bytes::BytesMut::with_capacity(self.carry.len() + data.len());
            merged.extend_from_slice(&self.carry);
            merged.extend_from_slice(&data);
            merged.freeze()
        };
        self.carry = bytes::Bytes::new();

        // Locate every `00 00 01` with SIMD-backed memchr instead of a byte loop.
        let needle: &[u8] = &[0, 0, 1];
        let mut starts: Vec<(usize, usize)> = Vec::new(); // (start code offset, payload offset)
        for m in memchr::memmem::find_iter(&data, needle) {
            // `00 00 00 01` (4-byte form) starts one byte earlier.
            let start = if m > 0 && data[m - 1] == 0 { m - 1 } else { m };
            starts.push((start, m + 3));
        }

        let mut nalus = Vec::new();
        for pair in starts.windows(2) {
            let (payload_start, payload_end) = (pair[0].1, pair[1].0);
            if payload_end > payload_start {
                let payload = data.slice(payload_start..payload_end);
                nalus.push(NalUnit {
                    nal_type: payload[0] & 0x1f,
                    data: payload,
                });
            }
        }

        // Everything from the last start code onwards is an unfinished NALU.
        // With no start code at all, keep the last two bytes in case a start
        // code is split across chunk boundaries.
        self.carry = match starts.last() {
            Some(&(start, _)) => data.slice(start..),
            None => {
                let keep_from = data.len().saturating_sub(2);
                data.slice(keep_from..)
            }
        };

        nalus
    }
}

impl FfmpegEncoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        hw: Option<EncoderType>,
    ) -> anyhow::Result<(Self, mpsc::Receiver<NalUnit>, EncoderType)> {
        let encoder = match hw {
            Some(enc) => {
                // A successful probe is cached (per user, under the OS cache
                // dir).  Re-probing spawns a full ffmpeg + GPU session and costs
                // ~700 ms on QSV; skipping it lets the real encoder start (and
                // produce its first IDR) that much sooner.  Entries older than a
                // couple of days are ignored so a driver/GPU change re-probes.
                if read_cached_encoder() == Some(enc) {
                    log!(
                        "[ffmpeg] using cached encoder {} (probe skipped)",
                        enc.as_str()
                    );
                    enc
                } else {
                    log!("[ffmpeg] requested encoder: {} ({:?})", enc.as_str(), enc);
                    if Self::probe(enc) {
                        write_cached_encoder(enc);
                        enc
                    } else {
                        // Never let a default encoder choice abort startup: fall
                        // back to the first encoder that actually initialises.
                        tracing::warn!(
                            "[ffmpeg] {} is not usable here (not built into ffmpeg, or the GPU/driver \
                             refuses to initialise it); falling back to the next working encoder",
                            enc.as_str()
                        );
                        Self::detect_encoder()?
                    }
                }
            }
            None => Self::detect_encoder()?,
        };
        log!("[ffmpeg] using encoder: {} ({:?})", encoder.as_str(), encoder);

        // Low-latency knobs.  Both can be overridden for A/B measurement
        // (`RD_TQS`, `RD_BUF`); the defaults below are the values that measured
        // lowest end-to-end latency.
        let tqs = env_or("RD_TQS", "1");
        let bufsize = env_or("RD_BUF", "1M");
        log!(
            "[ffmpeg] latency knobs: thread_queue_size={} bufsize={}",
            tqs, bufsize
        );

        let mut args: Vec<String> = vec![
            "-y".into(),
            "-f".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            "bgra".into(),
            "-s".into(),
            format!("{}x{}", width, height),
            "-r".into(),
            fps.to_string(),
            // Stamp every raw frame with its arrival time.  Without this ffmpeg
            // derives PTS from the frame counter at `-r 60`, so whenever DXGI
            // delivers fewer than 60 frames/s (it only emits on change) the
            // output timeline falls behind wall clock — the delay then grows
            // monotonically.  With wallclock PTS + `-fps_mode cfr` the output is
            // still 60 fps but stays aligned with real time.
            "-use_wallclock_as_timestamps".into(),
            "1".into(),
            // One packet of read-ahead.  A 1080p BGRA frame is 8.3 MB, so every
            // extra slot in this queue is a full frame of added latency; the
            // ffmpeg default of 8 costs ~133 ms at 60 fps.
            "-thread_queue_size".into(),
            tqs,
            "-i".into(),
            "-".into(),
            "-c:v".into(),
            encoder.as_str().into(),
        ];

        for arg in encoder.extra_args() {
            args.push(arg.into());
        }

        args.extend_from_slice(&[
            "-b:v".into(),
            "15M".into(),
            "-maxrate".into(),
            "15M".into(),
            // RC window: 8M at 15 Mbps is a 0.5 s budget the encoder may hold back.
            "-bufsize".into(),
            bufsize,
            "-g".into(),
            fps.to_string(),
            "-keyint_min".into(),
            fps.to_string(),
            "-sc_threshold".into(),
            "1".into(),
            "-bf".into(),
            "0".into(),
            "-profile:v".into(),
            "baseline".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-fflags".into(),
            "+nobuffer".into(),
            "-flags".into(),
            "+low_delay".into(),
            "-flush_packets".into(),
            "1".into(),
            // cfr is mandatory while `-r 60` is present (ffmpeg rejects
            // `-r` + passthrough as contradictory).  Measured: with wallclock
            // PTS vsync does not actually duplicate frames, output rate equals
            // capture rate, so the RTP timeline is driven by the real elapsed
            // time in `send_h264_over_sample` instead of a fixed 1/60 s.
            "-fps_mode".into(),
            "cfr".into(),
            "-r".into(),
            fps.to_string(),
            "-an".into(),
            "-f".into(),
            "h264".into(),
            "-".into(),
        ]);

        let mut child = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        // Log ffmpeg stderr
        thread::spawn(move || {
            let reader = std::io::BufReader::new(stderr);
            for l in reader.lines().map_while(Result::ok) {
                if l.contains("fps")
                    || l.contains("speed")
                    || l.contains("Error")
                    || l.contains("error")
                    || l.contains("Warning")
                    || l.contains("Output")
                    || l.contains("Stream")
                    || l.contains("Encoder")
                    || l.contains("frame")
                {
                    log!("[ffmpeg] {}", l.trim());
                }
            }
        });

        let (tx, rx) = mpsc::channel::<NalUnit>(120);

        // Read ffmpeg stdout, parse Annex-B stream into NALUs
        thread::spawn(move || {
            let mut parser = AnnexBParser::new();
            let mut buf = vec![0u8; 262144];
            let mut last_slice: Option<Instant> = None;
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let nalus = parser.feed(bytes::Bytes::copy_from_slice(&buf[..n]));
                        for nal in nalus {
                            // One *picture* = one sample.  Sliced encoders emit
                            // several slice NALUs per picture, so only count the
                            // slices that start a new one.
                            if (nal.nal_type == 1 || nal.nal_type == 5)
                                && starts_new_picture(&nal.data)
                            {
                                if latency::enabled() {
                                    let now = Instant::now();
                                    if let Some(prev) = last_slice {
                                        latency::NAL_INTERVAL.record(
                                            now.duration_since(prev).as_micros() as u32,
                                        );
                                    }
                                    last_slice = Some(now);
                                    latency::AUS_OUT
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                            if tx.blocking_send(nal).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        log!("[ffmpeg] stdout read error: {}", e);
                        break;
                    }
                }
            }
        });

        Ok((Self { stdin, _child: child }, rx, encoder))
    }

    pub fn send_frame(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.stdin.write_all(data)?;
        Ok(())
    }

    pub fn shutdown(self) {
        drop(self.stdin);
    }

    /// Really try the encoder on a 1-frame encode.  Parsing `ffmpeg -encoders`
    /// is not enough: `h264_qsv` is often listed even when the driver/GPU cannot
    /// open it, and that failure only shows up on a real encode.
    fn probe(enc: EncoderType) -> bool {
        let output = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "nullsrc=s=64x64:d=0.1",
                "-c:v",
                enc.as_str(),
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ])
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .output();

        matches!(output, Ok(o) if o.status.success())
    }

    fn detect_encoder() -> anyhow::Result<EncoderType> {
        let version = Command::new("ffmpeg")
            .arg("-version")
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .output();

        match version {
            Ok(o) if o.status.success() => {}
            _ => {
                return Err(anyhow::anyhow!(
                    "ffmpeg not found in PATH.\n\
                     Please install ffmpeg:\n\
                     Windows: winget install Gyan.FFmpeg\n\
                     Linux:   sudo apt install ffmpeg  (or yum/dnf/pacman)\n\
                     macOS:   brew install ffmpeg"
                ));
            }
        }

        // Probe order: hardware first (QSV is the default target on Windows).
        let candidates = [
            EncoderType::Qsv,
            EncoderType::Nvenc,
            EncoderType::Amf,
            EncoderType::Vaapi,
            EncoderType::Videotoolbox,
            EncoderType::X264,
        ];

        for enc in candidates {
            if Self::probe(enc) {
                write_cached_encoder(enc);
                return Ok(enc);
            }
            log!("[ffmpeg] encoder {} unavailable, trying next", enc.as_str());
        }

        Err(anyhow::anyhow!(
            "No usable H.264 encoder found.\n\
             Please ensure your ffmpeg supports one of:\n\
             - h264_nvenc        (NVIDIA GPU + GeForce driver)\n\
             - h264_amf          (AMD GPU + driver, Windows only)\n\
             - h264_qsv          (Intel CPU with QuickSync)\n\
             - h264_vaapi        (Linux VA-API hardware encoding)\n\
             - h264_videotoolbox (macOS VideoToolbox)\n\
             - libx264           (software fallback)"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encoder_type_from_str() {
        assert!(matches!(
            EncoderType::from_str("nvenc"),
            Some(EncoderType::Nvenc)
        ));
        assert!(matches!(
            EncoderType::from_str("NVIDIA"),
            Some(EncoderType::Nvenc)
        ));
        assert!(matches!(EncoderType::from_str("amf"), Some(EncoderType::Amf)));
        assert!(matches!(EncoderType::from_str("qsv"), Some(EncoderType::Qsv)));
        assert!(matches!(
            EncoderType::from_str("vaapi"),
            Some(EncoderType::Vaapi)
        ));
        assert!(matches!(
            EncoderType::from_str("videotoolbox"),
            Some(EncoderType::Videotoolbox)
        ));
        assert!(matches!(EncoderType::from_str("vt"), Some(EncoderType::Videotoolbox)));
        assert!(matches!(EncoderType::from_str("x264"), Some(EncoderType::X264)));
        assert!(matches!(
            EncoderType::from_str("software"),
            Some(EncoderType::X264)
        ));
        assert!(EncoderType::from_str("unknown").is_none());
        assert!(EncoderType::from_str("").is_none());
    }

    #[test]
    fn test_encoder_type_as_str() {
        assert_eq!(EncoderType::Nvenc.as_str(), "h264_nvenc");
        assert_eq!(EncoderType::Amf.as_str(), "h264_amf");
        assert_eq!(EncoderType::Qsv.as_str(), "h264_qsv");
        assert_eq!(EncoderType::Vaapi.as_str(), "h264_vaapi");
        assert_eq!(EncoderType::Videotoolbox.as_str(), "h264_videotoolbox");
        assert_eq!(EncoderType::X264.as_str(), "libx264");
    }

    #[test]
    fn test_encoder_type_from_str_as_str_roundtrip() {
        for (s, enc) in [
            ("nvenc", EncoderType::Nvenc),
            ("amf", EncoderType::Amf),
            ("qsv", EncoderType::Qsv),
            ("vaapi", EncoderType::Vaapi),
            ("videotoolbox", EncoderType::Videotoolbox),
            ("x264", EncoderType::X264),
        ] {
            assert_eq!(EncoderType::from_str(s).unwrap().as_str(), enc.as_str());
        }
    }

    #[test]
    fn test_annexb_parser_single_nalu_3byte_start() {
        // Start code 0x00 0x00 0x01 followed by NAL type 7 (SPS), then a trailing
        // start code so the parser knows the NALU is complete.
        let data = vec![
            0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x0a, // NALU payload
            0x00, 0x00, 0x01, // trailing start code (flushes previous NALU)
        ];
        let mut parser = AnnexBParser::new();
        let nalus = parser.feed(bytes::Bytes::from(data));
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0].nal_type, 7); // 0x67 & 0x1f = 7
        assert_eq!(nalus[0].data, vec![0x67, 0x42, 0x00, 0x0a]);
    }

    #[test]
    fn test_annexb_parser_single_nalu_4byte_start() {
        // Start code 0x00 0x00 0x00 0x01 followed by NAL type 1 (non-IDR)
        let data = vec![
            0x00, 0x00, 0x00, 0x01, 0x61, 0x00, 0xff, // NALU payload
            0x00, 0x00, 0x00, 0x01, // trailing start code
        ];
        let mut parser = AnnexBParser::new();
        let nalus = parser.feed(bytes::Bytes::from(data));
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0].nal_type, 1); // 0x61 & 0x1f = 1
    }

    #[test]
    fn test_annexb_parser_multiple_nalus() {
        // SPS (7) + PPS (8) with 4-byte start codes, plus a trailing start code
        let data = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x38, // PPS
            0x00, 0x00, 0x00, 0x01, // trailing start code (flushes PPS)
        ];
        let mut parser = AnnexBParser::new();
        let nalus = parser.feed(bytes::Bytes::from(data));
        assert_eq!(nalus.len(), 2);
        assert_eq!(nalus[0].nal_type, 7);
        assert_eq!(nalus[1].nal_type, 8);
    }

    #[test]
    fn test_annexb_parser_incomplete_trailing() {
        // Feed a partial NALU (no terminating start code)
        let data = vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42];
        let mut parser = AnnexBParser::new();
        let nalus = parser.feed(bytes::Bytes::from(data));
        // Incomplete -> no NALU returned yet
        assert!(nalus.is_empty());

        // Feed the rest of the same NALU plus a new start code
        let more = vec![0x00, 0x0a, 0x00, 0x00, 0x00, 0x01, 0x68, 0x00];
        let nalus = parser.feed(bytes::Bytes::from(more));
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0].nal_type, 7);
    }

    #[test]
    fn test_annexb_parser_empty_input() {
        let mut parser = AnnexBParser::new();
        let nalus = parser.feed(bytes::Bytes::new());
        assert!(nalus.is_empty());
    }

    #[test]
    fn test_annexb_parser_nal_type_masking() {
        // NAL type is lower 5 bits. 0xe7 & 0x1f = 7
        let data = vec![
            0x00, 0x00, 0x01, 0xe7, 0x42, // NALU payload (nal_ref_idc=3, type=7)
            0x00, 0x00, 0x01, // trailing start code
        ];
        let mut parser = AnnexBParser::new();
        let nalus = parser.feed(bytes::Bytes::from(data));
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0].nal_type, 7);
    }
}
