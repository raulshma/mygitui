//! Remote Access network exposure config (spec 11-lan-and-mobile
//! "Remote Access" / "Network configuration"): persisted at
//! `<hostData>/remote-access.json`, read by the daemon at startup.
//! LAN listening is OFF until the Host owner explicitly enables it;
//! daemon autostart and the local socket are independent of this
//! setting. An explicit `MYGITUI_HOST_TCP_PORT` env override (tests,
//! headless operators) wins over the file in both directions.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{read_json, write_json_atomic};

pub const DEFAULT_REMOTE_PORT: u16 = 9410;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteAccessConfig {
    /// Master switch for the TCP/WSS listener + mDNS announcement.
    pub enabled: bool,
    pub port: u16,
    #[serde(default = "default_true")]
    pub announce_mdns: bool,
    /// Explicit opt-in for remote ADB control (Milestone 5/7, spec
    /// Q47): when false, `host.adb*` daemon ops refuse even for
    /// Full-grant Clients. Default off — ADB can install/pair/reboot
    /// devices, so the Host owner enables it deliberately.
    #[serde(default)]
    pub adb_remote_enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for RemoteAccessConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_REMOTE_PORT,
            announce_mdns: true,
            adb_remote_enabled: false,
        }
    }
}

pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("remote-access.json")
}

/// Load the persisted config; a missing or unreadable file yields the
/// safe default (disabled, port 9410).
pub fn load(data_dir: &Path) -> RemoteAccessConfig {
    read_json(&config_path(data_dir))
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

pub fn save(data_dir: &Path, cfg: &RemoteAccessConfig) -> Result<(), String> {
    let v = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    write_json_atomic(&config_path(data_dir), &v, false)
}

/// Effective TCP listen port for a daemon start: an explicit env
/// override wins (0 disables); otherwise the persisted config rules
/// (disabled => 0 = no listener).
pub fn effective_tcp_port(cfg: &RemoteAccessConfig, env_override: Option<u16>) -> u16 {
    if let Some(port) = env_override {
        return port;
    }
    if cfg.enabled {
        cfg.port
    } else {
        0
    }
}

/// Advertised `https://` addresses for a Host: friendly `.local` name
/// and LAN IP forms from the TLS SAN list (loopback entries dropped),
/// deduplicated, in SAN order.
pub fn advertised_addresses(sans: &[String], port: u16) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in sans {
        if s == "localhost" || s == "127.0.0.1" {
            continue;
        }
        let url = format!("https://{s}:{port}");
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-remote-access-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn absent_file_defaults_to_disabled() {
        let dir = test_dir("absent");
        let cfg = load(&dir);
        assert!(!cfg.enabled);
        assert!(
            !cfg.adb_remote_enabled,
            "remote ADB opt-in defaults off (Q47)"
        );
        assert_eq!(cfg.port, DEFAULT_REMOTE_PORT);
        assert!(cfg.announce_mdns);
        assert_eq!(effective_tcp_port(&cfg, None), 0, "LAN off by default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_roundtrip_and_effective_port() {
        let dir = test_dir("roundtrip");
        let cfg = RemoteAccessConfig {
            enabled: true,
            port: 9411,
            announce_mdns: false,
            adb_remote_enabled: true,
        };
        save(&dir, &cfg).unwrap();
        assert_eq!(load(&dir), cfg);
        assert_eq!(effective_tcp_port(&cfg, None), 9411);
        // Explicit env override wins both ways.
        assert_eq!(effective_tcp_port(&cfg, Some(0)), 0);
        let disabled = RemoteAccessConfig::default();
        assert_eq!(effective_tcp_port(&disabled, Some(1234)), 1234);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn advertised_addresses_skip_loopback_and_dedupe() {
        let sans = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "mypc".to_string(),
            "mypc.local".to_string(),
            "192.168.1.10".to_string(),
            "mypc.local".to_string(),
        ];
        assert_eq!(
            advertised_addresses(&sans, 9410),
            vec![
                "https://mypc:9410",
                "https://mypc.local:9410",
                "https://192.168.1.10:9410",
            ]
        );
    }
}
