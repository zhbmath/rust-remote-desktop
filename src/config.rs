//! Configuration loading: TOML config file + CLI overrides.
//!
//! Config file location:
//!   - Linux:   ~/.config/remote-desktop/config.toml
//!   - macOS:   ~/Library/Application Support/remote-desktop/config.toml
//!   - Windows: %APPDATA%\remote-desktop\config.toml
//!
//! CLI arguments take precedence over config file values.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Server configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// HTTP/WebSocket listening port.
    #[serde(default = "default_port")]
    pub port: u16,

    /// Connection password. If set, clients must authenticate.
    #[serde(default)]
    pub password: Option<String>,

    /// Hardware encoder override: "auto", "nvenc", "qsv", "vaapi", etc.
    #[serde(default)]
    pub hw_encoder: Option<String>,

    /// Enable system audio capture (on by default: a remote desktop without
    /// sound is usually perceived as broken).
    #[serde(default = "default_true")]
    pub audio: bool,

    /// Enable microphone input (client -> server). On by default: the server
    /// side needs no local device, so an unused mic cannot break startup.
    #[serde(default = "default_true")]
    pub mic: bool,

    /// Screen capture method (Linux only): "auto", "pipewire", "x11".
    #[serde(default)]
    pub capture_method: Option<String>,

    /// Enable TLS (HTTPS). Requires cert/key paths.
    #[serde(default)]
    pub tls: bool,

    /// Path to TLS certificate file.
    #[serde(default)]
    pub tls_cert: Option<String>,

    /// Path to TLS private key file.
    #[serde(default)]
    pub tls_key: Option<String>,

    /// STUN/TURN servers for WebRTC ICE.
    #[serde(default = "default_ice_servers")]
    pub ice_servers: Vec<IceServer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceServer {
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
}

fn default_port() -> u16 {
    8000
}

fn default_true() -> bool {
    true
}

/// No default STUN/TURN server.  Host candidates are always gathered and are
/// all a LAN connection needs; a public STUN entry that cannot be resolved
/// (no internet access) used to stall ICE gathering for seconds on every
/// connection, so it is now opt-in via the config file.
fn default_ice_servers() -> Vec<IceServer> {
    Vec::new()
}

/// Resolve every `stun:` URL up front and drop the ones that do not resolve,
/// with a clear WARN.  Without this an unreachable STUN server keeps ICE in
/// "gathering" until its own deadline, which the client sees as a long black
/// screen.
pub async fn filter_reachable_stun(servers: Vec<IceServer>) -> Vec<IceServer> {
    let mut kept = Vec::new();
    for s in servers {
        let mut urls = Vec::new();
        for url in &s.urls {
            let host_port = url
                .strip_prefix("stun:")
                .or_else(|| url.strip_prefix("stuns:"))
                .map(|rest| {
                    if rest.contains(':') {
                        rest.to_string()
                    } else {
                        format!("{}:3478", rest)
                    }
                });
            match host_port {
                Some(hp) => {
                    let resolved = tokio::time::timeout(
                        std::time::Duration::from_millis(1500),
                        tokio::net::lookup_host(hp.clone()),
                    )
                    .await;
                    match resolved {
                        Ok(Ok(addrs)) => {
                            if addrs.into_iter().next().is_some() {
                                urls.push(url.clone());
                            } else {
                                tracing::warn!(
                                    "[ice] STUN server {} resolved to no address; skipping it",
                                    url
                                );
                            }
                        }
                        Ok(Err(e)) => tracing::warn!(
                            "[ice] STUN server {} cannot be resolved ({}); skipping it — \
                             connections will use host candidates only",
                            url, e
                        ),
                        Err(_) => tracing::warn!(
                            "[ice] STUN server {} did not resolve within 1.5s; skipping it — \
                             connections will use host candidates only",
                            url
                        ),
                    }
                }
                // Non-STUN entries (turn:/turns:) are kept as-is: they need
                // credentials and cannot be probed with a plain DNS lookup.
                None => urls.push(url.clone()),
            }
        }
        if !urls.is_empty() {
            kept.push(IceServer {
                urls,
                username: s.username.clone(),
                credential: s.credential.clone(),
            });
        }
    }
    kept
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: default_port(),
            password: None,
            hw_encoder: None,
            audio: true,
            mic: true,
            capture_method: None,
            tls: false,
            tls_cert: None,
            tls_key: None,
            ice_servers: default_ice_servers(),
        }
    }
}

