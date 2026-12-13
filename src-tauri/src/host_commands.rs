//! Tauri commands for the Hosts surface (spec 01.4): paired-Host records,
//! Local Host supervisor, pairing over direct TCP, Session listing/opening
//! on remote Hosts. The desktop frontend talks to these; repo ops against
//! an opened remote Session continue through the daemon MGP dispatch
//! (`protocol_request` below is the generic escape hatch).

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::host::client::{
    connect_host, connect_tcp_ws_pinned, load_hosts, save_hosts, upsert_host, ClientIdentity,
    Endpoint, PairedHost, ProtocolConnection, TransportKind,
};
use crate::host::daemon::{ensure_local_daemon, DEFAULT_TCP_PORT};
use crate::host::identity::load_host_identity;
use ts_rs::TS;

#[derive(Default)]
pub struct HostConnections {
    pub map: Mutex<HashMap<String, Arc<ProtocolConnection>>>,
    pub identity: Mutex<Option<Arc<ClientIdentity>>>,
    /// Hosts whose Session-event bridge task is already running.
    pub bridged: Mutex<std::collections::HashSet<String>>,
    /// Local-Host proxy: daemon RepoId -> SessionId (set on repo_open).
    pub repo_sessions: Mutex<HashMap<String, String>>,
    /// Highest event seq seen per Session (event bridge), for RESUME
    /// after a reconnect (spec 03.4).
    pub session_seqs: std::sync::Arc<Mutex<HashMap<String, u64>>>,
    /// Sessions known per Host (opened through the proxy / protocol
    /// requests): reattached + resumed on a fresh connection.
    pub host_sessions: std::sync::Arc<Mutex<HashMap<String, std::collections::HashSet<String>>>>,
}

fn identity(state: &HostConnections) -> Result<Arc<ClientIdentity>, String> {
    let mut guard = state.identity.lock();
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }
    let id = ClientIdentity::load_or_create()?;
    let arc = Arc::new(id);
    *guard = Some(arc.clone());
    Ok(arc)
}

fn local_host_stub() -> Result<PairedHost, String> {
    let id = load_host_identity()?;
    Ok(PairedHost {
        host_id: id.host_id(),
        display_name: id
            .host_record()
            .map(|r| r.display_name.clone())
            .unwrap_or_default(),
        fingerprint: id.fingerprint(),
        endpoints: vec![Endpoint {
            transport: TransportKind::Local,
            address: None,
            port: None,
            socket_path: Some(
                crate::host::daemon::local_socket_path()
                    .display()
                    .to_string(),
            ),
            ssh_host: None,
            ssh_user: None,
            broker_path: None,
            ssh_alias: None,
        }],
        host_pubkey_b64: id.public_key_b64(),
        tls_spki_pin: None,
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    })
}

fn app_emitter<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Arc<dyn Fn(String, Value) + Send + Sync> {
    use tauri::Emitter;
    let app = app.clone();
    Arc::new(move |name, payload| {
        let _ = app.emit(&name, payload);
    })
}

async fn connection_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &State<'_, HostConnections>,
    host_id: &str,
) -> Result<Arc<ProtocolConnection>, String> {
    connection_for_with_emitter(state, host_id, app_emitter(app)).await
}

async fn connection_for_with_emitter(
    state: &HostConnections,
    host_id: &str,
    emitter: Arc<dyn Fn(String, Value) + Send + Sync>,
) -> Result<Arc<ProtocolConnection>, String> {
    if let Some(conn) = state.map.lock().get(host_id) {
        return Ok(conn.clone());
    }
    let identity = identity(state)?;
    let hosts = load_hosts();
    let local = local_host_stub().ok();
    let host = hosts
        .iter()
        .find(|h| h.host_id == host_id)
        .cloned()
        .or_else(|| local.filter(|l| l.host_id == host_id))
        .ok_or_else(|| format!("unknown host: {host_id}"))?;
    let conn = if host
        .endpoints
        .iter()
        .any(|e| e.transport == TransportKind::Local)
    {
        crate::host::client::connect_local(&identity, host).await?
    } else {
        connect_host(&identity, &host).await?
    };
    let arc = Arc::new(conn);
    state.map.lock().insert(host_id.to_string(), arc.clone());
    start_event_bridge(state, host_id, &arc, emitter);
    // Mid-Session transport switch (spec 01.4): a fresh connection
    // reattaches known Sessions and RESUMEs each from its last seen seq.
    let known: Vec<String> = state
        .host_sessions
        .lock()
        .get(host_id)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();
    if !known.is_empty() {
        let arc2 = arc.clone();
        let seqs = state.session_seqs.clone();
        tauri::async_runtime::spawn(async move {
            for sid in known {
                let _ = arc2
                    .request(
                        "session.attach",
                        Some(&sid),
                        serde_json::json!({"sessionId": sid}),
                    )
                    .await;
                let after = seqs.lock().get(&sid).copied().unwrap_or(0);
                if after > 0 {
                    let _ = arc2.resume(&sid, after).await;
                }
            }
        });
    }
    Ok(arc)
}

