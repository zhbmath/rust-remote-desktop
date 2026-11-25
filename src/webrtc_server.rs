use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Mutex};
use warp::Filter;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;

use crate::audio_playback::AudioPlayback;
use crate::capture::Capture;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_remote::TrackRemote;
use webrtc::rtp_transceiver::rtp_receiver::RTCRtpReceiver;
use webrtc::rtp_transceiver::RTCRtpTransceiver;

use crate::audio_capture::OpusFrame;
use crate::ffmpeg_encoder::{starts_new_picture, NalUnit};
use crate::input::handle_input_message;
use crate::latency;
use crate::opus_decoder::MicOpusDecoder;

/// Verify the provided password against the configured password.
/// Returns `true` if authentication passes.
/// - If `expected` is `None`, authentication is disabled -> always pass.
/// - If `expected` is `Some`, the provided password must match exactly.
pub fn check_password(expected: &Option<String>, provided: Option<&str>) -> bool {
    match expected {
        None => true,
        Some(exp) => ct_eq(exp.as_bytes(), provided.unwrap_or("").as_bytes()),
    }
}

/// Constant-time byte comparison: avoids leaking a matching prefix of the
/// password through response timing.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Upper bound on simultaneous viewers; each one costs an encoder fan-out,
/// a DTLS connection and a 120-slot NALU queue.
const MAX_CLIENTS: usize = 8;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SignalRequest {
    pub sdp: String,
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SignalResponse {
    pub sdp: String,
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default)]
    pub encoder: String,
}

// `pc` and `video_track` are held alive by the Client struct (Arc keeps
// the peer connection and track from being dropped while the client exists).
#[allow(dead_code)]
struct Client {
    id: u64,
    pc: Arc<webrtc::peer_connection::RTCPeerConnection>,
    video_track: Arc<TrackLocalStaticSample>,
    nal_tx: mpsc::Sender<NalUnit>,
    opus_tx: Option<mpsc::Sender<OpusFrame>>,
    /// Set when a NALU was dropped for this client: everything until the next
    /// IDR is discarded so the decoder never sees a half frame.
    needs_keyframe: Arc<std::sync::atomic::AtomicBool>,
}

struct WebRtcServerInner {
    clients: Arc<Mutex<Vec<Client>>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    api: Arc<webrtc::api::API>,
    config: RTCConfiguration,
    sps: Arc<std::sync::Mutex<Option<bytes::Bytes>>>,
    pps: Arc<std::sync::Mutex<Option<bytes::Bytes>>>,
    last_idr: Arc<std::sync::Mutex<Option<bytes::Bytes>>>,
    /// "HW"/"SW" label reported to clients.  Shared because the server is now
    /// built (and HTTP starts serving) before the encoder has finished probing,
    /// so the real value is filled in as soon as the encoder is known.
    encoder_info: Arc<std::sync::Mutex<String>>,
    /// True when the encoder emits exactly one slice NALU per picture (QSV,
    /// NVENC, AMF, VideoToolbox).  Then each NALU is a complete picture and can
    /// be flushed immediately instead of waiting for the next picture boundary
    /// (which costs a full frame interval, ~16 ms at 60 fps).
    single_slice: Arc<std::sync::atomic::AtomicBool>,
    audio_enabled: bool,
    mic_enabled: bool,
    password: Option<String>,
    capture: Option<Arc<dyn Capture>>,
    clipboard_tx: broadcast::Sender<String>,
    clipboard_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Last clipboard text known to the server: written by the watcher (on every
    /// local change) and by the data-channel handler (when a client pushes text),
    /// so a text that just arrived from a client is not echoed back to everyone.
    clipboard_last: Arc<std::sync::Mutex<String>>,
    audio_playback: Arc<Mutex<Option<AudioPlayback>>>,
    active_mic_client: Arc<Mutex<Option<u64>>>,
}

pub struct WebRtcServer {
    inner: Arc<WebRtcServerInner>,
}

impl WebRtcServer {
    pub fn new(
        encoder_info: Arc<std::sync::Mutex<String>>,
        audio_enabled: bool,
        mic_enabled: bool,
        password: Option<String>,
        ice_servers: Vec<crate::config::IceServer>,
        capture: Option<Arc<dyn Capture>>,
    ) -> Self {
        let mut m = MediaEngine::default();

        // Register audio codecs (Opus)
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
                ..Default::default()
            },
            RTPCodecType::Audio,
        ).expect("register opus codec");

        // Register custom H.264 video codecs with correct profile-level-id
        // for 1440x900 resolution (needs Level >= 4.0)
        let video_rtcp_feedback = vec![
            RTCPFeedback { typ: "goog-remb".to_owned(), parameter: "".to_owned() },
            RTCPFeedback { typ: "ccm".to_owned(), parameter: "fir".to_owned() },
            RTCPFeedback { typ: "nack".to_owned(), parameter: "".to_owned() },
            RTCPFeedback { typ: "nack".to_owned(), parameter: "pli".to_owned() },
        ];

