//! Tauri commands for the Hosts surface (spec 01.4): paired-Host records,
//! Local Host supervisor, pairing over direct TCP, Session listing/opening
//! on remote Hosts. The desktop frontend talks to these; repo ops against
//! an opened remote Session continue through the daemon MGP dispatch
//! (`protocol_request` below is the generic escape hatch).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::host::client::{
    connect_host, connect_tcp_ws_pinned, edit_hosts, load_hosts, remove_host, upsert_host,
    ClientIdentity, Endpoint, PairedHost, ProtocolConnection, StreamEvent, TransportKind,
};
use crate::host::daemon::{ensure_local_daemon, DEFAULT_TCP_PORT};
use crate::host::identity::load_host_identity;
use ts_rs::TS;

#[derive(Default)]
pub struct HostConnections {
    pub map: Mutex<HashMap<String, Arc<ProtocolConnection>>>,
    /// Serializes connection establishment so concurrent first requests
    /// (session restore opens tabs in parallel) share one handshake and one
    /// stale-daemon restart instead of racing to kill the daemon another
    /// call just spawned.
    pub connect_lock: tokio::sync::Mutex<()>,
    pub identity: Mutex<Option<Arc<ClientIdentity>>>,
    /// Hosts whose Session-event bridge task is already running.
    pub bridged: Mutex<std::collections::HashSet<String>>,
    /// Local-Host proxy: daemon RepoId -> SessionId (set on repo_open).
    pub repo_sessions: Mutex<HashMap<String, String>>,
    /// Local-Host proxy: daemon RepoId -> workdir path (set on repo_open),
    /// so a repo whose daemon died can be reopened by path (QA2-#23).
    pub repo_roots: Mutex<HashMap<String, String>>,
    /// Local-Host proxy: stale RepoId -> successor RepoId, minted when a
    /// dead daemon's repo is reopened under a fresh id. Chains resolve
    /// transitively; frontend tabs keep their original id forever. Shared
    /// with the event bridge task, which walks it backwards so events
    /// minted under the live id also reach the tabs still on a stale one
    /// (`frontend_repo_ids`).
    pub repo_aliases: Arc<Mutex<HashMap<String, String>>>,
    /// Highest event seq seen per Session (event bridge), for RESUME
    /// after a reconnect (spec 03.4).
    pub session_seqs: std::sync::Arc<Mutex<HashMap<String, u64>>>,
    /// Sessions known per Host (opened through the proxy / protocol
    /// requests): reattached + resumed on a fresh connection.
    pub host_sessions: std::sync::Arc<Mutex<HashMap<String, std::collections::HashSet<String>>>>,
    /// The app's long-lived LAN browse (`host_discovery_start`).
    pub discovery: crate::host::discovery::Discovery,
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
    let cached = state.map.lock().get(host_id).cloned();
    if let Some(conn) = cached {
        if !conn.is_closed() {
            return Ok(conn);
        }
        // Writer task gone (daemon restarted): evict + redial below
        // instead of poisoning every caller with "connection closed"
        // (QA-ALIGN-8).
        evict_connection(state, host_id);
    }
    let _connect_guard = state.connect_lock.lock().await;
    let cached = state.map.lock().get(host_id).cloned();
    if let Some(conn) = cached {
        if !conn.is_closed() {
            return Ok(conn);
        }
        evict_connection(state, host_id);
    }
    let identity = identity(state)?;
    let hosts = load_hosts();
    let local = local_host_stub().ok();
    // The Local Host's own identity always resolves to the local stub
    // (Unix socket / named pipe), even when a persisted host record
    // for the same id carries only a TCP endpoint — a profile can
    // accumulate such a record (e.g. from an earlier registration),
    // and preferring it would dial TCP and silently skip the
    // stale-daemon self-heal below, which is gated on locality.
    let is_local_host = local.as_ref().is_some_and(|l| l.host_id == host_id);
    let host = if is_local_host {
        local.clone().expect("stub present when is_local_host")
    } else {
        hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .cloned()
            .or_else(|| local.filter(|l| l.host_id == host_id))
            .ok_or_else(|| format!("unknown host: {host_id}"))?
    };
    let is_local = is_local_host
        || host
            .endpoints
            .iter()
            .any(|e| e.transport == TransportKind::Local);
    let mut conn = if is_local {
        match crate::host::client::connect_local(&identity, host.clone()).await {
            Ok(conn) => conn,
            Err(_) => {
                // Boot-time restore can arrive before the daemon finished
                // starting. Ensure it once and retry instead of letting the
                // single call fall back to the in-process engine while later
                // calls land on the daemon (which never saw those repo ids).
                ensure_local_daemon().await.ok();
                crate::host::client::connect_local(&identity, host.clone()).await?
            }
        }
    } else {
        connect_host(&identity, &host).await?
    };
    // Stale-daemon self-heal (Local Host only): a daemon left running by
    // an older build answers `capability_missing` for newer ops (e.g.
    // `host.resources`) forever, because connect-or-spawn only checks
    // liveness. On a version OR per-build mismatch in the Hello ack
    // (the build id catches same-version rebuilds, where the package
    // version alone is identical — including acks from daemons built
    // before `daemon_build` existed, which deserialize as `""`), stop
    // it via its lockfile pid and respawn from this binary, then
    // reconnect once.
    if is_local_host
        && (conn.hello_ack.daemon_version != crate::host::daemon::DAEMON_VERSION
            || conn.hello_ack.daemon_build != crate::host::daemon::DAEMON_BUILD_ID)
    {
        tracing::warn!(
            daemon_version = %conn.hello_ack.daemon_version,
            client_version = crate::host::daemon::DAEMON_VERSION,
            daemon_build = %conn.hello_ack.daemon_build,
            client_build = crate::host::daemon::DAEMON_BUILD_ID,
            "local daemon is stale; restarting it from the current binary"
        );
        if crate::host::daemon::stop_local_daemon() {
            ensure_local_daemon().await.ok();
            if let Ok(fresh) = crate::host::client::connect_local(&identity, host.clone()).await {
                conn = fresh;
            }
        }
    }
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
    // Pre-op negotiation failures (connect/Noise handshake) are
    // transport failures too: no op was sent, so evicting the cached
    // connection and letting the caller fall back can never
    // double-execute. Answered op errors stay op errors — the daemon
    // already decided them.
    error.starts_with("connection closed")
        || error.starts_with("connection dropped")
        || error.starts_with("handshake timeout")
        || error.contains("handshake did not finish")
        || error.starts_with("relay envelope missing on handshake")
}

/// A stale-daemon op refusal: the daemon answered `capability_missing`
/// ("op … is not served by this daemon build yet; the desktop Client
/// falls back to its local engine" — its own words). The op was NOT
/// executed anywhere, so for the Local Host proxy this is safe to
/// classify like a transport failure (evict + `mgp-transport:` prefix):
/// the Client falls back to the in-process engine exactly once, and
/// the next call redials — re-running the Hello-ack build check that
/// respawns a current daemon. Never use this for remote Hosts, where
/// a local fallback would run against the wrong machine's files.
fn is_stale_daemon_op_error(error: &str) -> bool {
    error.contains("capability_missing")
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

/// The persisted Host list as presented to the frontend: the Local
/// Host always leads as the local stub (socket endpoint). A persisted
/// record carrying the Local Host's own identity but only a TCP
/// endpoint (e.g. left by an earlier self-pairing) must not shadow
/// the stub — consumers key locality off the endpoint transport
/// (`localHostId` in the Overview, connection routing), and a
/// TCP-only shadow made this machine present as a remote Host.
/// Pure so the merge rule is unit-testable without the command stack.
fn hosts_with_local_stub(mut hosts: Vec<PairedHost>, local: PairedHost) -> Vec<PairedHost> {
    hosts.retain(|h| h.host_id != local.host_id);
    hosts.insert(0, local);
    hosts
}

#[tauri::command(rename_all = "snake_case")]
pub async fn hosts_list(state: State<'_, HostConnections>) -> Result<Value, String> {
    let _ = identity(&state)?;
    let mut hosts = load_hosts();
    if let Ok(local) = local_host_stub() {
        hosts = hosts_with_local_stub(hosts, local);
    }
    Ok(json!({"hosts": hosts}))
}

/// Forgets a paired Host Client-side (Milestone 6, spec Q63): removes
/// its `hosts.json` record and drops the live connection + session
/// bookkeeping so nothing reconnects implicitly. Refuses the Local
/// Host itself. The Host-side pairing record survives (owner revokes
/// it Host-side); re-pairing mints a fresh one.
#[tauri::command(rename_all = "snake_case")]
pub async fn hosts_forget(
    state: State<'_, HostConnections>,
    host_id: String,
) -> Result<Value, String> {
    let _ = identity(&state)?;
    if let Ok(local) = load_host_identity() {
        if local.host_id() == host_id {
            return Err("cannot forget the Local Host".to_string());
        }
    }
    let removed = remove_host(&host_id);
    if removed {
        state.map.lock().remove(&host_id);
        state.host_sessions.lock().remove(&host_id);
        state.bridged.lock().remove(&host_id);
    }
    Ok(json!({"removed": removed}))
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

/// Shared local-daemon connection for Remote Access administration:
/// ensures the daemon runs, then dials its local-socket endpoint
/// (mode=local) via the normal connection pool.
async fn local_daemon_conn(
    app: &tauri::AppHandle,
    state: &State<'_, HostConnections>,
) -> Result<Arc<ProtocolConnection>, String> {
    ensure_local_daemon().await?;
    let local = local_host_stub()?;
    connection_for(app, state, &local.host_id).await
}

/// Remote Access status (Milestone 2): persisted network config,
/// advertised addresses, daemon identity and paired Clients with
/// their effective Access grants — served by the Local Host daemon
/// over its local socket.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_remote_access_status(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
) -> Result<Value, String> {
    let conn = local_daemon_conn(&app, &state).await?;
    conn.request("remoteAccess.status", None, json!({})).await
}

/// Enable/disable LAN Remote Access (persisted daemon-side in
/// `remote-access.json`; listeners rebind on daemon restart).
#[tauri::command(rename_all = "snake_case")]
pub async fn host_remote_access_set_enabled(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    enabled: bool,
    port: Option<u16>,
) -> Result<Value, String> {
    let conn = local_daemon_conn(&app, &state).await?;
    let mut params = json!({ "enabled": enabled });
    if let Some(port) = port.filter(|p| *p != 0) {
        params["port"] = json!(port);
    }
    conn.request("remoteAccess.setEnabled", None, params).await
}

/// Enable/disable remote ADB control by paired Clients (Milestone
/// 5/7, spec Q47): persisted daemon-side; `host.adb*` ops refuse
/// while off even for Full grants.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_remote_access_set_adb_enabled(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    enabled: bool,
) -> Result<Value, String> {
    let conn = local_daemon_conn(&app, &state).await?;
    conn.request(
        "remoteAccess.setAdbEnabled",
        None,
        json!({ "enabled": enabled }),
    )
    .await
}