/// Drop a cached connection after a transport failure so the next call
/// redials (possibly over another endpoint — spec 01.4 switching).
fn evict_connection(state: &HostConnections, host_id: &str) {
    state.map.lock().remove(host_id);
    state.bridged.lock().remove(host_id);
}

fn is_transport_failure(error: &str) -> bool {
    error.starts_with("connection closed") || error.starts_with("connection dropped")
}

/// Single mint site for the transport-failure sentinel the frontend
/// classifies on (`isMgpTransportError` in client.ts): a `mgp-transport:`
/// prefixed error means "daemon unreachable — fall back", anything else
/// is an op error the daemon answered.
fn transport_error(e: impl std::fmt::Display) -> String {
    format!("mgp-transport: {e}")
}

fn note_host_session(state: &HostConnections, host_id: &str, session_id: &str) {
    state
        .host_sessions
        .lock()
        .entry(host_id.to_string())
        .or_default()
        .insert(session_id.to_string());
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostStatusInfo {
    pub host_id: String,
    pub display_name: String,
    pub fingerprint: String,
    pub local: bool,
    pub autostart: String,
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hosts_list(state: State<'_, HostConnections>) -> Result<Value, String> {
    let _ = identity(&state)?;
    let mut hosts = load_hosts();
    if let Ok(local) = local_host_stub() {
        if !hosts.iter().any(|h| h.host_id == local.host_id) {
            hosts.insert(0, local);
        }
    }
    Ok(json!({"hosts": hosts}))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn host_local_status() -> Result<HostStatusInfo, String> {
    let id = load_host_identity()?;
    Ok(HostStatusInfo {
        host_id: id.host_id(),
        display_name: id
            .host_record()
            .map(|r| r.display_name.clone())
            .unwrap_or_default(),
        fingerprint: id.fingerprint(),
        local: true,
        autostart: format!("{:?}", crate::host::autostart::status()),
    })
}

/// Local Host supervisor (spec 05.4.3): register autostart + ensure the
/// daemon runs; attach-if-running, never duplicate.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_ensure_local(auto_register: bool) -> Result<Value, String> {
    let autostart_msg = if auto_register {
        crate::host::autostart::enable().unwrap_or_else(|e| format!("autostart: {e}"))
    } else {
        "autostart registration declined; daemon is app-lifetime scoped".to_string()
    };
    let socket = ensure_local_daemon().await?;
    let local = local_host_stub()?;
    Ok(json!({
        "socket_path": socket.display().to_string(),
        "host": local,
        "autostart": autostart_msg,
    }))
}

/// Begin pairing over direct TCP (spec 02.5.1): first-contact cert pin is
/// captured and returned for out-of-band fingerprint comparison.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_pair_begin_tcp(
    state: State<'_, HostConnections>,
    address: String,
    port: Option<u16>,
) -> Result<Value, String> {
    let identity = identity(&state)?;
    let stub = PairedHost {
        host_id: String::new(),
        display_name: address.clone(),
        fingerprint: String::new(),
        endpoints: vec![],
        host_pubkey_b64: String::new(),
        tls_spki_pin: None,
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    };
    let (conn, pin) = connect_tcp_ws_pinned(
        &identity,
        stub,
        &address,
        port.unwrap_or(DEFAULT_TCP_PORT),
        None,
        "pairing",
    )
    .await?;
    let ack = &conn.hello_ack;
    let started = conn
        .request(
            "pair.begin",
            None,
            json!({
                "clientId": identity.client_id,
                "clientName": identity.name(),
                "pubkeyEd25519": identity.public_key_b64(),
                "transport": "tcp",
            }),
        )
        .await?;
    // Keep the connection out of the pool (pairing-mode); confirm reuses
    // the pending slot over a fresh paired-mode connection below.
    Ok(json!({
        "started": started,
        "host_id": ack.host_id,
        "fingerprint": ack.fingerprint,
        "display_name": ack.display_name,
        "tls_pin": pin,
    }))
}

/// Confirm pairing (user typed the Host-displayed code). On success the
/// Host record (incl. TLS pin) is persisted Client-side (spec 07.2.3).
#[tauri::command(rename_all = "snake_case")]
pub async fn host_pair_confirm_tcp(
    state: State<'_, HostConnections>,
    address: String,
    port: Option<u16>,
    code: String,
    expected_fingerprint: String,
    tls_pin: Option<String>,
) -> Result<Value, String> {
    let identity = identity(&state)?;
    let port = port.unwrap_or(DEFAULT_TCP_PORT);
    let stub = PairedHost {
        host_id: String::new(),
        display_name: address.clone(),
        fingerprint: expected_fingerprint.clone(),
        endpoints: vec![],
        host_pubkey_b64: String::new(),
        tls_spki_pin: tls_pin.clone(),
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    };
    let (conn, pin) =
        connect_tcp_ws_pinned(&identity, stub, &address, port, tls_pin, "pairing").await?;
    let result = conn
        .request("pair.confirm", None, json!({"code": code}))
        .await?;
    let ack = &conn.hello_ack;
    if ack.fingerprint != expected_fingerprint {
        return Err(format!(
            "fingerprint mismatch: expected {expected_fingerprint}, host presented {}",
            ack.fingerprint
        ));
    }
    let host = PairedHost {
        host_id: ack.host_id.clone(),
        display_name: ack.display_name.clone(),
        fingerprint: ack.fingerprint.clone(),
        endpoints: vec![Endpoint {
            transport: TransportKind::Tcp,
            address: Some(address),
            port: Some(port),
            socket_path: None,
            ssh_host: None,
            ssh_user: None,
            broker_path: None,
            ssh_alias: None,
        }],
        host_pubkey_b64: result["pubkeyB64"].as_str().unwrap_or("").to_string(),
        tls_spki_pin: pin.or_else(|| result["tlsPin"].as_str().map(str::to_string)),
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    };
    upsert_host(host.clone());
    state.map.lock().remove(&host.host_id);
    Ok(json!({"paired": true, "host": host}))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn host_sessions(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    host_id: String,
) -> Result<Value, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    let sessions = conn
        .request("host.listSessions", None, json!({"includeDetached": true}))
        .await?;
    let checkouts = conn.request("host.listCheckouts", None, json!({})).await?;
    // The daemon answers `{sessions: [...]}` / `{checkouts: [...]}`;
    // the TS contract (`HostSessionsResult`) carries the bare arrays.
    let sessions = sessions.get("sessions").cloned().unwrap_or(sessions);
    let checkouts = checkouts.get("checkouts").cloned().unwrap_or(checkouts);
    Ok(json!({"sessions": sessions, "checkouts": checkouts, "host_id": host_id}))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn host_open_session(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    host_id: String,
    path: String,
) -> Result<Value, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    conn.request("session.open", None, json!({"path": path}))
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn host_close_session(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    host_id: String,
    session_id: String,
    force: bool,
) -> Result<Value, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    conn.request(
        "session.close",
        Some(&session_id),
        json!({"sessionId": session_id, "force": force}),
    )
    .await
}

/// Generic MGP op escape hatch for the Hosts surface (editor locks,
/// approvals, presence, core repo ops against remote Sessions).
#[tauri::command(rename_all = "snake_case")]
pub async fn protocol_request(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    host_id: String,
    op: String,
    session_id: Option<String>,
    params: Value,
) -> Result<Value, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    if let Some(sid) = &session_id {
        note_host_session(&state, &host_id, sid);
    }
    match conn.request(&op, session_id.as_deref(), params).await {
        Ok(v) => Ok(v),
        Err(e) => {
            if is_transport_failure(&e) {
                evict_connection(&state, &host_id);
            }
            Err(e)
        }
    }
}

