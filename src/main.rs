/// Unified logging macro backed by `tracing`.
/// Usage: log!("[audio] capture started");
///        log!("[webrtc] client {} connected", id);
///
/// All existing `log!(...)` call sites map to `tracing::info!`.
/// The module tag prefix inside the string (e.g. `[dxgi]`, `[webrtc]`)
/// serves as a human-readable category.  Set `RUST_LOG=debug` for more.
///
/// A leading level name can be used for noisy paths:
///   log!(debug, "[pipe] frame #{} ...", n);
macro_rules! log {
    (trace, $($arg:tt)*) => {
        tracing::trace!($($arg)*)
    };
    (debug, $($arg:tt)*) => {
        tracing::debug!($($arg)*)
    };
    (warn, $($arg:tt)*) => {
        tracing::warn!($($arg)*)
    };
    (error, $($arg:tt)*) => {
        tracing::error!($($arg)*)
    };
    ($($arg:tt)*) => {
        tracing::info!($($arg)*)
    };
}

use std::net::SocketAddr;
use std::sync::Arc;

mod audio_capture;
mod audio_playback;
mod capture;
mod config;
mod ffmpeg_encoder;
mod input;
mod latency;
mod opus_decoder;
mod protocol;
mod web_assets;
mod webrtc_server;

use config::Config;

use capture::{Capture, Frame};
#[cfg(target_os = "linux")]
use capture::X11FallbackCapture;
#[cfg(not(target_os = "linux"))]
use capture::PlatformCapture;
use ffmpeg_encoder::EncoderType;
use webrtc_server::WebRtcServer;

/// Writes every log line to stdout (unchanged default) and appends it to a file.
#[derive(Clone)]
struct TeeWriter {
    file: std::sync::Arc<std::sync::Mutex<std::fs::File>>,
}

impl std::io::Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stdout().write_all(buf);
        if let Ok(mut f) = self.file.lock() {
            let _ = f.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stdout().flush();
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Resolve the log file path: `--log <PATH>` / `--log=<PATH>`, otherwise
/// `remote-desktop-log.txt` next to the executable (not the CWD).
fn resolve_log_path(args: &[String]) -> (std::path::PathBuf, bool) {
    let mut explicit: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--log" && i + 1 < args.len() {
            explicit = Some(args[i + 1].clone());
        } else if let Some(v) = args[i].strip_prefix("--log=") {
            if !v.is_empty() {
                explicit = Some(v.to_string());
            }
        }
        i += 1;
    }
    if let Some(p) = explicit {
        return (std::path::PathBuf::from(p), true);
    }
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    (dir.join("remote-desktop-log.txt"), false)
}

/// Resolve `--loglevel <debug|info>` / `--loglevel=<debug|info>`, if given.
/// `RUST_LOG` still wins when set, so this only supplies the default level.
fn resolve_log_level(args: &[String]) -> Option<String> {
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--loglevel" && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(v) = args[i].strip_prefix("--loglevel=") {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
        i += 1;
    }
    None
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows (DXGI)"
    } else if cfg!(target_os = "linux") {
        "Linux (PipeWire/X11)"
    } else if cfg!(target_os = "macos") {
        "macOS (CoreGraphics)"
    } else {
        "Unknown"
    }
}

const HELP_TEXT: &str = r#"
Rust Remote Desktop - GPU H.264 + WebRTC

USAGE:
    remote-desktop [OPTIONS]

OPTIONS:
    -p, --port <PORT>       HTTP server port                       (default: 8000)
    --password <PW>         Require this password to connect       (default: none)
    --hw <ENCODER>          H.264 encoder                          (default: qsv)
    --capture <METHOD>      Screen capture method (Linux only)     (default: auto)
    --audio                 Capture system audio                   (default: on)
    --no-audio              Disable system audio capture
    --mic                   Accept client microphone audio         (default: on)
    --no-mic                Reject client microphone audio
    --log <PATH>            Also append logs to PATH
                            (default: <dir of executable>/remote-desktop-log.txt)
    --loglevel <LEVEL>      Log level: info or debug                (default: info)
                            debug adds input events, frame, queue and signaling detail
    -h, --help              Show this help message

    With no --password the server accepts every connection without
    authentication.  Passing --password "" is the same as not passing it.