/// Held across a browse's start or stop *and* the multicast lock change
/// it implies, so the two always reach the platform in the same order
/// whatever order the calls arrive in.
static DISCOVERY_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Start the long-lived LAN browse (idempotent) and return the current
/// list. While it runs, events reach the frontend as `host-discovered`
/// (payload: the Host), `host-lost` (`{host_id}`) and
/// `host-endpoint-refreshed` (`{host_id, address, port}`) when a paired
/// Host's TCP endpoint was re-pointed at its announced address. On
/// Android the browse holds a Wi-Fi multicast lock until
/// `host_discovery_stop`.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_discovery_start(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
) -> Result<Value, String> {
    let _ordered = DISCOVERY_ORDER.lock().await;
    let snapshot = state.discovery.start(app_emitter(&app)).await?;
    if snapshot.watching {
        crate::plugins::lan::set_multicast_lock(&app, true).await;
    }
    serde_json::to_value(snapshot).map_err(|e| e.to_string())
}

/// Stop the LAN browse and clear the list (idempotent). Returns once the
/// multicast lock is released too, so nothing is left held after it.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_discovery_stop(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
) -> Result<Value, String> {
    let _ordered = DISCOVERY_ORDER.lock().await;
    let snapshot = state.discovery.stop();
    crate::plugins::lan::set_multicast_lock(&app, false).await;
    serde_json::to_value(snapshot).map_err(|e| e.to_string())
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
    match conn
        .request("session.open", None, json!({"path": path}))
        .await
    {
        Ok(v) => {
            record_opened_repo(&state, &host_id, &path, &v);
            Ok(v)
        }
        Err(e) if is_transport_failure(&e) => {
            // Stale cached connection (daemon restarted since): evict,
            // redial once and retry. `session.open` is idempotent for a
            // path (re-opening attaches to the existing Session), so a
            // retry after a lost response is safe (QA-ALIGN-8).
            evict_connection(&state, &host_id);
            let conn = connection_for(&app, &state, &host_id).await?;
            let v = conn
                .request("session.open", None, json!({"path": path}))
                .await?;
            record_opened_repo(&state, &host_id, &path, &v);
            Ok(v)
        }
        Err(e) => Err(e),
    }
}

/// Extracts `(repo_id, session_id)` from a `session.open` response
/// (`repoInfo.repo_id` + `sessionId`).
fn opened_repo_ids(resp: &Value) -> (Option<String>, Option<String>) {
    let repo_id = resp["repoInfo"]["repo_id"]
        .as_str()
        .or_else(|| resp["repo_id"].as_str())
        .map(str::to_string);
    let sid = resp["sessionId"].as_str().map(str::to_string);
    (repo_id, sid)
}

/// Records a remotely opened repo in the alias/heal maps so a later
/// daemon restart can reopen it by path (see `reopen_repo`). Remote
/// opens previously skipped this, stranding tabs on
/// "repo not open: <stale id>" after a Host restart.
fn record_opened_repo(state: &HostConnections, host_id: &str, path: &str, resp: &Value) {
    let (repo_id, sid) = opened_repo_ids(resp);
    if let Some(repo_id) = repo_id {
        state
            .repo_roots
            .lock()
            .insert(repo_id.clone(), path.to_string());
        if let Some(sid) = sid {
            state.repo_sessions.lock().insert(repo_id, sid.clone());
            note_host_session(state, host_id, &sid);
        }
    }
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
    // Daemon-restart aliasing for remote tabs (mirrors
    // `local_proxy_core`): repo ids are minted per daemon process,
    // so after a Host restart the tab's id is stale — rewrite
    // through the alias map, and heal once via reopen-by-path when
    // the daemon rejects the stale id.
    let mut params = params;
    if let Some(rid) = params["repo_id"].as_str().map(str::to_string) {
        let resolved = resolve_repo_alias(&state, &rid);
        if resolved != rid {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("repo_id".into(), json!(resolved));
            }
        }
    }
    let conn = connection_for(&app, &state, &host_id).await?;
    if let Some(sid) = &session_id {
        note_host_session(&state, &host_id, sid);
    }
    match conn
        .request(&op, session_id.as_deref(), params.clone())
        .await
    {
        Ok(v) => Ok(v),
        Err(e)
            if is_repo_not_open(&e)
                && op != "repo_close"
                && op != "repo_open"
                && op != "session.open" =>
        {
            let stale_id = params["repo_id"].as_str().map(str::to_string);
            let emitter = app_emitter(&app);
            match reopen_repo(&state, &host_id, &emitter, stale_id.as_deref()).await {
                Ok((conn2, new_id, new_sid)) => {
                    if let Some(obj) = params.as_object_mut() {
                        obj.insert("repo_id".into(), json!(new_id));
                    }
                    conn2.request(&op, new_sid.as_deref(), params).await
                }
                // Heal unavailable (unknown root / reopen failed):
                // surface the original error unchanged.
                Err(_) => Err(e),
            }
        }
        Err(e) => {
            // Transport failures redial next call; a `capability_missing`
            // (stale daemon build) also evicts so the redial re-runs the
            // version check in `connection_for` instead of pinning the
            // dead-end connection forever.
            if is_transport_failure(&e) || is_stale_daemon_op_error(&e) {
                evict_connection(&state, &host_id);
            }
            Err(e)
        }
    }
}

/// Opens a Host stream from the webview. `ai.http` (the assistant's
/// tunnel to a Host's opencode) is the caller today; the shape carries
/// any stream kind. Resolves `{stream_id}` once STREAM_OPEN is on the
/// wire; every STREAM_DATA payload then arrives on `on_event` as
/// `{"type": "data", …}` and the stream ends with exactly one
/// `{"type": "close", "reason": "eof" | "cancelled" | "error",
/// "message"?}`. Cancel with `protocol_stream_close`. A connection drop
/// mid-stream surfaces as an error close, never a silent stall.
#[tauri::command(rename_all = "snake_case")]
pub async fn protocol_stream_open(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    host_id: String,
    stream_kind: String,
    params: Value,
    on_event: tauri::ipc::Channel<Value>,
) -> Result<Value, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    match conn.open_stream(&stream_kind, params).await {
        Ok((stream_id, mut events)) => {
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    let closing = matches!(event, StreamEvent::Close { .. });
                    let message = match event {
                        StreamEvent::Data(mut payload) => {
                            match payload.as_object_mut() {
                                Some(obj) => {
                                    obj.insert("type".into(), json!("data"));
                                }
                                None => {
                                    payload = json!({"type": "data", "data": payload});
                                }
                            }
                            payload
                        }
                        StreamEvent::Close { reason, message } => {
                            json!({"type": "close", "reason": reason, "message": message})
                        }
                    };
                    if on_event.send(message).is_err() {
                        // The webview channel is gone (page reloaded, tab
                        // closed): end the stream on the Host too, or
                        // whatever it carries — an assistant request, say
                        // — runs on there with nobody watching it.
                        conn.close_stream(stream_id).await;
                        break;
                    }
                    if closing {
                        break;
                    }
                }
            });
            Ok(json!({"stream_id": stream_id}))
        }
        Err(e) => {
            if is_transport_failure(&e) {
                evict_connection(&state, &host_id);
            }
            Err(e)
        }
    }
}