fn local_git_config_get(key: &str) -> Option<String> {
    let mut cmd = crate::process::command("git");
    cmd.args(["config", "--get", key]);
    crate::cli::apply_sanitized_env(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

fn shell_quote(value: &str) -> String {
    if cfg!(windows) {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// The Client machine's configured mergetool command template
/// (`mergetool.<tool>.cmd`, else `.path` + file args), resolved from
/// local git config — the desktop counterpart of ADR 0006 staging.
fn local_mergetool_template() -> Result<String, String> {
    let tool = local_git_config_get("merge.guitool")
        .or_else(|| local_git_config_get("merge.tool"))
        .ok_or_else(|| {
            "no local mergetool configured (merge.tool / merge.guitool unset)".to_string()
        })?;
    if let Some(cmd) = local_git_config_get(&format!("mergetool.{tool}.cmd")) {
        return Ok(cmd);
    }
    if let Some(p) = local_git_config_get(&format!("mergetool.{tool}.path")) {
        return Ok(format!("{} %base %ours %theirs %result", shell_quote(&p)));
    }
    Err(format!(
        "local mergetool '{tool}' has no mergetool.{tool}.cmd/.path configured"
    ))
}

fn file_hash(path: &std::path::Path) -> String {
    use sha2::Digest;
    match std::fs::read(path) {
        Ok(bytes) => {
            let digest = sha2::Sha256::digest(&bytes);
            crate::host::identity::hex(&digest)
        }
        Err(_) => String::new(),
    }
}

async fn forward_buffer_op(
    app: &tauri::AppHandle,
    host_id: &str,
    session_id: &str,
    op: &str,
    params: Value,
) -> Result<Value, String> {
    let state = app.state::<HostConnections>();
    let conn = connection_for_with_emitter(state.inner(), host_id, app_emitter(app)).await?;
    conn.request(op, Some(session_id), params).await
}

/// Desktop Client side of ADR 0006 mergetool streaming: writes the
/// staged base/ours/theirs/result copies to a Client temp dir, launches
/// the locally configured mergetool on them, streams result edits back
/// as version-guarded buffer writes, and on tool exit saves + releases
/// the Host buffer (daemon writes the worktree file under its guard).
#[tauri::command(rename_all = "snake_case")]
pub async fn mgp_editor_open_staged(
    app: tauri::AppHandle,
    _state: State<'_, HostConnections>,
    host_id: String,
    session_id: String,
    buffer_id: String,
    path: String,
    files: Value,
) -> Result<(), String> {
    use tauri::Emitter;
    let template = local_mergetool_template()?;
    let dir = std::env::temp_dir()
        .join("mygitui-mergetool")
        .join(&buffer_id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut paths: HashMap<String, std::path::PathBuf> = HashMap::new();
    for role in ["base", "ours", "theirs", "result"] {
        let name = files[role]["name"].as_str().unwrap_or(role);
        let safe = std::path::Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(role)
            .to_string();
        let bytes = files[role]["contentB64"]
            .as_str()
            .and_then(|s| crate::host::identity::unb64(s).ok())
            .unwrap_or_default();
        let file_path = dir.join(&safe);
        std::fs::write(&file_path, &bytes).map_err(|e| e.to_string())?;
        paths.insert(role.to_string(), file_path);
    }
    let mut cmdline = template.clone();
    for (token, role) in [
        ("%base", "base"),
        ("%ours", "ours"),
        ("%theirs", "theirs"),
        ("%result", "result"),
        ("$BASE", "base"),
        ("$LOCAL", "ours"),
        ("$REMOTE", "theirs"),
        ("$MERGED", "result"),
    ] {
        let quoted = shell_quote(&paths[role].to_string_lossy());
        cmdline = cmdline.replace(token, &quoted);
    }
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut cmd = crate::process::command(shell);
    cmd.arg(flag).arg(&cmdline);
    crate::cli::apply_sanitized_env(&mut cmd);
    crate::shell_env::apply_resolved(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn local mergetool: {e}"))?;
    let result_path = paths["result"].clone();
    let app2 = app.clone();
    let dir2 = dir.clone();
    tauri::async_runtime::spawn(async move {
        let mut last = file_hash(&result_path);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(_) => break,
            }
            let now = file_hash(&result_path);
            if now != last {
                last = now;
                if let Ok(bytes) = std::fs::read(&result_path) {
                    let _ = forward_buffer_op(
                        &app2,
                        &host_id,
                        &session_id,
                        "editor.writeBuffer",
                        json!({
                            "sessionId": session_id,
                            "bufferId": buffer_id,
                            "path": path,
                            "contentB64": crate::host::identity::b64(&bytes),
                        }),
                    )
                    .await;
                }
            }
        }
        let mut save_err: Option<String> = None;
        if let Ok(bytes) = std::fs::read(&result_path) {
            save_err = forward_buffer_op(
                &app2,
                &host_id,
                &session_id,
                "editor.writeBuffer",
                json!({
                    "sessionId": session_id,
                    "bufferId": buffer_id,
                    "path": path,
                    "contentB64": crate::host::identity::b64(&bytes),
                }),
            )
            .await
            .err();
            if save_err.is_none() {
                save_err = forward_buffer_op(
                    &app2,
                    &host_id,
                    &session_id,
                    "editor.saveBuffer",
                    json!({"sessionId": session_id, "path": path}),
                )
                .await
                .err();
            }
        }
        let _ = forward_buffer_op(
            &app2,
            &host_id,
            &session_id,
            "editor.releaseLock",
            json!({"sessionId": session_id, "bufferId": buffer_id}),
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir2);
        let ok = save_err.is_none();
        let _ = app2.emit(
            "mgp-editor-done",
            json!({"bufferId": buffer_id, "ok": ok, "error": save_err}),
        );
    });
    Ok(())
}

async fn device_session(
    app: &tauri::AppHandle,
    state: &State<'_, HostConnections>,
    registry: &State<'_, crate::remote::transport::DeviceRegistry>,
    device_id: &str,
) -> Result<Arc<crate::remote::transport::DeviceSession>, String> {
    let _ = state;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?;
    let profile = crate::remote::profiles::DeviceStore::under_dir(&dir)
        .get(device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let host_key_store = crate::remote::commands::host_key_store(app);
    registry
        .session_for(&profile, &host_key_store)
        .await
        .map_err(|e| format!("connect device: {e}"))
}

/// Assisted-install probe (spec 05.4.1 steps 1–3): OS/arch + the local
/// binary's SHA-256 for user confirmation before anything is pushed.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_assisted_probe(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    registry: State<'_, crate::remote::transport::DeviceRegistry>,
    device_id: String,
) -> Result<crate::host::assist::ProbeResult, String> {
    let session = device_session(&app, &state, &registry, &device_id).await?;
    crate::host::assist::probe(&session).await
}

/// Assisted install (spec 05.4.1 steps 4–5): push + verify + autostart +
/// start daemon over the Device's existing SSH session.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_assisted_install(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    registry: State<'_, crate::remote::transport::DeviceRegistry>,
    device_id: String,
    expected_sha256: String,
) -> Result<crate::host::assist::InstallResult, String> {
    let session = device_session(&app, &state, &registry, &device_id).await?;
    crate::host::assist::install(&session, &expected_sha256).await
}

/// Map a daemon Session event to the Tauri event the frontend already
/// listens on (spec 01.4 event fan-out). Unmapped kinds return None.
pub fn map_daemon_event(event: &crate::mgp::Event) -> Option<(String, Value)> {
    match event.kind.as_str() {
        "git.changed" => Some(("repo-changed".into(), event.data.clone())),
        "repo.watch_state" => Some(("repo-watch-state".into(), event.data.clone())),
        "terminal.output" => {
            let session_id = event.data["terminalId"].as_str().unwrap_or("");
            let bytes = event.data["chunkB64"]
                .as_str()
                .and_then(|s| crate::host::identity::unb64(s).ok())
                .unwrap_or_default();
            Some((
                "pty-output".into(),
                json!({
                    "session_id": session_id,
                    "data": String::from_utf8_lossy(&bytes),
                }),
            ))
        }
        "terminal.exit" => {
            let session_id = event.data["terminalId"].as_str().unwrap_or("");
            let code = event.data["exitCode"].as_i64().unwrap_or(1);
            Some((
                "pty-exit".into(),
                json!({"session_id": session_id, "code": code}),
            ))
        }
        "action.output" => Some(("action-output".into(), event.data.clone())),
        "op.progress" => Some(("op-progress".into(), event.data.clone())),
        // Clone-on-target progress (ADR 0009 Phase 3): payload already
        // matches the `clone-progress` CloneProgress shape.
        "clone.progress" => Some(("clone-progress".into(), event.data.clone())),
        "editor.externalOpen" => Some(("mgp-editor-external-open".into(), event.data.clone())),
        "approval.raised" => Some(("ai-approval-raised".into(), event.data.clone())),
        "approval.resolved" => Some(("ai-approval-resolved".into(), event.data.clone())),
        "error.raised" => Some(("mgp-error".into(), event.data.clone())),
        _ => None,
    }
}

/// Spawn (once per Host) the bridge from daemon Session events to Tauri
/// events, preserving the frontend's existing subscription names.
fn start_event_bridge(
    state: &HostConnections,
    host_id: &str,
    conn: &Arc<ProtocolConnection>,
    emitter: Arc<dyn Fn(String, Value) + Send + Sync>,
) {
    if !state.bridged.lock().insert(host_id.to_string()) {
        return;
    }
    let Some(mut rx) = conn.take_events() else {
        return;
    };
    let seqs = state.session_seqs.clone();
    let host_id_owned = host_id.to_string();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = rx.recv().await {
            if let Some(sid) = &event.session_id {
                let mut guard = seqs.lock();
                let entry = guard.entry(sid.clone()).or_insert(0);
                if event.seq > *entry {
                    *entry = event.seq;
                }
            }
            if let Some((name, mut payload)) = map_daemon_event(&event) {
                if name == "mgp-editor-external-open" {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("hostId".into(), json!(host_id_owned));
                        obj.insert("sessionId".into(), json!(event.session_id));
                    }
                }
                emitter(name, payload);
            }
        }
    });
}