ENCODERS:
    auto                    Probe every hardware encoder, then x264
    qsv                     Intel QuickSync                       (default)
    nvenc                   NVIDIA GPU (GeForce/Quadro + driver)
    amf                     AMD GPU (AMF, Windows only)
    vaapi                   VA-API (Intel/AMD GPU, Linux)
    videotoolbox (vt)       Apple VideoToolbox (macOS)
    x264                    Software fallback (libx264)

    The selected encoder is verified with a real one-frame encode before the
    stream starts.  If it cannot initialise (no GPU, missing driver, encoder
    not built into ffmpeg) the server logs a warning and falls back to the
    next working encoder, ending at libx264.  --hw never aborts startup.

CAPTURE METHODS (Linux only):
    auto                    Try PipeWire first, fall back to X11 (default)
    pipewire (pw)           PipeWire Portal + DMA-BUF zero-copy (Wayland/X11)
    x11                     X11 XComposite + XGetImage (X11 only)
    x11-root                X11 root window only, no compositor overlay

    PipeWire provides lower latency (1-5ms vs 50-70ms) and higher FPS
    (60 vs 15) by reading GPU framebuffers directly via DMA-BUF.
    Requires: xdg-desktop-portal + PipeWire daemon running.
    First run triggers a permission dialog on the desktop.

AUDIO:
    System audio (--audio, on by default) is captured via FFmpeg (WASAPI
    loopback on Windows, PulseAudio on Linux, AVFoundation on macOS) and
    streamed to the browser as Opus over WebRTC.

    Microphone (--mic, on by default) accepts the client's microphone and
    plays it on the server.  No local capture device is opened on the server,
    so a missing/busy microphone never breaks startup.

    Client controls:
        M key          Toggle system audio mute/unmute
        N key          Toggle microphone push-to-talk
        Notch button   Speaker / microphone icon to toggle

CONFIG FILE:
    Windows: %APPDATA%\remote-desktop\config.toml
    Linux:   ~/.config/remote-desktop/config.toml
    macOS:   ~/Library/Application Support/remote-desktop/config.toml

    Keys: port, password, hw_encoder, audio, mic, capture_method, ice_servers.
    Command-line flags override the file.  `tls`, `tls_cert` and `tls_key` are
    parsed for compatibility but NOT implemented: the HTTP/WebRTC listener is
    always plaintext and a warning is logged when tls = true.  Terminate TLS
    in a reverse proxy instead.

ENVIRONMENT:
    RUST_LOG=debug          Verbose logging (default: info)
    RD_LATENCY=1            Print per-stage latency statistics (P50/P95) every 5s
    RD_TIMECODE=1           Burn the capture timestamp into the frame (top-left
                            strip) so `?debug=1` in the browser shows glass-to-glass
    RD_TQS, RD_BUF         Diagnostic overrides for the ffmpeg low-latency knobs
                           (thread_queue_size / bufsize)
    RD_GATHER_WAIT_MS       Max ms to wait for ICE gathering before answering
                           (default 300, 0 = answer immediately with host
                           candidates; raise only if you rely on STUN/TURN)

LOGGING:
    Logs are written to the console AND appended to a file at the same time.
    --log <PATH> overrides the file location.  The default path is
    <directory containing the executable>/remote-desktop-log.txt - it follows
    the executable, not the current working directory.
    The level applies to both destinations.  Precedence is
    RUST_LOG (env) > --loglevel > info; if both RUST_LOG and --loglevel are
    set, RUST_LOG wins and a note is printed on stderr.  If the file cannot be
    opened (permissions, missing directory), a warning is printed and logging
    continues on the console only.

DIAGNOSTICS:
    --input-selftest        Run synthetic mouse moves + a click through the real
                            injection path, verify the OS cursor moved, then exit.
                            Exit codes: 0 = input reaches the desktop, 1 = blocked,
                            2 = inconclusive (another input source moving the cursor).

EXAMPLES:
    # Default startup: port 8000, QSV encoder, system audio + mic enabled,
    # no password
    remote-desktop

    # Require a password
    remote-desktop --password mysecret

    # Different port
    remote-desktop -p 9000

    # Force an encoder (falls back if it cannot initialise)
    remote-desktop --hw nvenc
    remote-desktop --hw x264

    # Software encoding, no audio, no mic
    remote-desktop --hw x264 --no-audio --no-mic

    # Linux - force PipeWire capture (DMA-BUF zero-copy)
    remote-desktop --capture pipewire

    # Linux - force X11 capture (XComposite + XGetImage)
    remote-desktop --capture x11

    # Linux - PipeWire + NVENC for best performance
    remote-desktop --capture pipewire --hw nvenc

