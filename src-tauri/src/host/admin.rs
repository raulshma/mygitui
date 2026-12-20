//! `mygitui host admin …` CLI (spec 05.7): status, fingerprint, pair-code,
//! pair-mint, grant, revoke, remote-access, stop, autostart
//! enable|disable|status, relay set, export-logs.
//!
//! Commands that change what a running daemon does (`remote-access`,
//! `grant`, `pair-mint`) take effect without a restart where the daemon
//! reads the same files: the grant store reloads live, and a pairing
//! challenge is handed over through `pairing/qr-challenge.json`. Listener
//! changes bind on the next start.

use std::path::Path;

use serde::Serialize;
use serde_json::json;

use super::autostart;
use super::identity::load_host_identity;
use super::pairing::PairingStore;

/// `host admin status --json`: the machine facts the remote-setup
/// wizard reads back over SSH. Field names are a contract with
/// `host::assist` — add, don't rename.
#[derive(Debug, Clone, Serialize)]
pub struct StatusJson {
    pub version: &'static str,
    pub build: &'static str,
    pub fingerprint: String,
    #[serde(rename = "hostId")]
    pub host_id: String,
    #[serde(rename = "displayName")]
    pub display_name: String,
    /// A daemon process is registered and alive (not merely installed).
    pub running: bool,
    /// What the running daemon was started as, when it is and reports
    /// it. `build` above is this binary's: the two differ while a daemon
    /// started from a previous binary is still up.
    #[serde(rename = "runningDaemon")]
    pub running_daemon: Option<super::daemon::RunningDaemon>,
    /// `enabled` | `disabled` | `unknown` (the detail is in the text form).
    pub autostart: String,
    #[serde(rename = "remoteAccess")]
    pub remote_access: RemoteAccessJson,
    /// Port the daemon binds with this config and environment (0 = off).
    #[serde(rename = "effectivePort")]
    pub effective_port: u16,
    /// The Host's Ed25519 public key. Read over SSH, it lets a Client
    /// pair with a machine known to be this one, not whichever answers
    /// at the address.
    #[serde(rename = "pubkeyB64")]
    pub pubkey_b64: String,
    /// Pin of the Host's TLS certificate (what Clients pin); empty until
    /// a daemon has run here and created the certificate.
    #[serde(rename = "tlsSpkiPin")]
    pub tls_spki_pin: String,
    pub clients: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteAccessJson {
    pub enabled: bool,
    pub port: u16,
    #[serde(rename = "announceMdns")]
    pub announce_mdns: bool,
}

pub async fn admin_main(args: &[String]) -> Result<(), String> {
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("status");
    let rest = &args[1..];
    match cmd {
        "status" => {
            if rest.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&status_json()?).map_err(|e| e.to_string())?
                );
                Ok(())
            } else {
                cmd_status()
            }
        }
        "fingerprint" => {
            let id = load_host_identity()?;
            println!("{}", id.fingerprint());
            Ok(())
        }
        "pair-code" => cmd_pair_code(),
        "pair-mint" => cmd_pair_mint(),
        "stop" => cmd_stop(),
        "remote-access" => cmd_remote_access(rest),
        "autostart" => {
            let sub = rest.first().map(|s| s.as_str()).unwrap_or("status");
            match sub {
                "enable" => println!("{}", autostart::enable()?),
                "disable" => println!("{}", autostart::disable()?),
                "status" => println!("{:?}", autostart::status()),
                other => return Err(format!("unknown autostart subcommand: {other}")),
            }
            Ok(())
        }
        "relay" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("");
            if sub == "set" {
                let url = args
                    .get(2)
                    .cloned()
                    .ok_or("usage: host admin relay set <url>")?;
                let path = super::host_data_dir().join("relay.json");
                super::write_json_atomic(&path, &serde_json::json!({"url": url}), false)?;
                println!("relay endpoint stored; daemon connects outbound on next start");
                Ok(())
            } else {
                Err("usage: host admin relay set <url>".into())
            }
        }
        "export-logs" => {
            let dest = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "mygitui-host-logs.txt".into());
            export_logs(Path::new(&dest))?;
            println!("logs exported to {dest}");
            Ok(())
        }
        "grant" => {
            // Host-owner review path for suspended legacy pairings and
            // level changes: `host admin grant <clientId> <viewer|developer|full>`.
            let client_id = args
                .get(1)
                .cloned()
                .ok_or("usage: host admin grant <clientId> <viewer|developer|full>")?;
            let level_s = args
                .get(2)
                .cloned()
                .ok_or("usage: host admin grant <clientId> <viewer|developer|full>")?;
            let level = super::pairing::AccessLevel::parse(&level_s)
                .ok_or(format!("unknown level: {level_s} (viewer|developer|full)"))?;
            let store = PairingStore::with_default_dir();
            let grant = super::pairing::AccessGrant::new(level);
            if store.set_grant(&client_id, grant) {
                println!("grant {} for {client_id}", level.as_str());
                Ok(())
            } else {
                Err(format!("no pairing for {client_id}"))
            }
        }
        "revoke" => {
            let client_id = args
                .get(1)
                .cloned()
                .ok_or("usage: host admin revoke <clientId>")?;
            let store = PairingStore::with_default_dir();
            if store.revoke(&client_id) {
                println!("revoked {client_id}");
                Ok(())
            } else {
                Err(format!("no pairing for {client_id}"))
            }
        }
        "--help" | "-h" | "help" => {
            println!("Usage: mygitui host admin <status [--json]|fingerprint|pair-code|pair-mint|stop|grant <clientId> <viewer|developer|full>|revoke <clientId>|remote-access <enable|disable|status> [--port N] [--mdns|--no-mdns]|autostart <enable|disable|status>|relay set <url>|export-logs [path]>");
            Ok(())
        }
        other => Err(format!("unknown admin command: {other}")),
    }
}