/// Local-Host proxy (spec 01.1 desktop shim): forwards one frontend
/// command to the Local Host daemon over MGP. `repo_open` additionally
/// opens+attaches the daemon Session so watcher/terminal events stream
/// back through the bridge; the mapping repo_id -> session_id lets later
/// ops carry their session for event routing.
#[tauri::command(rename_all = "snake_case")]
pub async fn mgp_local_request<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, HostConnections>,
    op: String,
    params: Value,
    session_id: Option<String>,
) -> Result<Value, String> {
    local_proxy_core(&state, op, params, session_id, app_emitter(&app)).await
}

/// Runtime-agnostic core of [`mgp_local_request`] (the command wrapper
/// only adapts Tauri State/AppHandle): forwards one frontend command to
/// the Local Host daemon, maintaining the repo_id -> session_id mapping
/// so Session events route back through the bridge emitter.
pub async fn local_proxy_core(
    state: &HostConnections,
    op: String,
    params: Value,
    session_id: Option<String>,
    emitter: Arc<dyn Fn(String, Value) + Send + Sync>,
) -> Result<Value, String> {
    let local = local_host_stub()?;
    let conn = connection_for_with_emitter(state, &local.host_id, emitter)
        .await
        .map_err(transport_error)?;
    if op == "repo_open" {
        let info = conn.request(&op, None, params.clone()).await.map_err(|e| {
            if is_transport_failure(&e) {
                evict_connection(state, &local.host_id);
                transport_error(e)
            } else {
                e
            }
        })?;
        if let (Some(path), Some(repo_id)) = (
            params["path"].as_str(),
            info["repo_id"].as_str().map(str::to_string),
        ) {
            if let Ok(sess) = conn
                .request("session.open", None, json!({"path": path}))
                .await
            {
                if let Some(sid) = sess["sessionId"].as_str() {
                    state.repo_sessions.lock().insert(repo_id, sid.to_string());
                    note_host_session(state, &local.host_id, sid);
                }
            }
        }
        return Ok(info);
    }
    if op == "repo_close" {
        let detach_sid = params["repo_id"]
            .as_str()
            .and_then(|rid| state.repo_sessions.lock().remove(rid));
        if let Some(sid) = detach_sid {
            let _ = conn
                .request("session.detach", Some(&sid), json!({"sessionId": sid}))
                .await;
        }
    }
    let sid = session_id.or_else(|| {
        params["repo_id"]
            .as_str()
            .and_then(|rid| state.repo_sessions.lock().get(rid).cloned())
    });
    if let Some(sid) = &sid {
        note_host_session(state, &local.host_id, sid);
    }
    conn.request(&op, sid.as_deref(), params)
        .await
        .map_err(|e| {
            if is_transport_failure(&e) {
                evict_connection(state, &local.host_id);
                transport_error(e)
            } else {
                e
            }
        })
}