REQUIREMENTS:
    - ffmpeg must be installed and in PATH.  It is spawned as a child process
      for H.264 encoding and audio capture; it is NOT bundled into this binary.
      Windows: winget install Gyan.FFmpeg
      Linux:   sudo apt install ffmpeg
      macOS:   brew install ffmpeg

    - Linux additionally requires:
      sudo apt install libxdo3 libxcb1 libx11-6

    - Linux PipeWire capture additionally requires:
      sudo apt install pipewire xdg-desktop-portal
      (plus a portal backend: xdg-desktop-portal-gnome, -kde, or -wlr)

    - Audio capture additionally requires (Linux):
      sudo apt install pulseaudio-utils
      PulseAudio must be running with a default sink.

    - The web client is embedded in the binary (include_str!), so no static/
      directory has to be shipped next to the executable.

DEPLOY AS SERVICE:

    ── Linux (systemd) ──────────────────────────────────────────────

    1. Copy the binary (the web UI is embedded):
       sudo cp remote-desktop /usr/local/bin/

    2. Create service file /etc/systemd/system/remote-desktop.service:

       [Unit]
       Description=Rust Remote Desktop (GPU H.264 + WebRTC)
       After=network.target display-manager.service
       Wants=display-manager.service

       [Service]
       Type=simple
       ExecStart=/usr/local/bin/remote-desktop --port 8000 --hw auto
       Environment=DISPLAY=:0
       Restart=on-failure
       RestartSec=5
       User=user
       WorkingDirectory=/usr/local/bin

       [Install]
       WantedBy=multi-user.target

    3. Enable and start:
       sudo systemctl daemon-reload
       sudo systemctl enable remote-desktop
       sudo systemctl start remote-desktop
       sudo systemctl status remote-desktop

    4. View logs:
       journalctl -u remote-desktop -f

    ── Windows (sc.exe) ─────────────────────────────────────────────

    1. Copy binary and static files:
       copy target\release\remote-desktop.exe C:\rd\remote-desktop.exe

    2. Install service (run CMD as Administrator):
       sc create RemoteDesktop binPath= "C:\rd\remote-desktop.exe --port 8000" start= auto DisplayName= "Rust Remote Desktop"
       sc description RemoteDesktop "GPU H.264 WebRTC remote desktop server"

    3. Configure failure recovery:
       sc failure RemoteDesktop reset= 86400 actions= restart/5000/restart/10000/restart/30000

    4. Start service:
       sc start RemoteDesktop

    5. Check status:
       sc query RemoteDesktop

    6. Stop / Delete service:
       sc stop RemoteDesktop
       sc delete RemoteDesktop

    NOTE: Windows services run in Session 0 and cannot access the desktop
    by default. For screen capture to work, either:
      a) Run as a scheduled task at logon instead of a service
      b) Use a tool like NSSM (nssm.cc) with the "Allow service to
         interact with desktop" option

    ── Windows (NSSM alternative, recommended) ──────────────────────

    1. Download nssm.exe from https://nssm.cc/download
    2. Install service:
       nssm install RemoteDesktop C:\rd\remote-desktop.exe "--port 8000"
       nssm set RemoteDesktop AppDirectory C:\rd
       nssm set RemoteDesktop DisplayName "Rust Remote Desktop"
       nssm set RemoteDesktop Start Service
       nssm set RemoteDesktop AppStdout C:\rd\service.log
       nssm set RemoteDesktop AppStderr C:\rd\error.log
    3. Start: nssm start RemoteDesktop
    4. Remove: nssm remove RemoteDesktop confirm