/// Ends a stream opened with `protocol_stream_open` (STREAM_CLOSE; the
/// daemon sets the stream's cancel token). No-op when the connection is
/// already gone — the stream died with it.
#[tauri::command(rename_all = "snake_case")]
pub async fn protocol_stream_close(
    state: State<'_, HostConnections>,
    host_id: String,
    stream_id: u64,
) -> Result<(), String> {
    let cached = state.map.lock().get(&host_id).cloned();
    if let Some(conn) = cached {
        conn.close_stream(stream_id).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inter-host file relay (host.fileRelay.v1): Client-orchestrated
// cross-machine paste legs. The Client process owns the transfer
// (progress events + cooperative cancel via `FileTransferRegistry`)
// and streams bytes chunk-by-chunk through the daemon's sessionless
// relay ops. Both commands are classified Client-local (never proxied
// to a daemon — see `CLIENT_LOCAL_OPS` / `LOCAL_ONLY_COMMANDS`).
// ---------------------------------------------------------------------------

/// Concrete `HostByteLane` over a pooled MGP connection to one Host.
struct MgpHostLane {
    conn: Arc<ProtocolConnection>,
}

impl MgpHostLane {
    async fn scan_inner(
        &self,
        paths: &[String],
        skip_git: bool,
    ) -> Result<Vec<crate::file_transfer::HostPathInfo>, String> {
        let v = self
            .conn
            .request(
                "host.scanPaths",
                None,
                json!({"paths": paths, "skipGit": skip_git}),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(entries) = v["entries"].as_array() {
            for e in entries {
                out.push(crate::file_transfer::HostPathInfo {
                    path: e["path"].as_str().unwrap_or("").to_string(),
                    is_dir: e["isDir"].as_bool().unwrap_or(false),
                    size: e["size"].as_u64().unwrap_or(0),
                    mode: e["mode"].as_u64().map(|m| m as u32),
                    modified_ms: e["modifiedMs"].as_u64().unwrap_or(0),
                });
            }
        }
        Ok(out)
    }

    async fn read_inner(
        &self,
        path: &str,
        offset: u64,
        length: usize,
    ) -> Result<(Vec<u8>, u64), String> {
        let v = self
            .conn
            .request(
                "host.readFileChunk",
                None,
                json!({"path": path, "offset": offset, "length": length}),
            )
            .await?;
        let bytes = crate::host::identity::unb64(v["contentB64"].as_str().unwrap_or(""))?;
        Ok((bytes, v["size"].as_u64().unwrap_or(0)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_inner(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
        create_parents: bool,
        truncate: bool,
        mode: Option<u32>,
    ) -> Result<(), String> {
        self.conn
            .request(
                "host.writeFileChunk",
                None,
                json!({
                    "path": path,
                    "offset": offset,
                    "contentB64": crate::host::identity::b64(data),
                    "createParents": create_parents,
                    "truncate": truncate,
                    "mode": mode,
                }),
            )
            .await
            .map(|_| ())
    }

    async fn ensure_inner(&self, path: &str) -> Result<(), String> {
        self.conn
            .request("host.createDir", None, json!({"path": path}))
            .await
            .map(|_| ())
    }

    async fn names_inner(
        &self,
        path: &str,
    ) -> Result<Option<std::collections::HashSet<String>>, String> {
        match self
            .conn
            .request("host.listDir", None, json!({"path": path}))
            .await
        {
            Ok(v) => {
                let mut names = std::collections::HashSet::new();
                if let Some(entries) = v["entries"].as_array() {
                    for e in entries {
                        if let Some(p) = e["path"].as_str() {
                            if let Some(base) =
                                p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()
                            {
                                if !base.is_empty() {
                                    names.insert(base.to_string());
                                }
                            }
                        }
                    }
                }
                Ok(Some(names))
            }
            Err(_) => Ok(None),
        }
    }

    async fn exists_inner(&self, path: &str) -> Result<bool, String> {
        match self.scan_inner(&[path.to_string()], false).await {
            Ok(entries) => Ok(!entries.is_empty()),
            Err(_) => Ok(false),
        }
    }

    async fn remove_inner(&self, path: &str) -> Result<(), String> {
        self.conn
            .request(
                "host.removePath",
                None,
                json!({"path": path, "recursive": false}),
            )
            .await
            .map(|_| ())
    }
}

impl crate::file_transfer::HostByteLane for MgpHostLane {
    fn scan_paths<'a>(
        &'a self,
        paths: &'a [String],
        skip_git: bool,
    ) -> crate::file_transfer::HostScanFuture<'a> {
        Box::pin(self.scan_inner(paths, skip_git))
    }

    fn read_chunk<'a>(
        &'a self,
        path: &'a str,
        offset: u64,
        length: usize,
    ) -> crate::file_transfer::HostReadFuture<'a> {
        Box::pin(self.read_inner(path, offset, length))
    }

    fn write_chunk<'a>(
        &'a self,
        path: &'a str,
        offset: u64,
        data: &'a [u8],
        create_parents: bool,
        truncate: bool,
        mode: Option<u32>,
    ) -> crate::file_transfer::HostUnitFuture<'a> {
        Box::pin(self.write_inner(path, offset, data, create_parents, truncate, mode))
    }

    fn ensure_dir<'a>(&'a self, path: &'a str) -> crate::file_transfer::HostUnitFuture<'a> {
        Box::pin(self.ensure_inner(path))
    }

    fn list_dir_names<'a>(&'a self, path: &'a str) -> crate::file_transfer::HostNamesFuture<'a> {
        Box::pin(self.names_inner(path))
    }

    fn path_exists<'a>(&'a self, path: &'a str) -> crate::file_transfer::HostBoolFuture<'a> {
        Box::pin(self.exists_inner(path))
    }

    fn remove_file<'a>(&'a self, path: &'a str) -> crate::file_transfer::HostUnitFuture<'a> {
        Box::pin(self.remove_inner(path))
    }

    fn rename_file<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> crate::file_transfer::HostUnitFuture<'a> {
        Box::pin(async move {
            self.conn
                .request(
                    "host.machineRename",
                    None,
                    json!({"path": from, "newPath": to, "overwrite": true}),
                )
                .await
                .map(|_| ())
        })
    }
}

/// Relay progress shaping for staged cross-machine pastes: a paste
/// runs two legs under one `transfer_id` (source → Client staging →
/// destination), so the first leg scales into the first half of the
/// percentage and must not emit a terminal event (the store would
/// retire the row mid-paste); the destination repo id, dest dir,
/// planned paths, and direction are rewritten to the final leg's
/// values so placeholder rows fill continuously across both legs.
#[derive(Debug, Clone)]
struct RelayProgressOpts {
    event_repo_id: Option<String>,
    event_dest_dir: Option<String>,
    event_created_paths: Option<Vec<String>>,
    event_direction: Option<crate::file_transfer::FileTransferDirection>,
    pct_offset: f64,
    pct_scale: f64,
    emit_terminal: bool,
}

impl Default for RelayProgressOpts {
    fn default() -> Self {
        Self {
            event_repo_id: None,
            event_dest_dir: None,
            event_created_paths: None,
            event_direction: None,
            pct_offset: 0.0,
            pct_scale: 1.0,
            emit_terminal: true,
        }
    }
}

fn transform_relay_event(
    ev: &mut crate::file_transfer::FileTransferProgress,
    opts: &RelayProgressOpts,
) {
    if let Some(repo_id) = &opts.event_repo_id {
        ev.repo_id = repo_id.clone();
    }
    if let Some(direction) = &opts.event_direction {
        ev.direction = *direction;
    }
    if let Some(dest_dir) = &opts.event_dest_dir {
        ev.dest_dir = dest_dir.clone();
    }
    if let Some(paths) = &opts.event_created_paths {
        if !paths.is_empty() {
            ev.created_paths = paths.clone();
        }
    }
    if let Some(pct) = ev.pct {
        ev.pct = Some((opts.pct_offset + pct * opts.pct_scale).clamp(0.0, 100.0));
    }
    if ev.done && !opts.emit_terminal {
        ev.done = false;
        if ev.phase == crate::file_transfer::FileTransferPhase::Done {
            ev.phase = crate::file_transfer::FileTransferPhase::Transferring;
        }
    }
}

fn relay_progress_sink(
    inner: crate::file_transfer::ProgressSink,
    opts: RelayProgressOpts,
) -> crate::file_transfer::ProgressSink {
    Arc::new(move |ev: &crate::file_transfer::FileTransferProgress| {
        let mut ev = ev.clone();
        transform_relay_event(&mut ev, &opts);
        inner(&ev);
    })
}

fn ensure_relay_capability(conn: &ProtocolConnection) -> Result<(), String> {
    if conn
        .hello_ack
        .capabilities
        .iter()
        .any(|c| c == "host.fileRelay.v1")
    {
        Ok(())
    } else {
        Err(
            "this Host's daemon is too old for inter-host file transfers — update the mygitui app running on that Host, then retry"
                .to_string(),
        )
    }
}

/// Relay-export leg: stream absolute paths from a paired Host's
/// filesystem into a Client-local directory (staging temp dir or a
/// user-picked folder) with file-transfer progress + cancel.
#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn host_relay_export(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    transfers: State<'_, crate::file_transfer::FileTransferRegistry>,
    host_id: String,
    source_paths: Vec<String>,
    dest_dir: String,
    transfer_id: String,
    conflict_policy: crate::file_transfer::ConflictPolicy,
    skip_git: Option<bool>,
    event_repo_id: Option<String>,
    event_dest_dir: Option<String>,
    event_created_paths: Option<Vec<String>>,
    event_direction: Option<crate::file_transfer::FileTransferDirection>,
    pct_offset: Option<f64>,
    pct_scale: Option<f64>,
    emit_terminal: Option<bool>,
) -> Result<crate::file_transfer::FileTransferResult, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    ensure_relay_capability(&conn)?;
    let lane = MgpHostLane { conn };
    let (cancel, _guard) = transfers.register(&transfer_id);
    let sink = relay_progress_sink(
        crate::file_transfer::app_sink(app),
        RelayProgressOpts {
            event_repo_id: event_repo_id.clone(),
            event_dest_dir,
            event_created_paths,
            event_direction,
            pct_offset: pct_offset.unwrap_or(0.0),
            pct_scale: pct_scale.unwrap_or(1.0),
            emit_terminal: emit_terminal.unwrap_or(true),
        },
    );
    crate::file_transfer::export_host_to_local(
        &lane,
        &source_paths,
        std::path::Path::new(&dest_dir),
        None,
        skip_git.unwrap_or(true),
        conflict_policy,
        transfer_id,
        event_repo_id.unwrap_or_default(),
        crate::file_transfer::FileTransferDirection::FromRepo,
        cancel,
        sink,
    )
    .await
}