        // H.264 Baseline Profile, Level 4.1, packetization-mode=1 (primary)
        // 1440x900 = 90*57=5130 MBs, Level 3.1 only supports 3600 MBs/frame
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=420029".to_owned(),
                    rtcp_feedback: video_rtcp_feedback.clone(),
                },
                payload_type: 102,
                ..Default::default()
            },
            RTPCodecType::Video,
        ).expect("register h264 baseline 4.1 codec");

        // H.264 High Profile, Level 4.1 (fallback for clients that prefer High)
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640029".to_owned(),
                    rtcp_feedback: video_rtcp_feedback.clone(),
                },
                payload_type: 123,
                ..Default::default()
            },
            RTPCodecType::Video,
        ).expect("register h264 high 4.1 codec");

        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut m).expect("register interceptors");

        let mut setting_engine = SettingEngine::default();
        // Candidate address policy:
        //   IPv4  — keep everything (LAN 10/172.16/192.168 and loopback
        //           127.0.0.1 included) except APIPA link-local 169.254/16.
        //   IPv6  — keep only loopback (::1) and Unique Local Addresses
        //           (fc00::/7).  Link-local (fe80::/10) and global IPv6
        //           addresses on dead/virtual adapters cannot be bound
        //           (os error 10049) and only produced warnings on every offer.
        setting_engine.set_ip_filter(Box::new(|ip: std::net::IpAddr| match ip {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                !(o[0] == 169 && o[1] == 254)
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
            }
        }));

        let api = APIBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .with_setting_engine(setting_engine)
            .build();

        // ICE servers come from the config file only.  There is deliberately no
        // built-in public STUN entry: host candidates are always gathered, and a
        // stale public STUN server stalls ICE gathering (and therefore the
        // first frame) whenever the machine has no internet access.
        let ice_servers: Vec<RTCIceServer> = ice_servers
            .into_iter()
            .map(|s| RTCIceServer {
                urls: s.urls,
                username: s.username.unwrap_or_default(),
                credential: s.credential.unwrap_or_default(),
                ..Default::default()
            })
            .collect();
        let config = RTCConfiguration {
            ice_servers,
            ..Default::default()
        };

        let (clipboard_tx, _clipboard_rx) = broadcast::channel::<String>(16);

        // Clipboard monitoring: `arboard` performs blocking OS calls, so it runs on
        // its own thread instead of a tokio worker. The thread also stops as soon
        // as `stop()` is called (see WebRtcServer::stop) and skips the blocking
        // clipboard read while no client is subscribed.
        let clipboard_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clipboard_last = Arc::new(std::sync::Mutex::new(String::new()));
        let cb_tx = clipboard_tx.clone();
        let cb_stop = clipboard_stop.clone();
        let cb_last = clipboard_last.clone();
        let _ = std::thread::Builder::new()
            .name("clipboard-watch".to_owned())
            .spawn(move || {
                use std::sync::atomic::Ordering;
                let mut clipboard = match arboard::Clipboard::new() {
                    Ok(c) => c,
                    Err(_) => {
                        log!("[clipboard] clipboard not available, sync disabled");
                        return;
                    }
                };
                // Baseline: whatever is already on the clipboard is not a change
                // (otherwise the first poll would broadcast stale content).
                if let Ok(t) = clipboard.get_text() {
                    if let Ok(mut g) = cb_last.lock() {
                        *g = t;
                    }
                }
                while !cb_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    if cb_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if cb_tx.receiver_count() == 0 {
                        continue;
                    }
                    match clipboard.get_text() {
                        Ok(text) if !text.is_empty() => {
                            let changed = {
                                let mut g = match cb_last.lock() {
                                    Ok(g) => g,
                                    Err(e) => e.into_inner(),
                                };
                                if *g == text {
                                    false
                                } else {
                                    *g = text.clone();
                                    true
                                }
                            };
                            if changed {
                                log!(
                                    "[clipboard] local clipboard changed ({} chars), broadcasting",
                                    text.len()
                                );
                                let _ = cb_tx.send(text);
                            }
                        }
                        _ => {}
                    }
                }
                log!("[clipboard] watcher stopped");
            });

        Self {
            inner: Arc::new(WebRtcServerInner {
                clients: Arc::new(Mutex::new(Vec::new())),
                next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
                api: Arc::new(api),
                config,
                sps: Arc::new(std::sync::Mutex::new(None)),
                pps: Arc::new(std::sync::Mutex::new(None)),
                last_idr: Arc::new(std::sync::Mutex::new(None)),
                encoder_info,
                single_slice: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                audio_enabled,
                mic_enabled,
                password,
                capture,
                clipboard_tx,
                clipboard_stop,
                clipboard_last,
                audio_playback: Arc::new(Mutex::new(None)),
                active_mic_client: Arc::new(Mutex::new(None)),
            }),
        }
    }

    pub async fn broadcast_nal(&self, nal: NalUnit) {
        self.inner.broadcast_nal(nal).await;
    }

    /// Tell the per-client senders whether the encoder emits one slice per
    /// picture (true) or several (false, e.g. libx264 with sliced threads).
    /// Must be called once after the encoder is created, before clients connect.
    pub fn set_single_slice(&self, single: bool) {
        self.inner
            .single_slice
            .store(single, std::sync::atomic::Ordering::Relaxed);
    }

    /// Update the "HW"/"SW" label shown to clients.
    pub fn set_encoder_info(&self, info: &str) {
        *self
            .inner
            .encoder_info
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = info.to_owned();
    }

    /// Stop the background clipboard watcher thread.
    pub fn stop(&self) {
        self.inner
            .clipboard_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub async fn broadcast_opus(&self, frame: OpusFrame) {
        self.inner.broadcast_opus(frame).await;
    }

    pub fn routes(
        &self,
    ) -> impl warp::Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
        let inner = self.inner.clone();
        let inner_signal = inner.clone();
        let inner_displays = inner.clone();
        let inner_select = inner.clone();

        let signal_route = warp::path("webrtc")
            .and(warp::path("offer"))
            .and(warp::post())
            .and(warp::body::json())
            .and_then(move |req: SignalRequest| {
                let inner = inner_signal.clone();
                async move {
                    // Password authentication
                    if !check_password(&inner.password, req.password.as_deref()) {
                        tracing::warn!("[webrtc] authentication failed (wrong password)");
                        let resp = serde_json::json!({"error": "authentication required"});
                        return Ok::<_, warp::Rejection>(warp::reply::with_status(
                            warp::reply::json(&resp),
                            warp::http::StatusCode::UNAUTHORIZED,
                        ));
                    }

                    match inner.handle_offer(req).await {
                        Ok(resp) => Ok::<_, warp::Rejection>(warp::reply::with_status(
                            warp::reply::json(&resp),
                            warp::http::StatusCode::OK,
                        )),
                        Err(e) => {
                            tracing::error!("[webrtc] signaling error: {:?}", e);
                            Err(warp::reject::not_found())
                        }
                    }
                }
            });

        // 前端页面已在编译期嵌入二进制，无需外部 static 目录
        let static_route = crate::web_assets::index_route();

        // GET /displays - list available displays (password protected)
        #[derive(Deserialize)]
        struct AuthQuery {
            password: Option<String>,
        }

        let displays_route = warp::path("displays")
            .and(warp::get())
            .and(warp::query::<AuthQuery>())
            .map(move |q: AuthQuery| {
                if !check_password(&inner_displays.password, q.password.as_deref()) {
                    return warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({"error": "authentication required"})),
                        warp::http::StatusCode::UNAUTHORIZED,
                    );
                }
                let displays = inner_displays
                    .capture
                    .as_ref()
                    .map(|c| c.enumerate_displays())
                    .unwrap_or_default();
                let resp: Vec<_> = displays
                    .into_iter()
                    .map(|(id, w, h, primary)| {
                        serde_json::json!({
                            "id": id,
                            "width": w,
                            "height": h,
                            "primary": primary
                        })
                    })
                    .collect();
                warp::reply::with_status(
                    warp::reply::json(&resp),
                    warp::http::StatusCode::OK,
                )
            });

        // POST /select-display { "id": N }
        #[derive(Deserialize)]
        struct SelectDisplayReq {
            id: u32,
        }
        let select_route = warp::path("select-display")
            .and(warp::post())
            .and(warp::body::json())
            .and(warp::query::<AuthQuery>())
            .map(move |req: SelectDisplayReq, q: AuthQuery| {
                if !check_password(&inner_select.password, q.password.as_deref()) {
                    return warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({"error": "authentication required"})),
                        warp::http::StatusCode::UNAUTHORIZED,
                    );
                }
                if let Some(cap) = &inner_select.capture {
                    match cap.select_display(req.id) {
                        Ok(_) => warp::reply::with_status(
                            warp::reply::json(&serde_json::json!({"ok": true, "id": req.id})),
                            warp::http::StatusCode::OK,
                        ),
                        Err(e) => warp::reply::with_status(
                            warp::reply::json(&serde_json::json!({"error": e.to_string()})),
                            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
                        ),
                    }
                } else {
                    warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({"error": "multi-display not supported"})),
                        warp::http::StatusCode::NOT_IMPLEMENTED,
                    )
                }
            });

        signal_route
            .or(displays_route)
            .or(select_route)
            .or(static_route)
    }
}