/// Everything `host admin status --json` reports (see [`StatusJson`]).
pub fn status_json() -> Result<StatusJson, String> {
    let id = load_host_identity()?;
    let cfg = super::remote_access::load(&super::host_data_dir());
    let env_port = std::env::var("MYGITUI_HOST_TCP_PORT")
        .ok()
        .and_then(|v| v.parse().ok());
    let autostart = match autostart::status() {
        autostart::AutostartState::Enabled => "enabled",
        autostart::AutostartState::Disabled => "disabled",
        autostart::AutostartState::Unknown(_) => "unknown",
    };
    let pairings = PairingStore::with_default_dir();
    Ok(StatusJson {
        version: crate::host::daemon::DAEMON_VERSION,
        build: crate::host::daemon::DAEMON_BUILD_ID,
        fingerprint: id.fingerprint(),
        host_id: id.host_id(),
        display_name: id
            .host_record()
            .map(|r| r.display_name.clone())
            .unwrap_or_else(|| "mygitui-host".to_string()),
        running: super::daemon::daemon_running(),
        running_daemon: super::daemon::running_daemon(),
        autostart: autostart.to_string(),
        effective_port: super::remote_access::effective_tcp_port(&cfg, env_port),
        pubkey_b64: id.public_key_b64(),
        tls_spki_pin: super::identity::stored_tls_spki_fingerprint().unwrap_or_default(),
        remote_access: RemoteAccessJson {
            enabled: cfg.enabled,
            port: cfg.port,
            announce_mdns: cfg.announce_mdns,
        },
        clients: pairings
            .list()
            .into_iter()
            .map(|c| {
                let level = pairings
                    .grant_for(&c.client_id)
                    .map(|g| g.level.as_str().to_string())
                    .unwrap_or_else(|| {
                        if c.mode == "local" {
                            "full (local)".to_string()
                        } else {
                            "suspended".to_string()
                        }
                    });
                json!({
                    "clientId": c.client_id,
                    "name": c.name,
                    "mode": c.mode,
                    "grant": level,
                })
            })
            .collect(),
    })
}

/// `host admin remote-access <enable|disable|status> [--port N]
/// [--mdns|--no-mdns]`: persists `remote-access.json`; the daemon binds
/// its LAN listener and announces over mDNS on its next start.
fn cmd_remote_access(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
    let data = super::host_data_dir();
    let mut cfg = super::remote_access::load(&data);
    let mut it = args.iter().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--mdns" => cfg.announce_mdns = true,
            "--no-mdns" => cfg.announce_mdns = false,
            "--port" => {
                let value = it
                    .next()
                    .ok_or("usage: remote-access <enable|disable|status> [--port N] [--mdns|--no-mdns]")?;
                let port: u16 = value
                    .parse()
                    .map_err(|_| format!("--port must be 1-65535 (got {value})"))?;
                if port == 0 {
                    return Err("--port must be 1-65535".into());
                }
                cfg.port = port;
            }
            other => {
                return Err(format!(
                    "unknown remote-access argument: {other} (enable|disable|status, --port N, --mdns|--no-mdns)"
                ))
            }
        }
    }
    match sub {
        "enable" => cfg.enabled = true,
        "disable" => cfg.enabled = false,
        "status" => {}
        other => {
            return Err(format!(
                "unknown remote-access subcommand: {other} (enable|disable|status)"
            ))
        }
    }
    if sub != "status" {
        super::remote_access::save(&data, &cfg)?;
    }
    let state = if cfg.enabled {
        format!("enabled on port {}", cfg.port)
    } else {
        "disabled".to_string()
    };
    println!(
        "remote access {state}; mDNS announcement {}; applies when the daemon next starts",
        if cfg.announce_mdns { "on" } else { "off" }
    );
    Ok(())
}