/// Relay-import leg: stream Client-local files/directories into a
/// paired Host's absolute destination directory (a repo workdir on
/// the Host) with file-transfer progress + cancel.
#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn host_relay_import(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    transfers: State<'_, crate::file_transfer::FileTransferRegistry>,
    host_id: String,
    sources: Vec<String>,
    dest_abs_dir: String,
    dest_dir_rel: String,
    transfer_id: String,
    conflict_policy: crate::file_transfer::ConflictPolicy,
    event_repo_id: Option<String>,
    event_dest_dir: Option<String>,
    event_created_paths: Option<Vec<String>>,
    event_direction: Option<crate::file_transfer::FileTransferDirection>,
    pct_offset: Option<f64>,
    pct_scale: Option<f64>,
    emit_terminal: Option<bool>,
) -> Result<crate::file_transfer::FileTransferResult, String> {
    let conn = connection_for(&app, &state, &host_id).await?;
    ensure_relay_capability(&conn)?;
    let lane = MgpHostLane { conn };
    let (cancel, _guard) = transfers.register(&transfer_id);
    let sink = relay_progress_sink(
        crate::file_transfer::app_sink(app),
        RelayProgressOpts {
            event_repo_id: event_repo_id.clone(),
            event_dest_dir,
            event_created_paths,
            event_direction,
            pct_offset: pct_offset.unwrap_or(0.0),
            pct_scale: pct_scale.unwrap_or(1.0),
            emit_terminal: emit_terminal.unwrap_or(true),
        },
    );
    let source_paths: Vec<PathBuf> = sources.into_iter().map(PathBuf::from).collect();
    crate::file_transfer::import_local_to_host(
        &lane,
        &source_paths,
        &dest_abs_dir,
        &dest_dir_rel,
        conflict_policy,
        transfer_id,
        event_repo_id.unwrap_or_default(),
        crate::file_transfer::FileTransferDirection::ToRepo,
        cancel,
        sink,
    )
    .await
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

/// Assisted-install probe (spec 05.4.1 steps 1–3): OS/arch, the local
/// binary's SHA-256 for user confirmation, and what is already on the
/// Host (nothing, this build, an older one, a running daemon).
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

/// How long one TCP dial to a Host may take before it is reported as
/// unreachable (a firewalled port drops packets instead of refusing).
const DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

/// The identity a Host must present, known before the dial from a source
/// that already speaks for the machine: the setup wizard's SSH session,
/// or the pairing QR its owner displayed. A fingerprint is only a claim
/// — whatever answers at the address can make it — so it is checked
/// against the public key, and the TLS pin makes the dial itself refuse
/// any other machine. All empty: first-contact pairing, where the user
/// compares what is presented.
#[derive(Debug, Clone, Copy, Default)]
struct ExpectedHost<'a> {
    fingerprint: &'a str,
    /// Empty when the source does not carry it.
    pubkey_b64: &'a str,
    tls_spki_pin: &'a str,
}

impl<'a> ExpectedHost<'a> {
    fn pin(&self) -> Option<String> {
        (!self.tls_spki_pin.is_empty()).then(|| self.tls_spki_pin.to_string())
    }
}

/// Refuses a Host presenting a fingerprint other than the expected one,
/// or one the known public key does not back. Nothing is sent to the
/// Host before this holds: a pairing challenge is a credential while it
/// lives, and a wrong machine must not be given one.
fn check_presented_host(presented: &str, expected: &ExpectedHost<'_>) -> Result<(), String> {
    use crate::host::identity::{fingerprint_of_pubkey, unb64};
    if expected.fingerprint.is_empty() {
        return Ok(());
    }
    let name_mismatch = || {
        format!(
            "fingerprint mismatch: expected {}, host presented {presented}",
            expected.fingerprint
        )
    };
    if !crate::host::discovery::fingerprints_match(presented, expected.fingerprint) {
        return Err(name_mismatch());
    }
    if expected.pubkey_b64.is_empty() {
        return Ok(());
    }
    let key = unb64(expected.pubkey_b64)
        .map_err(|_| "the expected Host identity could not be read".to_string())?;
    if !crate::host::discovery::fingerprints_match(&fingerprint_of_pubkey(&key), presented) {
        return Err(name_mismatch());
    }
    Ok(())
}

/// What a Host answered to `pair.confirm`, kept only once shown to come
/// from the machine it claims to be: the key it declares must be the one
/// the presented fingerprint names, and must have signed this pairing —
/// Client and Host ids together, so the signature cannot be replayed
/// onto another Client. When the key is already known it must be that
/// one. Returns the Host's public key.
fn verified_host_pubkey(
    result: &Value,
    ack: &crate::mgp::HelloAck,
    client_id: &str,
    expected: &ExpectedHost<'_>,
) -> Result<String, String> {
    use crate::host::identity::{fingerprint_of_pubkey, unb64, unhex};
    let refuse = |what: &str| {
        format!("not paired: the machine's answer to the pairing is not its own ({what})")
    };
    let pubkey_b64 = result["pubkeyB64"].as_str().unwrap_or_default();
    let key = unb64(pubkey_b64).map_err(|_| refuse("no public key"))?;
    if result["clientId"].as_str() != Some(client_id) {
        return Err(refuse("it names another Client"));
    }
    if result["hostId"].as_str() != Some(ack.host_id.as_str()) {
        return Err(refuse("it names another Host than the one presented"));
    }
    if !crate::host::discovery::fingerprints_match(&fingerprint_of_pubkey(&key), &ack.fingerprint) {
        return Err(refuse(
            "its key is not the one the presented fingerprint names",
        ));
    }
    if !expected.pubkey_b64.is_empty() && expected.pubkey_b64 != pubkey_b64 {
        return Err(refuse("its key is not the one reported for this machine"));
    }
    let no_signature = || refuse("no signature");
    let signature = result["signature"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(no_signature)
        .and_then(|s| unhex(s).map_err(|_| no_signature()))?;
    let signed = format!("{client_id}:{}", ack.host_id);
    if !crate::host::identity::verify(&key, signed.as_bytes(), &signature) {
        return Err(refuse("its signature does not verify"));
    }
    Ok(pubkey_b64.to_string())
}

/// Dials a Host to pair with it. With `qr_challenge`, `expected` must
/// name the Host: the challenge is sent only once the machine at the
/// address has presented that identity (over a pinned connection when
/// the source carries the pin).
async fn pair_begin_tcp(
    state: &HostConnections,
    address: &str,
    port: u16,
    qr_challenge: Option<&str>,
    expected: ExpectedHost<'_>,
) -> Result<Value, String> {
    let identity = identity(state)?;
    let stub = PairedHost {
        host_id: String::new(),
        display_name: address.to_string(),
        fingerprint: expected.fingerprint.to_string(),
        endpoints: vec![],
        host_pubkey_b64: String::new(),
        tls_spki_pin: None,
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    };
    let (conn, pin) = tokio::time::timeout(
        DIAL_TIMEOUT,
        connect_tcp_ws_pinned(&identity, stub, address, port, expected.pin(), "pairing"),
    )
    .await
    .map_err(|_| format!("dial {address}:{port} timed out"))??;
    let ack = &conn.hello_ack;
    check_presented_host(&ack.fingerprint, &expected)?;
    let mut begin_params = json!({
        "clientId": identity.client_id,
        "clientName": identity.name(),
        "pubkeyEd25519": identity.public_key_b64(),
        "transport": "tcp",
    });
    if let Some(challenge) = qr_challenge.filter(|s| !s.is_empty()) {
        begin_params["qrChallenge"] = json!(challenge);
    }
    let started = conn.request("pair.begin", None, begin_params).await?;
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

/// `tls_spki_pin` is the certificate the pairing must stick to: the one
/// captured at begin (first contact), or the one already known for the
/// machine.
async fn pair_confirm_tcp(
    state: &HostConnections,
    address: &str,
    port: u16,
    code: &str,
    expected: ExpectedHost<'_>,
) -> Result<Value, String> {
    let identity = identity(state)?;
    let stub = PairedHost {
        host_id: String::new(),
        display_name: address.to_string(),
        fingerprint: expected.fingerprint.to_string(),
        endpoints: vec![],
        host_pubkey_b64: String::new(),
        tls_spki_pin: None,
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    };
    let (conn, pin) = tokio::time::timeout(
        DIAL_TIMEOUT,
        connect_tcp_ws_pinned(&identity, stub, address, port, expected.pin(), "pairing"),
    )
    .await
    .map_err(|_| format!("dial {address}:{port} timed out"))??;
    let ack = &conn.hello_ack;
    // Before the code — good for one attempt — leaves this device.
    check_presented_host(&ack.fingerprint, &expected)?;
    let result = conn
        .request("pair.confirm", None, json!({ "code": code }))
        .await?;
    let host_pubkey_b64 = verified_host_pubkey(&result, ack, &identity.client_id, &expected)?;
    let host = PairedHost {
        host_id: ack.host_id.clone(),
        display_name: ack.display_name.clone(),
        fingerprint: ack.fingerprint.clone(),
        endpoints: vec![Endpoint {
            transport: TransportKind::Tcp,
            address: Some(address.to_string()),
            port: Some(port),
            socket_path: None,
            ssh_host: None,
            ssh_user: None,
            broker_path: None,
            ssh_alias: None,
        }],
        host_pubkey_b64,
        tls_spki_pin: pin.or_else(|| result["tlsPin"].as_str().map(str::to_string)),
        paired_at: crate::mgp::utc_now_iso(),
        relay_url: None,
    };
    upsert_host(host.clone());
    state.map.lock().remove(&host.host_id);
    Ok(json!({"paired": true, "host": host }))
}

/// Begin pairing over direct TCP (spec 02.5.1): the first-contact cert
/// pin is captured and returned for out-of-band fingerprint comparison.
/// With `qr_challenge` (a scanned Pairing QR), `expected_fingerprint`
/// is the fingerprint the QR announces and the Host must present before
/// the challenge is sent; `expected_tls_pin`, when the QR carries one,
/// pins the dial as well. The Host validates and consumes the one-time
/// challenge instead of minting a 6-digit code.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_pair_begin_tcp(
    state: State<'_, HostConnections>,
    address: String,
    port: Option<u16>,
    qr_challenge: Option<String>,
    expected_fingerprint: Option<String>,
    expected_tls_pin: Option<String>,
) -> Result<Value, String> {
    pair_begin_tcp(
        &state,
        &address,
        port.unwrap_or(DEFAULT_TCP_PORT),
        qr_challenge.as_deref(),
        ExpectedHost {
            fingerprint: expected_fingerprint.as_deref().unwrap_or_default(),
            pubkey_b64: "",
            tls_spki_pin: expected_tls_pin.as_deref().unwrap_or_default(),
        },
    )
    .await
}

/// Confirm pairing (user typed the Host-displayed code). On success —
/// the Host's answer is checked to be its own before anything is kept —
/// the Host record (incl. TLS pin) is persisted Client-side (spec
/// 07.2.3).
#[tauri::command(rename_all = "snake_case")]
pub async fn host_pair_confirm_tcp(
    state: State<'_, HostConnections>,
    address: String,
    port: Option<u16>,
    code: String,
    expected_fingerprint: String,
    tls_pin: Option<String>,
) -> Result<Value, String> {
    pair_confirm_tcp(
        &state,
        &address,
        port.unwrap_or(DEFAULT_TCP_PORT),
        &code,
        ExpectedHost {
            fingerprint: &expected_fingerprint,
            pubkey_b64: "",
            tls_spki_pin: tls_pin.as_deref().unwrap_or_default(),
        },
    )
    .await
}

/// `host-setup-progress` event payload: one phase of
/// [`host_setup_remote`] for one SSH Device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct HostSetupProgress {
    pub device_id: String,
    pub step: crate::host::assist::SetupStep,
    pub detail: Option<String>,
}