impl Config {
    /// Load config from the default config file location.
    /// Returns `Ok(None)` if no config file exists.
    pub fn load() -> anyhow::Result<Option<Self>> {
        let path = Self::config_path()?;
        if !path.exists() {
            return Ok(None);
        }
        let content = std::fs::read_to_string(&path)?;
        let cfg: Config = toml::from_str(&content)?;
        tracing::info!("[config] loaded from {}", path.display());
        Ok(Some(cfg))
    }

    /// Return the default config file path for the current platform.
    pub fn config_path() -> anyhow::Result<PathBuf> {
        let base = dirs::config_dir()
            .ok_or_else(|| anyhow::anyhow!("cannot determine config directory"))?;
        Ok(base.join("remote-desktop").join("config.toml"))
    }

    /// Parse config from a TOML string (used by tests and for in-memory loading).
    #[allow(dead_code)]
    pub fn from_toml(s: &str) -> anyhow::Result<Self> {
        let cfg: Config = toml::from_str(s)?;
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_port() {
        let cfg = Config::default();
        assert_eq!(cfg.port, 8000);
        assert_eq!(cfg.password, None);
        assert_eq!(cfg.audio, true);
        assert_eq!(cfg.mic, true);
        assert_eq!(cfg.tls, false);
        assert!(cfg.ice_servers.is_empty());
    }

    #[test]
    fn test_parse_full_config() {
        let toml_str = r#"
port = 9000
password = "secret"
audio = true
mic = true
tls = true
tls_cert = "/etc/ssl/cert.pem"
tls_key = "/etc/ssl/key.pem"
capture_method = "pipewire"
"#;
        let cfg = Config::from_toml(toml_str).unwrap();
        assert_eq!(cfg.port, 9000);
        assert_eq!(cfg.password.as_deref(), Some("secret"));
        assert!(cfg.audio);
        assert!(cfg.mic);
        assert!(cfg.tls);
        assert_eq!(cfg.tls_cert.as_deref(), Some("/etc/ssl/cert.pem"));
        assert_eq!(cfg.tls_key.as_deref(), Some("/etc/ssl/key.pem"));
        assert_eq!(cfg.capture_method.as_deref(), Some("pipewire"));
    }

    #[test]
    fn test_parse_partial_config_uses_defaults() {
        // Only port specified; everything else falls back to defaults
        let cfg = Config::from_toml("port = 8765\n").unwrap();
        assert_eq!(cfg.port, 8765);
        assert_eq!(cfg.password, None);
        assert_eq!(cfg.audio, true);
        // no STUN/TURN by default: LAN host candidates are enough
        assert!(cfg.ice_servers.is_empty());
    }

    #[test]
    fn test_parse_ice_servers() {
        let toml_str = r#"
[[ice_servers]]
urls = ["turn:turn.example.com:3478"]
username = "user"
credential = "pass"
"#;
        let cfg = Config::from_toml(toml_str).unwrap();
        assert_eq!(cfg.ice_servers.len(), 1);
        assert_eq!(cfg.ice_servers[0].urls, vec!["turn:turn.example.com:3478"]);
        assert_eq!(cfg.ice_servers[0].username.as_deref(), Some("user"));
        assert_eq!(cfg.ice_servers[0].credential.as_deref(), Some("pass"));
    }

    #[test]
    fn test_invalid_toml_fails() {
        let result = Config::from_toml("port = \"not_a_number\"");
        assert!(result.is_err());
    }

    #[test]
    fn test_empty_toml_uses_defaults() {
        let cfg = Config::from_toml("").unwrap();
        assert_eq!(cfg.port, 8000);
    }

    #[test]
    fn test_config_path_under_remote_desktop_dir() {
        if let Ok(path) = Config::config_path() {
            assert!(path
                .to_string_lossy()
                .contains("remote-desktop"));
            assert!(path.ends_with("config.toml"));
        }
    }
}
