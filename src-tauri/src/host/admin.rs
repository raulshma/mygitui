//! `mygitui host admin …` CLI (spec 05.7): status, fingerprint, pair-code,
//! autostart enable|disable|status, relay set, export-logs.

use std::path::Path;

use super::autostart;
use super::identity::load_host_identity;
use super::pairing::PairingStore;

pub async fn admin_main(args: &[String]) -> Result<(), String> {
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("status");
    match cmd {
        "status" => cmd_status(),
        "fingerprint" => {
            let id = load_host_identity()?;
            println!("{}", id.fingerprint());
            Ok(())
        }
        "pair-code" => cmd_pair_code(),
        "autostart" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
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
            println!("Usage: mygitui host admin <status|fingerprint|pair-code|grant <clientId> <viewer|developer|full>|revoke <clientId>|autostart <enable|disable|status>|relay set <url>|export-logs [path]>");
            Ok(())
        }
        other => Err(format!("unknown admin command: {other}")),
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