/// `host_setup_remote` result: the setup outcome with the pairing
/// outcome folded in. The one-time pairing challenge the setup
/// minted is deliberately absent — it is a credential while it
/// lives and never leaves this backend (the internal
/// `assist::SetupResult` also never serializes it).
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct HostSetupOutcome {
    pub install_path: String,
    pub sha256: String,
    pub fingerprint: String,
    pub host_id: String,
    pub display_name: String,
    /// `installed` | `upgraded` | `up-to-date`.
    pub action: &'static str,
    /// A running daemon was stopped and started again on the new
    /// binary or listener config (its Sessions ended).
    pub restarted: bool,
    pub autostart: String,
    pub port: u16,
    pub announce_mdns: bool,
    pub version: String,
    /// The Host's public key and TLS certificate pin, read over SSH
    /// and verified during pairing.
    pub pubkey_b64: String,
    pub tls_spki_pin: String,
    /// The address the pairing dialed (the SSH Device's host).
    pub address: String,
    /// This device is paired with the Host; the record is saved.
    pub paired: bool,
    pub host: Option<PairedHost>,
    /// Access this device was granted on the Host (`full`), or null
    /// when pairing or the grant raise did not complete.
    pub grant: Option<String>,
    /// What did not go as planned (pairing unreachable, grant not
    /// raised). The Host can be fully installed with warnings
    /// non-empty — that is reported, not failed.
    pub warnings: Vec<String>,
}

/// Set a machine up as a Host over its SSH Device session and pair this
/// device with it (the setup wizard). Installs or upgrades the binary the
/// user approved by checksum, switches on Remote Access, brings the
/// daemon up, then pairs over TCP with a challenge minted over SSH — the
/// machine answering at the SSH address must present the fingerprint the
/// Host reported over SSH — and, as its owner, raises this Client to
/// Full. Progress arrives as `host-setup-progress` events
/// (`{device_id, step, detail}`). When the Host is set up but cannot be
/// reached over the network, that is reported in `warnings`, not as a
/// failure: the Host is installed and other devices can pair with it.
#[tauri::command(rename_all = "snake_case")]
pub async fn host_setup_remote(
    app: tauri::AppHandle,
    state: State<'_, HostConnections>,
    registry: State<'_, crate::remote::transport::DeviceRegistry>,
    device_id: String,
    expected_sha256: String,
    port: Option<u16>,
    announce_mdns: Option<bool>,
) -> Result<HostSetupOutcome, String> {
    use crate::host::assist::SetupOptions;
    let session = device_session(&app, &state, &registry, &device_id).await?;
    let emitter = app_emitter(&app);
    let progress_device = device_id.clone();
    let progress: crate::host::assist::Progress = Arc::new(move |step, detail| {
        emitter(
            "host-setup-progress".into(),
            serde_json::to_value(HostSetupProgress {
                device_id: progress_device.clone(),
                step,
                detail,
            })
            .unwrap_or(Value::Null),
        );
    });
    let port = port.unwrap_or(DEFAULT_TCP_PORT);
    if port == 0 {
        return Err("Remote Access port must be 1-65535".into());
    }
    let opts = SetupOptions {
        port,
        announce_mdns: announce_mdns.unwrap_or(true),
    };
    let setup = crate::host::assist::setup(&session, &expected_sha256, &opts, &progress).await?;
    let (address, _) = session.endpoint();

    let mut warnings = Vec::new();
    let mut host = None;
    let mut grant = None;
    let client_id = identity(&state)?.client_id.clone();
    match pair_with_challenge(&state, &address, setup.port, &setup).await {
        Ok(paired) => {
            host = Some(paired);
            match raise_grant(&session, &setup.install_path, &client_id).await {
                Ok(level) => grant = Some(level),
                Err(e) => warnings.push(format!(
                    "Paired as Viewer only — raising this device's access on the Host failed: {e}"
                )),
            }
        }
        Err(e) => warnings.push(e),
    }

    // The pairing challenge is a credential while it lives; it stays
    // here. The outcome type has no field for it (and the internal
    // setup result never serializes it), so nothing below can leak it.
    let paired = host.is_some();
    Ok(HostSetupOutcome {
        install_path: setup.install_path,
        sha256: setup.sha256,
        fingerprint: setup.fingerprint,
        host_id: setup.host_id,
        display_name: setup.display_name,
        action: setup.action,
        restarted: setup.restarted,
        autostart: setup.autostart,
        port: setup.port,
        announce_mdns: setup.announce_mdns,
        version: setup.version,
        pubkey_b64: setup.pubkey_b64,
        tls_spki_pin: setup.tls_spki_pin,
        address,
        paired,
        host,
        grant,
        warnings,
    })
}

/// Pair with a Host using a challenge its owner minted, bound to the
/// identity that owner's SSH session reported for the machine: the dial
/// is pinned to the Host's certificate, the challenge leaves this device
/// only once the machine has presented the Host's key, and its answer
/// must be signed by that key. A Host that reports no key or certificate
/// is not paired with here — the challenge would go to whichever machine
/// answers at the address.
async fn pair_with_challenge(
    state: &HostConnections,
    address: &str,
    port: u16,
    setup: &crate::host::assist::SetupResult,
) -> Result<PairedHost, String> {
    let not_pinned = || {
        "Not paired: the Host reported no certificate to pin pairing to. \
         Pair with it from Nearby instead."
            .to_string()
    };
    if setup.tls_spki_pin.is_empty() || setup.pubkey_b64.is_empty() {
        return Err(not_pinned());
    }
    let expected = ExpectedHost {
        fingerprint: &setup.fingerprint,
        pubkey_b64: &setup.pubkey_b64,
        tls_spki_pin: &setup.tls_spki_pin,
    };
    let begun = pair_begin_tcp(state, address, port, Some(&setup.challenge), expected)
        .await
        .map_err(|e| format!("Not paired with the machine at {address}:{port}: {e}"))?;
    // The certificate the pinned dial saw is the one confirm must
    // present again.
    let pin = begun["tls_pin"].as_str().unwrap_or(&setup.tls_spki_pin);
    let confirmed = pair_confirm_tcp(
        state,
        address,
        port,
        &setup.challenge,
        ExpectedHost {
            tls_spki_pin: pin,
            ..expected
        },
    )
    .await?;
    serde_json::from_value::<PairedHost>(confirmed["host"].clone())
        .map_err(|e| format!("pairing response: {e}"))
}