/// Persisted paired hosts (used by settings export, spec 06.5 — public
/// keys/endpoints only; sanitization happens in migration.rs).
#[tauri::command(rename_all = "snake_case")]
pub fn hosts_export_public() -> Result<Value, String> {
    Ok(json!({"hosts": load_hosts()}))
}

#[tauri::command(rename_all = "snake_case")]
pub fn hosts_import_public(hosts: Value) -> Result<Value, String> {
    let list: Vec<PairedHost> = serde_json::from_value(hosts).map_err(|e| e.to_string())?;
    let mut existing = load_hosts();
    for h in list {
        existing.retain(|e| e.host_id != h.host_id);
        existing.push(h);
    }
    save_hosts(&existing)?;
    Ok(json!({"imported": existing.len()}))
}

#[cfg(test)]
mod bridge_tests {
    use super::*;

    fn ev(kind: &str, data: Value) -> crate::mgp::Event {
        crate::mgp::Event {
            seq: 1,
            ts: crate::mgp::utc_now_iso(),
            kind: kind.into(),
            session_id: Some("session_1".into()),
            data,
        }
    }

    #[test]
    fn git_changed_maps_verbatim() {
        let (name, payload) = map_daemon_event(&ev(
            "git.changed",
            json!({"repo_id": "r1", "paths": ["a.rs"], "head_moved": true, "full": false}),
        ))
        .unwrap();
        assert_eq!(name, "repo-changed");
        assert_eq!(payload["repo_id"], "r1");
        assert_eq!(payload["head_moved"], true);
    }