"#;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    // Log destination must be known before the subscriber is installed, so it is
    // pre-scanned here; the main argument loop below only consumes --log's value.
    let (log_path, log_path_explicit) = resolve_log_path(&args);
    let log_file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(f) => Some(std::sync::Arc::new(std::sync::Mutex::new(f))),
        Err(e) => {
            // Never drop logs silently: say so on stderr, then keep console output.
            eprintln!(
                "[log] cannot open log file {}: {} - continuing with console logging only",
                log_path.display(),
                e
            );
            None
        }
    };
    let has_log_file = log_file.is_some();

    // Initialize structured logging (tracing).
    // Level precedence: RUST_LOG (explicit env, keeps existing workflows) >
    // --loglevel (debug|info) > built-in default "info".  A single level is
    // resolved here and applied to both console and file; there is no second
    // independent switch fighting it.
    let cli_level = resolve_log_level(&args);
    if let Some(lv) = &cli_level {
        if !(lv.eq_ignore_ascii_case("debug") || lv.eq_ignore_ascii_case("info")) {
            eprintln!(
                "[log] invalid --loglevel '{}': expected 'debug' or 'info'. Run with --help for details.",
                lv
            );
            std::process::exit(1);
        }
    }
    let env_level = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let (effective_level, level_source) = match (env_level, cli_level) {
        (Some(env_lv), Some(cli_lv)) => {
            if !env_lv.eq_ignore_ascii_case(&cli_lv) {
                eprintln!(
                    "[log] RUST_LOG={} overrides --loglevel {} (env takes precedence)",
                    env_lv, cli_lv
                );
            }
            (env_lv, "RUST_LOG")
        }
        (Some(env_lv), None) => (env_lv, "RUST_LOG"),
        (None, Some(cli_lv)) => (cli_lv, "--loglevel"),
        (None, None) => ("info".to_string(), "default"),
    };
    let filter = tracing_subscriber::EnvFilter::try_new(&effective_level).unwrap_or_else(|e| {
        eprintln!(
            "[log] invalid log filter '{}': {} - falling back to info",
            effective_level, e
        );
        tracing_subscriber::EnvFilter::new("info")
    });
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_thread_ids(false);
    match log_file {
        Some(file) => builder.with_writer(TeeWriter { file }).init(),
        None => builder.init(),
    }

    if has_log_file {
        tracing::info!(
            "[log] appending to {} (explicit={}), console output kept",
            log_path.display(),
            log_path_explicit
        );
    } else {
        tracing::warn!(
            "[log] file logging disabled for {} (open failed), console only",
            log_path.display()
        );
    }

    tracing::info!(
        "[log] level={} (source: {})",
        effective_level,
        level_source
    );

    // Local injection self-test: feed synthetic clicks through the real input
    // path and check the OS cursor, then exit.  No browser or capture needed.
    if args.iter().any(|a| a == "--input-selftest") {
        tracing::info!("[selftest] running input injection self-test");
        match input::run_selftest() {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                tracing::error!("[selftest] failed: {e}");
                std::process::exit(1);
            }
        }
    }

    // Opt-in latency instrumentation (RD_LATENCY=1).  Off by default: each
    // sample point is one relaxed atomic load.
    if latency::init_from_env() {
        tracing::info!("[lat] instrumentation enabled (RD_LATENCY=1)");
        latency::spawn_reporter(60);
    }

    // Load config file (if present); CLI args override config values.
    let file_cfg = match Config::load() {
        Ok(Some(c)) => c,
        Ok(None) => Config::default(),
        Err(e) => {
            tracing::warn!("[config] failed to load config file: {}, using defaults", e);
            Config::default()
        }
    };

    let mut port: u16 = file_cfg.port;
    let mut password: Option<String> = file_cfg.password.clone();
    // Encoder selection: config file wins, then the built-in default (QSV, which
    // is verified at startup and falls back automatically if unusable).
    let mut hw: Option<EncoderType> = match file_cfg.hw_encoder.as_deref() {
        Some(s) if s.eq_ignore_ascii_case("auto") => None,
        Some(s) => match EncoderType::from_str(s) {
            Some(enc) => Some(enc),
            None => {
                tracing::warn!(
                    "[config] unknown hw_encoder '{}' in config file, using default (qsv)",
                    s
                );
                Some(EncoderType::Qsv)
            }
        },
        None => Some(EncoderType::Qsv),
    };
    let mut audio_enabled: bool = file_cfg.audio;
    let mut mic_enabled: bool = file_cfg.mic;
    if file_cfg.tls {
        tracing::warn!(
            "[config] tls=true is not implemented in this build; the HTTP/WebRTC server stays plaintext. \
             Either put it behind a TLS reverse proxy or remove `tls`/`tls_cert`/`tls_key` from the config."
        );
    }
    #[cfg(target_os = "linux")]
    let mut capture_method: Option<String> = file_cfg.capture_method.clone(); // None = auto

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{}", HELP_TEXT.trim());
                std::process::exit(0);
            }
            "-p" | "--port" => {
                i += 1;
                if i < args.len() {
                    if let Ok(p) = args[i].parse::<u16>() {
                        port = p;
                    } else {
                        log!("[main] invalid port '{}'. Run with --help for details.", args[i]);
                        std::process::exit(1);
                    }
                } else {
                    log!("[main] -p/--port requires a port number. Run with --help for details.");
                    std::process::exit(1);
                }
            }
            "--hw" => {
                i += 1;
                if i < args.len() {
                    if args[i].to_lowercase() == "auto" {
                        hw = None; // auto-detect
                    } else {
                        match EncoderType::from_str(&args[i]) {
                            Some(enc) => hw = Some(enc),
                            None => {
                                log!(
                                    "[main] unknown encoder '{}'\n\nAvailable encoders:\n  auto (auto-detect)\n  Windows: nvenc, amf, qsv, x264\n  Linux:   nvenc, qsv, vaapi, x264\n  macOS:   videotoolbox (vt), x264\n\nRun with --help for details.",
                                    args[i]
                                );
                                std::process::exit(1);
                            }
                        }
                    }
                } else {
                    log!("[main] --hw requires an argument. Run with --help for details.");
                    std::process::exit(1);
                }
            }
            "--capture" => {
                #[cfg(target_os = "linux")]
                {
                    i += 1;
                    if i < args.len() {
                        let method = args[i].to_lowercase();
                        if method == "auto" || method == "pipewire" || method == "pw" || method == "x11" || method == "x11-root" {
                            capture_method = Some(method);
                        } else {
                            log!(
                                "[main] unknown capture method '{}'\n\nAvailable methods:\n  auto (try PipeWire, fall back to X11)\n  pipewire / pw (PipeWire Portal + DMA-BUF)\n  x11 (XComposite + XGetImage)\n\nRun with --help for details.",
                                args[i]
                            );
                            std::process::exit(1);
                        }
                    } else {
                        log!("[main] --capture requires an argument. Run with --help for details.");
                        std::process::exit(1);
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    log!("[main] --capture is only supported on Linux. Run with --help for details.");
                    std::process::exit(1);
                }
            }
            "--audio" => {
                audio_enabled = true;
            }
            "--no-audio" => {
                audio_enabled = false;
            }
            "--mic" => {
                mic_enabled = true;
            }
            "--no-mic" => {
                mic_enabled = false;
            }
            "--password" => {
                i += 1;
                if i < args.len() {
                    password = Some(args[i].clone());
                } else {
                    log!("[main] --password requires an argument. Run with --help for details.");
                    std::process::exit(1);
                }
            }
            "--log" => {
                // Already consumed by resolve_log_path() before logging was set up;
                // here we only skip the value so it is not reported as unknown.
                i += 1;
                if i >= args.len() {
                    log!("[main] --log requires a file path. Run with --help for details.");
                    std::process::exit(1);
                }
            }
            s if s.starts_with("--log=") => {}
            "--loglevel" => {
                // Already consumed by resolve_log_level() before logging was set up;
                // here we only skip the value so it is not reported as unknown.
                i += 1;
                if i >= args.len() {
                    log!("[main] --loglevel requires a value (debug|info). Run with --help for details.");
                    std::process::exit(1);
                }
            }
            s if s.starts_with("--loglevel=") => {}
            other => {
                log!("[main] unknown option '{}'. Run with --help for details.", other);
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let local_ip = local_ip_address::local_ip().unwrap_or_else(|_| "127.0.0.1".parse().unwrap());

    println!("=================================================");
    println!("  Rust Remote Desktop - GPU H.264 + WebRTC");
    println!("=================================================");
    println!("  Platform:  {}", platform_name());
    println!("  HTTP:      http://{}:{}", local_ip, port);
    println!("  WebRTC:    POST http://{}:{}/webrtc/offer", local_ip, port);
    println!("  Encoder:   {}", hw.map(|e| format!("{:?} ({})", e, e.as_str())).unwrap_or_else(|| "auto".to_string()));
    println!("  Audio:     {}", if audio_enabled { "enabled" } else { "disabled" });
    println!("  Mic:       {}", if mic_enabled { "enabled" } else { "disabled" });
    println!("  Password:  {}", if password.is_some() { "required" } else { "none" });
    println!("=================================================");

    // 1. Start platform-specific screen capture
    let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<Frame>(2);

    #[cfg(target_os = "linux")]
    let capture: Arc<dyn Capture> = {
        let method = capture_method.as_deref().unwrap_or("auto");
        let use_pipewire = match method {
            "pipewire" | "pw" => true,
            "x11" | "x11-root" => false,
            _ => {
                // auto: try PipeWire if available
                // Check WAYLAND_DISPLAY, /run/pipewire, or /run/user/<uid>/pipewire-0
                std::env::var("WAYLAND_DISPLAY").is_ok()
                    || std::path::Path::new("/run/pipewire/pipewire-0").exists()
                    || std::path::Path::new("/run/user")
                        .read_dir()
                        .ok()
                        .map(|mut d| {
                            d.any(|e| {
                                e.ok()
                                    .map(|e| {
                                        e.path().join("pipewire-0").exists()
                                            || e.path().join("pipewire/pipewire-0").exists()
                                    })
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false)
            }
        };

        if use_pipewire {
            log!("[main] trying PipeWire Portal capture...");
            match capture::PipeWireCapture::try_new() {
                Ok(pw) => {
                    log!("[main] using PipeWire capture (DMA-BUF zero-copy)");
                    println!("  Capture:   PipeWire (DMA-BUF)");
                    Arc::new(pw) as Arc<dyn Capture>
                }
                Err(e) => {
                    if method == "pipewire" || method == "pw" {
                        return Err(anyhow::anyhow!(
                            "PipeWire capture requested but not available: {}. Use --capture x11 for fallback.",
                            e
                        ));
                    }
                    log!("[main] PipeWire not available: {}, falling back to X11", e);
                    println!("  Capture:   X11 (fallback)");
                    Arc::new(X11FallbackCapture::new()) as Arc<dyn Capture>
                }
            }
        } else if method == "x11-root" {
            log!("[main] using X11 capture (root window, no overlay)");
            println!("  Capture:   X11 (root-only)");
            Arc::new(X11FallbackCapture::new_root_only()) as Arc<dyn Capture>
        } else {
            log!("[main] using X11 capture");
            println!("  Capture:   X11");
            Arc::new(X11FallbackCapture::new()) as Arc<dyn Capture>
        }
    };

    #[cfg(not(target_os = "linux"))]
    let capture: Arc<dyn Capture> = {
        println!("  Capture:   {}", platform_name());
        Arc::new(PlatformCapture::new()) as Arc<dyn Capture>
    };

    capture.start(frame_tx)?;

    // 2. Wait for first frame to get actual resolution
    log!("[main] waiting for first frame to detect resolution...");
    let first_frame = frame_rx
        .recv()
        .map_err(|e| anyhow::anyhow!("capture thread died: {}", e))?;
    let screen_width = first_frame.width;
    let screen_height = first_frame.height;
    log!(
        "[main] detected resolution: {}x{}",
        screen_width, screen_height
    );

    // Initialize input simulator with actual resolution
    input::init_input(screen_width, screen_height)?;

    // 2.5 Start the HTTP/WebRTC server *before* the encoder finishes probing /
    // warming up.  Page load and the SDP exchange then overlap the (slow) QSV
    // session creation instead of waiting behind it.  The first client is served
    // a cached IDR as soon as one exists (bounded wait in `handle_offer`).
    // The HW/SW label is a placeholder here and is corrected right below once the
    // real encoder is known.
    let encoder_info = Arc::new(std::sync::Mutex::new(guess_encoder_info(hw)));
    let ice_servers = config::filter_reachable_stun(file_cfg.ice_servers.clone()).await;
    let server = Arc::new(WebRtcServer::new(
        encoder_info.clone(),
        audio_enabled,
        mic_enabled,
        password,
        ice_servers,
        Some(capture.clone()),
    ));
    let routes = server.routes();
    let addr: SocketAddr = format!("0.0.0.0:{}", port).parse()?;
    println!("[main] server listening on http://0.0.0.0:{}", port);
    println!("[main] open http://{}:{} in Chrome/Edge", local_ip, port);
    let http_task = tokio::spawn(async move {
        warp::serve(routes).run(addr).await;
        log!("[main] http server ended");
    });
    let server_for_video = server.clone();
    let server_for_audio = server.clone();

    // 3. Start FFmpeg GPU encoder with actual resolution
    let fps = 60u32;
    let (mut encoder, nal_rx, actual_encoder) =
        ffmpeg_encoder::FfmpegEncoder::new(screen_width, screen_height, fps, hw)?;

    // The real encoder is known now: correct the label and tell the per-client
    // senders whether one NALU is a whole picture (so they can flush immediately).
    {
        let label = if matches!(actual_encoder, EncoderType::X264) { "SW" } else { "HW" };
        server.set_encoder_info(label);
        server.set_single_slice(!matches!(actual_encoder, EncoderType::X264));
        log!("[main] encoder info sent to client: {} ({})", label, actual_encoder.as_str());
    }

    // Send the first frame immediately
    log!("[pipe] first frame: {}x{}, data_len={}, expected={}",
        first_frame.width, first_frame.height,
        first_frame.data.len(),
        first_frame.width as usize * first_frame.height as usize * 4
    );
    // Dump first frame pixel samples for diagnostics
    {
        let d = &first_frame.data;
        let w = first_frame.width as usize;
        let h = first_frame.height as usize;
        log!("[pipe] first frame pixel samples (BGRA):");
        for row in [0, h/4, h/2, 3*h/4].iter() {
            for col in [0, w/4, w/2, 3*w/4].iter() {
                let off = (row * w + col) * 4;
                if off + 3 < d.len() {
                    log!("  ({},{}) B={} G={} R={} A={}",
                        col, row, d[off], d[off+1], d[off+2], d[off+3]);
                }
            }
        }
        // Also dump first 32 raw bytes
        log!("[pipe] first 32 bytes: {:02x?}", &d[..32.min(d.len())]);
        // Check green ratio
        let mut green = 0u32;
        let mut total = 0u32;
        let step = (w * h / 500).max(1);
        for i in (0..w*h).step_by(step) {
            let off = i * 4;
            if off + 3 < d.len() {
                let b = d[off] as i32;
                let g = d[off+1] as i32;
                let r = d[off+2] as i32;
                if g > 80 && g - r > 40 && g - b > 40 {
                    green += 1;
                }
                total += 1;
            }
        }
        log!("[pipe] green ratio: {:.1}% ({}/{})", green as f32 / total as f32 * 100.0, green, total);
    }
    if let Err(e) = encoder.send_frame(&first_frame.data) {
        log!("[pipe] first frame write error: {}", e);
    }

    // 4. Pipeline: capture frames -> FFmpeg stdin (blocking thread)
    // Frames whose size does not match the encoder's geometry are dropped: ffmpeg
    // was configured for the startup resolution and a mismatched frame would
    // desynchronise the rawvideo stream (garbled picture).
    let expected_frame_len = screen_width as usize * screen_height as usize * 4;
    let pipe_task = tokio::task::spawn_blocking(move || {
        let mut frame_count = 0u64;
        let mut size_mismatch = 0u64;

        // Fixed-rate pacing.  DXGI only emits when the screen changes, so the
        // encoded stream arrives in bursts with gaps of up to hundreds of ms.
        // Chrome's jitter estimator reacts to that irregularity by growing its
        // playout buffer (measured: jitterBufferDelay 221 ms idle, 490 ms while
        // scrolling), which is the bulk of the observed 0.5-1 s glass-to-glass
        // latency.  Re-sending the newest frame on a fixed grid makes arrival
        // regular, which keeps the browser buffer at its minimum.
        // RD_PACE=<fps> overrides, 0 disables (falls back to blocking recv).
        let pace_fps: u32 = std::env::var("RD_PACE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60);
        let pace = if pace_fps == 0 {
            None
        } else {
            Some(std::time::Duration::from_micros(1_000_000 / pace_fps as u64))
        };
        let mut next_slot = std::time::Instant::now();
        // (buffer, width, height) of the most recent captured frame.
        let mut last_frame: Option<(std::sync::Arc<Vec<u8>>, u32, u32)> = None;

        loop {
            let frame = match pace {
                Some(interval) => {
                    // Event-driven: wake as soon as a frame arrives; only if the
                    // screen stays static until the next slot do we repeat the
                    // last frame.  This keeps the arrival cadence regular (what
                    // the browser needs) without making a fresh frame wait for
                    // the 16.7 ms grid.
                    let wait = next_slot.saturating_duration_since(std::time::Instant::now());
                    let mut newest: Option<Frame> = match frame_rx.recv_timeout(wait) {
                        Ok(f) => Some(f),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    };
                    // Drop older queued frames: only the newest content matters.
                    if newest.is_some() {
                        while let Ok(f) = frame_rx.try_recv() {
                            newest = Some(f);
                        }
                    }
                    next_slot = std::time::Instant::now() + interval;
                    if let Some(f) = newest {
                        last_frame = Some((f.data, f.width, f.height));
                    }
                    match &last_frame {
                        // A repeat of unchanged content is current as of now.
                        Some((data, w, h)) => Frame {
                            data: data.clone(),
                            width: *w,
                            height: *h,
                            timestamp: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64,
                        },
                        None => continue,
                    }
                }
                None => match frame_rx.recv() {
                    Ok(f) => f,
                    Err(_) => break,
                },
            };
            if frame.data.len() != expected_frame_len {
                size_mismatch += 1;
                if size_mismatch == 1 || size_mismatch.is_multiple_of(300) {
                    log!(
                        "[pipe] dropping frame with unexpected size: {}x{} data_len={} expected={} (count={})",
                        frame.width, frame.height, frame.data.len(), expected_frame_len, size_mismatch
                    );
                }
                continue;
            }
            // Periodic diagnostic: log frame size every 300 frames (~5s at 60fps)
            if frame_count.is_multiple_of(300) {
                log!("[pipe] frame #{}: {}x{}, data_len={}, expected={}",
                    frame_count, frame.width, frame.height,
                    frame.data.len(),
                    frame.width as usize * frame.height as usize * 4
                );
            }
            if latency::enabled() {
                // Age of this frame: capture timestamp -> hand-off to ffmpeg.
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                latency::CAPTURE_AGE.record(now_ms.saturating_sub(frame.timestamp) as u32);
            }
            let t_write = std::time::Instant::now();
            let write_result = encoder.send_frame(&frame.data);
            if latency::enabled() {
                latency::STDIN_WRITE.record(t_write.elapsed().as_micros() as u32);
                latency::FRAMES_IN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Err(e) = write_result {
                log!("[pipe] ffmpeg write error: {}", e);
                break;
            }
            frame_count += 1;
        }
        encoder.shutdown();
        log!("[pipe] encoder pipeline ended");
    });

    // 5. (WebRTC server + HTTP listener were already started above, before the
    //     encoder, so the page can load while QSV warms up.)
    if audio_enabled {
        log!("[audio] system audio capture: enabled (WASAPI loopback -> Opus)");
    } else {
        tracing::warn!(
            "[audio] system audio capture is DISABLED (no audio track will be offered). \
             If the config file sets `audio = false`, remove that line or pass --audio."
        );
    }
    // Broadcast NALUs to all WebRTC clients
    let video_task = tokio::spawn(async move {
        let mut nal_rx = nal_rx;
        while let Some(nal) = nal_rx.recv().await {
            server_for_video.broadcast_nal(nal).await;
        }
        log!("[video] broadcast ended");
    });

    // 6. Audio capture and broadcast (if enabled)
    // The AudioCapture handle must stay alive for the whole process lifetime:
    // dropping it immediately would stop reaping the FFmpeg child / WASAPI
    // thread, and shutdown could never stop them.
    let mut audio_capture_guard: Option<audio_capture::AudioCapture> = None;
    let audio_task = if audio_enabled {
        match audio_capture::AudioCapture::new() {
            Ok((capture, opus_rx)) => {
                audio_capture_guard = Some(capture);
                log!("[audio] capture started");
                Some(tokio::spawn(async move {
                    let mut opus_rx = opus_rx;
                    while let Some(frame) = opus_rx.recv().await {
                        server_for_audio.broadcast_opus(frame).await;
                    }
                    log!("[audio] broadcast ended");
                }))
            }
            Err(e) => {
                log!("[audio] capture failed: {}. Continuing without audio.", e);
                None
            }
        }
    } else {
        None
    };

    // Graceful shutdown: wait for Ctrl+C (all platforms) or SIGTERM (Unix).
    let capture_ref = capture.clone();
    let shutdown = async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            tokio::select! {
                _ = &mut ctrl_c => {
                    log!("[main] received Ctrl+C, shutting down...");
                }
                _ = async { if let Some(s) = sigterm.as_mut() { s.recv().await; } else { std::future::pending::<()>().await; } } => {
                    log!("[main] received SIGTERM, shutting down...");
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            log!("[main] received Ctrl+C, shutting down...");
        }
        // Stop the capture; this cascades to stop the encoder pipe and broadcast tasks.
        capture_ref.stop();
    };

    if let Some(at) = audio_task {
        tokio::select! {
            _ = pipe_task => log!("[main] pipe task ended"),
            _ = video_task => log!("[main] video task ended"),
            _ = at => log!("[main] audio task ended"),
            _ = http_task => log!("[main] http server ended"),
            _ = shutdown => log!("[main] shutdown signal received"),
        }
    } else {
        tokio::select! {
            _ = pipe_task => log!("[main] pipe task ended"),
            _ = video_task => log!("[main] video task ended"),
            _ = http_task => log!("[main] http server ended"),
            _ = shutdown => log!("[main] shutdown signal received"),
        }
    }

    log!("[main] cleaning up...");
    server.stop();
    if let Some(mut audio_capture) = audio_capture_guard.take() {
        audio_capture.stop();
        log!("[main] audio capture stopped");
    }
    capture.stop();
    log!("[main] shutdown complete");
    Ok(())
}

/// Optimistic HW/SW label used before the encoder is probed.  Corrected with the
/// real value as soon as `FfmpegEncoder::new` returns.
fn guess_encoder_info(hw: Option<EncoderType>) -> String {
    match hw {
        Some(EncoderType::X264) => "SW",
        _ => "HW",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_platform_name_not_empty() {
        let name = platform_name();
        assert!(!name.is_empty());
        // Should contain one of the known platform identifiers
        assert!(
            name.contains("Windows") || name.contains("Linux") || name.contains("macOS") || name.contains("Unknown")
        );
    }
}