/// Host-owner action over SSH: give this Client Full access on the Host
/// (QR pairing alone grants Viewer). Returns the level on success.
async fn raise_grant(
    session: &Arc<crate::remote::transport::DeviceSession>,
    bin: &str,
    client_id: &str,
) -> Result<String, String> {
    use crate::remote::quoting::shell_quote;
    let out = session
        .exec(
            &format!(
                "{} host admin grant {} full",
                shell_quote(bin),
                shell_quote(client_id)
            ),
            std::time::Duration::from_secs(30),
        )
        .await?;
    out.checked("grant Full access")?;
    Ok("full".to_string())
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
        // File-transfer progress (daemon lanes serialize the same
        // FileTransferProgress shape the in-process sink emits).
        "file.transfer.progress" => Some((
            crate::file_transfer::FILE_TRANSFER_PROGRESS_EVENT.into(),
            event.data.clone(),
        )),
        "editor.externalOpen" => Some(("mgp-editor-external-open".into(), event.data.clone())),
        // Follow-device (M6, Q22): presence focus changes reach the
        // frontend as `mgp-presence-changed` (hostId/sessionId injected
        // by the bridge, like editor.externalOpen).
        "presence.changed" => Some(("mgp-presence-changed".into(), event.data.clone())),
        "approval.raised" => Some(("ai-approval-raised".into(), event.data.clone())),
        "approval.resolved" => Some(("ai-approval-resolved".into(), event.data.clone())),
        "error.raised" => Some(("mgp-error".into(), event.data.clone())),
        _ => None,
    }
}