    #[test]
    fn terminal_output_decodes_lossy() {
        let (name, payload) = map_daemon_event(&ev(
            "terminal.output",
            json!({"terminalId": "pty-1", "chunkB64": crate::host::identity::b64(b"hello \xff")}),
        ))
        .unwrap();
        assert_eq!(name, "pty-output");
        assert_eq!(payload["session_id"], "pty-1");
        assert!(payload["data"].as_str().unwrap().starts_with("hello "));
    }

    #[test]
    fn terminal_exit_shape() {
        let (name, payload) = map_daemon_event(&ev(
            "terminal.exit",
            json!({"terminalId": "pty-9", "exitCode": 3}),
        ))
        .unwrap();
        assert_eq!(name, "pty-exit");
        assert_eq!(payload, json!({"session_id": "pty-9", "code": 3}));
    }

    #[test]
    fn unmapped_kinds_drop() {
        assert!(map_daemon_event(&ev("presence.changed", json!({}))).is_none());
        assert!(map_daemon_event(&ev("buffer.updated", json!({}))).is_none());
    }
}

// Unix-only: drives the real daemon over the local Unix socket (the
// harness probes the socket file directly); Windows uses the named-pipe
// client for the same path but this harness is not ported.
#[cfg(all(test, unix))]
mod proxy_e2e_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Command-level E2E (spec 08 WP1 exit, desktop shim): boots the real
    /// Host daemon, then drives the exact core behind the
    /// `mgp_local_request` Tauri command — repo_open (auto session.open),
    /// create/write/stage/commit/status through the daemon, and a bridged
    /// `repo-changed` Tauri event after an external file change.
    #[tokio::test]
    async fn local_proxy_open_commit_and_bridged_event() {
        // Short component: the daemon socket path (<base>/run/mygitui/host.sock)
        // must stay under the ~104-char sun_path limit on macOS, whose
        // temp_dir is a long /var/folders/... prefix.
        let base = std::env::temp_dir().join(format!(
            "mg-proxy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                % 1_000_000_000
        ));
        let host_dir = base.join("host");
        let run_dir = base.join("run");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        std::env::set_var("MYGITUI_HOST_DATA", &host_dir);
        std::env::set_var("MYGITUI_CLIENT_DATA", base.join("client"));
        std::env::set_var("XDG_RUNTIME_DIR", &run_dir);
        std::env::set_var("MYGITUI_HOST_TCP_PORT", "0");
        std::env::set_var("MYGITUI_HOST_NO_MDNS", "1");

        // Boot the real daemon (same entrypoint as `mygitui host daemon`).
        tokio::spawn(async move {
            let _ = crate::host::daemon::daemon_main(&[]).await;
        });
        let sock = crate::host::daemon::local_socket_path();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            #[cfg(unix)]
            {
                if tokio::net::UnixStream::connect(&sock).await.is_ok() {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "daemon socket never came up");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let repo_dir = base.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        {
            let repo = git2::Repository::init(&repo_dir).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "E2E").unwrap();
            cfg.set_str("user.email", "e2e@example.com").unwrap();
        }

        let state = HostConnections::default();
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = events.clone();
        let emitter: Arc<dyn Fn(String, Value) + Send + Sync> =
            Arc::new(move |name, payload| recorded.lock().push((name, payload)));

        let info = local_proxy_core(
            &state,
            "repo_open".into(),
            json!({"path": repo_dir.to_string_lossy()}),
            None,
            emitter.clone(),
        )
        .await
        .expect("repo_open via proxy");
        let repo_id = info["repo_id"].as_str().expect("repo_id").to_string();

        for (op, params) in [
            (
                "repo_create_entry",
                json!({"repo_id": repo_id, "path": "a.txt", "kind": "file"}),
            ),
            (
                "repo_write_file",
                json!({"repo_id": repo_id, "path": "a.txt", "content_b64": crate::host::identity::b64(b"hello\n"), "expected_mtime_ms": null}),
            ),
            ("stage_all", json!({"repo_id": repo_id, "unstage": false})),
        ] {
            let r = local_proxy_core(&state, op.into(), params, None, emitter.clone())
                .await
                .unwrap_or_else(|e| panic!("{op} via proxy: {e}"));
            let _ = r;
        }
        let committed = local_proxy_core(
            &state,
            "commit".into(),
            json!({"repo_id": repo_id, "options": {"message": "init", "amend": false, "no_verify": false, "allow_empty": false}}),
            None,
            emitter.clone(),
        )
        .await
        .expect("commit via proxy");
        assert!(
            committed.as_str().is_some_and(|s| !s.is_empty()),
            "commit result (sha string): {committed}"
        );
        let status = local_proxy_core(
            &state,
            "repo_status".into(),
            json!({"repo_id": repo_id}),
            None,
            emitter.clone(),
        )
        .await
        .expect("status via proxy");
        assert!(status["entries"].is_array(), "status: {status}");

        // External change -> daemon watcher -> Session event -> bridge.
        std::fs::write(repo_dir.join("a.txt"), b"changed\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw = false;
        while Instant::now() < deadline {
            {
                let evts = events.lock();
                if evts
                    .iter()
                    .any(|(name, payload)| name == "repo-changed" && payload["repo_id"] == repo_id)
                {
                    saw = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(
            saw,
            "expected bridged repo-changed event, got: {:?}",
            events.lock()
        );

        let _ = local_proxy_core(
            &state,
            "repo_close".into(),
            json!({"repo_id": repo_id}),
            None,
            emitter.clone(),
        )
        .await;
        let _ = std::fs::remove_dir_all(&base);
    }
}

// Unix-only for the same reason as `proxy_e2e_tests` above.
#[cfg(all(test, unix))]
mod invoke_e2e_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn invoke(
        window: &tauri::WebviewWindow<tauri::test::MockRuntime>,
        cmd: &str,
        body: Value,
    ) -> Result<Value, Value> {
        let request = tauri::webview::InvokeRequest {
            cmd: cmd.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: if cfg!(any(windows, target_os = "android")) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        };
        tauri::test::get_ipc_response(window, request).map(|r| r.deserialize().unwrap())
    }

    /// Invoke-level E2E (spec 08 WP1 exit, desktop shim): boots the real
    /// Tauri command stack on the mock runtime with the Local-Host proxy
    /// core registered, spawns the real Host daemon, and drives
    /// `mgp_local_request` through actual IPC for repo_open/commit/status.
    /// Asserts the frontend `repo-changed` listener receives the bridged
    /// daemon watcher event after an external change.
    #[test]
    fn mgp_local_request_invoke_e2e() {
        // Short component for the macOS sun_path limit (see proxy_e2e_tests).
        let base = std::env::temp_dir().join(format!(
            "mg-invoke-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                % 1_000_000_000
        ));
        let host_dir = base.join("host");
        let run_dir = base.join("run");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        std::env::set_var("MYGITUI_HOST_DATA", &host_dir);
        std::env::set_var("MYGITUI_CLIENT_DATA", base.join("client"));
        std::env::set_var("XDG_RUNTIME_DIR", &run_dir);
        std::env::set_var("MYGITUI_HOST_TCP_PORT", "0");
        std::env::set_var("MYGITUI_HOST_NO_MDNS", "1");

        tauri::async_runtime::spawn(async move {
            let _ = crate::host::daemon::daemon_main(&[]).await;
        });
        let sock = crate::host::daemon::local_socket_path();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            #[cfg(unix)]
            {
                if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "daemon socket never came up");
            std::thread::sleep(Duration::from_millis(100));
        }

        let repo_dir = base.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        {
            let repo = git2::Repository::init(&repo_dir).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "E2E").unwrap();
            cfg.set_str("user.email", "e2e@example.com").unwrap();
        }

        let app = tauri::test::mock_builder()
            .manage(HostConnections::default())
            .invoke_handler(tauri::generate_handler![
                mgp_local_request,
                host_ensure_local
            ])
            .build(tauri::generate_context!("tauri.conf.json", test = true))
            .expect("mock app builds");
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("mock window builds");

        // Frontend-style event listener (the same subscription the GUI
        // uses for repo-changed).
        use tauri::Listener;
        let heard: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let heard2 = heard.clone();
        app.listen("repo-changed", move |event| {
            if let Ok(v) = serde_json::from_str::<Value>(event.payload()) {
                heard2.lock().push(v);
            }
        });

        // Regression guard (Windows user report): the frontend sends
        // snake_case args (`auto_register`, `session_id`)
        // like every other command in the app, so these commands must
        // declare `rename_all = "snake_case"` — with Tauri's camelCase
        // default they failed `missing required key autoRegister`
        // before ever reaching the daemon. `auto_register: false`
        // keeps the test off the real autostart registry.
        let ensured = invoke(
            &window,
            "host_ensure_local",
            json!({"auto_register": false}),
        )
        .expect("host_ensure_local invoke (snake_case auto_register)");
        assert!(
            ensured["host"]["host_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "host_ensure_local host_id: {ensured}"
        );
        assert!(
            ensured["socket_path"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "host_ensure_local socket_path: {ensured}"
        );

        let info = invoke(
            &window,
            "mgp_local_request",
            json!({"op": "repo_open", "params": {"path": repo_dir.to_string_lossy()}, "session_id": null}),
        )
        .expect("repo_open invoke");
        let repo_id = info["repo_id"].as_str().expect("repo_id").to_string();

        for (op, params) in [
            (
                "repo_create_entry",
                json!({"repo_id": repo_id, "path": "a.txt", "kind": "file"}),
            ),
            (
                "repo_write_file",
                json!({"repo_id": repo_id, "path": "a.txt", "content_b64": crate::host::identity::b64(b"hello\n"), "expected_mtime_ms": null}),
            ),
            ("stage_all", json!({"repo_id": repo_id, "unstage": false})),
        ] {
            let r = invoke(
                &window,
                "mgp_local_request",
                json!({"op": op, "params": params, "session_id": null}),
            )
            .unwrap_or_else(|e| panic!("{op} invoke: {e}"));
            let _ = r;
        }
        let committed = invoke(
            &window,
            "mgp_local_request",
            json!({"op": "commit", "params": {"repo_id": repo_id, "options": {"message": "init", "amend": false, "no_verify": false, "allow_empty": false}}, "session_id": null}),
        )
        .expect("commit invoke");
        assert!(
            committed.as_str().is_some_and(|s| !s.is_empty()),
            "commit sha: {committed}"
        );
        let status = invoke(
            &window,
            "mgp_local_request",
            json!({"op": "repo_status", "params": {"repo_id": repo_id}, "session_id": null}),
        )
        .expect("status invoke");
        assert!(status["entries"].is_array(), "status: {status}");

        std::fs::write(repo_dir.join("a.txt"), b"changed\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw = false;
        while Instant::now() < deadline {
            if heard.lock().iter().any(|v| v["repo_id"] == repo_id) {
                saw = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(
            saw,
            "frontend repo-changed listener never fired: {:?}",
            heard.lock()
        );

        let _ = invoke(
            &window,
            "mgp_local_request",
            json!({"op": "repo_close", "params": {"repo_id": repo_id}, "session_id": null}),
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