impl WebRtcServerInner {
    async fn broadcast_nal(&self, nal: NalUnit) {
        // These three caches are plain `std::sync::Mutex`: the critical sections
        // never await, so there is no reason to pay for an async lock per frame.
        if nal.nal_type == 7 {
            let mut guard = self.sps.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(nal.data.clone());
            log!(debug, "[webrtc] cached SPS len={}", nal.data.len());
        }
        if nal.nal_type == 8 {
            let mut guard = self.pps.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(nal.data.clone());
            log!(debug, "[webrtc] cached PPS len={}", nal.data.len());
        }
        // Cache IDR frames so new clients get an immediate reference frame
        if nal.nal_type == 5 {
            let mut guard = self.last_idr.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(nal.data.clone());
        }

        let clients = self.clients.lock().await;
        for client in clients.iter() {
            // `NalUnit::clone` is a refcount bump now, so fan-out copies nothing.
            if client.nal_tx.try_send(nal.clone()).is_err() {
                // A dropped NALU tears the current frame apart; tell this client's
                // sender to discard everything until the next IDR.
                if !client
                    .needs_keyframe
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    log!(
                        "[webrtc] client {} channel full, dropping until next keyframe",
                        client.id
                    );
                }
            }
        }
    }

    async fn broadcast_opus(&self, frame: OpusFrame) {
        let clients = self.clients.lock().await;
        for client in clients.iter() {
            if let Some(tx) = &client.opus_tx {
                if tx.try_send(frame.clone()).is_err() {
                    log!(debug, "[audio] opus channel full, dropping frame (capacity={})", tx.capacity());
                }
            }
        }
    }

    async fn handle_offer(&self, offer: SignalRequest) -> Result<SignalResponse> {
        // Refuse new viewers once the fan-out budget is used up, instead of
        // letting an unauthenticated caller exhaust sockets/memory.
        {
            let clients = self.clients.lock().await;
            if clients.len() >= MAX_CLIENTS {
                anyhow::bail!(
                    "too many viewers (max {}), please retry later",
                    MAX_CLIENTS
                );
            }
        }

        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let pc = Arc::new(self.api.new_peer_connection(self.config.clone()).await?);

        // Use the same stream_id for both video and audio tracks so the browser
        // places them in the same MediaStream (required for audio to play with video)
        let stream_id = format!("rdp-stream-{}", id);

        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90000,
                channels: 0,
                // profile-level-id: Baseline Profile (0x42), Level 4.1 (0x29)
                // 1440x900 = 90*57=5130 macroblocks, needs Level >= 4.0
                // Level 3.1 (0x1f) only supports up to 3600 MBs/frame
                sdp_fmtp_line: "profile-level-id=420029;packetization-mode=1".to_owned(),
                rtcp_feedback: vec![],
            },
            "video".to_owned(),
            stream_id.clone(),
        ));

        pc.add_track(video_track.clone()).await?;

        // Create audio track if audio is enabled
        let audio_track = if self.audio_enabled {
            let track = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    rtcp_feedback: vec![],
                },
                "audio".to_owned(),
                stream_id,
            ));
            pc.add_track(track.clone()).await?;
            log!("[audio] client {} added audio track", id);
            Some(track)
        } else {
            None
        };

        // Handle incoming tracks (client microphone audio)
        let mic_enabled = self.mic_enabled;
        let audio_playback = self.audio_playback.clone();
        let active_mic_client = self.active_mic_client.clone();

        pc.on_track(Box::new(move |track: Arc<TrackRemote>,
                                 _receiver: Arc<RTCRtpReceiver>,
                                 _transceiver: Arc<RTCRtpTransceiver>| {
            if !mic_enabled {
                log!("[mic] mic not enabled, ignoring incoming track");
                return Box::pin(async {});
            }

            if track.kind() != RTPCodecType::Audio {
                return Box::pin(async {});
            }

            log!("[mic] received audio track from client {}, codec={:?}, ssrc={}",
                 id, track.codec(), track.ssrc());

            // Mic lock (single-client exclusive) must be taken inside the async
            // block: `blocking_lock()` panics when called from a tokio worker
            // thread, and this callback already runs on the runtime.
            let playback = audio_playback.clone();
            let active_mic = active_mic_client.clone();
            let client_id = id;

            Box::pin(async move {
                {
                    let mut guard = active_mic.lock().await;
                    if let Some(active_id) = *guard {
                        if active_id != client_id {
                            log!("[mic] mic lock held by client {}, rejecting client {}", active_id, client_id);
                            return;
                        }
                    }
                    *guard = Some(client_id);
                    log!("[mic] client {} acquired mic lock", client_id);
                }

                // Lazy-init audio playback
                {
                    let mut guard = playback.lock().await;
                    if guard.is_none() {
                        match AudioPlayback::new() {
                            Ok(p) => {
                                *guard = Some(p);
                                log!("[mic] audio playback initialized");
                            }
                            Err(e) => {
                                log!("[mic] audio playback init failed: {}", e);
                                // Release mic lock on failure
                                let mut mic_guard = active_mic.lock().await;
                                if mic_guard.as_ref() == Some(&client_id) {
                                    *mic_guard = None;
                                }
                                return;
                            }
                        }
                    }
                }

                let mut decoder = match MicOpusDecoder::new() {
                    Ok(d) => d,
                    Err(e) => {
                        log!("[mic] opus decoder init failed: {}", e);
                        let mut mic_guard = active_mic.lock().await;
                        if mic_guard.as_ref() == Some(&client_id) {
                            *mic_guard = None;
                        }
                        return;
                    }
                };

                let mut frame_count: u64 = 0;
                let mut last_diag = std::time::Instant::now();
                let mut diag_frames: u64 = 0;

                loop {
                    match track.read_rtp().await {
                        Ok((packet, _attributes)) => {
                            if packet.payload.is_empty() {
                                continue;
                            }

                            match decoder.decode(&packet.payload) {
                                Ok(pcm) => {
                                    let mut guard = playback.lock().await;
                                    if let Some(ref mut p) = *guard {
                                        p.write_pcm(&pcm);
                                    }
                                    frame_count += 1;
                                    diag_frames += 1;
                                }
                                Err(e) => {
                                    if frame_count < 3 || frame_count.is_multiple_of(100) {
                                        log!("[mic] opus decode error #{}: {:?}", frame_count, e);
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            log!("[mic] RTP read error: {:?}, stopping", e);
                            break;
                        }
                    }

                    // Periodic diagnostics
                    if last_diag.elapsed().as_secs() >= 5 {
                        log!("[mic] stats: total={}, recent={}/5s", frame_count, diag_frames);
                        diag_frames = 0;
                        last_diag = std::time::Instant::now();
                    }
                }

                // Release mic lock when track ends
                {
                    let mut mic_guard = active_mic.lock().await;
                    if mic_guard.as_ref() == Some(&client_id) {
                        *mic_guard = None;
                        log!("[mic] client {} released mic lock", client_id);
                    }
                }

                log!("[mic] track reader ended, total frames={}", frame_count);
            })
        }));

        let encoder_info = self.encoder_info.clone();
        let clip_last_dc = self.clipboard_last.clone();
        let clipboard_rx = self.clipboard_tx.subscribe();
        pc.on_data_channel(Box::new(move |dc: Arc<webrtc::data_channel::RTCDataChannel>| {
            use webrtc::data_channel::data_channel_state::RTCDataChannelState;
            log!("[webrtc] client {} data channel: {}, readyState={:?}", id, dc.label(), dc.ready_state());

            // Send server encoder info to client (read at send time: the real
            // encoder may only be known after the offer was accepted).
            let encoder_name = encoder_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let info_msg = format!("{{\"type\":\"server_info\",\"encode\":\"{}\"}}", encoder_name);
            let dc_send = dc.clone();
            let client_id = id;
            tokio::spawn(async move {
                for _ in 0..50 {
                    if dc_send.ready_state() == RTCDataChannelState::Open {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                // Text, not binary: the page parses data-channel messages with
                // JSON.parse(ev.data), which only works for string payloads.
                match dc_send.send_text(info_msg).await {
                    Ok(_) => log!("[webrtc] client {} sent encoder info: {}", client_id, encoder_name),
                    Err(e) => log!("[webrtc] client {} failed to send encoder info: {:?}", client_id, e),
                }
            });

            // Forward server clipboard changes to this client.  The loop also
            // notices when the channel closes so the broadcast receiver — and
            // with it the watcher's "someone is listening" check — is released.
            let dc_cb = dc.clone();
            let client_id_cb = id;
            let mut cb_rx = clipboard_rx.resubscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        r = cb_rx.recv() => {
                            let text = match r { Ok(t) => t, Err(_) => break };
                            // The channel may still be opening: drop this update
                            // instead of killing the forwarder (the next change
                            // will get through).
                            if dc_cb.ready_state() != RTCDataChannelState::Open {
                                continue;
                            }
                            let msg = serde_json::json!({"type": "clipboard", "text": text}).to_string();
                            log!("[clipboard] push to client {} ({} chars)", client_id_cb, text.len());
                            // Text frame: the browser side JSON.parses the payload.
                            let _ = dc_cb.send_text(msg).await;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {
                            if dc_cb.ready_state() != RTCDataChannelState::Open {
                                break;
                            }
                        }
                    }
                }
            });

            let clip_last_msg = clip_last_dc.clone();
            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let text = match String::from_utf8(msg.data.to_vec()) {
                    Ok(t) => t,
                    Err(_) => {
                        log!(warn, "[input] non-utf8 message from client {} ({} bytes)", id, msg.data.len());
                        return Box::pin(async {});
                    }
                };
                let event = match serde_json::from_str::<crate::protocol::ClientMessage>(&text) {
                    Ok(e) => e,
                    Err(e) => {
                        // Previously swallowed silently: a version/field mismatch looked
                        // exactly like "the click was never sent".
                        let head: String = text.chars().take(120).collect();
                        log!(warn, "[input] bad message from client {}: {:?} ({})", id, head, e);
                        return Box::pin(async {});
                    }
                };
                match &event {
                    crate::protocol::ClientMessage::Clipboard { text } => {
                        // Set local clipboard from client
                        if let Ok(mut clipboard) = arboard::Clipboard::new() {
                            if clipboard.set_text(text.clone()).is_err() {
                                log!("[clipboard] failed to set clipboard text");
                            } else {
                                // Remember it so the watcher does not broadcast
                                // the client's own text straight back to everyone.
                                if let Ok(mut g) = clip_last_msg.lock() {
                                    *g = text.clone();
                                }
                                log!("[clipboard] set local clipboard from client ({} chars)", text.len());
                            }
                        }
                    }
                    _ => {
                        handle_input_message(event);
                    }
                }
                Box::pin(async {})
            }));
            Box::pin(async {})
        }));

        let clients = self.clients.clone();
        let pc_for_check = pc.clone();
        let active_mic_for_state = self.active_mic_client.clone();
        pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
            let clients = clients.clone();
            let pc = pc_for_check.clone();
            let active_mic = active_mic_for_state.clone();
            Box::pin(async move {
                log!("[webrtc] client {} state: {:?}", id, state);
                match state {
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        // Release mic lock if held by this client
                        {
                            let mut mic_guard = active_mic.lock().await;
                            if mic_guard.as_ref() == Some(&id) {
                                *mic_guard = None;
                                log!("[mic] client {} released mic lock (connection closed)", id);
                            }
                        }
                        // Immediately remove on fatal states
                        let mut guard = clients.lock().await;
                        guard.retain(|c| c.id != id);
                        log!("[webrtc] client {} removed (fatal)", id);
                    }
                    RTCPeerConnectionState::Disconnected => {
                        // Grace period: wait 10s, only remove if still disconnected
                        log!("[webrtc] client {} disconnected, starting 10s grace period", id);
                        let clients = clients.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            let state = pc.connection_state();
                            if state == RTCPeerConnectionState::Disconnected
                                || state == RTCPeerConnectionState::Failed
                                || state == RTCPeerConnectionState::Closed
                            {
                                let mut guard = clients.lock().await;
                                guard.retain(|c| c.id != id);
                                log!("[webrtc] client {} removed after grace (still {:?})", id, state);
                            } else {
                                log!("[webrtc] client {} recovered ({:?})", id, state);
                            }
                        });
                    }
                    _ => {}
                }
            })
        }));

        let (nal_tx, nal_rx) = mpsc::channel::<NalUnit>(120);
        let needs_keyframe = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (opus_tx, opus_rx) = if self.audio_enabled {
            let (tx, rx) = mpsc::channel::<OpusFrame>(50);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        // If the encoder is already streaming but we happen to be between
        // keyframes, wait briefly so the client gets a reference frame now
        // instead of after the next GOP.  We deliberately don't wait while the
        // encoder is still starting up (no SPS yet): the live broadcast will
        // deliver SPS/PPS/IDR as soon as it exists anyway, and blocking here
        // would only delay ICE/DTLS setup without shortening the black screen.
        // RD_IDR_WAIT_MS overrides the budget (0 disables).
        let idr_wait_ms: u64 = std::env::var("RD_IDR_WAIT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000);
        let encoder_started = self
            .sps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if idr_wait_ms > 0 && encoder_started {
            let t = std::time::Instant::now();
            loop {
                let have = self
                    .last_idr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                if have || t.elapsed() >= Duration::from_millis(idr_wait_ms) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        // Kickstart the decoder only AFTER the transport can actually carry
        // packets.  `write_sample` before ICE picks a pair — and, more
        // importantly, before DTLS has installed the SRTP keys — is silently
        // dropped.  The leading RTP packets of an IDR carry the top-left
        // macroblocks, so a client that starts decoding a truncated keyframe
        // shows a thin garbled strip in the top-left corner which P-frames then
        // keep predicting from.  `ice_connection_state()==Connected` is NOT
        // enough (DTLS/SRTP completes a few ms later), so gate on the full
        // peer-connection state and drop NALUs in the sender until then.
        let transport_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pc_kick = pc.clone();
        let sps_kick = self.sps.clone();
        let pps_kick = self.pps.clone();
        let idr_kick = self.last_idr.clone();
        let nal_tx_kick = nal_tx.clone();
        let ready_kick = transport_ready.clone();
        tokio::spawn(async move {
            use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
            let t = std::time::Instant::now();
            loop {
                if pc_kick.connection_state() == RTCPeerConnectionState::Connected {
                    break;
                }
                if t.elapsed() >= Duration::from_secs(5) {
                    tracing::warn!(
                        "[webrtc] client {} peer connection not ready after 5s, \
                         waiting for the live keyframe instead of injecting one",
                        id
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let (sps, pps, idr) = {
                let s = sps_kick.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let p = pps_kick.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let i = idr_kick.lock().unwrap_or_else(|e| e.into_inner()).clone();
                (s, p, i)
            };
            // Let the sender start consuming.  It still drops NALUs until the
            // first IDR, so the very first sample the client sees is a complete
            // keyframe rather than a burst of pre-connect frames.
            ready_kick.store(true, std::sync::atomic::Ordering::Relaxed);
            if let (Some(sps), Some(pps)) = (sps, pps) {
                let _ = nal_tx_kick.send(NalUnit { nal_type: 7, data: sps }).await;
                let _ = nal_tx_kick.send(NalUnit { nal_type: 8, data: pps }).await;
                if let Some(idr) = idr {
                    let _ = nal_tx_kick.send(NalUnit { nal_type: 5, data: idr.clone() }).await;
                    log!(
                        "[webrtc] client {} sent keyframe after DTLS connected ({} bytes, {}ms)",
                        id,
                        idr.len(),
                        t.elapsed().as_millis()
                    );
                } else {
                    tracing::warn!(
                        "[webrtc] client {} has no cached IDR at connect (encoder still warming up)",
                        id
                    );
                }
            }
        });

        let vt = video_track.clone();
        let nk = needs_keyframe.clone();
        let ss = self.single_slice.clone();
        let ready_send = transport_ready.clone();
        tokio::spawn(async move {
            if let Err(e) = send_h264_over_sample(nal_rx, vt, nk, ss, ready_send).await {
                log!("[webrtc] client {} sample sender error: {:?}", id, e);
            }
        });

        // Spawn audio sample sender if audio is enabled
        if let (Some(at), Some(opus_rx)) = (audio_track, opus_rx) {
            tokio::spawn(async move {
                if let Err(e) = send_opus_over_sample(opus_rx, at).await {
                    log!("[audio] client {} audio sample sender error: {:?}", id, e);
                }
            });
        }

        log!(debug, "[webrtc] client {} offer SDP:\n{}", id, offer.sdp);
        let offer_desc = RTCSessionDescription::offer(offer.sdp)?;
        
        pc.set_remote_description(offer_desc).await?;

        let answer = pc.create_answer(None).await?;
        pc.set_local_description(answer.clone()).await?;

        // Wait only briefly for host candidates to be folded into the SDP.
        // A full `gathering_complete` wait used to add a fixed 5 s to *every*
        // connection (and much longer when a STUN server was unreachable,
        // because gathering only completes on the STUN deadline).
        // RD_GATHER_WAIT_MS overrides the budget (0 = do not wait at all).
        let gather_wait_ms: u64 = std::env::var("RD_GATHER_WAIT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300);
        let t_gather = std::time::Instant::now();
        let mut completed = gather_wait_ms == 0;
        if gather_wait_ms > 0 {
            let mut gather_complete = pc.gathering_complete_promise().await;
            completed = tokio::time::timeout(
                Duration::from_millis(gather_wait_ms),
                gather_complete.recv(),
            )
            .await
            .is_ok();
        }
        log!(
            "[webrtc] client {} answer ready in {}ms (gathering {})",
            id,
            t_gather.elapsed().as_millis(),
            if completed { "complete" } else { "partial" }
        );

        let final_answer = pc.local_description().await.unwrap_or(answer);
        log!(debug, "[webrtc] client {} answer SDP:\n{}", id, final_answer.sdp);

        {
            let mut guard = self.clients.lock().await;
            guard.push(Client {
                id,
                pc,
                video_track,
                nal_tx,
                opus_tx,
                needs_keyframe,
            });
        }

        log!("[webrtc] client {} connected", id);

        Ok(SignalResponse {
            sdp: final_answer.sdp,
            type_: "answer".to_owned(),
            encoder: self
                .encoder_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        })
    }
}

/// `write_sample` with optional latency accounting: this call does the RTP
/// packetization and hands the packets to the peer connection.
async fn write_sample_timed(track: &TrackLocalStaticSample, sample: &Sample) {
    if latency::enabled() {
        let t0 = std::time::Instant::now();
        let _ = track.write_sample(sample).await;
        latency::SAMPLE_WRITE.record(t0.elapsed().as_micros() as u32);
    } else {
        let _ = track.write_sample(sample).await;
    }
}

/// Sample duration taken from the real elapsed time since the previous sample,
/// clamped so a long idle period or a burst cannot create a nonsense delta.
fn real_sample_duration(
    last: &mut Option<std::time::Instant>,
    nominal: Duration,
) -> Duration {
    let now = std::time::Instant::now();
    let d = match *last {
        Some(prev) => now.duration_since(prev),
        None => nominal,
    };
    *last = Some(now);
    Duration::from_micros(d.as_micros().clamp(500, 250_000) as u64)
}

async fn send_h264_over_sample(
    mut nal_rx: mpsc::Receiver<NalUnit>,
    track: Arc<TrackLocalStaticSample>,
    needs_keyframe: Arc<std::sync::atomic::AtomicBool>,
    single_slice: Arc<std::sync::atomic::AtomicBool>,
    transport_ready: Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    let fps = 60u32;
    // Nothing is handed to the track until DTLS/SRTP is up AND a keyframe is in
    // hand: the first sample the client decodes must be a complete IDR.
    let mut started = false;

    let mut current_frame = Vec::new();
    let mut pending_sps: Option<bytes::Bytes> = None;
    let mut pending_pps: Option<bytes::Bytes> = None;
    // Wall-clock stamp of the previous sample.  ffmpeg emits one sample per
    // captured frame, and DXGI only produces frames when the screen changes, so
    // the real output rate is 30-70 fps — NOT the 60 fps a fixed 1/60 s sample
    // duration would claim.  With a fixed duration the RTP clock advances
    // slower than wall clock and the browser's playout falls further and
    // further behind (this was the "extremely laggy on LAN" symptom).
    let mut last_emit: Option<std::time::Instant> = None;
    let mut frame_count: u64 = 0;
    // Time from "sender attached for this client" to the first sample handed to
    // the track.  Paired with the `answer ready in ...ms` line it shows how much
    // of the initial black screen was signalling vs. waiting for a keyframe.
    let t_attach = std::time::Instant::now();
    let mut first_sample_logged = false;
    let mut last_diag = std::time::Instant::now();
    let mut diag_idr_count: u64 = 0;
    let mut diag_p_count: u64 = 0;
    let mut diag_sps_count: u64 = 0;
    let mut diag_pps_count: u64 = 0;
    let mut diag_other_types: std::collections::HashMap<u8, u64> = std::collections::HashMap::new();

    while let Some(nal) = nal_rx.recv().await {
        // Pre-connect frames carry no value for the client (their RTP packets
        // would be dropped anyway) and flushing them in one burst right after
        // the handshake would only cause loss.  Drop everything until the
        // transport is up and the first IDR arrives.
        if !started {
            // Parameter sets are recorded (they are needed to prefix the first
            // IDR sample) but nothing is written until the transport is up and
            // a keyframe is available.
            match nal.nal_type {
                7 => {
                    pending_sps = Some(nal.data);
                    continue;
                }
                8 => {
                    pending_pps = Some(nal.data);
                    continue;
                }
                5 if transport_ready.load(std::sync::atomic::Ordering::Relaxed) => {
                    started = true;
                }
                _ => {
                    current_frame.clear();
                    continue;
                }
            }
        }

        // A dropped NALU breaks the reference chain: skip everything up to the
        // next IDR instead of feeding the decoder a torn frame.
        if needs_keyframe.load(std::sync::atomic::Ordering::Relaxed) {
            if nal.nal_type == 5 {
                needs_keyframe.store(false, std::sync::atomic::Ordering::Relaxed);
                current_frame.clear();
                log!("[webrtc] keyframe arrived, resuming stream");
            } else {
                current_frame.clear();
                continue;
            }
        }

        match nal.nal_type {
            7 => {
                pending_sps = Some(nal.data);
                diag_sps_count += 1;
            }
            8 => {
                pending_pps = Some(nal.data);
                diag_pps_count += 1;
            }
            5 => {
                // Same multi-slice rule as P-frames below.
                let new_picture = starts_new_picture(&nal.data);
                if new_picture && !current_frame.is_empty() {
                    let sample = Sample {
                        data: bytes::Bytes::from(std::mem::take(&mut current_frame)),
                        duration: real_sample_duration(&mut last_emit, Duration::from_millis(1000 / fps as u64)),
                        ..Default::default()
                    };

                    // Log first 3 samples for diagnostics
                    if frame_count < 3 {
                        log!(debug, "[webrtc] sample #{}: IDR flush, size={} bytes, has_sps={}, has_pps={}",
                            frame_count, sample.data.len(),
                            pending_sps.is_some(), pending_pps.is_some());
                    }

                    write_sample_timed(&track, &sample).await;
                    frame_count += 1;
                }

                if new_picture {
                    if let Some(sps) = &pending_sps {
                        current_frame.extend_from_slice(&[0, 0, 0, 1]);
                        current_frame.extend_from_slice(sps);
                    }
                    if let Some(pps) = &pending_pps {
                        current_frame.extend_from_slice(&[0, 0, 0, 1]);
                        current_frame.extend_from_slice(pps);
                    }
                }

                current_frame.extend_from_slice(&[0, 0, 0, 1]);
                current_frame.extend_from_slice(&nal.data);
                diag_idr_count += 1;

                // Single-slice encoders (QSV/NVENC/AMF/VT) emit a whole picture
                // per NALU, so flush it now instead of holding it until the next
                // picture starts (~16 ms at 60 fps).
                if single_slice.load(std::sync::atomic::Ordering::Relaxed)
                    && !current_frame.is_empty()
                {
                    let sample = Sample {
                        data: bytes::Bytes::from(std::mem::take(&mut current_frame)),
                        duration: real_sample_duration(&mut last_emit, Duration::from_millis(1000 / fps as u64)),
                        ..Default::default()
                    };
                    if frame_count < 3 {
                        log!(debug, "[webrtc] sample #{}: IDR flush (immediate), size={} bytes",
                            frame_count, sample.data.len());
                    }
                    write_sample_timed(&track, &sample).await;
                    frame_count += 1;
                }
            }
            1 => {
                // x264 (zerolatency / sliced threads) emits several slice NALUs
                // per picture, QSV emits one.  A slice whose first_mb_in_slice
                // is 0 starts a new picture; anything else continues the
                // current one, so keep appending instead of flushing a torn
                // half-frame to the decoder.
                let new_picture = starts_new_picture(&nal.data);
                if new_picture && !current_frame.is_empty() {
                    let sample = Sample {
                        data: bytes::Bytes::from(std::mem::take(&mut current_frame)),
                        duration: real_sample_duration(&mut last_emit, Duration::from_millis(1000 / fps as u64)),
                        ..Default::default()
                    };

                    // Log first 3 samples for diagnostics
                    if frame_count < 3 {
                        log!(debug, "[webrtc] sample #{}: P-frame, size={} bytes",
                            frame_count, sample.data.len());
                    }

                    write_sample_timed(&track, &sample).await;
                    frame_count += 1;
                }

                if new_picture {
                    // Prepend SPS/PPS before P-frames too if this is the first
                    // frame (client might have missed the IDR with SPS/PPS)
                    if frame_count == 0 {
                        if let Some(sps) = &pending_sps {
                            current_frame.extend_from_slice(&[0, 0, 0, 1]);
                            current_frame.extend_from_slice(sps);
                        }
                        if let Some(pps) = &pending_pps {
                            current_frame.extend_from_slice(&[0, 0, 0, 1]);
                            current_frame.extend_from_slice(pps);
                        }
                    }
                }

                current_frame.extend_from_slice(&[0, 0, 0, 1]);
                current_frame.extend_from_slice(&nal.data);
                diag_p_count += 1;

                if single_slice.load(std::sync::atomic::Ordering::Relaxed)
                    && !current_frame.is_empty()
                {
                    let sample = Sample {
                        data: bytes::Bytes::from(std::mem::take(&mut current_frame)),
                        duration: real_sample_duration(&mut last_emit, Duration::from_millis(1000 / fps as u64)),
                        ..Default::default()
                    };
                    if frame_count < 3 {
                        log!(debug, "[webrtc] sample #{}: P-frame flush (immediate), size={} bytes",
                            frame_count, sample.data.len());
                    }
                    write_sample_timed(&track, &sample).await;
                    frame_count += 1;
                }
            }
            6 => {} // SEI — ignore
            9 => {} // AUD — ignore
            0 => {
                // Some encoders use nal_type 0 for non-IDR slices
                // Treat same as nal_type 1
                if !current_frame.is_empty() {
                    let sample = Sample {
                        data: bytes::Bytes::from(current_frame),
                        duration: real_sample_duration(&mut last_emit, Duration::from_millis(1000 / fps as u64)),
                        ..Default::default()
                    };
                    write_sample_timed(&track, &sample).await;
                    frame_count += 1;
                }
                current_frame = Vec::new();
                current_frame.extend_from_slice(&[0, 0, 0, 1]);
                current_frame.extend_from_slice(&nal.data);
                diag_p_count += 1;
            }
            other => {
                // Log unexpected NALU types for diagnostics
                *diag_other_types.entry(other).or_insert(0) += 1;
                if frame_count < 10 || diag_other_types.get(&other).copied().unwrap_or(0) <= 2 {
                    log!(debug, "[webrtc] unexpected NALU type={}, size={}", other, nal.data.len());
                }
            }
        }

        if !first_sample_logged && frame_count > 0 {
            first_sample_logged = true;
            log!(
                "[webrtc] first sample written {}ms after attach",
                t_attach.elapsed().as_millis()
            );
        }

        // Periodic diagnostics (every 5 seconds)
        if last_diag.elapsed().as_secs() >= 5 {
            let other_str = if diag_other_types.is_empty() {
                String::new()
            } else {
                let mut pairs: Vec<String> = diag_other_types.iter()
                    .map(|(k, v)| format!("type{}={}", k, v))
                    .collect();
                pairs.sort();
                format!(", other=[{}]", pairs.join(", "))
            };
            log!(
                debug,
                "[webrtc] h264 stats: frames={}, IDR={}, P={}, SPS={}, PPS={}, current_sample_len={}{}",
                frame_count, diag_idr_count, diag_p_count, diag_sps_count, diag_pps_count,
                current_frame.len(),
                other_str
            );
            last_diag = std::time::Instant::now();
        }
    }

    Ok(())
}

async fn send_opus_over_sample(
    mut opus_rx: mpsc::Receiver<OpusFrame>,
    track: Arc<TrackLocalStaticSample>,
) -> Result<()> {
    let mut frame_count: u64 = 0;
    let mut last_diag = std::time::Instant::now();
    let mut diag_frames: u64 = 0;
    let mut total_write_us: u64 = 0;
    let mut write_errors: u64 = 0;
    while let Some(frame) = opus_rx.recv().await {
        let t0 = std::time::Instant::now();
        let sample = Sample {
            data: bytes::Bytes::from(frame.data),
            duration: Duration::from_millis(frame.duration_ms as u64),
            ..Default::default()
        };

        // Log first 3 frames for diagnostics
        if frame_count < 3 {
            log!(
                "[audio] opus sample #{}: size={} bytes, duration={}ms",
                frame_count, sample.data.len(), frame.duration_ms
            );
        }

        if let Err(e) = track.write_sample(&sample).await {
            write_errors += 1;
            if write_errors <= 3 {
                log!("[audio] opus write_sample error #{}: {:?}", write_errors, e);
            }
        }
        total_write_us += t0.elapsed().as_micros() as u64;
        frame_count += 1;
        diag_frames += 1;

        // Periodic diagnostics (every 5 seconds)
        if last_diag.elapsed().as_secs() >= 5 {
            let avg_write_us = total_write_us.checked_div(diag_frames).unwrap_or(0);
            log!(
                "[audio] opus stats: frames={}, recent={}/5s, avg_write={}us, write_errors={}",
                frame_count, diag_frames, avg_write_us, write_errors
            );
            diag_frames = 0;
            total_write_us = 0;
            last_diag = std::time::Instant::now();
        }
    }

    log!("[audio] opus sample sender ended, total frames={}, write_errors={}", frame_count, write_errors);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_starts_new_picture() {
        // NAL header 0x41 (non-IDR slice), slice header first_mb_in_slice = 0
        assert!(starts_new_picture(&[0x41, 0x80]));
        // first_mb_in_slice > 0 -> continuation slice of the same picture
        assert!(!starts_new_picture(&[0x41, 0x40]));
        // truncated payload: be safe and treat it as a new picture
        assert!(starts_new_picture(&[0x41]));
    }

    #[test]
    fn test_check_password_no_password_set_allows_any() {
        // No password configured -> authentication disabled
        assert!(check_password(&None, None));
        assert!(check_password(&None, Some("")));
        assert!(check_password(&None, Some("anything")));
        assert!(check_password(&None, Some("wrong-password")));
    }

    #[test]
    fn test_check_password_correct_password_passes() {
        let expected = Some("s3cr3t".to_string());
        assert!(check_password(&expected, Some("s3cr3t")));
    }

    #[test]
    fn test_check_password_wrong_password_rejected() {
        let expected = Some("s3cr3t".to_string());
        assert!(!check_password(&expected, None));
        assert!(!check_password(&expected, Some("")));
        assert!(!check_password(&expected, Some("wrong")));
        assert!(!check_password(&expected, Some("S3CR3T"))); // case sensitive
    }

    #[test]
    fn test_signal_request_serialization_with_password() {
        let req = SignalRequest {
            sdp: "v=0\r\n".to_string(),
            type_: "offer".to_string(),
            password: Some("pass".to_string()),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"password\":\"pass\""));
        let back: SignalRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.password, Some("pass".to_string()));
    }

    #[test]
    fn test_signal_request_without_password() {
        let json = r#"{"sdp":"v=0","type":"offer"}"#;
        let req: SignalRequest = serde_json::from_str(json).unwrap();
        assert!(req.password.is_none());
    }
}