/// Spawn (once per Host) the bridge from daemon Session events to Tauri
/// events, preserving the frontend's existing subscription names. Repo
/// events are re-keyed through the alias map (`frontend_repo_ids`) so a
/// tab still on a pre-restart id hears its Checkout's changes.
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
        // Marked bridged but there is no stream to drain (the connection's
        // events were already taken): undo the mark, or this Host would
        // never be bridged again this process.
        state.bridged.lock().remove(host_id);
        return;
    };
    let seqs = state.session_seqs.clone();
    let aliases = state.repo_aliases.clone();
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
                if name == "mgp-editor-external-open" || name == "mgp-presence-changed" {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("hostId".into(), json!(host_id_owned));
                        obj.insert("sessionId".into(), json!(event.session_id));
                    }
                }
                emit_for_repo_ids(&aliases.lock(), &name, payload, emitter.as_ref());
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
    let conn = connection_for_with_emitter(state, &local.host_id, emitter.clone())
        .await
        .map_err(transport_error)?;
    if op == "repo_open" {
        let info = conn.request(&op, None, params.clone()).await.map_err(|e| {
            if is_transport_failure(&e) || is_stale_daemon_op_error(&e) {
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
            state
                .repo_roots
                .lock()
                .insert(repo_id.clone(), path.to_string());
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
    // Daemon-restart aliasing (QA2-#23): repo ids are minted per daemon
    // process, so after a restart every frontend tab's id is stale. The
    // first op against a stale id heals it (reopen by path + retry once,
    // below); later ops rewrite through the alias map here so tabs never
    // notice.
    let mut params = params;
    if let Some(rid) = params["repo_id"].as_str().map(str::to_string) {
        let resolved = resolve_repo_alias(state, &rid);
        if resolved != rid {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("repo_id".into(), json!(resolved));
            }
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
    let result = conn.request(&op, sid.as_deref(), params.clone()).await;
    match result {
        Ok(v) => Ok(v),
        Err(e) if is_repo_not_open(&e) && op != "repo_close" => {
            // The daemon rejected the op before dispatch (a previous
            // daemon lifetime minted this id), so nothing executed and
            // retrying once after a reopen-by-path is safe.
            let stale_id = params["repo_id"].as_str().map(str::to_string);
            match reopen_repo(state, &local.host_id, &emitter, stale_id.as_deref()).await {
                Ok((conn2, new_id, new_sid)) => {
                    if let Some(obj) = params.as_object_mut() {
                        obj.insert("repo_id".into(), json!(new_id));
                    }
                    conn2
                        .request(&op, new_sid.as_deref(), params)
                        .await
                        .map_err(|e| {
                            if is_transport_failure(&e) || is_stale_daemon_op_error(&e) {
                                evict_connection(state, &local.host_id);
                                transport_error(e)
                            } else {
                                e
                            }
                        })
                }
                // Heal unavailable (unknown root / reopen failed): surface
                // the original error unchanged.
                Err(_) => Err(e),
            }
        }
        Err(e) => Err(
            if is_transport_failure(&e) || is_stale_daemon_op_error(&e) {
                evict_connection(state, &local.host_id);
                transport_error(e)
            } else {
                e
            },
        ),
    }
}

/// True when the daemon answered that the repo id belongs to a previous
/// daemon lifetime (`repo_handle`'s "repo not open: {id}").
fn is_repo_not_open(error: &str) -> bool {
    error.contains("repo not open")
}

/// Follows the stale-id alias chain (`old -> new -> newer`) to the live
/// id; unknown ids return themselves. Cycle-guarded.
fn resolve_repo_alias(state: &HostConnections, repo_id: &str) -> String {
    resolve_alias(&state.repo_aliases.lock(), repo_id)
}

/// [`resolve_repo_alias`] over an already-locked alias map.
fn resolve_alias(aliases: &HashMap<String, String>, repo_id: &str) -> String {
    let mut current = repo_id.to_string();
    for _ in 0..16 {
        match aliases.get(&current) {
            Some(next) if *next != current => current = next.clone(),
            _ => break,
        }
    }
    current
}

/// Every repo id a frontend tab may hold for the live daemon id an event
/// carries — the live id first, then each stale id whose alias chain ends
/// there. Repo ids are minted per daemon process: after a Host restart a
/// tab keeps its original id forever and only REQUESTS are rewritten
/// through the alias map, while events carried the live id alone — so no
/// tab matched them, and status, history and the open diff on that
/// Checkout went silent until an app restart (the "works after I refresh"
/// staleness). Re-keying the event for every stale id keeps those tabs
/// live; a tab opened after the restart matches the live id copy.
fn frontend_repo_ids(aliases: &HashMap<String, String>, live_id: &str) -> Vec<String> {
    let mut ids = vec![live_id.to_string()];
    ids.extend(
        aliases
            .keys()
            .filter(|stale| **stale != live_id && resolve_alias(aliases, stale) == live_id)
            .cloned(),
    );
    ids
}

/// Emits one mapped daemon event per frontend-visible repo id (see
/// [`frontend_repo_ids`]); events without a string `repo_id` pass through
/// unchanged.
fn emit_for_repo_ids(
    aliases: &HashMap<String, String>,
    name: &str,
    payload: Value,
    emitter: &(dyn Fn(String, Value) + Send + Sync),
) {
    let Some(live) = payload
        .get("repo_id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        emitter(name.to_string(), payload);
        return;
    };
    for id in frontend_repo_ids(aliases, &live) {
        let mut payload = payload.clone();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("repo_id".into(), json!(id));
        }
        emitter(name.to_string(), payload);
    }
}

/// Reopens the repo a stale id belonged to on a fresh daemon connection:
/// evicts the dead connection, redials, replays `repo_open` +
/// `session.open` by path, and records the alias + session mapping.
/// Returns the new connection, the fresh repo id, and its Session id.
async fn reopen_repo(
    state: &HostConnections,
    host_id: &str,
    emitter: &Arc<dyn Fn(String, Value) + Send + Sync>,
    stale_id: Option<&str>,
) -> Result<(Arc<ProtocolConnection>, String, Option<String>), String> {
    let stale_id = stale_id.ok_or("no repo_id to reopen")?;
    let path = state
        .repo_roots
        .lock()
        .get(stale_id)
        .cloned()
        .ok_or_else(|| format!("no recorded root for repo {stale_id}"))?;
    evict_connection(state, host_id);
    let conn = connection_for_with_emitter(state, host_id, emitter.clone())
        .await
        .map_err(transport_error)?;
    let info = conn
        .request("repo_open", None, json!({"path": path}))
        .await?;
    let new_id = info["repo_id"]
        .as_str()
        .map(str::to_string)
        .ok_or("repo_open after restart returned no repo_id")?;
    state.repo_roots.lock().insert(new_id.clone(), path.clone());
    let mut new_sid = None;
    if let Ok(sess) = conn
        .request("session.open", None, json!({"path": path}))
        .await
    {
        if let Some(sid) = sess["sessionId"].as_str() {
            state
                .repo_sessions
                .lock()
                .insert(new_id.clone(), sid.to_string());
            note_host_session(state, host_id, sid);
            new_sid = Some(sid.to_string());
        }
    }
    if new_id != stale_id {
        state
            .repo_aliases
            .lock()
            .insert(stale_id.to_string(), new_id.clone());
    }
    Ok((conn, new_id, new_sid))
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
    let mut imported = 0;
    edit_hosts(|existing| {
        for host in &list {
            existing.retain(|e| e.host_id != host.host_id);
            existing.push(host.clone());
        }
        imported = existing.len();
        true
    })?;
    Ok(json!({"imported": imported}))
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
    fn transport_classification_covers_pre_op_failures_only() {
        // Socket/request failures.
        assert!(is_transport_failure("connection closed"));
        assert!(is_transport_failure("connection dropped mid-request"));
        // Pre-op negotiation failures: no op was ever sent, so these
        // are safe to fall back on (see `is_transport_failure`).
        assert!(is_transport_failure("handshake timeout"));
        assert!(is_transport_failure("noise handshake did not finish"));
        assert!(is_transport_failure("relay noise handshake did not finish"));
        assert!(is_transport_failure(
            "relay envelope missing on handshake message"
        ));
        assert!(is_transport_failure("connection closed during handshake"));
        // Answered op errors are NOT transport failures: the daemon
        // already decided them, and falling back could re-execute.
        assert!(!is_transport_failure("not a git repository: /nope"));
        assert!(!is_transport_failure("validation failed: path is required"));
        assert!(!is_transport_failure(
            "capability_missing: op repo_open is not served by this daemon build yet"
        ));
    }

    #[test]
    fn stale_daemon_op_error_is_capability_missing_only() {
        // The op was not executed anywhere, so the Local Host proxy
        // may classify it like a transport failure (evict + fall back).
        assert!(is_stale_daemon_op_error(
            "capability_missing: op host.resources is not served by this daemon build yet; the desktop Client falls back to its local engine for Local-Host repos"
        ));
        assert!(!is_stale_daemon_op_error("connection closed"));
        assert!(!is_stale_daemon_op_error("not a git repository: /nope"));
    }

    #[test]
    fn hello_ack_daemon_build_defaults_for_older_daemons() {
        // Acks from daemons built before `daemon_build` existed must
        // deserialize with an empty build id — which then mismatches
        // the Client's own build id and triggers the stale-daemon
        // restart in `connection_for_with_emitter`.
        let ack: crate::mgp::HelloAck = serde_json::from_value(json!({
            "protocol": {"major": 1, "minor": 0},
            "host_id": "h1",
            "fingerprint": "fp",
            "daemon_version": "0.7.0",
            "display_name": "host",
            "capabilities": []
        }))
        .unwrap();
        assert_eq!(ack.daemon_build, "");
        assert_ne!(ack.daemon_build, crate::host::daemon::DAEMON_BUILD_ID);

        let ack: crate::mgp::HelloAck = serde_json::from_value(json!({
            "protocol": {"major": 1, "minor": 0},
            "host_id": "h1",
            "fingerprint": "fp",
            "daemon_version": "0.7.0",
            "daemon_build": "abc123-42",
            "display_name": "host",
            "capabilities": []
        }))
        .unwrap();
        assert_eq!(ack.daemon_build, "abc123-42");
    }

    #[test]
    fn hosts_list_local_stub_replaces_tcp_shadow() {
        // A persisted TCP-only record for the Local Host's own
        // identity must not shadow the local stub: the presented
        // list leads with the stub (local endpoint), the shadow is
        // dropped, and unrelated Hosts keep their order.
        fn host(id: &str, transport: TransportKind, port: Option<u16>) -> PairedHost {
            PairedHost {
                host_id: id.into(),
                display_name: "h".into(),
                fingerprint: "fp".into(),
                endpoints: vec![Endpoint {
                    transport,
                    address: Some("127.0.0.1".into()),
                    port,
                    socket_path: None,
                    ssh_host: None,
                    ssh_user: None,
                    broker_path: None,
                    ssh_alias: None,
                }],
                host_pubkey_b64: String::new(),
                tls_spki_pin: None,
                paired_at: String::new(),
                relay_url: None,
            }
        }
        let stub = host("host_local", TransportKind::Local, None);
        let merged = hosts_with_local_stub(
            vec![
                host("host_phantom", TransportKind::Tcp, Some(9411)),
                host("host_local", TransportKind::Tcp, Some(9410)),
            ],
            stub,
        );
        assert_eq!(merged.len(), 2, "shadow dropped, phantom kept: {merged:?}");
        assert_eq!(merged[0].host_id, "host_local");
        assert_eq!(merged[0].endpoints[0].transport, TransportKind::Local);
        assert_eq!(merged[1].host_id, "host_phantom");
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
    fn file_transfer_progress_maps_verbatim() {
        let (name, payload) = map_daemon_event(&ev(
            "file.transfer.progress",
            json!({"transfer_id": "t1", "pct": 42.0, "created_paths": ["a.txt"]}),
        ))
        .unwrap();
        assert_eq!(name, crate::file_transfer::FILE_TRANSFER_PROGRESS_EVENT);
        assert_eq!(payload["transfer_id"], "t1");
        assert_eq!(payload["created_paths"], json!(["a.txt"]));
    }

    #[test]
    fn presence_changed_maps_for_follow_device() {
        let (name, payload) = map_daemon_event(&ev(
            "presence.changed",
            json!({"clientId": "c2", "focusedPath": "/repo-b", "role": "driver"}),
        ))
        .unwrap();
        assert_eq!(name, "mgp-presence-changed");
        assert_eq!(payload["focusedPath"], "/repo-b");
        assert_eq!(payload["clientId"], "c2");
    }

    #[test]
    fn unmapped_kinds_drop() {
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
    // Holding the env lock across awaits is the point (see
    // `HOST_ENV_TEST_LOCK`); contenders are other test threads, and
    // the spawned daemon never takes the lock, so no deadlock.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn local_proxy_open_commit_and_bridged_event() {
        let _env_guard = crate::host::HOST_ENV_TEST_LOCK.lock();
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
        let _env_guard = crate::host::HOST_ENV_TEST_LOCK.lock();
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

        // Overview scan tier (sessionless): the daemon must serve the
        // exact `RepoSummary` payload the in-process `repo_summary`
        // command returns (spec 02.5: payloads identical). An
        // `{info, status}` envelope here made the frontend's
        // `applySummary` throw on the missing `entries`, which the
        // scan loop reported as a failed fetch — every library row
        // read "missing" with Local-Host routing on.
        let summary = invoke(
            &window,
            "mgp_local_request",
            json!({"op": "repo_summary", "params": {"path": repo_dir.to_string_lossy()}, "session_id": null}),
        )
        .expect("repo_summary invoke");
        for key in [
            "root",
            "name",
            "branch",
            "detached",
            "ahead",
            "behind",
            "conflicts",
            "staged",
            "unstaged",
            "untracked",
            "entries",
            "last_commit",
            "remote_url",
            "has_remote",
        ] {
            assert!(
                summary.get(key).is_some(),
                "repo_summary missing {key}: {summary}"
            );
        }
        assert!(summary["entries"].is_array(), "summary entries: {summary}");
        assert!(
            summary["last_commit"]["sha"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "summary last_commit: {summary}"
        );
        assert_eq!(summary["has_remote"], json!(false), "summary: {summary}");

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

    #[test]
    fn relay_progress_scales_first_leg_and_suppresses_terminal() {
        use crate::file_transfer::{
            FileTransferDirection, FileTransferPhase, FileTransferProgress,
        };
        let mut ev = FileTransferProgress {
            transfer_id: "tx".into(),
            repo_id: "src-repo".into(),
            direction: FileTransferDirection::FromRepo,
            phase: FileTransferPhase::Transferring,
            current_file: "a.txt".into(),
            bytes_transferred: 5,
            total_bytes: 10,
            files_completed: 0,
            total_files: 1,
            pct: Some(50.0),
            done: false,
            error: None,
            dest_dir: "/tmp/stage".into(),
            created_paths: vec!["/tmp/stage/a.txt".into()],
        };
        let leg_a = RelayProgressOpts {
            event_repo_id: Some("dest-repo".into()),
            event_dest_dir: Some("app".into()),
            event_created_paths: Some(vec!["app/a.txt".into()]),
            event_direction: Some(FileTransferDirection::WithinRepo),
            pct_offset: 0.0,
            pct_scale: 0.5,
            emit_terminal: false,
        };
        transform_relay_event(&mut ev, &leg_a);
        assert_eq!(ev.repo_id, "dest-repo");
        assert_eq!(ev.direction, FileTransferDirection::WithinRepo);
        assert_eq!(ev.dest_dir, "app");
        assert_eq!(ev.created_paths, vec!["app/a.txt".to_string()]);
        assert_eq!(ev.pct, Some(25.0));

        // The staging leg's terminal event must not retire the row:
        // it degrades to a transferring event at the scaled ceiling.
        ev.phase = FileTransferPhase::Done;
        ev.done = true;
        ev.pct = Some(100.0);
        transform_relay_event(&mut ev, &leg_a);
        assert!(!ev.done);
        assert_eq!(ev.phase, FileTransferPhase::Transferring);
        assert_eq!(ev.pct, Some(50.0));

        // The destination leg scales into the second half and keeps
        // its terminal event.
        let leg_b = RelayProgressOpts {
            pct_offset: 50.0,
            pct_scale: 0.5,
            ..RelayProgressOpts::default()
        };
        ev.phase = FileTransferPhase::Done;
        ev.done = true;
        ev.pct = Some(100.0);
        transform_relay_event(&mut ev, &leg_b);
        assert!(ev.done);
        assert_eq!(ev.phase, FileTransferPhase::Done);
        assert_eq!(ev.pct, Some(100.0));
    }

    #[test]
    fn repo_not_open_detection_matches_daemon_error() {
        assert!(is_repo_not_open("engine: repo not open: abc-123"));
        assert!(is_repo_not_open("repo not open: abc-123"));
        assert!(!is_repo_not_open("engine: invalid path or ref: x"));
        assert!(!is_repo_not_open("connection closed"));
    }

    #[test]
    fn repo_alias_resolution_follows_chains_and_ignores_unknown() {
        let state = HostConnections::default();
        // Unknown id resolves to itself.
        assert_eq!(resolve_repo_alias(&state, "live"), "live");
        // Two daemon lifetimes: a -> b -> c.
        {
            let mut aliases = state.repo_aliases.lock();
            aliases.insert("a".to_string(), "b".to_string());
            aliases.insert("b".to_string(), "c".to_string());
        }
        assert_eq!(resolve_repo_alias(&state, "a"), "c");
        assert_eq!(resolve_repo_alias(&state, "b"), "c");
        assert_eq!(resolve_repo_alias(&state, "c"), "c");
        // A corrupt cycle terminates instead of looping.
        {
            let mut aliases = state.repo_aliases.lock();
            aliases.insert("c".to_string(), "a".to_string());
        }
        let resolved = resolve_repo_alias(&state, "a");
        assert!(matches!(resolved.as_str(), "a" | "b" | "c"));
    }

    #[test]
    fn events_reach_every_stale_id_that_aliases_to_the_live_one() {
        let mut aliases = HashMap::new();
        // Two daemon lifetimes for one Checkout (a -> b -> c) and an
        // unrelated Checkout (x -> y).
        aliases.insert("a".to_string(), "b".to_string());
        aliases.insert("b".to_string(), "c".to_string());
        aliases.insert("x".to_string(), "y".to_string());
        // The live id is always first; both stale ids of that Checkout follow
        // (map iteration order is unspecified, so compare them as a set).
        let mut ids = frontend_repo_ids(&aliases, "c");
        assert_eq!(ids.remove(0), "c");
        ids.sort();
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
        // An unrelated live id sees only its own stale id.
        assert_eq!(
            frontend_repo_ids(&aliases, "y"),
            vec!["y".to_string(), "x".to_string()]
        );
        // An id with no alias history is emitted exactly once.
        assert_eq!(
            frontend_repo_ids(&aliases, "fresh"),
            vec!["fresh".to_string()]
        );
    }

    #[test]
    fn emit_for_repo_ids_rekeys_the_payload_per_id() {
        let mut aliases = HashMap::new();
        aliases.insert("stale".to_string(), "live".to_string());
        let seen: Mutex<Vec<(String, String, bool)>> = Mutex::new(Vec::new());
        let emitter = |name: String, payload: Value| {
            let repo = payload["repo_id"].as_str().unwrap_or("").to_string();
            let head_moved = payload["head_moved"].as_bool().unwrap_or(false);
            seen.lock().push((name, repo, head_moved));
        };
        emit_for_repo_ids(
            &aliases,
            "repo-changed",
            json!({"repo_id": "live", "head_moved": true, "full": false}),
            &emitter,
        );
        // One copy per frontend-visible id; every other field rides along.
        assert_eq!(
            seen.lock().clone(),
            vec![
                ("repo-changed".to_string(), "live".to_string(), true),
                ("repo-changed".to_string(), "stale".to_string(), true),
            ]
        );
        // An event without a repo id (terminal output) passes through once.
        seen.lock().clear();
        emit_for_repo_ids(
            &aliases,
            "terminal.exit",
            json!({"session_id": "s"}),
            &emitter,
        );
        assert_eq!(seen.lock().len(), 1);
    }

    #[test]
    fn record_opened_repo_populates_heal_maps() {
        let state = HostConnections::default();
        let resp = json!({
            "sessionId": "sess-1",
            "repoInfo": {"repo_id": "repo-9"}
        });
        record_opened_repo(&state, "host-1", "/tmp/repo", &resp);
        assert_eq!(
            state.repo_roots.lock().get("repo-9").map(String::as_str),
            Some("/tmp/repo")
        );
        assert_eq!(
            state.repo_sessions.lock().get("repo-9").map(String::as_str),
            Some("sess-1")
        );
        // Missing ids record nothing rather than panicking.
        record_opened_repo(&state, "host-1", "/tmp/other", &json!({}));
        assert_eq!(state.repo_roots.lock().len(), 1);
    }
}

/// What stands between a pairing challenge or a saved Host record and a
/// machine that merely answers at the address (the setup wizard dials
/// the address its SSH session reached; only the key and certificate
/// read over SSH say which machine that is).
#[cfg(test)]
mod pairing_identity_tests {
    use super::*;
    use crate::host::identity::{fingerprint_of_pubkey, Ed25519Identity};

    fn key() -> Ed25519Identity {
        Ed25519Identity::generate().unwrap()
    }

    fn ack_of(host: &Ed25519Identity) -> crate::mgp::HelloAck {
        serde_json::from_value(json!({
            "protocol": { "major": 1, "minor": 0 },
            "host_id": "host-1",
            "fingerprint": host.fingerprint(),
            "daemon_version": "0.0.0",
            "daemon_build": "test",
            "display_name": "Studio",
            "capabilities": [],
        }))
        .unwrap()
    }

    /// What a Host answering `pair.confirm` sends, signed by `signer`.
    fn answer(host: &Ed25519Identity, signer: &Ed25519Identity, client_id: &str) -> Value {
        let signed = format!("{client_id}:{}", "host-1");
        json!({
            "paired": true,
            "hostId": "host-1",
            "fingerprint": host.fingerprint(),
            "pubkeyB64": host.public_key_b64(),
            "signature": signer.sign_hex(signed.as_bytes()),
            "clientId": client_id,
            "grant": "viewer",
        })
    }

    #[test]
    fn a_presented_fingerprint_must_be_backed_by_the_expected_key() {
        let host = key();
        let other = key();
        let expected = ExpectedHost {
            fingerprint: &host.fingerprint(),
            pubkey_b64: &host.public_key_b64(),
            tls_spki_pin: "",
        };
        // The same fingerprint, however it is spelled.
        assert!(check_presented_host(&host.fingerprint(), &expected).is_ok());
        let bare: String = host
            .fingerprint()
            .chars()
            .filter(|c| *c != '-')
            .collect::<String>()
            .to_lowercase();
        assert!(check_presented_host(&bare, &expected).is_ok());
        // Another machine's fingerprint.
        let err = check_presented_host(&other.fingerprint(), &expected).unwrap_err();
        assert!(err.contains("fingerprint mismatch"), "{err}");
        // The right fingerprint, but the key known for the machine is
        // another: the claim is not backed.
        let mismatched = ExpectedHost {
            pubkey_b64: &other.public_key_b64(),
            ..expected
        };
        assert!(check_presented_host(&host.fingerprint(), &mismatched).is_err());
        // A fingerprint alone (no key known) is compared as before.
        let name_only = ExpectedHost {
            pubkey_b64: "",
            ..expected
        };
        assert!(check_presented_host(&host.fingerprint(), &name_only).is_ok());
        assert!(check_presented_host(&other.fingerprint(), &name_only).is_err());
        // First contact: nothing to check against.
        assert!(check_presented_host(&other.fingerprint(), &ExpectedHost::default()).is_ok());
    }

    #[test]
    fn a_confirm_answer_is_kept_only_when_signed_by_the_presented_host() {
        let host = key();
        let attacker = key();
        let ack = ack_of(&host);
        let client_id = "client-1";

        let kept = verified_host_pubkey(
            &answer(&host, &host, client_id),
            &ack,
            client_id,
            &ExpectedHost::default(),
        )
        .unwrap();
        assert_eq!(kept, host.public_key_b64());

        // Declares the attacker's key under the Host's fingerprint.
        let err = verified_host_pubkey(
            &answer(&attacker, &attacker, client_id),
            &ack,
            client_id,
            &ExpectedHost::default(),
        )
        .unwrap_err();
        assert!(err.contains("presented fingerprint"), "{err}");

        // A signature over another Client's pairing, replayed here.
        let replayed = {
            let mut v = answer(&host, &host, "client-2");
            v["clientId"] = json!(client_id);
            v
        };
        assert!(
            verified_host_pubkey(&replayed, &ack, client_id, &ExpectedHost::default()).is_err()
        );

        // Not signed at all.
        let mut unsigned = answer(&host, &host, client_id);
        unsigned.as_object_mut().unwrap().remove("signature");
        let err =
            verified_host_pubkey(&unsigned, &ack, client_id, &ExpectedHost::default()).unwrap_err();
        assert!(err.contains("no signature"), "{err}");

        // Names another Host than the one that presented itself.
        let mut renamed = answer(&host, &host, client_id);
        renamed["hostId"] = json!("host-2");
        let err =
            verified_host_pubkey(&renamed, &ack, client_id, &ExpectedHost::default()).unwrap_err();
        assert!(err.contains("another Host"), "{err}");
    }

    #[test]
    fn a_self_consistent_impostor_is_refused_when_the_hosts_key_is_known() {
        // A machine with its own key presenting its own fingerprint
        // throughout: consistent, but not the Host the owner's SSH
        // session reported.
        let host = key();
        let impostor = key();
        let expected = ExpectedHost {
            fingerprint: &host.fingerprint(),
            pubkey_b64: &host.public_key_b64(),
            tls_spki_pin: "ab12",
        };
        assert!(check_presented_host(&impostor.fingerprint(), &expected).is_err());
        let err = verified_host_pubkey(
            &answer(&impostor, &impostor, "client-1"),
            &ack_of(&impostor),
            "client-1",
            &expected,
        )
        .unwrap_err();
        assert!(err.contains("reported for this machine"), "{err}");
    }

    #[test]
    fn an_expected_key_must_decode() {
        let host = key();
        let expected = ExpectedHost {
            fingerprint: &fingerprint_of_pubkey(host.public_key()),
            pubkey_b64: "not base64!",
            tls_spki_pin: "",
        };
        let err = check_presented_host(&host.fingerprint(), &expected).unwrap_err();
        assert!(err.contains("could not be read"), "{err}");
    }
}