/// `host admin pair-mint`: mint a one-time QR pairing challenge for the
/// running daemon (the wizard carries it to the Client it sets up).
fn cmd_pair_mint() -> Result<(), String> {
    let token = PairingStore::with_default_dir().mint_qr_challenge();
    println!("{token}");
    Ok(())
}

/// `host admin stop`: stop the registered daemon (TERM, then KILL after a
/// grace period). Sessions it owned end; Clients reconnect when it is
/// started again.
fn cmd_stop() -> Result<(), String> {
    if super::daemon::stop_local_daemon() {
        println!("daemon stopped");
        Ok(())
    } else {
        Err("daemon is still running after the stop grace period".into())
    }
}

fn cmd_status() -> Result<(), String> {
    let id = load_host_identity()?;
    let store = PairingStore::with_default_dir();
    let clients = store.list();
    println!(
        "mygitui host daemon {}",
        crate::host::daemon::DAEMON_VERSION
    );
    println!(
        "protocol: MGP/{}.{}",
        crate::mgp::PROTOCOL_MAJOR,
        crate::mgp::PROTOCOL_MINOR
    );
    if let Some(rec) = id.host_record() {
        println!("hostId: {}", rec.host_id);
        println!("displayName: {}", rec.display_name);
    }
    println!("fingerprint: {}", id.fingerprint());
    println!("dataDir: {}", super::host_data_dir().display());
    println!("autostart: {:?}", autostart::status());
    println!("pairedClients: {}", clients.len());
    for c in &clients {
        let grant = match &c.grant {
            Some(g) => format!(
                "{}{}",
                g.level.as_str(),
                if g.is_restricted_to_repos() {
                    " (repo-restricted)"
                } else {
                    ""
                }
            ),
            None if c.mode == "local" => "full (local)".to_string(),
            None => "SUSPENDED (no grant — assign via `host admin grant`)".to_string(),
        };
        println!(
            "  {} ({}) mode={} grant={} pairedAt={}",
            c.client_id, c.name, c.mode, grant, c.paired_at
        );
    }
    let sessions = super::sessions::SessionManager::with_default_dir();
    let live = sessions.list_sessions();
    println!("recordedSessions: {}", live.len());
    Ok(())
}

fn cmd_pair_code() -> Result<(), String> {
    let store = PairingStore::with_default_dir();
    match store.pending_display() {
        Some((name, code)) => {
            println!("Pairing code for {name}: {code}");
            println!("Enter it in the Client within 300 seconds.");
            Ok(())
        }
        None => Err("no pairing in progress — start pairing from the Client (pair.begin) first; the code is minted per ClientId (spec 07.3)".into()),
    }
}

fn export_logs(dest: &Path) -> Result<(), String> {
    let data = super::host_data_dir();
    let mut out = String::new();
    out.push_str(&format!(
        "mygitui host diagnostics {}\n",
        crate::mgp::utc_now_iso()
    ));
    if let Ok(id) = load_host_identity() {
        out.push_str(&format!(
            "hostId: {}\nfingerprint: {}\n",
            id.host_id(),
            id.fingerprint()
        ));
    }
    let log = data.join("logs/mygitui.log");
    if let Ok(text) = std::fs::read_to_string(&log) {
        // Tail 1000 lines: diagnostics bundles stay bounded (contracts).
        let tail: Vec<&str> = text.lines().rev().take(1000).collect();
        out.push_str("\n--- daemon log (tail) ---\n");
        for line in tail.iter().rev() {
            out.push_str(line);
            out.push('\n');
        }
    }
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    std::fs::write(dest, out).map_err(|e| format!("write {}: {e}", dest.display()))
}
