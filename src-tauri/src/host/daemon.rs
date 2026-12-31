//! Host daemon (spec 01.2, 02): one process per Host user serving MGP over
//! the machine-local socket, direct-TCP/WSS (TLS 1.3), Broker stdio (via
//! `broker_main`), and outbound Relay. Owns Checkouts/Sessions and executes
//! every repo op Host-side through the WP0 services.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use ts_rs::TS;

/// Replay-buffered stream: bytes already read from the TLS stream are
/// served first, then the live stream — so request routing can peek the
/// first chunk without losing the WS handshake.
struct PrefixStream<S> {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: S,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for PrefixStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let pos = self.prefix.position();
        let remaining = self.prefix.get_ref().len() as u64 - pos;
        if remaining > 0 {
            let n = (remaining as usize).min(buf.remaining());
            let start = pos as usize;
            let data = self.prefix.get_ref()[start..start + n].to_vec();
            self.prefix.set_position(pos + n as u64);
            buf.put_slice(&data);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PrefixStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

use super::identity::{b64, sha256_hex, Ed25519Identity};
use super::pairing::{AccessGrant, AccessLevel, PairingStore};
use super::sessions::{file_sha256, Role, SessionError, SessionManager};
use crate::mgp::{
    accepts_peer_major, decode_body, encode_body, format_unix, frame_json, parse_json, utc_now_iso,
    Event, Frame, FrameDecoder, Hello, HelloAck, Request, Response, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};
use crate::repo::RepoManager;
use crate::services::{ForgeService, LocalWorkspaceService, WorkspaceService};

pub const DEFAULT_TCP_PORT: u16 = 9410;
pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Per-build fingerprint of this binary (minted by `build.rs` as
/// `MYGITUI_BUILD_ID`): reported in the Hello ack so a Client from a
/// different build can detect a stale same-version daemon and restart
/// it. `option_env!` keeps bare `cargo check`/docs builds working if
/// the build script env is ever absent.
pub const DAEMON_BUILD_ID: &str = match option_env!("MYGITUI_BUILD_ID") {
    Some(v) => v,
    None => "unknown",
};

pub struct Daemon {
    pub identity: Ed25519Identity,
    pub pairing: Arc<PairingStore>,
    pub sessions: Arc<SessionManager>,
    pub repos: Arc<RepoManager>,
    pub data_dir: PathBuf,
    /// session_id -> event subscribers
    subscribers: Mutex<HashMap<String, Vec<mpsc::Sender<Frame>>>>,
    /// checkout_id -> ephemeral RepoId (daemon-side)
    checkout_repo: Mutex<HashMap<String, crate::engine::types::RepoId>>,
    /// terminal_id -> pty master writer + child killer handle
    terminals: Arc<Mutex<HashMap<String, TerminalHandle>>>,
    pub actions: crate::actions::ActionRegistry,
    pub opencode: crate::opencode::OpenCodeServerRegistry,
    /// In-flight file transfers (transferId -> control flags). The desktop
    /// FileTransferRegistry stays Client-side; the daemon owns its own.
    pub transfers: Mutex<HashMap<String, Arc<crate::file_transfer::TransferFlags>>>,
    /// In-flight clone children (runId -> child) for clone_cancel.
    pub clones: Mutex<HashMap<String, Arc<Mutex<std::process::Child>>>>,
    /// Cancellation tokens for sessionless `host.cloneCheckout` runs
    /// (runId -> flag): `host.cloneCancel` flips the flag and the
    /// streaming git wait kills the child (ADR 0009 Phase 3).
    pub clone_tokens: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// Autofetch timer tasks per Session (spec 03.6): aborted on close.
    pub autofetch_tasks: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    pub next_op_id: std::sync::atomic::AtomicU64,
    /// Cancel flags for the cancellable StreamOpen streams (`log.pages`,
    /// `ai.http`), keyed by the connection that opened the stream and
    /// the stream id. Ids are each connection's own counter from 1, so
    /// a bare id is shared by every client on this Host: with it, one
    /// client's StreamClose could end another's walk (see `StreamKey`).
    /// A connection's end sets the flags of whatever it left in flight.
    pub stream_cancels: Mutex<HashMap<StreamKey, Arc<std::sync::atomic::AtomicBool>>>,
    /// Cancellation tokens for daemon-hosted AI jobs (run id -> flag).
    pub ai_job_cancels: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// Staged external-editor/mergetool copies (bufferId -> staging dir
    /// under <data>/editor-staging); removed on lock release (ADR 0006).
    pub editor_staging: Mutex<HashMap<String, PathBuf>>,
    /// Cancellation tokens for in-flight dispatched ops (op id -> flag).
    pub op_cancels: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// creds prompt answers waiting (requestId -> value)
    creds_answers: Arc<Mutex<HashMap<String, String>>>,
    /// Host resources/pressure sampler (ADR 0010): daemon-resident 5 s
    /// sampling behind the sessionless `host.resources` op.
    pub resources: Arc<super::resources::ResourceSampler>,
    pub display_name: String,
}

struct TerminalHandle {
    writer: Box<dyn std::io::Write + Send>,
    #[allow(dead_code)]
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    #[allow(dead_code)]
    master: Box<dyn portable_pty::MasterPty + Send>,
}

pub struct DaemonConfig {
    pub data_dir: PathBuf,
    pub tcp_port: u16,
    pub announce_mdns: bool,
    pub relay_url: Option<String>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let port = std::env::var("MYGITUI_HOST_TCP_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_TCP_PORT);
        Self {
            data_dir: super::host_data_dir(),
            tcp_port: port,
            announce_mdns: std::env::var("MYGITUI_HOST_NO_MDNS").is_err(),
            relay_url: std::env::var("MYGITUI_HOST_RELAY")
                .ok()
                .filter(|s| !s.is_empty()),
        }
    }
}

impl Daemon {
    pub fn new(config: &DaemonConfig) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&config.data_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(config.data_dir.join("logs")).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(config.data_dir.join("sessions")).map_err(|e| e.to_string())?;
        let identity = super::identity::load_host_identity()?;
        let display_name = identity
            .host_record()
            .map(|r| r.display_name.clone())
            .unwrap_or_else(|| "mygitui-host".to_string());
        Ok(Arc::new(Self {
            identity,
            pairing: Arc::new(PairingStore::new(&config.data_dir)),
            sessions: Arc::new(SessionManager::new(&config.data_dir)),
            repos: Arc::new(RepoManager::new()),
            data_dir: config.data_dir.clone(),
            subscribers: Mutex::new(HashMap::new()),
            checkout_repo: Mutex::new(HashMap::new()),
            terminals: Arc::new(Mutex::new(HashMap::new())),
            creds_answers: Arc::new(Mutex::new(HashMap::new())),
            actions: crate::actions::ActionRegistry::default(),
            opencode: crate::opencode::OpenCodeServerRegistry::default(),
            transfers: Mutex::new(HashMap::new()),
            autofetch_tasks: Mutex::new(HashMap::new()),
            clones: Mutex::new(HashMap::new()),
            clone_tokens: Mutex::new(HashMap::new()),
            op_cancels: Mutex::new(HashMap::new()),
            next_op_id: std::sync::atomic::AtomicU64::new(1),
            ai_job_cancels: Mutex::new(HashMap::new()),
            editor_staging: Mutex::new(HashMap::new()),
            stream_cancels: Mutex::new(HashMap::new()),
            resources: Arc::new(super::resources::ResourceSampler::new(
                config.data_dir.clone(),
            )),
            display_name,
        }))
    }

    pub fn host_info(&self) -> Value {
        json!({
            "hostId": self.identity.host_id(),
            "displayName": self.display_name,
            "fingerprint": self.identity.fingerprint(),
            "daemonVersion": DAEMON_VERSION,
            "protocol": {"major": PROTOCOL_MAJOR, "minor": PROTOCOL_MINOR},
            "endpoints": self.endpoints(),
            "capabilities": crate::mgp::CAPABILITIES,
            "pubkeyB64": self.identity.public_key_b64(),
            "rendezvousId": super::relay::rendezvous_id(self.identity.public_key()),
        })
    }

    fn endpoints(&self) -> Value {
        json!([
            {"transport": "local", "socketPath": local_socket_path().display().to_string()},
            {"transport": "tcp", "port": DEFAULT_TCP_PORT, "path": "/mgp"},
        ])
    }

    fn hello_ack(&self, challenge: Option<String>) -> HelloAck {
        HelloAck {
            protocol: crate::mgp::ProtocolVersion {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
            },
            host_id: self.identity.host_id(),
            fingerprint: self.identity.fingerprint(),
            daemon_version: DAEMON_VERSION.to_string(),
            daemon_build: DAEMON_BUILD_ID.to_string(),
            display_name: self.display_name.clone(),
            capabilities: crate::mgp::CAPABILITIES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            auth_challenge: challenge,
        }
    }

    fn broadcast(&self, session_id: &str, event: &Event) {
        let frame = match frame_json(crate::mgp::kind::EVENT, event.seq, event) {
            Ok(f) => f,
            Err(_) => return,
        };
        let subs = self.subscribers.lock();
        if let Some(list) = subs.get(session_id) {
            for tx in list {
                let _ = tx.try_send(frame.clone());
            }
        }
    }

    pub fn emit_event(
        &self,
        session_id: &str,
        kind: &str,
        data: Value,
    ) -> Result<Event, SessionError> {
        let event = self.sessions.append_event(session_id, kind, data)?;
        self.broadcast(session_id, &event);
        Ok(event)
    }

    /// (Re)start the autofetch timer for a Session from its Tier-1
    /// `autofetch.cadenceSecs` (0/absent = off). The timer is daemon-owned
    /// (spec 03.6): it keeps running across Client disconnects and stops
    /// only on Session close. Fetches run Host-side with the Host user's
    /// credentials and broadcast `git.changed` on success.
    pub fn start_autofetch(self: &Arc<Self>, session_id: &str) {
        self.stop_autofetch(session_id);
        let Some(tier1) = self.sessions.tier1(session_id) else {
            return;
        };
        let cadence = tier1
            .autofetch
            .get("cadenceSecs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if cadence == 0 {
            return;
        }
        let cadence = std::time::Duration::from_secs(cadence.max(5));
        let checkout_id = tier1.checkout_id.clone();
        let daemon = self.clone();
        let sid = session_id.to_string();
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(cadence).await;
                let Some(checkout) = daemon.sessions.checkout_by_id(&checkout_id) else {
                    break;
                };
                let root = checkout.path.clone();
                let repos = daemon.repos.clone();
                let fetched = tokio::task::spawn_blocking(move || {
                    let info = repos
                        .open_unwatched(Path::new(&root))
                        .map_err(|e| e.to_string())?;
                    let handle = repos.get(&info.repo_id).ok_or("repo vanished")?;
                    let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                    let repo = repo_arc.lock();
                    let opts = crate::engine::types::FetchOptions {
                        remote: "origin".to_string(),
                        prune: true,
                        refs: Vec::new(),
                        depth: None,
                        unshallow: None,
                    };
                    handle
                        .engine()
                        .fetch(&repo, &opts, &mut |_| {})
                        .map_err(|e| e.to_string())?;
                    Ok::<String, String>(info.repo_id.0.clone())
                })
                .await;
                match fetched {
                    Ok(Ok(repo_id)) => {
                        let now = crate::mgp::utc_now_iso();
                        if let Ok(mut t) = serde_json::to_value(
                            daemon
                                .sessions
                                .tier1(&sid)
                                .map(|t| t.autofetch)
                                .unwrap_or(json!({})),
                        ) {
                            let _ = t.as_object_mut().map(|o| {
                                o.insert("lastFetchAt".into(), json!(now));
                            });
                            let _ = daemon.sessions.update_tier1(&sid, json!({"autofetch": t}));
                        }
                        let _ = daemon.emit_event(
                            &sid,
                            "git.changed",
                            json!({"repo_id": repo_id, "paths": [], "head_moved": false, "full": false}),
                        );
                    }
                    Ok(Err(e)) => {
                        let _ = daemon.emit_event(
                            &sid,
                            "error.raised",
                            json!({"op": "autofetch", "message": e}),
                        );
                    }
                    Err(_) => break,
                }
            }
        });
        self.autofetch_tasks
            .lock()
            .insert(session_id.to_string(), handle.abort_handle());
    }

    pub fn stop_autofetch(&self, session_id: &str) {
        if let Some(handle) = self.autofetch_tasks.lock().remove(session_id) {
            handle.abort();
        }
    }

    /// Mint + register a cancellation token for one dispatched op.
    pub fn register_op(&self) -> (String, Arc<std::sync::atomic::AtomicBool>) {
        let n = self
            .next_op_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let op_id = format!("dop-{n:x}");
        let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.op_cancels.lock().insert(op_id.clone(), token.clone());
        (op_id, token)
    }

    pub fn unregister_op(&self, op_id: &str) {
        self.op_cancels.lock().remove(op_id);
    }

    fn subscribe(&self, session_id: &str, tx: &mpsc::Sender<Frame>) {
        self.subscribers
            .lock()
            .entry(session_id.to_string())
            .or_default()
            .push(tx.clone());
    }

    fn unsubscribe(&self, session_id: &str, tx: &mpsc::Sender<Frame>) {
        if let Some(list) = self.subscribers.lock().get_mut(session_id) {
            list.retain(|s| !s.same_channel(tx));
        }
    }
}

// ---------------------------------------------------------------------------
// Per-connection handling
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ConnState {
    /// Transmitted Noise static (X25519 form) for relay connections:
    /// `pair.begin` pubkeys must convert to this (peer binding, spec 02.5.3).
    noise_peer_x: Option<Vec<u8>>,
    client_id: Option<String>,
    client_name: Option<String>,
    auth_mode: String,
    authenticated: bool,
    transport: String,
    attached: HashSet<String>,
    /// pending > nonce bytes hex for paired challenge
    nonce_hex: Option<String>,
    /// Names this connection's streams (see `StreamKey`): fresh per
    /// connection, so it is not the client id — two connections of one
    /// client (a phone and a desktop) must not reach each other's
    /// streams either.
    stream_scope: String,
    /// Stream ids of this connection's terminals still in flight, so
    /// the connection's end can kill them.
    terminal_streams: HashSet<u64>,
    /// Registry keys of this connection's in-flight repository
    /// searches, so the connection's end can cancel them (the search
    /// dispatch runs on a spawned task with a cloned state).
    active_searches: Arc<Mutex<HashSet<String>>>,
}

/// A stream as its own connection names it. Stream ids are each
/// connection's counter from 1, so every client on a Host has a stream
/// 1; keyed by the id alone, one client's StreamClose could end
/// another's log walk or AI tunnel, and kill its terminal. Only the
/// connection that opened a stream can close it, write to it, or have
/// it cancelled when it goes away.
type StreamKey = (String, u64);

/// The `terminals` key of a stream-opened terminal (opaque to clients).
fn stream_terminal_key(scope: &str, stream_id: u64) -> String {
    format!("stream-{scope}-{stream_id}")
}

/// The cancel flag of a stream, registered under its connection. The
/// task running the stream removes the entry when it ends.
fn register_stream(
    daemon: &Daemon,
    scope: &str,
    stream_id: u64,
) -> Arc<std::sync::atomic::AtomicBool> {
    let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
    daemon
        .stream_cancels
        .lock()
        .insert((scope.to_string(), stream_id), token.clone());
    token
}

const PREAUTH_OPS: &[&str] = &["host.info", "pair.begin", "pair.confirm", "pair.status"];

/// Host-level ops that are deliberately Sessionless (ADR 0009 Phase 3):
/// clone-on-target runs BEFORE the target Checkout (and thus any
/// Session) exists, so the Observer gate's Driver-presence requirement
/// cannot apply. Trust instead comes from pairing: these ops are only
/// reachable post-auth (non-PREAUTH ops require an authenticated
/// connection at the conn layer), and a paired Client is already
/// trusted to open Sessions and run ops on every Checkout.
const SESSIONLESS_HOST_OPS: &[&str] = &[
    "host.cloneCheckout",
    "host.cloneCancel",
    "host.createDir",
    "host.resources",
    // Inter-host file relay (`host.fileRelay.v1` capability): the
    // Client streams bytes chunk-by-chunk for cross-machine paste
    // legs (Host↔Client staging). Path-based like clone/createDir —
    // reachable post-auth by a paired Client, which is already
    // trusted to open Sessions and run ops on every Checkout.
    "host.scanPaths",
    "host.readFileChunk",
    "host.writeFileChunk",
    "host.removePath",
    // Text clipboard transfer (Milestone 7, spec Q43): explicit
    // Client-initiated read/write of the Host OS clipboard. Host-
    // global state like the machine ops below → Full access via the
    // sessionless class; never synced in the background.
    "host.clipboardReadText",
    "host.clipboardWriteText",
    // Remote ADB control (Milestone 5/7, spec Q47): a paired Client
    // drives THIS Host's adb server/devices. Privileged (install/
    // pair/reboot class) → sessionless Full ops, plus the explicit
    // `adb_remote_enabled` Remote Access opt-in checked per arm.
    "host.adbSnapshot",
    "host.adbHistory",
    "host.adbDaemon",
    "host.adbConnect",
    "host.adbPair",
    "host.adbTcpip",
    "host.adbReboot",
    "host.adbPromptRsa",
    "host.adbScrcpyStart",
    "host.adbScrcpyStop",
    // Machine files screen (ADR 0011, host.machineFiles.v1):
    // arbitrary-path filesystem ops for the dual-pane screen, which
    // has no Checkout Session to attach to. Same paired trust class
    // as the relay ops above; Observer-only Clients are refused
    // mutating machine ops by the dispatch pre-check (observer-only
    // across every attached Session) and read-only ops are exempted
    // in is_mutating_op.
    "host.machineHomeDir",
    "host.machineListDir",
    "host.machineStat",
    "host.machineHash",
    "host.machineCreateEntry",
    "host.machineRename",
    "host.machineDelete",
    "host.machineCommitWrite",
    "host.machineChmod",
    "host.machineSetReadonly",
    "host.machineAclList",
    "host.machineAclApply",
    "host.machineAclRemove",
    // Daemon-managed opencode serve lifecycle (`ai.hostManagedServe`
    // dials these sessionless): Host-global state with no Checkout
    // Session to attach to. Mutating, so without this entry the
    // observer gate refused every remote start/stop; the grant
    // ladder still limits them to an unrestricted Full grant
    // (`op_requires_full`).
    "opencode_serve_start",
    "opencode_serve_stop",
];

pub async fn handle_connection(
    daemon: Arc<Daemon>,
    mut rx: mpsc::Receiver<Frame>,
    tx: mpsc::Sender<Frame>,
    transport: &str,
    noise_peer_x: Option<Vec<u8>>,
) {
    let mut state = ConnState {
        noise_peer_x,
        client_id: None,
        client_name: None,
        auth_mode: String::new(),
        authenticated: false,
        transport: transport.to_string(),
        attached: HashSet::new(),
        nonce_hex: None,
        stream_scope: uuid::Uuid::new_v4().to_string(),
        terminal_streams: HashSet::new(),
        active_searches: Arc::new(Mutex::new(HashSet::new())),
    };
    let mut greeted = false;
    while let Some(frame) = rx.recv().await {
        tracing::debug!(
            kind = frame.kind,
            id = frame.id,
            "mgp frame from client ({transport})"
        );
        match frame.kind {
            k if k == crate::mgp::kind::HELLO => {
                if !greeted {
                    match handle_hello(&daemon, &frame, &mut state, &tx).await {
                        Ok(()) => {
                            greeted = true;
                        }
                        Err(code) => {
                            let _ = tx
                                .send(
                                    frame_json(
                                        crate::mgp::kind::RESPONSE,
                                        frame.id,
                                        &Response::err(code, "hello refused"),
                                    )
                                    .unwrap_or(Frame {
                                        kind: 3,
                                        id: frame.id,
                                        payload: vec![],
                                    }),
                                )
                                .await;
                            return;
                        }
                    }
                } else {
                    // Second Hello carries the challenge signature.
                    let _ = handle_hello(&daemon, &frame, &mut state, &tx).await;
                }
            }
            k if k == crate::mgp::kind::REQUEST => {
                let req: Request = match parse_json(&frame) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ =
                            send_response(&tx, frame.id, Response::err("invalid", e.to_string()))
                                .await;
                        continue;
                    }
                };
                if !greeted {
                    let _ = send_response(
                        &tx,
                        frame.id,
                        Response::err("unauthenticated", "send Hello first"),
                    )
                    .await;
                    continue;
                }
                if !state.authenticated && !PREAUTH_OPS.contains(&req.op.as_str()) {
                    let _ = send_response(
                        &tx,
                        frame.id,
                        Response::err("unauthenticated", "pairing required"),
                    )
                    .await;
                    continue;
                }
                // Live revocation: a grant revoked/expired after Hello
                // loses authorization on the next frame; closing here
                // runs the detach cleanup below (ADR 0015). Only the
                // repair handshake ops stay reachable on a dead grant.
                if state.authenticated
                    && state.auth_mode != "local"
                    && !matches!(
                        req.op.as_str(),
                        "pair.begin" | "pair.confirm" | "pair.status"
                    )
                    && !daemon
                        .pairing
                        .is_authorized_remote(state.client_id.as_deref().unwrap_or(""))
                {
                    let _ = send_response(
                        &tx,
                        frame.id,
                        Response::err("unauthenticated", "access revoked or expired"),
                    )
                    .await;
                    break;
                }
                // Repository search may run for seconds on a large tree:
                // dispatch it off the frame loop so `repo_search_cancel`
                // and every other request on this connection keep
                // flowing (responses carry the request id, so replies may
                // arrive out of order).
                if req.op == "repo_search" {
                    let daemon = Arc::clone(&daemon);
                    let state = state.clone();
                    let tx = tx.clone();
                    let frame_id = frame.id;
                    tokio::spawn(async move {
                        let resp = dispatch(&daemon, &state, &req, &tx).await;
                        let _ = send_response(&tx, frame_id, resp).await;
                    });
                    continue;
                }
                let resp = dispatch(&daemon, &state, &req, &tx).await;
                let _ = send_response(&tx, frame.id, resp).await;
            }
            k if k == crate::mgp::kind::STREAM_OPEN => {
                if !state.authenticated {
                    continue;
                }
                handle_stream_open(daemon.clone(), &mut state, frame, tx.clone()).await;
            }
            k if k == crate::mgp::kind::STREAM_DATA => {
                if !state.authenticated {
                    continue;
                }
                // Terminal input is Full-access execution (ADR 0015);
                // repository-restricted grants never reach it.
                if state.auth_mode != "local" && !conn_allows_full(&daemon, &state) {
                    continue;
                }
                // Terminal input: payload is (terminalId is the stream id).
                write_terminal_input(&daemon, &state.stream_scope, frame.id, &frame.payload);
            }
            k if k == crate::mgp::kind::STREAM_CLOSE => {
                if !state.authenticated {
                    continue;
                }
                // Only this connection's own stream (see `StreamKey`).
                if let Some(flag) = daemon
                    .stream_cancels
                    .lock()
                    .get(&(state.stream_scope.clone(), frame.id))
                {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                kill_terminal(&daemon, &stream_terminal_key(&state.stream_scope, frame.id));
                state.terminal_streams.remove(&frame.id);
            }
            k if k == crate::mgp::kind::PING => {
                let pong = Frame {
                    kind: crate::mgp::kind::PONG,
                    id: frame.id,
                    payload: frame.payload.clone(),
                };
                let _ = tx.send(pong).await;
            }
            k if k == crate::mgp::kind::RESUME => {
                if !state.authenticated {
                    let _ = send_response(
                        &tx,
                        frame.id,
                        Response::err("unauthenticated", "pairing required"),
                    )
                    .await;
                    continue;
                }
                let params: crate::mgp::ResumeParams = match parse_json(&frame) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ =
                            send_response(&tx, frame.id, Response::err("invalid", e.to_string()))
                                .await;
                        continue;
                    }
                };
                match daemon.sessions.resume(&params.session_id, params.after_seq) {
                    Ok(events) => {
                        for ev in &events {
                            if let Ok(f) = frame_json(crate::mgp::kind::EVENT, ev.seq, ev) {
                                let _ = tx.send(f).await;
                            }
                        }
                        let _ = send_response(
                            &tx,
                            frame.id,
                            Response::ok(json!({"replayed": events.len()})),
                        )
                        .await;
                    }
                    Err(e) => {
                        let _ = send_response(&tx, frame.id, err_response(&e)).await;
                    }
                }
            }
            _ => {}
        }
    }
    // Transport drop: detach from every session (releases editor locks).
    for sid in &state.attached {
        daemon.unsubscribe(sid, &tx);
        if let Some(cid) = &state.client_id {
            daemon.sessions.detach(sid, cid);
        }
    }
    cancel_connection_streams(&daemon, &state);
}

/// Ends what a connection left in flight when it goes away (see
/// `StreamKey`). The tasks behind `log.pages` and `ai.http` only notice
/// a dead channel when they next try to send, which an idle proxy never
/// does — the cancel flag stops them now. A stream's terminal outlives
/// its reader too: the shell sees the closed pty as a hangup, which it
/// is free to ignore.
fn cancel_connection_streams(daemon: &Daemon, state: &ConnState) {
    {
        let cancels = daemon.stream_cancels.lock();
        for (key, flag) in cancels.iter() {
            if key.0 == state.stream_scope {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    for stream_id in &state.terminal_streams {
        kill_terminal(
            daemon,
            &stream_terminal_key(&state.stream_scope, *stream_id),
        );
    }
    // Searches dispatched off the frame loop would otherwise run to
    // completion for a client that has already gone.
    for key in state.active_searches.lock().iter() {
        crate::search::global_registry().cancel(key);
    }
}

async fn send_response(tx: &mpsc::Sender<Frame>, id: u64, resp: Response) {
    // Never drop a response silently: the connection writers skip
    // frames that fail the size-capped encode, so an oversized collect
    // (e.g. a 100k-commit `{pages}` payload) would leave the client
    // hanging on an id that never arrives. Check the serialized size
    // here and answer with a small `frame_too_large` error instead
    // (the fallback frame always fits).
    let failure: Option<String> = match frame_json(crate::mgp::kind::RESPONSE, id, &resp) {
        Ok(f) => {
            if f.payload.len() + 9 > crate::mgp::MAX_FRAME_BYTES {
                Some(format!(
                    "response of {} bytes exceeds the maximum frame size {}",
                    f.payload.len() + 9,
                    crate::mgp::MAX_FRAME_BYTES
                ))
            } else {
                let _ = tx.send(f).await;
                None
            }
        }
        Err(e) => Some(format!("response encode failed: {e}")),
    };
    if let Some(message) = failure {
        tracing::warn!(id, message, "sending frame_too_large fallback");
        let fallback = Response::err("frame_too_large", message);
        if let Ok(f) = frame_json(crate::mgp::kind::RESPONSE, id, &fallback) {
            let _ = tx.send(f).await;
        }
    }
}

fn err_response(e: &SessionError) -> Response {
    match e {
        SessionError::Busy(blockers) => Response::err_detail(
            "session_busy",
            "session has running work",
            json!({"blockers": blockers}),
        ),
        SessionError::ResumeGap { oldest } => Response::err_detail(
            "resume_gap",
            "event cursor pruned; request a fresh snapshot",
            json!({"oldestRetainedSeq": oldest}),
        ),
        SessionError::EditorLocked {
            holder,
            holder_name,
        } => Response::err_detail(
            "editor_locked",
            "buffer is being edited by another client",
            json!({"holder": holder, "holderName": holder_name}),
        ),
        SessionError::BufferConflict { base, current } => Response::err_detail(
            "buffer_conflict",
            "file changed on disk since the buffer was loaded",
            json!({"baseSha256": base, "currentSha256": current}),
        ),
        other => Response::err(other.code(), other.to_string()),
    }
}

async fn handle_hello(
    daemon: &Daemon,
    frame: &Frame,
    state: &mut ConnState,
    tx: &mpsc::Sender<Frame>,
) -> Result<(), &'static str> {
    let hello: Hello = match parse_json(frame) {
        Ok(h) => h,
        Err(e) => {
            tracing::debug!("handle_hello parse failed: {e}");
            return Err("invalid");
        }
    };
    tracing::debug!(major = hello.protocol.major, mode = %hello.auth_mode, transport = %state.transport, client = %hello.client_id, "handle_hello parsed");
    if !accepts_peer_major(hello.protocol.major) {
        return Err("protocol_version");
    }
    state.client_id = Some(hello.client_id.clone());
    state.client_name = Some(hello.client_name.clone());
    state.auth_mode = hello.auth_mode.clone();
    match hello.auth_mode.as_str() {
        "local" => {
            // Auto-pair is SAME-USER socket trust only: the direct local
            // endpoint. Broker-proxied (SSH) connections arrive labelled
            // "broker" and must complete paired challenge-response —
            // SSH credentials alone never drive the daemon API (spec
            // 02 §4.3, 07 §3a).
            if state.transport != "local" {
                return Err("unauthenticated");
            }
            let pubkey = hello.pubkey_ed25519.as_deref().unwrap_or("");
            if !super::pairing::pubkey_is_valid_b64(pubkey) {
                return Err("unauthenticated");
            }
            daemon
                .pairing
                .ensure_local(&hello.client_id, &hello.client_name, pubkey);
            state.authenticated = true;
            state.nonce_hex = None;
            let ack = daemon.hello_ack(None);
            let _ = tx
                .send(
                    frame_json(crate::mgp::kind::HELLO, frame.id, &ack)
                        .map_err(|_| "unauthenticated")?,
                )
                .await;
            Ok(())
        }
        "pairing" => {
            state.authenticated = false;
            let ack = daemon.hello_ack(None);
            let _ = tx
                .send(
                    frame_json(crate::mgp::kind::HELLO, frame.id, &ack)
                        .map_err(|_| "unauthenticated")?,
                )
                .await;
            Ok(())
        }
        "paired" => {
            // Unknown client, legacy pairing without an Access grant, or
            // an expired/revoked grant: no remote authorization (ADR
            // 0015). Re-checking per Hello also makes revocation live.
            if !daemon.pairing.is_authorized_remote(&hello.client_id) {
                // Unknown/unauthorized client: pairing flow guidance.
                let ack = daemon.hello_ack(None);
                let _ = tx
                    .send(
                        frame_json(crate::mgp::kind::HELLO, frame.id, &ack)
                            .map_err(|_| "unauthenticated")?,
                    )
                    .await;
                return Err("unauthenticated");
            }
            match &hello.signature {
                Some(sig_hex) => {
                    let nonce_hex = state.nonce_hex.clone().unwrap_or_default();
                    let nonce = super::identity::unhex(&nonce_hex).unwrap_or_default();
                    if daemon
                        .pairing
                        .verify_challenge(&hello.client_id, &nonce, sig_hex)
                    {
                        state.authenticated = true;
                        state.nonce_hex = None;
                        daemon.pairing.touch_seen(&hello.client_id);
                        let ack = daemon.hello_ack(None);
                        let _ = tx
                            .send(
                                frame_json(crate::mgp::kind::HELLO, frame.id, &ack)
                                    .map_err(|_| "unauthenticated")?,
                            )
                            .await;
                        Ok(())
                    } else {
                        Err("unauthenticated")
                    }
                }
                None => {
                    // Issue a nonce; client retries Hello with signature.
                    let mut buf = [0u8; 32];
                    use ring::rand::SecureRandom;
                    let _ = ring::rand::SystemRandom::new().fill(&mut buf);
                    let nonce_hex = super::identity::hex(&buf);
                    state.nonce_hex = Some(nonce_hex.clone());
                    let ack = daemon.hello_ack(Some(nonce_hex));
                    let _ = tx
                        .send(
                            frame_json(crate::mgp::kind::HELLO, frame.id, &ack)
                                .map_err(|_| "unauthenticated")?,
                        )
                        .await;
                    Ok(())
                }
            }
        }
        _ => Err("unauthenticated"),
    }
}

// ---------------------------------------------------------------------------
// Op dispatch
// ---------------------------------------------------------------------------

fn chat_append(daemon: &Daemon, session_id: &str, role: &str, content: &str) -> Result<(), String> {
    let mut tier1 = daemon
        .sessions
        .tier1(session_id)
        .ok_or_else(|| "unknown session".to_string())?;
    let mut chat = tier1.chat.clone();
    if !chat.is_object() {
        chat = json!({"messages": []});
    }
    let mut arr = chat["messages"].as_array().cloned().unwrap_or_default();
    arr.push(json!({"role": role, "content": content, "ts": utc_now_iso()}));
    chat["messages"] = json!(arr);
    tier1.chat = chat;
    daemon
        .sessions
        .update_tier1(session_id, json!({"chat": tier1.chat}))
        .map_err(|e| e.to_string())?;
    let _ = daemon.emit_event(
        session_id,
        "chat.message",
        json!({"role": role, "content": content}),
    );
    Ok(())
}

/// Minimal HTTP/1.1 JSON client for the loopback opencode serve:
/// Connection: close, Content-Length or chunked bodies, Basic auth,
/// cancel token polled between read chunks.
fn opencode_http_json(
    base_url: &str,
    method: &str,
    path: &str,
    body: &Value,
    password: &str,
    token: &std::sync::atomic::AtomicBool,
) -> Result<Value, String> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    let Some(rest) = base_url.strip_prefix("http://") else {
        return Err(format!("unsupported opencode serve URL: {base_url}"));
    };
    let hostport = rest.split('/').next().unwrap_or(rest);
    let addr = hostport
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| format!("cannot resolve {hostport}"))?;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))
        .map_err(|e| format!("connect opencode serve: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(200)))
        .ok();
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let auth = crate::host::identity::b64(format!("opencode:{password}").as_bytes());
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nAuthorization: Basic {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write opencode request: {e}"))?;
    let mut raw: Vec<u8> = Vec::new();
    loop {
        if token.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let mut buf = [0u8; 8192];
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(format!("read opencode response: {e}")),
        }
        // Complete once headers + Content-Length body are present.
        if let Some(header_end) = find_subslice(&raw, b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&raw[..header_end]).to_lowercase();
            if let Some(len) = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
            {
                if raw.len() >= header_end + 4 + len {
                    break;
                }
            }
        }
    }
    let header_end = find_subslice(&raw, b"\r\n\r\n").ok_or("opencode response missing headers")?;
    let status_line = String::from_utf8_lossy(&raw[..header_end]);
    let status: u32 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = status_line.to_lowercase();
    let mut body_bytes = raw[header_end + 4..].to_vec();
    if headers.contains("transfer-encoding: chunked") {
        body_bytes = dechunk(&body_bytes);
    }
    if !(200..300).contains(&status) {
        return Err(format!(
            "opencode {path} -> {status}: {}",
            String::from_utf8_lossy(&body_bytes)
        ));
    }
    serde_json::from_slice(&body_bytes).map_err(|e| format!("parse opencode response: {e}"))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = data;
    while let Some(nl) = find_subslice(rest, b"\r\n") {
        let size_str = String::from_utf8_lossy(&rest[..nl]).trim().to_string();
        let Ok(size) = usize::from_str_radix(size_str.split(';').next().unwrap_or("0"), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let start = nl + 2;
        let end = (start + size).min(rest.len());
        out.extend_from_slice(&rest[start..end]);
        rest = &rest[(end + 2).min(rest.len())..];
    }
    out
}

/// opencode_http_json with bounded retry while the serve reports
/// `503 service_starting` during boot warm-up.
fn opencode_http_json_retry(
    base_url: &str,
    method: &str,
    path: &str,
    body: &Value,
    password: &str,
    token: &std::sync::atomic::AtomicBool,
) -> Result<Value, String> {
    let mut last_err = String::new();
    for _ in 0..120 {
        if token.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        match opencode_http_json(base_url, method, path, body, password, token) {
            Ok(v) => return Ok(v),
            Err(e) if e.contains("503") || e.contains("service_starting") => {
                last_err = e;
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Err(e) => return Err(e),
        }
    }
    Err(format!("opencode {path} never became ready: {last_err}"))
}

/// Extract the latest assistant text from a session message list payload
/// (v2 shapes: bare array, {"data":[...]}, items carrying role at top level
/// or under "info", text under "parts" or "content").
fn extract_assistant_text(list: &Value) -> String {
    let items = if let Some(arr) = list.as_array() {
        arr
    } else if let Some(arr) = list["data"].as_array() {
        arr
    } else {
        return String::new();
    };
    let mut latest = String::new();
    for item in items {
        let role = item["role"]
            .as_str()
            .filter(|r| *r == "assistant")
            .or_else(|| item["type"].as_str().filter(|r| *r == "assistant"))
            .or_else(|| item["info"]["role"].as_str().filter(|r| *r == "assistant"));
        if role.is_none() {
            continue;
        }
        let text = extract_prompt_text(item);
        if !text.is_empty() {
            latest = text;
        }
    }
    latest
}

fn extract_prompt_text(resp: &Value) -> String {
    // opencode v2 wraps payloads in {"data": ...}.
    let resp = if resp["data"].is_object() {
        &resp["data"]
    } else {
        resp
    };
    if let Some(parts) = resp["parts"].as_array() {
        let text: Vec<&str> = parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect();
        if !text.is_empty() {
            return text.join("");
        }
    }
    if let Some(t) = resp["text"].as_str() {
        return t.to_string();
    }
    // Assistant message wrappers (content array) and other shapes.
    if let Some(content) = resp["content"].as_array() {
        let text: Vec<&str> = content
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect();
        if !text.is_empty() {
            return text.join("");
        }
    }
    String::new()
}

async fn run_ai_job(
    daemon: Arc<Daemon>,
    session_id: String,
    run_id: String,
    feature: String,
    prompt: String,
    root: std::path::PathBuf,
    token: Arc<std::sync::atomic::AtomicBool>,
) {
    let daemon2 = daemon.clone();
    let sid = session_id.clone();
    let rid = run_id.clone();
    let feat = feature.clone();
    let prompt2 = prompt.clone();
    let root2 = root.clone();
    let token2 = token.clone();
    let result = tokio::task::spawn_blocking(move || {
        run_ai_job_blocking(&daemon2, &feat, &prompt2, &root2, &token2).map_err(|e| e.to_string())
    })
    .await;
    let status = if token.load(std::sync::atomic::Ordering::Relaxed) {
        "cancelled"
    } else {
        match &result {
            Ok(Ok(_)) => "done",
            _ => "failed",
        }
    };
    match result {
        Ok(Ok(answer)) => {
            let _ = chat_append(&daemon, &session_id, "assistant", &answer);
            let _ = ai_job_update(
                &daemon,
                &session_id,
                &run_id,
                &feature,
                status,
                &json!({"answerChars": answer.chars().count()}),
            );
        }
        Ok(Err(e)) => {
            let _ = ai_job_update(
                &daemon,
                &session_id,
                &run_id,
                &feature,
                status,
                &json!({"error": e}),
            );
        }
        Err(e) => {
            let _ = ai_job_update(
                &daemon,
                &session_id,
                &run_id,
                &feature,
                "failed",
                &json!({"error": format!("ai job task failed: {e}")}),
            );
        }
    }
    daemon.ai_job_cancels.lock().remove(&run_id);
    let _ = (sid, rid);
}

fn run_ai_job_blocking(
    daemon: &Daemon,
    feature: &str,
    prompt: &str,
    root: &std::path::Path,
    token: &std::sync::atomic::AtomicBool,
) -> Result<String, String> {
    // 1) Ensure the daemon-managed opencode serve is running (idempotent).
    let state = daemon.opencode.start();
    let url = state.url.clone().ok_or_else(|| {
        state
            .error
            .clone()
            .unwrap_or_else(|| "opencode serve did not start".into())
    })?;
    let password = state.password.clone().unwrap_or_default();
    // 2) Create a session bound to the repository (the server itself runs
    //    from a neutral cwd; workspaces are addressed per request).
    let mut create_body = json!({"title": feature});
    if let Some(directory) = crate::opencode::normalize_directory(root) {
        create_body["location"] = json!({"directory": directory});
    }
    let created =
        opencode_http_json_retry(&url, "POST", "/api/session", &create_body, &password, token)?;
    let oc_session = created["data"]["id"]
        .as_str()
        .or_else(|| created["id"].as_str())
        .ok_or_else(|| format!("opencode session create returned no id: {created}"))?
        .to_string();
    // 3) Gather Host-side context and prompt.
    let context = match daemon.repos.open_unwatched(root) {
        Ok(info) => match daemon.repos.get(&info.repo_id) {
            Some(handle) => gather_ai_context(&handle)
                .map(|(t, _, _)| t)
                .unwrap_or_default(),
            None => String::new(),
        },
        Err(_) => String::new(),
    };
    let full_prompt = if context.is_empty() {
        prompt.to_string()
    } else {
        format!("{prompt}\n\nRepository context:\n{context}")
    };
    // v2 prompt is async: it returns the queued user message; the
    // assistant reply lands in the session message list. Poll it
    // (bounded, token-checked) until an assistant text part appears.
    let _prompt_resp = opencode_http_json_retry(
        &url,
        "POST",
        &format!("/api/session/{oc_session}/prompt"),
        &json!({"text": full_prompt}),
        &password,
        token,
    )?;
    let mut answer = String::new();
    for _ in 0..360 {
        if token.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let list = match opencode_http_json_retry(
            &url,
            "GET",
            &format!("/api/session/{oc_session}/message"),
            &json!(null),
            &password,
            token,
        ) {
            Ok(v) => v,
            Err(e) => {
                return Err(e);
            }
        };
        answer = extract_assistant_text(&list);
        if !answer.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if answer.is_empty() {
        return Err(format!("opencode prompt returned no text: {}", oc_session));
    }
    Ok(answer)
}

fn ai_job_update(
    daemon: &Daemon,
    session_id: &str,
    run_id: &str,
    feature: &str,
    status: &str,
    detail: &Value,
) -> Response {
    let Some(mut tier1) = daemon.sessions.tier1(session_id) else {
        return Response::err("session_not_found", "unknown session");
    };
    let mut ai = tier1.ai.clone();
    if !ai.is_object() {
        ai = json!({"jobs": {}});
    }
    if ai["jobs"].as_object().is_none() {
        ai["jobs"] = json!({});
    }
    let job = json!({
        "runId": run_id,
        "feature": feature,
        "status": status,
        "detail": detail,
        "updatedAt": utc_now_iso(),
    });
    ai["jobs"][run_id] = job.clone();
    tier1.ai = ai;
    match daemon
        .sessions
        .update_tier1(session_id, json!({"ai": tier1.ai}))
    {
        Ok(_) => {
            let _ = daemon.emit_event(session_id, "job.updated", job.clone());
            Response::ok(job)
        }
        Err(e) => err_response(&e),
    }
}

/// Single-shot AI context gathered Host-side (spec 03.6): status summary +
/// recent commits, so browser/remote Clients get identical context without
/// FE-side IPC gathering.
fn gather_ai_context(handle: &crate::repo::RepoHandle) -> Result<(String, usize, usize), String> {
    let repo_arc = handle.repo().map_err(|e| e.to_string())?;
    let repo = repo_arc.lock();
    let engine = handle.engine();
    let status = engine.status(&repo, None).map_err(|e| e.to_string())?;
    let filter = crate::engine::types::LogFilter::default();
    let (commits, _) = engine
        .log(&repo, &filter, 5, None)
        .map_err(|e| e.to_string())?;
    let mut text = format!("Repository: {}\n", handle.root.display());
    text.push_str(&format!("Changed entries: {}\n", status.entries.len()));
    for entry in status.entries.iter().take(20) {
        text.push_str(&format!("- {}\n", entry.path));
    }
    text.push_str("Recent commits:\n");
    for c in &commits {
        text.push_str(&format!("- {} {}\n", c.sha, c.summary));
    }
    Ok((text, status.entries.len(), commits.len()))
}

fn ai_context_op(daemon: &Daemon, p: &Value) -> Response {
    let handle = match repo_handle(daemon, p) {
        Ok(h) => h,
        Err(r) => return r,
    };
    match run_blocking(move || gather_ai_context(&handle)) {
        Ok((context, changed, recent)) => Response::ok(json!({
            "contextText": context,
            "changedEntries": changed,
            "recentCommits": recent,
        })),
        Err(e) => Response::err("engine", e),
    }
}

/// Resolve the live Session id for a daemon RepoId (repo_id -> checkout ->
/// Session), for op-progress routing when the request omitted sessionId.
fn session_for_repo(daemon: &Daemon, repo_id: &Value) -> Option<String> {
    let rid = repo_id.as_str()?;
    let checkout_id = daemon
        .checkout_repo
        .lock()
        .iter()
        .find(|(_cid, v)| v.0 == rid)
        .map(|(cid, _v)| cid.clone())?;
    daemon
        .sessions
        .list_sessions()
        .into_iter()
        .find(|s| s.checkout_id == checkout_id && !s.closed)
        .map(|s| s.session_id)
}

async fn dispatch(
    daemon: &Arc<Daemon>,
    state: &ConnState,
    req: &Request,
    tx: &mpsc::Sender<Frame>,
) -> Response {
    let p = &req.params;
    let client_id = state.client_id.clone().unwrap_or_default();
    // Machine-files Observer pre-check (ADR 0011): sessionless
    // mutating `host.machine*` ops bypass the Session gate below
    // (SESSIONLESS_HOST_OPS, like the relay), so refuse them here
    // when this Client is Observer-only across every attached
    // Session. Local-socket Clients are trusted without presence.
    // ADR 0015 grants are the authority for paired Clients: a Full
    // unrestricted grant already permits arbitrary-path ops in the
    // ladder below, so the pre-check must not also refuse the relay
    // lane (which dials sessionless) merely because the Client holds
    // an Observer repo Session — device-verified: SAF share-import
    // chunk writes landed but `host.machineCommitWrite` finish was
    // refused `forbidden_role`. Viewer/Developer grants still fail
    // the ladder with `forbidden_access`.
    if state.auth_mode != "local"
        && req.op.starts_with("host.machine")
        && is_mutating_op(&req.op)
        && client_is_observer_only(daemon, &client_id)
        && !conn_allows_full(daemon, state)
    {
        return err_response(&super::sessions::SessionError::ForbiddenRole);
    }
    // Access-grant ladder (ADR 0015): Host-enforced per paired Client,
    // independent of Session presence — a Viewer grant cannot mutate
    // even as an attached Driver, Developer cannot run terminals or
    // arbitrary-path ops, and a repository-restricted grant is confined
    // to its Checkout roots. Same-machine `local` Clients are trusted.
    // PREAUTH ops are exempt (pairing handshake itself).
    if state.auth_mode != "local" && state.authenticated && !PREAUTH_OPS.contains(&req.op.as_str())
    {
        let Some(grant) = conn_grant(daemon, state) else {
            return Response::err(
                "access_suspended",
                "remote access grant missing, expired or revoked",
            );
        };
        if !grant_allows_op(&grant, &req.op) {
            return Response::err(
                "forbidden_access",
                "access grant does not permit this operation",
            );
        }
        if grant.is_restricted_to_repos() {
            // Resolve the Checkout this op targets, when it has one.
            let (has_target, target) = target_checkout_path(daemon, req, p);
            if has_target
                && !target
                    .as_ref()
                    .is_some_and(|t| repo_scope_allows(&grant.repo_paths, t))
            {
                return Response::err(
                    "forbidden_access",
                    "repository is outside this client's access grant",
                );
            }
        }
    }
    // Observer gate (spec 03.5), fail closed: mutating Session ops from
    // non-local connections require an attached Driver. The Session is
    // resolved from the frame or the params (older Clients omit the frame
    // field); a mutating op with no resolvable Session is refused —
    // except pair.revoke, whose arm enforces local-or-self. Same-machine
    // `mode=local` Clients (owner GUI / host admin on the direct socket)
    // are trusted without presence.
    if state.auth_mode != "local"
        && is_mutating_op(&req.op)
        && !PREAUTH_OPS.contains(&req.op.as_str())
        && !SESSIONLESS_HOST_OPS.contains(&req.op.as_str())
        // Client-local ops (spec 04 C/F) are refused by classification in
        // dispatch below; the session gate would otherwise mask that
        // honest refusal behind a misleading forbidden_role.
        && !CLIENT_LOCAL_OPS.contains(&req.op.as_str())
    {
        let sid = req.session_id.clone().or_else(|| {
            p["sessionId"]
                .as_str()
                .or_else(|| p["session_id"].as_str())
                .map(str::to_string)
        });
        match &sid {
            Some(sid) => {
                if let Err(e) = daemon.sessions.assert_can_mutate(sid, &client_id) {
                    return err_response(&e);
                }
            }
            None if req.op != "pair.revoke" => {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            None => {}
        }
    }
    match req.op.as_str() {
        "host.info" => Response::ok(daemon.host_info()),
        "pair.status" => Response::ok(json!({
            "paired": daemon.pairing.is_paired(&client_id),
            "authorized": daemon.pairing.is_authorized_remote(&client_id),
            "grant": daemon.pairing.grant_for(&client_id),
            "fingerprint": daemon.identity.fingerprint(),
        })),
        "pair.begin" => {
            let cid = p["clientId"].as_str().unwrap_or(&client_id).to_string();
            let name = p["clientName"].as_str().unwrap_or("client").to_string();
            let pubkey = p["pubkeyEd25519"].as_str().unwrap_or("").to_string();
            if !super::pairing::pubkey_is_valid_b64(&pubkey) {
                return Response::err(
                    "invalid",
                    "pubkeyEd25519 must be base64 32-byte Ed25519 key",
                );
            }
            if let Some(peer_x) = &state.noise_peer_x {
                let claimed = super::identity::unb64(&pubkey).unwrap_or_default();
                match super::relay::ed_pub_to_x25519_pub(&claimed) {
                    Ok(converted) if converted.as_slice() == peer_x.as_slice() => {}
                    _ => {
                        return Response::err(
                            "unauthenticated",
                            "pair.begin pubkey does not match the relay tunnel peer",
                        )
                    }
                }
            }
            // QR pairing: a scanned challenge replaces the 6-digit
            // code — begin validates+consumes it (single-use, 5 min)
            // and binds the pending pairing to this Client's key; the
            // Client then confirms with the challenge as its code.
            // The challenge is never echoed back or displayed Host-side.
            if let Some(challenge) = p["qrChallenge"].as_str().filter(|s| !s.is_empty()) {
                return match daemon
                    .pairing
                    .begin_with_challenge(&cid, &name, &pubkey, challenge)
                {
                    Ok(()) => {
                        Response::ok(json!({"started": true, "expiresInSecs": 300, "viaQr": true}))
                    }
                    Err(e) => Response::err(e.code(), e.to_string()),
                };
            }
            match daemon.pairing.begin(&cid, &name, &pubkey) {
                Ok(code) => {
                    // Displayed Host-side only (admin CLI / GUI / display
                    // file). The code itself stays out of the log.
                    daemon.pairing.write_display(&name, &code);
                    tracing::warn!("pairing code displayed for {name} (expires in 300s)");
                    Response::ok(json!({"started": true, "expiresInSecs": 300}))
                }
                Err(e) => Response::err(e.code(), e.to_string()),
            }
        }
        "pair.confirm" => {
            let code = p["code"].as_str().unwrap_or("");
            match daemon.pairing.confirm(&client_id, code) {
                Ok(rec) => {
                    let sig = daemon.identity.sign_hex(
                        format!("{}:{}", rec.client_id, daemon.identity.host_id()).as_bytes(),
                    );
                    Response::ok(json!({
                        "paired": true,
                        "hostId": daemon.identity.host_id(),
                        "fingerprint": daemon.identity.fingerprint(),
                        "pubkeyB64": daemon.identity.public_key_b64(),
                        "signature": sig,
                        "clientId": rec.client_id,
                        // New approvals default to Viewer (ADR 0015);
                        // the Host owner raises it explicitly.
                        "grant": rec.grant,
                    }))
                }
                Err(e) => Response::err(e.code(), e.to_string()),
            }
        }
        "pair.revoke" => {
            if !state.authenticated {
                return Response::err("unauthenticated", "pairing required");
            }
            let target = p["clientId"].as_str().unwrap_or("");
            // Paired-driver only (spec 02 §2.5): the same-machine owner
            // Client (mode=local), or a Client revoking itself. A remote
            // paired Client cannot revoke other Clients.
            if state.auth_mode != "local" && target != client_id {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            let removed = daemon.pairing.revoke(target);
            Response::ok(json!({"revoked": removed}))
        }
        // Host-owner grant administration (ADR 0015): same-machine
        // `local` Clients only — a remote Client can never raise its
        // own grant. Also the review path for suspended legacy
        // pairings. Params: {clientId, level, repoPaths?, expiresAtUnix?,
        // unattended?}.
        "pair.setGrant" => {
            if state.auth_mode != "local" || !state.authenticated {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            let target = p["clientId"].as_str().unwrap_or("").to_string();
            let level = p["level"].as_str().and_then(AccessLevel::parse);
            let Some(level) = level else {
                return Response::err("invalid", "level must be viewer, developer or full");
            };
            let repo_paths: Vec<String> = p["repoPaths"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let grant = AccessGrant {
                level,
                repo_paths,
                expires_at_unix: p["expiresAtUnix"].as_u64(),
                unattended: p["unattended"].as_bool().unwrap_or(false),
            };
            if daemon.pairing.set_grant(&target, grant.clone()) {
                Response::ok(json!({"clientId": target, "grant": grant}))
            } else {
                Response::err("not_found", "unknown clientId")
            }
        }
        // Emergency: revoke every remote pairing at once. Live remote
        // connections re-check their grant on the next frame and are
        // disconnected; same-machine local access is preserved.
        "pair.revokeAll" => {
            if state.auth_mode != "local" || !state.authenticated {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            let removed = daemon.pairing.revoke_all_remote();
            Response::ok(json!({"revoked": removed}))
        }
        // Mint a one-time QR pairing challenge (Milestone 2): Host
        // owner only (same-machine local Client). The token is
        // returned once, for the Remote Access screen to render into
        // the Pairing QR payload; scanning it grants Viewer only.
        "pair.mintQrChallenge" => {
            if state.auth_mode != "local" || !state.authenticated {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            let challenge = daemon.pairing.mint_qr_challenge();
            Response::ok(json!({
                "challenge": challenge,
                "expiresInSecs": super::pairing::PAIR_CODE_TTL_SECS,
                // Goes into the QR with the challenge: a Client that pins
                // its dial to it reaches this Host or no one — a machine
                // at the same address cannot read the challenge.
                "tlsPin": super::identity::stored_tls_spki_fingerprint().unwrap_or_default(),
            }))
        }
        // Remote Access diagnostics + configuration (Milestone 2):
        // local-owner only — the client list and network config are
        // Host administration. setEnabled persists remote-access.json;
        // listeners rebind on daemon restart (`requiresRestart`).
        "remoteAccess.status" => {
            if state.auth_mode != "local" || !state.authenticated {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            Response::ok(remote_access_status(daemon))
        }
        "remoteAccess.setEnabled" => {
            if state.auth_mode != "local" || !state.authenticated {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            let enabled = p["enabled"].as_bool().unwrap_or(false);
            let mut cfg = super::remote_access::load(&daemon.data_dir);
            cfg.enabled = enabled;
            if let Some(port) = p["port"].as_u64().and_then(|v| u16::try_from(v).ok()) {
                if port != 0 {
                    cfg.port = port;
                }
            }
            if let Some(announce) = p["announceMdns"].as_bool() {
                cfg.announce_mdns = announce;
            }
            match super::remote_access::save(&daemon.data_dir, &cfg) {
                Ok(()) => Response::ok(remote_access_status(daemon)),
                Err(e) => Response::err("engine", e),
            }
        }
        "remoteAccess.setAdbEnabled" => {
            // Local-owner only (same gate as setEnabled): flipping the
            // remote-ADB opt-in is a Host-owner security setting.
            if state.auth_mode != "local" || !state.authenticated {
                return err_response(&super::sessions::SessionError::ForbiddenRole);
            }
            let enabled = p["enabled"].as_bool().unwrap_or(false);
            let mut cfg = super::remote_access::load(&daemon.data_dir);
            cfg.adb_remote_enabled = enabled;
            match super::remote_access::save(&daemon.data_dir, &cfg) {
                Ok(()) => Response::ok(remote_access_status(daemon)),
                Err(e) => Response::err("engine", e),
            }
        }
        "host.listSessions" => Response::ok(json!({"sessions": daemon.sessions.list_sessions()})),
        "host.listCheckouts" => {
            Response::ok(json!({"checkouts": daemon.sessions.list_checkouts()}))
        }
        // Clone-on-target (ADR 0009 Phase 3): sessionless by design —
        // see SESSIONLESS_HOST_OPS. Progress streams to THIS connection
        // as `clone.progress` events; cancellation rides runId tokens.
        "host.cloneCheckout" => {
            let daemon_c = daemon.clone();
            let params = p.clone();
            let tx_c = tx.clone();
            match run_blocking(move || host_clone_checkout_inner(&daemon_c, &params, &tx_c)) {
                Ok(resp) => resp,
                Err(e) => Response::err("engine", e),
            }
        }
        "host.cloneCancel" => {
            let run_id = sp(p, "runId");
            let cancelled = daemon
                .clone_tokens
                .lock()
                .get(&run_id)
                .map(|flag| {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                    true
                })
                .unwrap_or(false);
            Response::ok(json!({"cancelled": cancelled}))
        }
        "host.rename" => {
            let name = p["displayName"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                return Response::err("invalid", "displayName required");
            }
            // Persist into host.json displayName.
            let record_path = daemon.data_dir.join("identity/host.json");
            let mut value = super::read_json(&record_path).unwrap_or(json!({}));
            value["displayName"] = json!(name);
            let _ = super::write_json_atomic(&record_path, &value, false);
            Response::ok(json!({"displayName": name}))
        }
        "session.open" => session_open(daemon, state, p, tx).await,
        "session.attach" => session_attach(daemon, state, p, tx).await,
        "session.detach" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            daemon.sessions.detach(sid, &client_id);
            daemon.unsubscribe(sid, tx);
            Response::ok(json!({"detached": true}))
        }
        "session.close" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let force = p["force"].as_bool().unwrap_or(false);
            match daemon.sessions.close_session(sid, force) {
                Ok(()) => {
                    // Close kills work (spec 03 §2): PTY children owned by
                    // this Session are killed and its running AI jobs are
                    // cancelled via their tokens.
                    for tid in daemon.sessions.terminal_ids(sid) {
                        kill_terminal(daemon, &tid);
                    }
                    if let Some(tier1) = daemon.sessions.tier1(sid) {
                        if let Some(jobs) = tier1.ai.get("jobs").and_then(|j| j.as_object()) {
                            for (run_id, job) in jobs {
                                if matches!(job["status"].as_str(), Some("running" | "queued")) {
                                    if let Some(flag) = daemon.ai_job_cancels.lock().get(run_id) {
                                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                    }
                    daemon.stop_autofetch(sid);
                    Response::ok(json!({"closed": true}))
                }
                Err(e) => err_response(&e),
            }
        }
        "session.resume" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let after = p["afterSeq"].as_u64().unwrap_or(0);
            match daemon.sessions.resume(sid, after) {
                Ok(events) => Response::ok(
                    json!({"events": events, "lastSeq": daemon.sessions.last_seq(sid)}),
                ),
                Err(e) => err_response(&e),
            }
        }
        "session.updateTier1" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            // Clients may patch UI-owned slices only; chat/ai state is
            // daemon-owned (written via the ai.* ops / job runner).
            let mut patch = p["tier1"].clone();
            if let Some(obj) = patch.as_object_mut() {
                obj.retain(|k, _| matches!(k.as_str(), "ui" | "autofetch" | "bookmarks"));
            }
            match daemon.sessions.update_tier1(sid, patch) {
                Ok(t) => {
                    daemon.start_autofetch(sid);
                    Response::ok(json!(t))
                }
                Err(e) => err_response(&e),
            }
        }
        "presence.set" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let role = match p["role"].as_str() {
                Some("observer") => Role::Observer,
                Some("driver") => Role::Driver,
                _ => {
                    // focusedPath-only update.
                    let _ = daemon.emit_event(
                        sid,
                        "presence.changed",
                        json!({
                            "clientId": client_id,
                            "focusedPath": p["focusedPath"],
                            // Per-file Follow granularity (Q22): passthrough
                            // so followers can mirror the active file.
                            "focusedFile": p["focusedFile"],
                        }),
                    );
                    return Response::ok(json!({"ok": true}));
                }
            };
            match daemon.sessions.set_role(sid, &client_id, role) {
                Ok(()) => {
                    let _ = daemon.emit_event(
                        sid,
                        "presence.changed",
                        json!({
                            "clientId": client_id,
                            "role": p["role"],
                            "presence": daemon.sessions.presence(sid),
                        }),
                    );
                    Response::ok(json!({"role": p["role"]}))
                }
                Err(e) => err_response(&e),
            }
        }
        "approval.respond" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let aid = p["approvalId"].as_str().unwrap_or("");
            let decision = p["decision"].as_str().unwrap_or("");
            // Drivers only (enforced in respond_approval). A same-machine
            // local Client answering an approval reattaches as Driver
            // first (its presence does not survive a daemon restart).
            if state.auth_mode == "local" && daemon.sessions.role_of(sid, &client_id).is_none() {
                let _ = daemon.sessions.attach(
                    sid,
                    super::sessions::PresenceEntry {
                        client_id: client_id.clone(),
                        client_name: state
                            .client_name
                            .clone()
                            .unwrap_or_else(|| client_id.clone()),
                        role: Role::Driver,
                        attached_at: utc_now_iso(),
                        focused_path: None,
                        transport: display_transport(&state.transport),
                    },
                );
            }
            match daemon
                .sessions
                .respond_approval(sid, aid, &client_id, decision)
            {
                Ok(rec) => {
                    let _ = daemon.emit_event(
                        sid,
                        "approval.resolved",
                        json!({
                            "approvalId": aid, "decision": rec.status, "byClient": client_id,
                        }),
                    );
                    Response::ok(json!(rec))
                }
                Err(e) => err_response(&e),
            }
        }
        "editor.acquireLock" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let path = p["path"].as_str().unwrap_or("");
            let checkout_path = checkout_root_for_session(daemon, sid);
            let disk_sha = checkout_path
                .as_ref()
                .and_then(|root| file_sha256(&root.join(path)).ok())
                .unwrap_or_else(|| sha256_hex(b""));
            let disk_content_b64 = checkout_path
                .as_ref()
                .and_then(|root| std::fs::read(root.join(path)).ok())
                .map(|bytes| super::identity::b64(&bytes))
                .unwrap_or_default();
            match daemon.sessions.acquire_lock(
                sid,
                path,
                &client_id,
                state.client_name.as_deref().unwrap_or(&client_id),
                &disk_sha,
                &disk_content_b64,
            ) {
                Ok(buf) => {
                    let _ = daemon.emit_event(
                        sid,
                        "buffer.lock",
                        json!({
                            "bufferId": buf.buffer_id, "path": path,
                            "holder": client_id, "holderName": buf.lock_holder_name,
                        }),
                    );
                    Response::ok(json!(buf))
                }
                Err(e) => err_response(&e),
            }
        }
        "editor.releaseLock" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let bid = p["bufferId"].as_str().unwrap_or("");
            let _ = daemon.sessions.release_lock(sid, bid, &client_id);
            if let Some(dir) = daemon.editor_staging.lock().remove(bid) {
                let _ = std::fs::remove_dir_all(dir);
            }
            let _ = daemon.emit_event(sid, "buffer.lock", json!({"bufferId": bid, "holder": null}));
            Response::ok(json!({"released": true}))
        }
        "editor.writeBuffer" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let bid = p["bufferId"].as_str().unwrap_or("");
            let content = p["contentB64"].as_str().unwrap_or("");
            let force = p["force"].as_bool().unwrap_or(false);
            let checkout_path = checkout_root_for_session(daemon, sid);
            let buf_path = daemon
                .sessions
                .buffer_for_path(sid, p["path"].as_str().unwrap_or(""))
                .map(|b| b.path)
                .unwrap_or_default();
            let disk_sha = checkout_path
                .as_ref()
                .and_then(|root| file_sha256(&root.join(&buf_path)).ok())
                .unwrap_or_else(|| sha256_hex(b""));
            match daemon
                .sessions
                .write_buffer(sid, bid, &client_id, content, &disk_sha, force)
            {
                Ok(buf) => {
                    daemon.sessions.persist_buffer(sid, bid);
                    let _ = daemon.emit_event(
                        sid,
                        "buffer.updated",
                        json!({
                            "bufferId": bid, "path": buf.path, "updatedBy": client_id,
                        }),
                    );
                    Response::ok(json!(buf))
                }
                Err(e) => err_response(&e),
            }
        }
        "editor.saveBuffer" => {
            // Explicit Save: write buffer content to disk through the
            // WorkspaceService atomic write, then advance the base version.
            let sid = p["sessionId"].as_str().unwrap_or("");
            let path = p["path"].as_str().unwrap_or("");
            let Some(buf) = daemon.sessions.buffer_for_path(sid, path) else {
                return Response::err("session_not_found", "buffer not found");
            };
            let Some(root) = checkout_root_for_session(daemon, sid) else {
                return Response::err("session_not_found", "checkout not found");
            };
            // SHA-256 guard (spec 03.7): only the lock holder may save,
            // and only when the on-disk file still matches the buffer's
            // base version — a stale save is a buffer_conflict, never a
            // silent overwrite.
            if buf.lock_holder.as_deref() != Some(client_id.as_str()) {
                return Response::err_detail(
                    "editor_locked",
                    "buffer lock held by another client",
                    json!({"holder": buf.lock_holder, "holderName": buf.lock_holder_name}),
                );
            }
            let disk_sha = file_sha256(&root.join(path)).unwrap_or_else(|_| sha256_hex(b""));
            if disk_sha != buf.base_sha256 {
                return Response::err_detail(
                    "buffer_conflict",
                    "on-disk file changed since the buffer's base version",
                    json!({
                        "bufferId": buf.buffer_id, "path": path,
                        "baseSha256": buf.base_sha256, "diskSha256": disk_sha,
                    }),
                );
            }
            let content = super::identity::unb64(&buf.content_b64).unwrap_or_default();
            let ws = LocalWorkspaceService::new(root);
            match ws.write_file(path, &content, None) {
                Ok(_) => {
                    let new_sha = sha256_hex(&content);
                    daemon
                        .sessions
                        .mark_buffer_saved(sid, &buf.buffer_id, &new_sha);
                    daemon.sessions.persist_buffer(sid, &buf.buffer_id);
                    let _ = daemon.emit_event(
                        sid,
                        "buffer.saved",
                        json!({
                            "bufferId": buf.buffer_id, "path": path, "sha256": new_sha,
                        }),
                    );
                    Response::ok(json!({"saved": true, "sha256": new_sha}))
                }
                Err(e) => Response::err("io", e),
            }
        }
        "ai.chat.append" => {
            // Session-owned chat (spec 03.6): append to Tier-1 chat state
            // on the Host and broadcast. Provider calls themselves run
            // against the daemon-managed opencode serve (opencode_serve_*
            // ops) or Host-configured keys — never Client-side for remote
            // Checkouts.
            let sid = p["sessionId"].as_str().unwrap_or("");
            let message = p["message"].clone();
            // Clients may only append USER messages: assistant/system
            // entries are daemon/opencode-produced (spec 03.6) — a Client
            // must not be able to forge them into Tier-1 chat.
            if message["role"].as_str() != Some("user") {
                return Response::err("invalid", "clients may only append user-role chat messages");
            }
            let Some(mut tier1) = daemon.sessions.tier1(sid) else {
                return Response::err("session_not_found", "unknown session");
            };
            let mut chat = tier1.chat.clone();
            if !chat.is_object() {
                chat = json!({"messages": []});
            }
            let entry = json!({
                "role": message["role"],
                "content": message["content"],
                "ts": utc_now_iso(),
            });
            let mut arr = chat["messages"].as_array().cloned().unwrap_or_default();
            arr.push(entry.clone());
            let count = arr.len();
            chat["messages"] = json!(arr);
            tier1.chat = chat;
            match daemon
                .sessions
                .update_tier1(sid, json!({"chat": tier1.chat}))
            {
                Ok(_) => {
                    let _ = daemon.emit_event(sid, "chat.message", entry.clone());
                    Response::ok(json!({"appended": true, "count": count}))
                }
                Err(e) => err_response(&e),
            }
        }
        "ai.job.start" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let run_id =
                sp_opt(p, "runId").unwrap_or_else(|| format!("run_{}", uuid::Uuid::new_v4()));
            let feature = p["feature"].as_str().unwrap_or("ai");
            ai_job_update(daemon, sid, &run_id, feature, "queued", &json!({}))
        }
        "ai.job.update" => {
            let sid = p["sessionId"].as_str().unwrap_or("");
            let run_id = sp(p, "runId");
            let status = sp(p, "status");
            if run_id.is_empty() || status.is_empty() {
                return Response::err("invalid", "runId and status required");
            }
            // Terminal statuses are daemon-owned (set by ai.job.run):
            // Clients may only move jobs to queued/running + set detail.
            if matches!(status.as_str(), "done" | "failed" | "cancelled") {
                return Response::err("invalid", "terminal job statuses are daemon-owned");
            }
            ai_job_update(
                daemon,
                sid,
                &run_id,
                p["feature"].as_str().unwrap_or("ai"),
                &status,
                &p["detail"].clone(),
            )
        }
        "ai.context" => ai_context_op(daemon, p),
        "ai.job.run" => {
            // Daemon-hosted AI job (spec 03.6): executes against the
            // daemon-managed opencode serve with Host credentials and
            // Host-side context gathering; progress lands in Tier-1 jobs
            // + chat and broadcasts job.updated/chat.message events.
            let sid = p["sessionId"].as_str().unwrap_or("").to_string();
            let Some(root) = checkout_root_for_session(daemon, &sid) else {
                return Response::err("session_not_found", "unknown session");
            };
            let run_id =
                sp_opt(p, "runId").unwrap_or_else(|| format!("run_{}", uuid::Uuid::new_v4()));
            let feature = sp_opt(p, "feature").unwrap_or_else(|| "ai".to_string());
            let prompt = sp(p, "prompt");
            if prompt.trim().is_empty() {
                return Response::err("invalid", "prompt required");
            }
            let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
            daemon
                .ai_job_cancels
                .lock()
                .insert(run_id.clone(), token.clone());
            let _ = ai_job_update(daemon, &sid, &run_id, &feature, "running", &json!({}));
            let daemon2 = daemon.clone();
            let run_id2 = run_id.clone();
            let sid2 = sid.clone();
            let feature2 = feature.clone();
            tauri::async_runtime::spawn(async move {
                run_ai_job(daemon2, sid2, run_id2, feature2, prompt, root, token).await;
            });
            Response::ok(json!({"runId": run_id, "status": "running"}))
        }
        "ai.job.cancel" => {
            let run_id = sp(p, "runId");
            let cancelled = daemon
                .ai_job_cancels
                .lock()
                .get(&run_id)
                .map(|flag| {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    true
                })
                .unwrap_or(false);
            Response::ok(json!({"cancelled": cancelled}))
        }
        "creds.promptAnswer" => {
            let rid = p["requestId"].as_str().unwrap_or("").to_string();
            let value = p["value"].as_str().unwrap_or("").to_string();
            daemon.creds_answers.lock().insert(rid.clone(), value);
            Response::ok(json!({"answered": rid}))
        }
        "host.listDir" => {
            // In-app Host path picker backing op (spec 04.1.1). An
            // empty path asks for the picker's start folder — the Host
            // user's home (the phone folder picker's machine-home
            // step) — and the response carries the resolved path.
            let requested = p["path"].as_str().unwrap_or("");
            // The sibling `host.machineListDir` lane resolves home via
            // `local_home()` (HOME, else USERPROFILE on Windows) —
            // reading HOME alone opened a Windows Host without it at
            // the drive root instead of the user profile.
            let abs = if requested.trim().is_empty() || requested == "~" {
                crate::machine_files::local_home()
            } else {
                requested.to_string()
            };
            let ws = LocalWorkspaceService::new(PathBuf::from("/"));
            match ws.list_dir_absolute(Path::new(&abs)) {
                Ok(entries) => Response::ok(json!({
                    "path": abs,
                    // The listing may be capped before the .git entry.
                    "isCheckout": Path::new(&abs).join(".git").exists(),
                    "entries": entries.iter().map(|(path, is_dir)| json!({"path": path, "isDir": is_dir})).collect::<Vec<_>>(),
                })),
                Err(e) => Response::err("invalid", e),
            }
        }
        "host.createDir" => {
            // Picker "new folder" backing op (spec 04.1.1):
            // sessionless like host.listDir/clone (SESSIONLESS_HOST_OPS)
            // — the picker runs before any Session exists.
            let abs = p["path"].as_str().unwrap_or("");
            match host_create_dir(abs) {
                Ok(()) => Response::ok(json!({"path": abs})),
                Err(e) => Response::err("invalid", e),
            }
        }
        // ---- Inter-host file relay (host.fileRelay.v1) ----
        // Chunked byte lane for cross-machine paste: the Client
        // orchestrates (scan → per-file read/write chunks) so one
        // transfer can span Host↔Client staging legs with unified
        // progress/cancel in the Client process. All four ops are
        // sessionless (SESSIONLESS_HOST_OPS), absolute-path based.
        "host.scanPaths" => {
            let paths = vstr(p, "paths");
            let skip_git = bparam(p, "skipGit", true);
            match run_blocking(move || relay_scan_paths(&paths, skip_git)) {
                Ok(entries) => Response::ok(json!({
                    "entries": entries.iter().map(|e| json!({
                        "path": e.path,
                        "isDir": e.is_dir,
                        "size": e.size,
                        "mode": e.mode,
                        "modifiedMs": e.modified_ms,
                    })).collect::<Vec<_>>(),
                })),
                Err(e) => Response::err("io", e),
            }
        }
        "host.readFileChunk" => {
            let path = sp(p, "path");
            let offset = uparam(p, "offset", 0);
            let length = uparam(p, "length", 256 * 1024) as usize;
            match run_blocking(move || relay_read_chunk(&path, offset, length)) {
                Ok((bytes, size)) => Response::ok(json!({
                    "contentB64": super::identity::b64(&bytes),
                    "size": size,
                })),
                Err(e) => Response::err("io", e),
            }
        }
        "host.writeFileChunk" => {
            let path = sp(p, "path");
            let offset = uparam(p, "offset", 0);
            let create_parents = bparam(p, "createParents", false);
            let truncate = bparam(p, "truncate", false);
            let mode = p["mode"].as_u64().map(|m| m as u32);
            let bytes = match super::identity::unb64(&sp(p, "contentB64")) {
                Ok(b) => b,
                Err(e) => {
                    return Response::err("invalid", format!("contentB64 is not valid base64: {e}"))
                }
            };
            let written = bytes.len() as u64;
            match run_blocking(move || {
                relay_write_chunk(&path, offset, &bytes, create_parents, truncate, mode)
            }) {
                Ok(size) => Response::ok(json!({"written": written, "size": size})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.removePath" => {
            let path = sp(p, "path");
            let recursive = bparam(p, "recursive", false);
            match run_blocking(move || relay_remove_path(&path, recursive)) {
                Ok(removed) => Response::ok(json!({"removed": removed})),
                Err(e) => Response::err("io", e),
            }
        }
        // ---- Text clipboard (Milestone 7, spec Q43) ----
        // Explicit actions only (no sync): a paired Full Client reads
        // the Host clipboard into its own, or sends its clipboard
        // text to the Host. Headless daemons error cleanly.
        "host.clipboardReadText" => match super::clipboard::read_text() {
            Ok(text) => Response::ok(json!({"text": text})),
            Err(e) => Response::err("internal", e),
        },
        "host.clipboardWriteText" => {
            let text = sp(p, "text");
            match super::clipboard::write_text(&text) {
                Ok(()) => Response::ok(json!(true)),
                Err(e) => Response::err("internal", e),
            }
        }
        // ---- Remote ADB (Milestone 5/7, spec Q47) ----
        // A paired Full Client drives this Host's adb server. Every arm
        // first checks the explicit `adb_remote_enabled` opt-in; the
        // work itself is the same `crate::adb` core the local Tauri
        // commands wrap, run blocking like the machine-file arms.
        "host.adbSnapshot" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                match run_blocking(|| Ok(crate::adb::snapshot_sync())) {
                    Ok(snap) => Response::ok(json!(snap)),
                    Err(e) => Response::err("engine", e),
                }
            }
        }
        "host.adbHistory" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                Response::ok(json!(crate::adb::history()))
            }
        }
        "host.adbDaemon" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                match p["action"].as_str() {
                    Some("start") => {
                        adb_op_response(run_blocking(|| Ok(crate::adb::op_daemon_start())))
                    }
                    Some("restart") => {
                        adb_op_response(run_blocking(|| Ok(crate::adb::op_daemon_restart())))
                    }
                    Some("kill") => {
                        adb_op_response(run_blocking(|| Ok(crate::adb::op_daemon_kill())))
                    }
                    _ => Response::err(
                        "invalid",
                        "host.adbDaemon action must be start|restart|kill",
                    ),
                }
            }
        }
        "host.adbConnect" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let address = sp(p, "address");
                adb_op_response(run_blocking(move || Ok(crate::adb::op_connect(&address))))
            }
        }
        "host.adbPair" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let address = sp(p, "address");
                let code = sp(p, "code");
                adb_op_response(run_blocking(move || {
                    Ok(crate::adb::op_pair(&address, &code))
                }))
            }
        }
        "host.adbTcpip" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let serial = sp(p, "serial");
                adb_op_response(run_blocking(move || Ok(crate::adb::op_tcpip(&serial))))
            }
        }
        "host.adbReboot" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let serial = sp(p, "serial");
                adb_op_response(run_blocking(move || Ok(crate::adb::op_reboot(&serial))))
            }
        }
        "host.adbPromptRsa" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let serial = sp(p, "serial");
                adb_op_response(run_blocking(move || Ok(crate::adb::op_prompt_rsa(&serial))))
            }
        }
        "host.adbScrcpyStart" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let serial = sp(p, "serial");
                adb_op_response(run_blocking(move || {
                    Ok(crate::adb::op_scrcpy_start(&serial))
                }))
            }
        }
        "host.adbScrcpyStop" => {
            if !adb_remote_enabled(daemon) {
                Response::err(
                    "adb_remote_disabled",
                    "Remote ADB is disabled on this Host — enable it in Remote Access settings",
                )
            } else {
                let serial = sp(p, "serial");
                adb_op_response(run_blocking(move || {
                    Ok(crate::adb::op_scrcpy_stop(&serial))
                }))
            }
        }
        // ---- Machine files (host.machineFiles.v1, ADR 0011) ----
        // Arbitrary-path filesystem ops backing the dual-pane screen.
        // Implementations reuse the Client-process local lane
        // (`crate::machine_files`) — this process's filesystem is the
        // Host's. All sessionless (SESSIONLESS_HOST_OPS); mutating ops
        // additionally pass the Observer-only pre-check above.
        "host.machineHomeDir" => Response::ok(json!({
            "path": crate::machine_files::local_home(),
        })),
        "host.machineListDir" => {
            let raw = sp(p, "path");
            match run_blocking(move || {
                let dir = if raw.trim().is_empty() || raw == "~" {
                    crate::machine_files::normalize_absolute(&crate::machine_files::local_home())
                } else {
                    crate::machine_files::normalize_absolute(&raw)
                }?;
                crate::machine_files::local_list(&dir)
            }) {
                Ok(listing) => match serde_json::to_value(&listing) {
                    Ok(v) => Response::ok(v),
                    Err(e) => Response::err("internal", e.to_string()),
                },
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineStat" => {
            let raw = sp(p, "path");
            // The content kind rides along (ADR 0020): one bounded head read.
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::local_stat_info(&path)
            }) {
                Ok(info) => match serde_json::to_value(&info) {
                    Ok(v) => Response::ok(v),
                    Err(e) => Response::err("internal", e.to_string()),
                },
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineHash" => {
            let raw = sp(p, "path");
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::local_hash(&path)
            }) {
                Ok(hex) => Response::ok(json!({"sha256": hex})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineCreateEntry" => {
            let raw = sp(p, "path");
            let kind = match p["kind"].as_str().unwrap_or("file") {
                "dir" => crate::workspace::NewEntryKind::Dir,
                "file" => crate::workspace::NewEntryKind::File,
                other => {
                    return Response::err("invalid", format!("unknown kind `{other}`"));
                }
            };
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::local_create(&path, kind)
            }) {
                Ok(()) => Response::ok(json!({"created": true})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineRename" => {
            let raw = sp(p, "path");
            let new_raw = sp(p, "newPath");
            let overwrite = bparam(p, "overwrite", false);
            match run_blocking(move || {
                let src = crate::machine_files::normalize_absolute(&raw)?;
                let dst = crate::machine_files::normalize_absolute(&new_raw)?;
                crate::machine_files::local_rename(&src, &dst, overwrite)
            }) {
                Ok(()) => Response::ok(json!({"renamed": true})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineDelete" => {
            let raw = sp(p, "path");
            let recursive = bparam(p, "recursive", false);
            match run_blocking(move || machine_delete(&raw, recursive)) {
                Ok(()) => Response::ok(json!({"deleted": true})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineCommitWrite" => {
            let temp = sp(p, "tempPath");
            let dest = sp(p, "destPath");
            let expected = p["expectedMtimeMs"].as_u64();
            let mode = p["mode"].as_u64().map(|m| m as u32);
            match run_blocking(move || machine_commit_write(&temp, &dest, expected, mode)) {
                Ok(info) => match serde_json::to_value(&info) {
                    Ok(v) => Response::ok(v),
                    Err(e) => Response::err("internal", e.to_string()),
                },
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineChmod" => {
            let raw = sp(p, "path");
            let mode = uparam(p, "mode", 0) as u32;
            let recursive = bparam(p, "recursive", false);
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::local_chmod(&path, mode, recursive)
            }) {
                Ok(changed) => Response::ok(json!({"changed": changed})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineSetReadonly" => {
            let raw = sp(p, "path");
            let readonly = bparam(p, "readonly", false);
            let recursive = bparam(p, "recursive", false);
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::local_set_readonly(&path, readonly, recursive)
            }) {
                Ok(changed) => Response::ok(json!({"changed": changed})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineAclList" => {
            let raw = sp(p, "path");
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::acl_list_local(&path)
            }) {
                Ok(entries) => match serde_json::to_value(&entries) {
                    Ok(v) => Response::ok(json!({"entries": v})),
                    Err(e) => Response::err("internal", e.to_string()),
                },
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineAclApply" => {
            let raw = sp(p, "path");
            let principal = sp(p, "principal");
            let rights = sp(p, "rights");
            let deny = bparam(p, "deny", false);
            let recursive = bparam(p, "recursive", false);
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::acl_apply_local(&path, &principal, &rights, deny, recursive)
            }) {
                Ok(changed) => Response::ok(json!({"changed": changed})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.machineAclRemove" => {
            let raw = sp(p, "path");
            let principal = sp(p, "principal");
            let deny = bparam(p, "deny", false);
            let recursive = bparam(p, "recursive", false);
            match run_blocking(move || {
                let path = crate::machine_files::normalize_absolute(&raw)?;
                crate::machine_files::acl_remove_local(&path, &principal, deny, recursive)
            }) {
                Ok(changed) => Response::ok(json!({"changed": changed})),
                Err(e) => Response::err("io", e),
            }
        }
        "host.resources" => {
            // Live Host resources + pressure (ADR 0010): sessionless
            // read (SESSIONLESS_HOST_OPS) — the footer chip polls it for
            // the active Tab's Host, including before/without any
            // Session. `path` optionally names the active Checkout on
            // this Host so `storage` is that Checkout's volume.
            let path = p["path"].as_str();
            match serde_json::to_value(daemon.resources.snapshot(path)) {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err("internal", e.to_string()),
            }
        }
        other => {
            let (op_id, token) = daemon.register_op();
            let repo_id_val = p["repo_id"].clone();
            // Resolve the Session for progress routing when the caller
            // did not carry one explicitly (browser clients often omit
            // it; the repo_id -> checkout -> Session mapping is daemon-side).
            let eff_sid = req
                .session_id
                .clone()
                .or_else(|| session_for_repo(daemon, &repo_id_val));
            // Progress parity with the in-process lane (QA2-#6/#15/#21):
            // queue-dispatched READS emit no started/done events there, so
            // a read failure surfaces only as the command error — never as
            // an OpStore error toast the caller's own catch cannot
            // suppress, and never as a stuck status-bar chip. Mutations
            // keep the wrapper pair (net ops additionally stream their own
            // intermediate progress under the same op_id).
            let emit_progress = is_mutating_op(other);
            if emit_progress {
                if let Some(sid) = &eff_sid {
                    let _ = daemon.emit_event(
                        sid,
                        "op.progress",
                        json!({
                            "repo_id": repo_id_val,
                            "op_id": op_id,
                            "kind": other,
                            "message": "running",
                            "pct": null,
                            "done": false,
                            "error": null,
                            "outcome": null,
                        }),
                    );
                }
            }
            let mut resp = dispatch_engine_op(
                daemon,
                other,
                p,
                req.session_id.clone(),
                token.clone(),
                op_id.clone(),
                &DispatchCaller {
                    client_id: &client_id,
                    client_name: state.client_name.as_deref(),
                    auth_mode: &state.auth_mode,
                    active_searches: &state.active_searches,
                },
            )
            .await;
            daemon.unregister_op(&op_id);
            if let Some(error) = &mut resp.error {
                attach_git_recovery(other, p, error);
            }
            if emit_progress {
                if let Some(sid) = &eff_sid {
                    // Format the done-error exactly as the caller receives
                    // it (`format_response_error`: "{code}: {message}" or
                    // the JSON envelope) so the OpStore toast text matches
                    // the caller's own toast byte-for-byte and the toast
                    // coalescer merges the pair into one (QA2-#8).
                    let format_err = |resp: &Response| {
                        resp.error
                            .as_ref()
                            .map(crate::host::client::format_response_error)
                    };
                    let (outcome, error) = if resp.ok {
                        ("completed", None)
                    } else if token.load(std::sync::atomic::Ordering::Relaxed) {
                        ("cancelled", format_err(&resp))
                    } else {
                        ("failed", format_err(&resp))
                    };
                    let _ = daemon.emit_event(
                        sid,
                        "op.progress",
                        json!({
                            "repo_id": repo_id_val,
                            "op_id": op_id,
                            "kind": other,
                            "message": "done",
                            "pct": null,
                            "done": true,
                            "error": error,
                            "outcome": outcome,
                        }),
                    );
                }
            }
            resp
        }
    }
}

/// True when `client_id` is attached as Observer to at least one
/// Session on this Host and as Driver to none. Machine-files
/// mutating ops (sessionless, ADR 0011) refuse Observer-only
/// Clients; a paired Client attached nowhere yet (the standalone
/// screen before any Tab) keeps the relay ops' paired trust.
fn client_is_observer_only(daemon: &Daemon, client_id: &str) -> bool {
    let mut seen_observer = false;
    for summary in daemon.sessions.list_sessions() {
        match daemon.sessions.role_of(&summary.session_id, client_id) {
            Some(Role::Driver) => return false,
            Some(Role::Observer) => seen_observer = true,
            None => {}
        }
    }
    seen_observer
}

/// Ops that execute on the Host outside any single Checkout's Session
/// trust, touch arbitrary Host paths, run terminals, or administer the
/// machine. ADR 0015: Full access only, and never for a
/// repository-restricted grant (unrestricted shell cannot be confined
/// to one repository). `host.resources` stays read-level (sampled,
/// read-only) so Viewer dashboards keep working.
///
/// `ai.job.run` is here for the reason `ai.http` is (see the stream
/// handler): it runs a client-written prompt on the daemon-managed
/// opencode serve with the Host user's privileges, which no
/// repository-scoped grant can confine.
fn op_requires_full(op: &str) -> bool {
    SESSIONLESS_HOST_OPS.contains(&op) && op != "host.resources"
        || op.starts_with("host.machine")
        || matches!(
            op,
            "host.cloneCheckout"
                | "host.cloneCancel"
                | "host.rename"
                | "pair.setGrant"
                | "pair.revokeAll"
                | "pair.mintQrChallenge"
                | "remoteAccess.status"
                | "remoteAccess.setEnabled"
                | "remoteAccess.setAdbEnabled"
                | "pty_create"
                | "pty_write"
                | "pty_resize"
                | "pty_kill"
                | "opencode_serve_start"
                | "opencode_serve_stop"
                | "ai.job.run"
        )
}

/// Pure grant ladder for one op (ADR 0015 presets): reads need any
/// grant, mutating ops need Developer+, `op_requires_full` ops need
/// Full and an unrestricted (whole-Host) grant.
fn grant_allows_op(grant: &AccessGrant, op: &str) -> bool {
    if op_requires_full(op) {
        return grant.is_unrestricted_full();
    }
    if is_mutating_op(op) {
        return grant.level.allows_mutate();
    }
    true
}

/// Effective grant for a connection: same-machine `local` is trusted
/// (Full, no ladder); remote connections must hold a live grant.
fn conn_grant(daemon: &Daemon, state: &ConnState) -> Option<AccessGrant> {
    if state.auth_mode == "local" {
        return Some(AccessGrant::full());
    }
    daemon
        .pairing
        .grant_for(state.client_id.as_deref().unwrap_or(""))
}

fn conn_allows_full(daemon: &Daemon, state: &ConnState) -> bool {
    conn_grant(daemon, state).is_some_and(|g| g.is_unrestricted_full())
}

/// Repository-scope check: path must equal or sit under an allowed
/// root (both canonicalized when they exist, so symlinks/`..` in a
/// request cannot escape the scope).
/// Canonicalize the longest existing ancestor of `path`, then append the
/// remaining components with `.`/`..` resolved lexically. Plain
/// `canonicalize().unwrap_or(path)` breaks containment checks
/// asymmetrically: an existing root resolves symlinks and verbatim
/// prefixes (macOS `/var` -> `/private/var`, Windows `\\?\`) while a
/// not-yet-existing target stays raw, so `starts_with` misses. Resolving
/// `..` in the remainder keeps an escaping suffix from slipping under
/// the canonical ancestor.
fn canonicalize_prefix(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(canonical) = ancestor.canonicalize() {
            let mut out = canonical;
            if let Ok(rest) = path.strip_prefix(ancestor) {
                for comp in rest.components() {
                    match comp {
                        std::path::Component::Normal(c) => out.push(c),
                        std::path::Component::ParentDir => {
                            out.pop();
                        }
                        _ => {}
                    }
                }
            }
            return out;
        }
    }
    path.to_path_buf()
}

fn repo_scope_allows(allowed: &[String], path: &Path) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let target = canonicalize_prefix(path);
    allowed.iter().any(|root| {
        let root = canonicalize_prefix(Path::new(root));
        target == root || target.starts_with(&root)
    })
}

/// Session roles can only narrow a grant: a Viewer grant attaches as
/// Observer no matter what role the Client asks for, so the existing
/// Observer gate in `assert_can_mutate` refuses its mutations.
fn cap_role_by_grant(daemon: &Daemon, state: &ConnState, role: Role) -> Role {
    if state.auth_mode == "local" {
        return role;
    }
    match conn_grant(daemon, state) {
        Some(g) if g.level.allows_mutate() => role,
        _ => Role::Observer,
    }
}

/// Resolve the Checkout an op targets for repository-scope checks.
/// `(true, Some(path))` when resolvable, `(true, None)` when the op
/// names a Session/Checkout that does not resolve (fail closed for
/// restricted grants), `(false, None)` when the op carries no target.
fn target_checkout_path(daemon: &Daemon, req: &Request, p: &Value) -> (bool, Option<PathBuf>) {
    if req.op == "session.open" {
        if let Some(cid) = p["checkoutId"].as_str() {
            return (
                true,
                daemon
                    .sessions
                    .checkout_by_id(cid)
                    .map(|r| PathBuf::from(r.path)),
            );
        }
        if let Some(path) = p["path"].as_str() {
            return (true, Some(canonicalize_checkout_path(path)));
        }
        return (true, None);
    }
    let sid = req.session_id.clone().or_else(|| {
        p["sessionId"]
            .as_str()
            .or_else(|| p["session_id"].as_str())
            .map(str::to_string)
    });
    match sid {
        Some(sid) => (true, checkout_root_for_session(daemon, &sid)),
        None => (false, None),
    }
}

/// `remoteAccess.status` payload (Milestone 2 diagnostics): persisted
/// config, advertised addresses, daemon identity, and the paired
/// Client list with effective grants (legacy `pinned` records without
/// a grant report `suspended: true`).
/// Whether the Host owner enabled remote ADB control (Q47 opt-in,
/// Remote Access settings). Read from the persisted config per op —
/// adb ops are user-paced, so a file read per call is fine and owner
/// toggles apply without a daemon restart.
fn adb_remote_enabled(daemon: &Daemon) -> bool {
    super::remote_access::load(&daemon.data_dir).adb_remote_enabled
}

/// Shapes an adb core result into a dispatch response.
fn adb_op_response(r: Result<crate::adb::AdbCommandResult, String>) -> Response {
    match r {
        Ok(result) => Response::ok(json!(result)),
        Err(e) => Response::err("engine", e),
    }
}

fn remote_access_status(daemon: &Daemon) -> Value {
    let cfg = super::remote_access::load(&daemon.data_dir);
    let env_port = std::env::var("MYGITUI_HOST_TCP_PORT")
        .ok()
        .and_then(|v| v.parse().ok());
    let effective_port = super::remote_access::effective_tcp_port(&cfg, env_port);
    let sans = super::identity::tls_sans_for(
        super::identity::host_name_hint().as_deref(),
        super::identity::primary_lan_ipv4(),
    );
    let clients: Vec<Value> = daemon
        .pairing
        .list()
        .into_iter()
        .map(|c| {
            let grant = daemon.pairing.grant_for(&c.client_id);
            json!({
                "clientId": c.client_id,
                "name": c.name,
                "mode": c.mode,
                "pairedAt": c.paired_at,
                "lastSeenAt": c.last_seen_at,
                "grant": grant,
                "suspended": grant.is_none() && c.mode != "local",
            })
        })
        .collect();
    json!({
        "enabled": cfg.enabled,
        "configuredPort": cfg.port,
        "effectivePort": effective_port,
        "announceMdns": cfg.announce_mdns,
        "adbRemoteEnabled": cfg.adb_remote_enabled,
        "envPortOverride": env_port.is_some(),
        // Listener changes apply on daemon restart (listeners are
        // bound at startup); the local socket serves status now.
        "requiresRestart": true,
        "addresses": super::remote_access::advertised_addresses(&sans, cfg.port),
        "hostId": daemon.identity.host_id(),
        "displayName": daemon.display_name,
        "fingerprint": daemon.identity.fingerprint(),
        "daemonVersion": DAEMON_VERSION,
        "clients": clients,
    })
}

fn is_mutating_op(op: &str) -> bool {
    // Conservative: everything except pure reads and presence/session
    // attach-style ops requires Driver when attached as Observer.
    !matches!(
        op,
        "host.info"
            | "pair.status"
            | "session.open"
            | "session.attach"
            | "session.detach"
            | "session.resume"
            | "presence.set"
            | "repo_status"
            | "repo_status_counts"
            | "repo_summary"
            | "repo_refs"
            | "repo_blame"
            | "repo_diff"
            | "repo_merge_base"
            | "repo_remote_contains"
            | "branches"
            | "tags"
            | "tag_list"
            | "remotes"
            | "remote_branches"
            | "repo_read_file"
            | "repo_list_dir"
            | "repo_stat_file"
            | "repo_file_index"
            | "repo_search"
            | "repo_search_cancel"
            | "forge_status"
            | "forge_hosts"
            | "forge_context"
            | "forge_snapshot"
            | "forge_pr_files"
            | "forge_pr_refs"
            | "forge_pr_blob"
            | "forge_pr_blob_range"
            | "forge_commit_checks"
            | "forge_pr_review_threads"
            | "repo_log"
            | "repo_log_stream"
            | "repo_file_history"
            | "repo_diff_stream"
            | "repo_blob"
            | "repo_blob_info"
            | "repo_read_range"
            | "repo_health"
            | "repo_commit_message"
            | "sparse_info"
            | "lfs_status"
            | "lfs_locks"
            | "hooks_list"
            | "commit_signature"
            | "commit_activity"
            | "commit_notes"
            | "contributor_stats"
            | "count_objects"
            | "describe"
            | "signing_info"
            | "conflicts"
            | "reflog"
            | "stash_list"
            | "stash_show"
            | "submodules"
            | "worktrees"
            | "bisect_state"
            | "bisect_log"
            | "rebase_state"
            | "autosquash_plan"
            | "branch_is_merged"
            | "branch_trash_list"
            | "checkpoints"
            | "notifications_list"
            | "issues_list"
            | "issues_detail"
            | "issues_comments"
            | "issues_metadata"
            | "issues_identity"
            | "issues_activity_since"
            | "pr_list"
            | "pr_checks"
            | "pr_template"
            | "workflow_list"
            | "workflow_runs"
            | "workflow_run_detail"
            | "workflow_run_logs"
            | "gitignore_templates"
            | "mergetool_info"
            | "detect_editors"
            | "diagnostics_bundle"
            | "repo_check_transfer_conflicts"
            | "opencode_detect"
            | "opencode_serve_status"
            | "host.listSessions"
            | "host.listCheckouts"
            | "host.listDir"
            | "host.resources"
            | "host.machineHomeDir"
            | "host.machineListDir"
            | "host.machineStat"
            | "host.machineHash"
    )
}

/// Client-facing transport label for presence records: Broker-proxied
/// connections present as their underlying SSH transport (spec 02.4
/// names transports local|tcp|ssh|relay; "broker" is internal).
fn display_transport(transport: &str) -> String {
    if transport == "broker" {
        "ssh".to_string()
    } else {
        transport.to_string()
    }
}

struct StageContents {
    base: Vec<u8>,
    ours: Vec<u8>,
    theirs: Vec<u8>,
}

/// Index-stage contents for a conflicted path (1=base, 2=ours, 3=theirs)
/// for mergetool staging (ADR 0006). Missing stages read as empty.
fn mergetool_stage_contents(root: &Path, path: &str) -> Result<StageContents, String> {
    let repo = git2::Repository::open(root).map_err(|e| e.to_string())?;
    let index = repo.index().map_err(|e| e.to_string())?;
    let get = |stage: i32| -> Vec<u8> {
        index
            .get_path(Path::new(path), stage)
            .and_then(|entry| repo.find_blob(entry.id).ok())
            .map(|blob| blob.content().to_vec())
            .unwrap_or_default()
    };
    Ok(StageContents {
        base: get(1),
        ours: get(2),
        theirs: get(3),
    })
}

/// Stage a remote mergetool run (ADR 0006): lock the conflicted path's
/// buffer (seeded with the result copy = ours), keep Host-side staging
/// copies, and emit `editor.externalOpen` with all four copies for the
/// desktop Client's local tool.
#[allow(clippy::too_many_arguments)]
fn stage_mergetool_stream(
    daemon: &Daemon,
    client_id: &str,
    client_name: Option<&str>,
    sid: &str,
    root: &Path,
    path: &str,
    tool: Option<&str>,
) -> Response {
    if sid.is_empty() {
        return Response::err(
            "invalid",
            "mergetool_run from a remote Client requires a session",
        );
    }
    let StageContents { base, ours, theirs } = match mergetool_stage_contents(root, path) {
        Ok(v) => v,
        Err(e) => return Response::err("engine", e),
    };
    const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;
    if [base.len(), ours.len(), theirs.len()]
        .iter()
        .any(|n| *n > MAX_STREAM_BYTES)
    {
        return Response::err("too_large", "conflict file too large to stream");
    }
    let disk_sha = file_sha256(&root.join(path)).unwrap_or_else(|_| sha256_hex(b""));
    let buf = match daemon.sessions.acquire_lock(
        sid,
        path,
        client_id,
        client_name.unwrap_or(client_id),
        &disk_sha,
        &super::identity::b64(&ours),
    ) {
        Ok(b) => b,
        Err(e) => return err_response(&e),
    };
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let dir = daemon.data_dir.join("editor-staging").join(&buf.buffer_id);
    let _ = std::fs::create_dir_all(&dir);
    for (name, bytes) in [
        ("base", &base),
        ("ours", &ours),
        ("theirs", &theirs),
        ("result", &ours),
    ] {
        let _ = std::fs::write(dir.join(format!("{name}{ext}")), bytes);
    }
    daemon
        .editor_staging
        .lock()
        .insert(buf.buffer_id.clone(), dir);
    let _ = daemon.emit_event(
        sid,
        "editor.externalOpen",
        json!({
            "bufferId": buf.buffer_id,
            "path": path,
            "kind": "mergetool",
            "tool": tool,
            "files": {
                "base": {"name": format!("base{ext}"), "contentB64": super::identity::b64(&base)},
                "ours": {"name": format!("ours{ext}"), "contentB64": super::identity::b64(&ours)},
                "theirs": {"name": format!("theirs{ext}"), "contentB64": super::identity::b64(&theirs)},
                "result": {"name": format!("result{ext}"), "contentB64": super::identity::b64(&ours)},
            },
        }),
    );
    Response::ok(json!({"streamed": true, "bufferId": buf.buffer_id}))
}

fn checkout_root_for_session(daemon: &Daemon, session_id: &str) -> Option<PathBuf> {
    let tier1 = daemon.sessions.tier1(session_id)?;
    let rec = daemon.sessions.checkout_by_id(&tier1.checkout_id)?;
    Some(PathBuf::from(rec.path))
}

async fn session_open(
    daemon: &Arc<Daemon>,
    state: &ConnState,
    p: &Value,
    tx: &mpsc::Sender<Frame>,
) -> Response {
    let checkout = if let Some(cid) = p["checkoutId"].as_str() {
        match daemon.sessions.checkout_by_id(cid) {
            Some(rec) => rec,
            None => return Response::err("session_not_found", "unknown checkoutId"),
        }
    } else if let Some(path) = p["path"].as_str() {
        let canonical = canonicalize_checkout_path(path);
        daemon.sessions.register_checkout(&canonical)
    } else {
        return Response::err("invalid", "session.open needs path or checkoutId");
    };
    // ADR 0009: identity recomputes on open so a remote-URL change
    // re-groups this Checkout in Clients on their next derivation.
    let checkout = daemon
        .sessions
        .refresh_checkout_identity(&checkout.checkout_id)
        .unwrap_or(checkout);
    let tier1 = match daemon.sessions.open_session(&checkout.checkout_id) {
        Ok(t) => t,
        Err(e) => return err_response(&e),
    };
    let client_id = state.client_id.clone().unwrap_or_default();
    let role_pref = p["rolePreference"].as_str();
    let role = if role_pref == Some("observer") {
        Role::Observer
    } else {
        Role::Driver
    };
    // Session roles only narrow the Access grant (ADR 0015).
    let role = cap_role_by_grant(daemon, state, role);
    let entry = super::sessions::PresenceEntry {
        client_id: client_id.clone(),
        client_name: state
            .client_name
            .clone()
            .unwrap_or_else(|| client_id.clone()),
        role,
        attached_at: utc_now_iso(),
        focused_path: None,
        transport: display_transport(&state.transport),
    };
    if let Err(e) = daemon.sessions.attach(&tier1.session_id, entry) {
        return err_response(&e);
    }
    daemon.subscribe(&tier1.session_id, tx);
    // Open the repo engine-side (idempotent per checkout).
    let repo_info = ensure_repo_open(daemon, &checkout.path, &tier1.session_id);
    let _ = daemon.emit_event(
        &tier1.session_id,
        "presence.changed",
        json!({
            "presence": daemon.sessions.presence(&tier1.session_id),
        }),
    );
    Response::ok(json!({
        "sessionId": tier1.session_id,
        "checkoutId": checkout.checkout_id,
        "checkout": checkout,
        "snapshot": tier1,
        "repoInfo": repo_info,
        "lastSeq": daemon.sessions.last_seq(&tier1.session_id),
        "presence": daemon.sessions.presence(&tier1.session_id),
    }))
}

async fn session_attach(
    daemon: &Arc<Daemon>,
    state: &ConnState,
    p: &Value,
    tx: &mpsc::Sender<Frame>,
) -> Response {
    let sid = p["sessionId"].as_str().unwrap_or("");
    let client_id = state.client_id.clone().unwrap_or_default();
    let role = if p["rolePreference"].as_str() == Some("observer") {
        Role::Observer
    } else {
        Role::Driver
    };
    // Session roles only narrow the Access grant (ADR 0015).
    let role = cap_role_by_grant(daemon, state, role);
    let entry = super::sessions::PresenceEntry {
        client_id: client_id.clone(),
        client_name: state
            .client_name
            .clone()
            .unwrap_or_else(|| client_id.clone()),
        role,
        attached_at: utc_now_iso(),
        focused_path: None,
        transport: display_transport(&state.transport),
    };
    match daemon.sessions.attach(sid, entry) {
        Ok(entry) => {
            daemon.subscribe(sid, tx);
            let _ = daemon.emit_event(
                sid,
                "presence.changed",
                json!({
                    "presence": daemon.sessions.presence(sid),
                }),
            );
            Response::ok(json!({
                "role": entry.role,
                "snapshot": daemon.sessions.tier1(sid),
                "lastSeq": daemon.sessions.last_seq(sid),
                "presence": daemon.sessions.presence(sid),
                "pendingApprovals": daemon.sessions.pending_approvals(sid),
            }))
        }
        Err(e) => err_response(&e),
    }
}

fn canonicalize_checkout_path(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    // Resolve symlinks/.. when the path exists (daemon-side canonical path
    // is the Checkout registry key, spec 03.8); fall back to the raw path.
    p.canonicalize().unwrap_or(p)
}

fn ensure_repo_open(daemon: &Arc<Daemon>, root: &str, session_id: &str) -> Value {
    if let Some(id) = daemon.checkout_repo.lock().values().find(|_| false) {
        let _ = id;
    }
    match daemon.repos.open_unwatched(Path::new(root)) {
        Ok(info) => {
            // Start the FS watcher with daemon callbacks (spec 01.2):
            // batches become Session `git.changed` events in the exact
            // frontend RepoChangedEvent shape.
            if let Some(handle) = daemon.repos.get(&info.repo_id) {
                let daemon2 = daemon.clone();
                let daemon3 = daemon2.clone();
                let sid = session_id.to_string();
                let sid2 = sid.clone();
                handle.ensure_watcher(
                    move |batch| {
                        let _ = daemon2.emit_event(&sid, "git.changed", json!(batch.event));
                    },
                    move |state| {
                        let _ = daemon3.emit_event(&sid2, "repo.watch_state", json!(state));
                    },
                );
            }
            daemon.checkout_repo.lock().insert(
                daemon
                    .sessions
                    .list_checkouts()
                    .iter()
                    .find(|c| c.path == root)
                    .map(|c| c.checkout_id.clone())
                    .unwrap_or_default(),
                info.repo_id.clone(),
            );
            json!(info)
        }
        Err(e) => json!({"error": e.to_string()}),
    }
}

// ---------------------------------------------------------------------------
// Engine op dispatch (existing contracts.md payloads, spec 02.5/01.1)
// ---------------------------------------------------------------------------

// The Err payload is the dispatch layer's return type (every handler
// answers with a Response by value), so boxing it would only churn ~90
// call sites for a cold error path.
#[allow(clippy::result_large_err)]
fn repo_handle(daemon: &Daemon, p: &Value) -> Result<Arc<crate::repo::RepoHandle>, Response> {
    let repo_id_str = p["repo_id"]
        .as_str()
        .or_else(|| p["repoId"].as_str())
        .ok_or_else(|| Response::err("invalid", "repo_id required"))?;
    let id = crate::engine::types::RepoId(repo_id_str.to_string());
    daemon
        .repos
        .get(&id)
        .ok_or_else(|| Response::err("engine", format!("repo not open: {repo_id_str}")))
}

// ---------------------------------------------------------------------------
// Extended dispatch (WP5 parity): every remaining D-class op from
// docs/contracts.md, served daemon-side through the same engine/workspace/
// forge cores the Tauri handlers use. Returns None for ops that are
// Client-local by classification (spec 04 C/F classes) so the caller can
// answer with a labelled capability_missing.
// ---------------------------------------------------------------------------

fn sp(p: &Value, key: &str) -> String {
    p[key].as_str().unwrap_or("").to_string()
}

fn sp_opt(p: &Value, key: &str) -> Option<String> {
    p[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn uparam(p: &Value, key: &str, default: u64) -> u64 {
    p[key].as_u64().unwrap_or(default)
}

fn bparam(p: &Value, key: &str, default: bool) -> bool {
    p[key].as_bool().unwrap_or(default)
}

fn vstr(p: &Value, key: &str) -> Vec<String> {
    p[key]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// Keep the MGP code and readable message for older clients. New clients
// receive the same envelope as direct IPC in the optional detail field.
fn attach_git_recovery(op: &str, params: &Value, error: &mut crate::mgp::ResponseErr) {
    use crate::engine::failure::{diagnose_text, FailureKind, OpSubject};
    use crate::engine::types::{ErrCode, IpcErrorEnvelope};
    if error.detail.is_some() || !matches!(error.code.as_str(), "engine" | "cli") {
        return;
    }
    let envelope = if error.message.starts_with("{\"mygitui_error\":") {
        let Ok(envelope) = serde_json::from_str::<IpcErrorEnvelope>(&error.message) else {
            return;
        };
        envelope
    } else {
        // Name the op's remote in the subject when the params carry one
        // (fetch/pull/push options), so plans that act on a remote (the
        // SSH host-key trust step, fetch-and-retry, …) can be built.
        let remote = params
            .pointer("/options/remote")
            .or_else(|| params.pointer("/opts/remote"))
            .or_else(|| params.get("remote"))
            .and_then(Value::as_str)
            .filter(|remote| !remote.is_empty())
            .map(str::to_owned);
        let subject = OpSubject {
            remote,
            branch: None,
        };
        let Some(plan) = diagnose_text(git_op_kind(op), &error.message, &subject) else {
            return;
        };
        if plan.kind == FailureKind::Unknown {
            return;
        }
        let code = if error.code == "cli" {
            ErrCode::Cli
        } else {
            ErrCode::Engine
        };
        plan.attach_to(IpcErrorEnvelope::new(code, error.message.clone()))
    };
    error.message = envelope.message.clone();
    error.detail = Some(json!(envelope));
}

fn git_op_kind(op: &str) -> &'static str {
    match op {
        "merge_branch" => "merge",
        "worktree_remove" => "worktree",
        "branch_switch" | "branch_checkout_remote" => "checkout",
        "branch_create" | "branch_delete" | "branch_rename" | "tag_create_signed" => "branch",
        "commit" => "commit",
        "fetch" => "fetch",
        "push" => "push",
        "pull" => "pull",
        _ => "git",
    }
}

/// Run `f` under the repo lock (read lane semantics: no generation bump).
fn read_with_repo<T, F>(handle: &Arc<crate::repo::RepoHandle>, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(
            &crate::repo::RepoHandle,
            &git2::Repository,
        ) -> Result<T, crate::engine::git_engine::EngineError>
        + Send
        + 'static,
{
    let handle = handle.clone();
    run_blocking(move || {
        let repo_arc = handle.repo().map_err(|e| e.to_string())?;
        let repo = repo_arc.lock();
        f(&handle, &repo).map_err(|e| e.to_string())
    })
}

/// Most bytes `repo_read_file` / `repo_blob` put in one daemon response
/// (ADR 0020). Base64 turns it into ~10.7 MiB of JSON — inside the
/// 16 MiB MGP frame with room for the envelope. A bigger file is read in
/// `repo_read_range` chunks instead, up to the shared preview cap, so a
/// Host read no longer fails where the old one-shot envelope ended.
const REPO_READ_ONESHOT_MAX: u64 = 8 * 1024 * 1024;

/// Per-side content cap of a `forge_pr_blob` response: two sides of this
/// size base64 to ~13.4 MiB of JSON, under the 16 MiB response frame. A
/// larger side answers with oid/size/kind and no content (the viewer falls
/// back to the REST patch); the in-process command keeps the 32 MiB cap —
/// a gh download cannot be chunked without a Host-side cache.
const FORGE_BLOB_SIDE_MAX: u64 = 5 * 1024 * 1024;

/// What a daemon single-response file read answers: the bytes, or the
/// size of a file that has to come in `repo_read_range` chunks instead.
enum RepoRead {
    Bytes(Vec<u8>),
    TooLarge { size: u64 },
}

impl RepoRead {
    fn into_response(self) -> Response {
        match self {
            RepoRead::Bytes(bytes) => Response::ok(json!({ "contentB64": b64(&bytes) })),
            RepoRead::TooLarge { size } => Response::err(
                "too_large",
                format!(
                    "{size} bytes exceed the {} MiB single-response limit; read it in repo_read_range chunks",
                    REPO_READ_ONESHOT_MAX / (1024 * 1024)
                ),
            ),
        }
    }
}

/// Run `f` under the repo lock as a mutation (generation bump after, like
/// the desktop op queue).
fn mut_with_repo<T, F>(
    kind: &'static str,
    handle: &Arc<crate::repo::RepoHandle>,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static + serde::Serialize,
    F: FnOnce(
            &crate::repo::RepoHandle,
            &git2::Repository,
        ) -> Result<T, crate::engine::git_engine::EngineError>
        + Send
        + 'static,
{
    let handle = handle.clone();
    run_blocking(move || {
        let result = {
            let repo_arc = handle.repo().map_err(|e| e.to_string())?;
            let repo = repo_arc.lock();
            f(&handle, &repo)
                .map_err(|e| crate::ipc::diagnosed_err(kind, e, Some(&repo), &Default::default()))
        };
        handle
            .generation_shared()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        result
    })
}

macro_rules! engine_arm {
    ($daemon:expr, $p:expr, $op:expr, $call:expr) => {{
        let handle = match repo_handle($daemon, $p) {
            Ok(h) => h,
            Err(r) => return Some(r),
        };
        let __call = $call;
        match mut_with_repo(git_op_kind($op), &handle, __call) {
            Ok(v) => Response::ok(serde_json::to_value(v).unwrap_or(Value::Null)),
            Err(err) => Response::err("engine", err),
        }
    }};
}

macro_rules! read_arm {
    ($daemon:expr, $p:expr, $call:expr) => {{
        let handle = match repo_handle($daemon, $p) {
            Ok(h) => h,
            Err(r) => return Some(r),
        };
        let __call = $call;
        match read_with_repo(&handle, __call) {
            Ok(v) => Response::ok(json!(v)),
            Err(err) => Response::err("engine", err),
        }
    }};
}

/// Client-local / legacy-fallback ops (spec 04 classes C/F): never proxied
/// to a daemon; labelled capability_missing with the class.
pub(crate) const CLIENT_LOCAL_OPS: &[&str] = &[
    "cli_args_initial",
    "os_accent_color",
    "clipboard_read_files",
    "clipboard_write_files",
    "device_list",
    "device_add",
    "device_update",
    "device_remove",
    "device_connect",
    "device_disconnect",
    "device_status",
    "device_test",
    "device_hostkey_respond",
    "device_auth_respond",
    "device_forget_host_key",
    "device_host_key",
    "device_browse_dir",
    "device_clone_checkout",
    "device_scan_repos",
    "device_repo_remotes",
    "device_perf_sample",
    "remote_repo_open",
    "remote_poll_set_paused",
    "rshell_create",
    "rshell_write",
    "rshell_resize",
    "rshell_kill",
    "open_popout",
    // Editor launches always happen on the Client machine (the editor
    // binary + Remote-SSH dial-out live there); the daemon handler would
    // ignore `device_id` and launch locally against a device-side path.
    "detect_editors",
    "open_with",
    "open_with_custom",
    // Inter-host file relay orchestration (host.fileRelay.v1): the
    // Client process dials this Host's chunk ops itself and owns
    // progress/cancel; proxied to a daemon it would stream against
    // the wrong machine's filesystem.
    "host_relay_export",
    "host_relay_import",
    // Machine-files Client-process lanes (Local/Device, ADR 0011):
    // Host panes use the sessionless `host.machine*` daemon ops, so a
    // proxied `machine_*` command would run against the wrong
    // machine's filesystem.
    "machine_home_dir",
    "machine_list_dir",
    "machine_stat",
    "machine_read_file",
    "machine_read_range",
    "machine_write_file",
    "machine_create_entry",
    "machine_rename_entry",
    "machine_delete_entry",
    "machine_hash_file",
    "machine_chmod",
    "machine_set_readonly",
    "machine_copy_local",
    "machine_upload_to_device",
    "machine_download_from_device",
    "machine_copy_device_to_device",
    "machine_archive_create",
    "machine_archive_extract",
    "machine_archive_list",
    "machine_acl_list",
    "machine_acl_apply",
    "machine_acl_remove",
    "perf_config_get",
    "perf_config_set",
    "perf_trim_memory",
    "perf_relaunch",
    "updater_check",
    "updater_download_and_install",
    "updater_relaunch",
    "secrets_get",
    "secrets_set",
    "secrets_delete",
    "github_configure",
    "export_text",
    "export_bytes",
    "hosts_list",
    "host_local_status",
    "host_ensure_local",
    "host_pair_begin_tcp",
    "host_pair_confirm_tcp",
    "host_sessions",
    "host_open_session",
    "host_close_session",
    "protocol_request",
    "hosts_export_public",
    "hosts_import_public",
    "host_assisted_probe",
    "host_setup_remote",
    "host_discovery_start",
    "host_discovery_stop",
    "protocol_stream_open",
    "protocol_stream_close",
    "hosts_forget",
    "host_remote_access_set_adb_enabled",
];

fn forge_repo(
    p: &Value,
    handle: &crate::repo::RepoHandle,
) -> (crate::forge::ForgeRepo, Option<String>) {
    let _ = p;
    (
        crate::forge::ForgeRepo {
            root: handle.root.clone(),
            remote: None,
        },
        None,
    )
}

fn remote_override(p: &Value) -> Option<String> {
    sp_opt(p, "remote")
}

struct DaemonActionSink {
    daemon: Arc<Daemon>,
    session_id: Option<String>,
}

impl crate::actions::ActionSink for DaemonActionSink {
    fn emit(&self, event: &crate::actions::ActionOutput) {
        if let Some(sid) = &self.session_id {
            let _ = self.daemon.emit_event(sid, "action.output", json!(event));
        }
    }
}

async fn dispatch_engine_op2(
    daemon: &Arc<Daemon>,
    op: &str,
    p: &Value,
    session_id: Option<String>,
    token: Arc<std::sync::atomic::AtomicBool>,
    caller: &DispatchCaller<'_>,
) -> Option<Response> {
    // ---- Merge / rebase / bisect / sequencer (M3 trait) ----
    match op {
        "merge_branch" => {
            let opts: crate::engine::types::MergeOptions =
                match serde_json::from_value(p["opts"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let ref_name = sp(p, "ref_name");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().merge_branch(repo, &ref_name, &opts)
                }
            ))
        }
        "merge_abort" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().merge_abort(repo)
            }
        )),
        "sequencer_abort" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().sequencer_abort(repo)
            }
        )),
        "conflicts" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| { h.m3().conflicts(repo) }
        )),
        "conflict_resolve" => {
            let path = sp(p, "path");
            let resolution: crate::engine::types::ConflictResolution =
                match serde_json::from_value(p["resolution"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let custom = p["custom_content_b64"]
                .as_str()
                .and_then(|s| super::identity::unb64(s).ok());
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3()
                        .conflict_resolve(repo, &path, resolution, custom.as_deref())
                }
            ))
        }
        "cherry_pick" => {
            let shas = vstr(p, "shas");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().cherry_pick(repo, &shas)
                }
            ))
        }
        "revert" => {
            let shas = vstr(p, "shas");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().revert(repo, &shas)
                }
            ))
        }
        "reset" => {
            let kind: crate::engine::types::ResetKind =
                match serde_json::from_value(p["kind"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let to = sp(p, "to");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().reset(repo, kind, &to, &mut |_| {})
                }
            ))
        }
        "rebase_start" => {
            let plan: Vec<crate::engine::types::RebaseStep> =
                match serde_json::from_value(p["plan"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let onto = sp_opt(p, "onto");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().rebase_start(repo, &plan, onto.as_deref())
                }
            ))
        }
        "rebase_state" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().rebase_state(repo)
            }
        )),
        "rebase_continue" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().rebase_continue(repo)
            }
        )),
        "rebase_skip" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().rebase_skip(repo)
            }
        )),
        "rebase_abort" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().rebase_abort(repo)
            }
        )),
        "bisect_start" => {
            let bad = sp_opt(p, "bad");
            let good = sp_opt(p, "good");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().bisect_start(repo, bad.as_deref(), good.as_deref())
                }
            ))
        }
        "bisect_state" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().bisect_state(repo)
            }
        )),
        "bisect_mark" => {
            let mark: crate::engine::types::BisectMark =
                match serde_json::from_value(p["mark"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().bisect_mark(repo, mark)
                }
            ))
        }
        "bisect_reset" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().bisect_reset(repo)
            }
        )),
        "bisect_log" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m12().bisect_log(repo)
            }
        )),
        "describe" => {
            let spec = sp(p, "spec");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().describe(repo, &spec)
                }
            ))
        }
        "autosquash_plan" => {
            let base = sp(p, "base");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().autosquash_plan(repo, &base)
                }
            ))
        }
        // ---- Stash / worktrees (M3/M12) ----
        "stash_push" => {
            let message = sp_opt(p, "message");
            let keep_index = bparam(p, "keep_index", false);
            let include_untracked = bparam(p, "include_untracked", true);
            let paths = vstr(p, "paths");
            let paths_opt: Option<Vec<String>> = if paths.is_empty() { None } else { Some(paths) };
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_push(
                        repo,
                        message.as_deref(),
                        keep_index,
                        include_untracked,
                        paths_opt.as_deref(),
                    )
                }
            ))
        }
        "stash_show" => {
            let index = uparam(p, "index", 0) as u32;
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_show(repo, index)
                }
            ))
        }
        "stash_apply" => {
            let index = uparam(p, "index", 0) as u32;
            let pop = bparam(p, "pop", false);
            let restore = p["restore_index"].as_bool().unwrap_or(false);
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_apply(repo, index, pop, restore)
                }
            ))
        }
        "stash_rename" => {
            let index = uparam(p, "index", 0) as u32;
            let message = sp(p, "message");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_rename(repo, index, &message)
                }
            ))
        }
        "stash_drop" => {
            let index = uparam(p, "index", 0) as u32;
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_drop(repo, index)
                }
            ))
        }
        "stash_store" => {
            let sha = sp(p, "sha");
            let message = sp(p, "message");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_store(repo, &sha, &message)
                }
            ))
        }
        "stash_branch" => {
            let name = sp(p, "name");
            let index = uparam(p, "index", 0) as u32;
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().stash_branch(repo, &name, index)
                }
            ))
        }
        "worktrees" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| { h.m3().worktrees(repo) }
        )),
        "worktree_add" => {
            let path = sp(p, "path");
            let branch = sp_opt(p, "branch");
            let new_branch = sp_opt(p, "new_branch");
            let from_remote = sp_opt(p, "from_remote");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().worktree_add(
                        repo,
                        &path,
                        branch.as_deref(),
                        new_branch.as_deref(),
                        from_remote.as_deref(),
                    )
                }
            ))
        }
        "worktree_remove" => {
            let name = sp(p, "name");
            let force = bparam(p, "force", false);
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().worktree_remove(repo, &name, force)
                }
            ))
        }
        "worktree_prune" => Some(engine_arm!(
            daemon,
            p,
            op,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m12().worktree_prune(repo)
            }
        )),
        "worktree_lock" => {
            let path = sp(p, "path");
            let reason = sp_opt(p, "reason");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().worktree_lock(repo, &path, reason.as_deref())
                }
            ))
        }
        "worktree_unlock" => {
            let path = sp(p, "path");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().worktree_unlock(repo, &path)
                }
            ))
        }
        // ---- Checkpoints / previews / clean ----
        "checkpoint_create" | "guard_checkpoint" => {
            let reason = sp(p, "reason");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().checkpoint_create(repo, &reason)
                }
            ))
        }
        "checkpoints" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m3().checkpoints(repo)
            }
        )),
        "checkpoint_restore" => {
            let id = sp(p, "id");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().checkpoint_restore(repo, &id)
                }
            ))
        }
        "checkpoint_gc" => {
            let days = uparam(p, "older_than_days", 30) as u32;
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().checkpoint_gc(repo, days)
                }
            ))
        }
        "ops_preview" => {
            let kind = sp(p, "kind");
            let params = p["params"].clone();
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().ops_preview(repo, &kind, &params)
                }
            ))
        }
        "reflog" => {
            let name = sp_opt(p, "name");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m3().reflog(repo, name.as_deref())
                }
            ))
        }
        "repo_clean" => Some(clean_op_daemon(daemon, p)),
        // ---- Branches/tags/remotes/submodules misc ----
        "branch_is_merged" => {
            let name = sp(p, "name");
            let into = sp(p, "into");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().branch_is_merged(repo, &name, &into)
                }
            ))
        }
        "commit_checkout" => {
            let sha = sp(p, "sha");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().checkout_commit(repo, &sha, &mut |_| {})
                }
            ))
        }
        "branch_checkout_remote" => {
            let remote = sp(p, "remote");
            let name = sp(p, "name");
            let new_local = sp_opt(p, "new_local");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().branch_checkout_remote(
                        repo,
                        &remote,
                        &name,
                        new_local.as_deref(),
                        &mut |_| {},
                    )
                }
            ))
        }
        "remote_add" => {
            let name = sp(p, "name");
            let url = sp(p, "url");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().remote_add(repo, &name, &url)
                }
            ))
        }
        "remote_remove" => {
            let name = sp(p, "name");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().remote_remove(repo, &name)
                }
            ))
        }
        "remote_set_url" => {
            let name = sp(p, "name");
            let url = sp(p, "url");
            let push = bparam(p, "push", false);
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().remote_set_url(repo, &name, &url, push)
                }
            ))
        }
        "signing_info" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.engine().signing_info(repo)
            }
        )),
        "hooks_list" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| { h.engine().hooks(repo) }
        )),
        "commit_signature" => {
            let sha = sp(p, "sha");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().commit_signature(repo, &sha)
                }
            ))
        }
        "branch_trash_list" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m12().branch_trash_list(repo)
            }
        )),
        "branch_trash_restore" => {
            let id = sp(p, "id");
            let new_name = sp_opt(p, "new_name");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().branch_trash_restore(repo, &id, new_name.as_deref())
                }
            ))
        }
        "submodules" => Some(read_arm!(
            daemon,
            p,
            move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                h.m12().submodules(repo)
            }
        )),
        "submodule_update" => {
            let path = sp(p, "path");
            let init = bparam(p, "init", false);
            let recursive = bparam(p, "recursive", false);
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().submodule_update(repo, &path, init, recursive)
                }
            ))
        }
        "submodule_checkout" => {
            let path = sp(p, "path");
            let sha = sp(p, "sha");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().submodule_checkout(repo, &path, &sha)
                }
            ))
        }
        "submodule_sync" => {
            let path = sp_opt(p, "path");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().submodule_sync(repo, path.as_deref())
                }
            ))
        }
        "submodule_add" => {
            let url = sp(p, "url");
            let path = sp(p, "path");
            let name = sp_opt(p, "name");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().submodule_add(repo, &url, &path, name.as_deref())
                }
            ))
        }
        "submodule_deinit" => {
            let path = sp(p, "path");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().submodule_deinit(repo, &path)
                }
            ))
        }
        "tag_create_signed" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let name = sp(p, "name");
            let target = sp_opt(p, "target");
            let message = sp(p, "message");
            Some(
                match run_blocking(move || {
                    crate::mergetool::tag_sign_via_cli(&root, &name, target.as_deref(), &message)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "repo_merge_base" => {
            let a = sp(p, "a");
            let b = sp(p, "b");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().merge_base(repo, &a, &b)
                }
            ))
        }
        "repo_remote_contains" => {
            let shas: Vec<String> = match serde_json::from_value(p["shas"].clone()) {
                Ok(v) => v,
                Err(e) => return Some(Response::err("invalid", e.to_string())),
            };
            Some(read_arm!(
                daemon,
                p,
                move |_h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    crate::engine::pushed::remote_contains(repo, &shas)
                }
            ))
        }
        "repo_commit_message" => {
            let sha = sp(p, "sha");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.engine().commit_message(repo, &sha)
                }
            ))
        }
        "repo_blob" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let side: crate::engine::types::DiffSide =
                match serde_json::from_value(p["side"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let path = sp(p, "path");
            Some(
                match read_with_repo(
                    &handle,
                    move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                        // Size from the ODB header first: a blob past the
                        // single-response limit is refused before it is
                        // inflated — the Client reads it in chunks instead.
                        let size = h.engine().blob_info(repo, &side, &path)?.size;
                        if size > REPO_READ_ONESHOT_MAX {
                            return Ok(RepoRead::TooLarge { size });
                        }
                        Ok(RepoRead::Bytes(h.engine().blob(repo, &side, &path)?))
                    },
                ) {
                    Ok(read) => read.into_response(),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        // Kind, MIME and size of a blob on a diff side (ADR 0020). The
        // worktree side is a Host filesystem read — no repo lock needed;
        // the stored sides classify through the engine.
        "repo_blob_info" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let side: crate::engine::types::DiffSide =
                match serde_json::from_value(p["side"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let path = sp(p, "path");
            if matches!(side, crate::engine::types::DiffSide::Worktree) {
                let root = handle.root.clone();
                return Some(
                    match run_blocking(move || LocalWorkspaceService::new(root).blob_info(&path)) {
                        Ok(info) => Response::ok(json!(info)),
                        Err(e) => Response::err("io", e),
                    },
                );
            }
            Some(
                match read_with_repo(&handle, move |h, repo| {
                    h.engine().blob_info(repo, &side, &path)
                }) {
                    Ok(info) => Response::ok(json!(info)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        // Bounded slice of a blob on a diff side (ADR 0020): the hex
        // fallback's page, and the chunk a whole file is assembled from.
        // Each call is capped by the workspace range limit, so the base64
        // envelope stays far inside an MGP frame at any offset.
        "repo_read_range" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let side: crate::engine::types::DiffSide =
                match serde_json::from_value(p["side"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            let path = sp(p, "path");
            let offset = uparam(p, "offset", 0);
            let length = usize::try_from(uparam(p, "length", 0)).unwrap_or(usize::MAX);
            let (bytes, size) = if matches!(side, crate::engine::types::DiffSide::Worktree) {
                let root = handle.root.clone();
                match run_blocking(move || {
                    LocalWorkspaceService::new(root).read_range(&path, offset, length)
                }) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("io", e)),
                }
            } else {
                match read_with_repo(&handle, move |h, repo| {
                    let size = h.engine().blob_info(repo, &side, &path)?.size;
                    let bytes = h.engine().blob_range(repo, &side, &path, offset, length)?;
                    Ok((bytes, size))
                }) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("engine", e)),
                }
            };
            Some(Response::ok(json!({
                "contentB64": b64(&bytes),
                "size": size,
            })))
        }
        "repo_status_counts" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let paths = vstr(p, "paths");
            Some(
                match run_blocking(move || {
                    let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                    let repo = repo_arc.lock();
                    crate::engine::libgit2::Libgit2Engine::new()
                        .status_counts_impl(&repo, &paths)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "mergetool_info" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            Some(
                match read_with_repo(
                    &handle,
                    move |_h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                        Ok(crate::mergetool::mergetool_info(repo))
                    },
                ) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "mergetool_run" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let path = sp(p, "path");
            let tool = sp_opt(p, "tool");
            // Same-machine Client (mode=local): the Host launch edits the
            // real worktree files on this machine — correct and direct
            // (labelled H path, ADR 0006).
            if caller.auth_mode == "local" {
                return Some(
                    match run_blocking(move || {
                        crate::mergetool::mergetool_run(&root, &path, tool.as_deref())
                            .map_err(|e| e.to_string())
                    }) {
                        Ok(v) => Response::ok(json!({"hostRun": true, "result": v})),
                        Err(e) => Response::err("engine", e),
                    },
                );
            }
            // Remote Client (ADR 0006): stage base/ours/theirs/result
            // copies, stream them to the Client's locally configured
            // mergetool, and write the result copy back under the buffer
            // version guard (editor.saveBuffer).
            let sid = session_id.clone().unwrap_or_default();
            Some(stage_mergetool_stream(
                daemon,
                caller.client_id,
                caller.client_name,
                &sid,
                &root,
                &path,
                tool.as_deref(),
            ))
        }
        // ---- Notes / stats (maintenance + M12) ----
        "commit_notes" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let sha = sp(p, "sha");
            Some(
                match run_blocking(move || {
                    crate::maintenance::commit_notes(&root, &sha).map_err(|e| e.to_string())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "note_add" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let sha = sp(p, "sha");
            let text = sp(p, "text");
            let note_ref = sp_opt(p, "note_ref");
            Some(
                match run_blocking(move || {
                    crate::maintenance::note_add(&root, &sha, &text, note_ref.as_deref())
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "note_remove" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let sha = sp(p, "sha");
            let note_ref = sp_opt(p, "note_ref");
            Some(
                match run_blocking(move || {
                    crate::maintenance::note_remove(&root, &sha, note_ref.as_deref())
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "commit_activity" => {
            let max_days = uparam(p, "max_days", 365) as u32;
            let author = sp_opt(p, "author");
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().commit_activity(repo, max_days, author.as_deref())
                }
            ))
        }
        "contributor_stats" => {
            let max_days = uparam(p, "max_days", 365) as u32;
            Some(read_arm!(
                daemon,
                p,
                move |h: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    h.m12().contributor_stats(repo, max_days)
                }
            ))
        }
        // ---- Health / maintenance / sparse / LFS ----
        "repo_health" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let git_dir = handle.git_dir.clone();
            Some(
                match run_blocking(move || {
                    Ok::<_, String>(crate::maintenance::repo_health(&root, &git_dir))
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "maintenance_run" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let git_dir = handle.git_dir.clone();
            let op_name = sp(p, "op");
            Some(
                match run_blocking(move || maintenance_op_run(&root, &git_dir, &op_name)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "archive" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let spec = sp(p, "spec");
            let format = sp(p, "format");
            let destination = sp(p, "destination");
            if !["zip", "tar", "tar.gz"].contains(&format.as_str())
                || !crate::maintenance::cli_arg_ok(&spec)
                || !crate::maintenance::cli_arg_ok(&destination)
            {
                return Some(Response::err("invalid", "invalid archive arguments"));
            }
            Some(
                match run_blocking(move || {
                    crate::maintenance::git_run(
                        &root,
                        &["archive", "--format", &format, &spec, "-o", &destination],
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "repo_bundle" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let out_path = sp(p, "out_path");
            let refs = vstr(p, "refs");
            let all = bparam(p, "all", false);
            if !crate::maintenance::cli_arg_ok(&out_path)
                || refs.iter().any(|r| !crate::maintenance::cli_arg_ok(r))
            {
                return Some(Response::err("invalid", "invalid bundle arguments"));
            }
            Some(
                match run_blocking(move || {
                    crate::maintenance::bundle_create(&root, &out_path, &refs, all)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "repo_bundle_verify" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let path = sp(p, "path");
            if !crate::maintenance::cli_arg_ok(&path) {
                return Some(Response::err("invalid", "invalid bundle arguments"));
            }
            Some(
                match run_blocking(move || {
                    crate::maintenance::bundle_verify(&root, &path).map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(true)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "repo_fetch_bundle" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let bundle_path = sp(p, "bundle_path");
            let refspecs = vstr(p, "refspecs");
            if !crate::maintenance::cli_arg_ok(&bundle_path)
                || refspecs.iter().any(|r| !crate::maintenance::cli_arg_ok(r))
            {
                return Some(Response::err("invalid", "invalid bundle arguments"));
            }
            Some(
                match run_blocking(move || {
                    crate::maintenance::fetch_bundle(&root, &bundle_path, &refspecs)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "repo_update_ref" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let refname = sp(p, "refname");
            let new_oid = sp(p, "new_oid");
            let old_oid = sp_opt(p, "old_oid");
            if !crate::maintenance::cli_arg_ok(&refname)
                || !crate::maintenance::cli_arg_ok(&new_oid)
            {
                return Some(Response::err("invalid", "invalid update-ref arguments"));
            }
            Some(
                match run_blocking(move || {
                    crate::maintenance::update_ref(&root, &refname, &new_oid, old_oid.as_deref())
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "sparse_info" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            Some(
                match run_blocking(move || Ok::<_, String>(crate::maintenance::sparse_info(&root)))
                {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "sparse_apply" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let patterns = vstr(p, "patterns");
            let add = bparam(p, "add", false);
            Some(
                match run_blocking(move || {
                    crate::maintenance::sparse_apply(&root, &patterns, add)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "lfs_status" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            Some(
                match run_blocking(move || Ok::<_, String>(crate::maintenance::lfs_status(&root))) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "set_identity" => {
            let name = sp(p, "name");
            let email = sp(p, "email");
            Some(engine_arm!(
                daemon,
                p,
                op,
                move |_: &crate::repo::RepoHandle, repo: &git2::Repository| {
                    crate::ipc::mutations::write_identity(repo, &name, &email)
                }
            ))
        }
        "remove_git_lock" | "lfs_track" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let path = sp(p, "path");
            let paths = vstr(p, "paths");
            let remove = op == "remove_git_lock";
            Some(
                match run_blocking(move || {
                    if remove {
                        crate::ipc::health::remove_git_lock_at(&handle.git_dir, &path)?;
                        Ok(Value::Null)
                    } else {
                        crate::maintenance::lfs_track(&handle.root, &paths).map(Value::String)
                    }
                }) {
                    Ok(value) => Response::ok(value),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "ssh_trust_host_key" => {
            let host = sp(p, "host");
            let user = sp_opt(p, "user");
            let port_raw = uparam(p, "port", 22);
            Some(
                match run_blocking(move || {
                    let port = u16::try_from(port_raw)
                        .map_err(|_| format!("invalid ssh port {port_raw}"))?;
                    crate::ipc::health::trust_ssh_host_key_at(&host, port, user.as_deref())?;
                    Ok(Value::Null)
                }) {
                    Ok(value) => Response::ok(value),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "lfs_run" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let sub = sp(p, "subcommand");
            Some(
                match run_blocking(move || {
                    crate::maintenance::lfs_run(&root, &sub).map_err(|e| e.to_string())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "lfs_locks" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            Some(
                match run_blocking(move || {
                    crate::maintenance::lfs_locks(&root).map_err(|e| e.to_string())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "lfs_lock" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let path = sp(p, "path");
            Some(
                match run_blocking(move || {
                    crate::maintenance::lfs_lock(&root, &path).map_err(|e| e.to_string())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "lfs_unlock" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let path = sp(p, "path");
            Some(
                match run_blocking(move || {
                    crate::maintenance::lfs_unlock(&root, &path).map_err(|e| e.to_string())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        // ---- Workspace entries / gitignore ----
        "repo_create_entry" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let path = sp(p, "path");
            let kind: crate::workspace::NewEntryKind =
                match serde_json::from_value(p["kind"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            Some(
                match run_blocking(move || {
                    let ws = LocalWorkspaceService::new(root);
                    ws.create_entry(&path, kind).map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("io", e),
                },
            )
        }
        "repo_rename_entry" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let path = sp(p, "path");
            let new_path = sp(p, "new_path");
            Some(
                match run_blocking(move || {
                    let ws = LocalWorkspaceService::new(root);
                    ws.rename_entry(&path, &new_path).map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("io", e),
                },
            )
        }
        "repo_delete_entry" => Some(delete_entry_daemon(daemon, p)),
        "gitignore_add" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let pattern = sp(p, "pattern");
            Some(
                match run_blocking(move || {
                    crate::ipc::workspace::gitignore_add_sync(&root, &pattern)
                        .map_err(|e| e.to_string())
                }) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err("io", e),
                },
            )
        }
        "gitignore_templates" => Some(Response::ok(json!(
            crate::ipc::workspace::gitignore_templates_list()
        ))),
        "gitignore_apply_template" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            let name = sp(p, "name");
            let template = crate::ipc::workspace::gitignore_templates_list()
                .into_iter()
                .find(|t| t.name == name);
            match template {
                Some(t) => Some(
                    match run_blocking(move || {
                        crate::ipc::workspace::gitignore_apply_template_sync(&root, &t)
                            .map_err(|e| e.to_string())
                    }) {
                        Ok(()) => Response::ok(json!(null)),
                        Err(e) => Response::err("io", e),
                    },
                ),
                None => Some(Response::err(
                    "invalid",
                    format!("unknown gitignore template: {name}"),
                )),
            }
        }
        // ---- Forge / PRs / issues / workflows / notifications ----
        "forge_context" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, ov) = forge_repo(p, &handle);
            let ov = ov.or_else(|| remote_override(p));
            Some(
                match forge_blocking(move || crate::forge::context_sync(&repo, ov.as_deref())) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_snapshot" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, ov) = forge_repo(p, &handle);
            let ov = ov.or_else(|| remote_override(p));
            Some(
                match forge_blocking(move || {
                    crate::forge::forge_snapshot_sync(&repo, ov.as_deref())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_commit_checks" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let sha = sp(p, "sha");
            Some(
                match forge_blocking(move || crate::forge::forge_commit_checks_sync(&repo, &sha)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_pr_files" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            Some(
                match forge_blocking(move || crate::forge::forge_pr_files_sync(&repo, number)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_pr_refs" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            Some(
                match forge_blocking(move || crate::forge::forge_pr_refs_sync(&repo, number)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_pr_blob" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let path = sp(p, "path");
            let previous_path = sp_opt(p, "previous_path");
            let base_sha = sp(p, "base_sha");
            let head_sha = sp(p, "head_sha");
            let sides = sp_opt(p, "sides");
            Some(
                match forge_blocking(move || {
                    crate::forge::forge_pr_blob_sync(
                        &repo,
                        &path,
                        previous_path.as_deref(),
                        &base_sha,
                        &head_sha,
                        sides.as_deref(),
                        FORGE_BLOB_SIDE_MAX,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_pr_blob_range" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let path = sp(p, "path");
            let previous_path = sp_opt(p, "previous_path");
            let base_sha = sp(p, "base_sha");
            let head_sha = sp(p, "head_sha");
            let side = sp(p, "side");
            let offset = uparam(p, "offset", 0);
            let length = uparam(p, "length", 0);
            Some(
                match forge_blocking(move || {
                    crate::forge::forge_pr_blob_range_sync(
                        &repo,
                        &path,
                        previous_path.as_deref(),
                        &base_sha,
                        &head_sha,
                        &side,
                        offset,
                        length,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "forge_pr_review_threads" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            Some(
                match forge_blocking(move || {
                    crate::forge::forge_pr_review_threads_sync(&repo, number)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_list" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let state = sp_opt(p, "state_filter").unwrap_or_else(|| "open".to_string());
            Some(
                match forge_blocking(move || crate::forge::pr_list_sync(&repo, &state)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_create" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let base = sp(p, "base");
            let title = sp(p, "title");
            let body = sp(p, "body");
            let draft = bparam(p, "draft", false);
            Some(
                match forge_blocking(move || {
                    crate::forge::pr_create_sync(&repo, &base, &title, &body, draft)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_checks" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            Some(
                match forge_blocking(move || crate::forge::pr_checks_sync(&repo, number)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_merge" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let method = sp(p, "method");
            let delete_branch = bparam(p, "delete_branch", false);
            let auto = bparam(p, "auto", false);
            Some(
                match forge_blocking(move || {
                    crate::forge::pr_merge_sync(&repo, number, &method, delete_branch, auto)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_close" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let comment = sp_opt(p, "comment");
            Some(
                match forge_blocking(move || {
                    crate::forge::pr_close_sync(&repo, number, comment.as_deref())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_reopen" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let comment = sp_opt(p, "comment");
            Some(
                match forge_blocking(move || {
                    crate::forge::pr_reopen_sync(&repo, number, comment.as_deref())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_ready" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let ready = bparam(p, "ready", true);
            Some(
                match forge_blocking(move || crate::forge::pr_ready_sync(&repo, number, ready)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_checkout" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            Some(
                match forge_blocking(move || crate::forge::pr_checkout_sync(&repo, number)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_comment" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let body = sp(p, "body");
            Some(
                match forge_blocking(move || crate::forge::pr_comment_sync(&repo, number, &body)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_review" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let action = sp(p, "action");
            let body = sp(p, "body");
            Some(
                match forge_blocking(move || {
                    crate::forge::pr_review_sync(&repo, number, &action, &body)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_edit" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let number = uparam(p, "number", 0);
            let title = sp_opt(p, "title");
            let body = sp_opt(p, "body");
            Some(
                match forge_blocking(move || {
                    crate::forge::pr_edit_sync(&repo, number, title.as_deref(), body.as_deref())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "pr_template" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            Some(
                match run_blocking(move || Ok::<_, String>(crate::forge::pr_template_sync(&root))) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "notifications_list" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            Some(
                match forge_blocking(move || crate::forge::notifications_list_sync(&repo)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "notification_mark_read" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let id = uparam(p, "id", 0);
            Some(
                match forge_blocking(move || crate::forge::notification_mark_read_sync(&repo, id)) {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "notifications_mark_all_read" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            Some(
                match forge_blocking(move || crate::forge::notifications_mark_all_read_sync(&repo))
                {
                    Ok(()) => Response::ok(json!(null)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_runs" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let limit = uparam(p, "limit", 30) as u32;
            let branch = sp(p, "branch");
            let status_filter = sp(p, "status_filter");
            let workflow = sp(p, "workflow");
            Some(
                match forge_blocking(move || {
                    crate::forge::workflow_runs_sync(
                        &repo,
                        limit,
                        &branch,
                        &status_filter,
                        &workflow,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_run_detail" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let run_id = uparam(p, "run_id", 0);
            Some(
                match forge_blocking(move || crate::forge::workflow_run_detail_sync(&repo, run_id))
                {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_run_logs" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let run_id = uparam(p, "run_id", 0);
            let job_id = p["job_id"].as_u64();
            let failed_only = bparam(p, "failed_only", false);
            Some(
                match forge_blocking(move || {
                    crate::forge::workflow_run_logs_sync(&repo, run_id, job_id, failed_only)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_run_cancel" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let run_id = uparam(p, "run_id", 0);
            Some(
                match forge_blocking(move || crate::forge::workflow_run_cancel_sync(&repo, run_id))
                {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_run_rerun" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let run_id = uparam(p, "run_id", 0);
            let failed_only = bparam(p, "failed_only", false);
            Some(
                match forge_blocking(move || {
                    crate::forge::workflow_run_rerun_sync(&repo, run_id, failed_only)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_dispatch" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let workflow = sp(p, "workflow");
            let git_ref = sp(p, "git_ref");
            let inputs: Vec<crate::forge::WorkflowInput> =
                match serde_json::from_value(p["inputs"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            Some(
                match forge_blocking(move || {
                    crate::forge::workflow_dispatch_sync(&repo, &workflow, &git_ref, &inputs)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "workflow_list" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            Some(
                match forge_blocking(move || crate::forge::workflow_list_sync(&repo)) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_identity" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_identity_sync(&repo, ov.as_deref())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_list" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let query: crate::forge::issues::IssueListQuery =
                match serde_json::from_value(p["query"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Some(Response::err("invalid", e.to_string())),
                };
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_list_sync(&repo, ov.as_deref(), query)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_detail" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let number = uparam(p, "number", 0);
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_detail_sync(&repo, ov.as_deref(), number)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_comments" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let number = uparam(p, "number", 0);
            let page = p["page"].as_u64().map(|v| v as u32);
            let per_page = uparam(p, "per_page", 30) as u32;
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_comments_sync(
                        &repo,
                        ov.as_deref(),
                        number,
                        page,
                        per_page,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_metadata" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_metadata_sync(&repo, ov.as_deref())
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_create" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let title = sp(p, "title");
            let body = sp(p, "body");
            let labels = vstr(p, "labels");
            let assignees = vstr(p, "assignees");
            let milestone = p["milestone"].as_u64();
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_create_sync(
                        &repo,
                        ov.as_deref(),
                        title,
                        body,
                        labels,
                        assignees,
                        milestone,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_update" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let number = uparam(p, "number", 0);
            let title = sp(p, "title");
            let body = sp(p, "body");
            let labels = vstr(p, "labels");
            let assignees = vstr(p, "assignees");
            let milestone = p["milestone"].as_u64();
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_update_sync(
                        &repo,
                        ov.as_deref(),
                        number,
                        title,
                        body,
                        labels,
                        assignees,
                        milestone,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_comment" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let number = uparam(p, "number", 0);
            let body = sp(p, "body");
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_comment_sync(&repo, ov.as_deref(), number, body)
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_set_state" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let number = uparam(p, "number", 0);
            let state = sp(p, "state");
            let comment = sp_opt(p, "comment");
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_set_state_sync(
                        &repo,
                        ov.as_deref(),
                        number,
                        state,
                        comment,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        "issues_activity_since" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let (repo, _) = forge_repo(p, &handle);
            let ov = remote_override(p);
            let issue_since = sp_opt(p, "issue_since");
            let comment_since = sp_opt(p, "comment_since");
            Some(
                match forge_blocking(move || {
                    crate::forge::issues::issue_activity_sync(
                        &repo,
                        ov.as_deref(),
                        issue_since,
                        comment_since,
                    )
                }) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err_detail(
                        "forge",
                        e.to_string(),
                        serde_json::to_value(&e).unwrap_or(serde_json::Value::Null),
                    ),
                },
            )
        }
        // ---- Streams as request ops (browser transport pages) ----
        "repo_log_stream" | "repo_file_history" => {
            Some(log_stream_op(daemon, p, op, token.clone()))
        }
        "repo_diff_stream" => Some(diff_stream_op(daemon, p)),
        "repo_diff_stream_cancel" => Some(Response::ok(json!(true))),
        // ---- Clone / transfers ----
        "repo_clone" => Some(clone_op(daemon, p, false, token.clone())),
        "clone_blobless" => Some(clone_op(daemon, p, true, token.clone())),
        "clone_cancel" => {
            let run_id = sp(p, "run_id");
            let killed = daemon
                .clones
                .lock()
                .remove(&run_id)
                .map(|child| {
                    let mut child = child.lock();
                    child.kill().is_ok()
                })
                .unwrap_or(false);
            Some(Response::ok(json!(killed)))
        }
        "repo_check_transfer_conflicts" => Some(transfer_conflicts_op(daemon, p)),
        "repo_import_entries" => Some(transfer_op(
            daemon,
            p,
            session_id.clone(),
            TransferKind::Import,
        )),
        "repo_export_entries" => Some(transfer_op(
            daemon,
            p,
            session_id.clone(),
            TransferKind::Export,
        )),
        "repo_copy_entries" => Some(transfer_op(
            daemon,
            p,
            session_id.clone(),
            TransferKind::Copy,
        )),
        "file_transfer_cancel" => {
            let transfer_id = sp(p, "transfer_id");
            let cancelled = daemon
                .transfers
                .lock()
                .get(&transfer_id)
                .map(|flag| {
                    flag.set_cancelled();
                    true
                })
                .unwrap_or(false);
            Some(Response::ok(json!(cancelled)))
        }
        "file_transfer_set_paused" => {
            let transfer_id = sp(p, "transfer_id");
            let paused = p["paused"].as_bool().unwrap_or(false);
            let applied = daemon
                .transfers
                .lock()
                .get(&transfer_id)
                .map(|flag| {
                    flag.set_paused(paused);
                    true
                })
                .unwrap_or(false);
            Some(Response::ok(json!(applied)))
        }
        // Bandwidth budget (Milestone 7): same Host-owned flags the
        // engine loops pace through; Developer+ via the mutation
        // ladder like pause/cancel.
        "file_transfer_set_rate_limit" => {
            let transfer_id = sp(p, "transfer_id");
            let bps = p["rate_limit_bps"].as_u64().unwrap_or(0);
            let applied = daemon
                .transfers
                .lock()
                .get(&transfer_id)
                .map(|flag| {
                    flag.set_rate_limit_bps(bps);
                    true
                })
                .unwrap_or(false);
            Some(Response::ok(json!(applied)))
        }
        // ---- Actions / PTY / project / opencode / editors ----
        "action_run" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let spec = crate::actions::ActionSpec {
                repo_id: handle.id.0.clone(),
                name: sp(p, "name"),
                command: sp(p, "command"),
                cwd: handle.root.clone(),
            };
            let sink: Arc<dyn crate::actions::ActionSink> = Arc::new(DaemonActionSink {
                daemon: daemon.clone(),
                session_id: session_id.clone(),
            });
            Some(
                match crate::actions::run_action(&daemon.actions, spec, sink) {
                    Ok(launch) => Response::ok(json!(launch.run_id)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "action_cancel" => {
            let run_id = sp(p, "run_id");
            Some(Response::ok(json!(daemon.actions.cancel(&run_id))))
        }
        "pty_create" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let Some(sid) = session_id.clone().or_else(|| sp_opt(p, "sessionId")) else {
                return Some(Response::err("invalid", "pty_create requires a sessionId"));
            };
            let terminal_id = format!("pty-{}", uuid::Uuid::new_v4());
            let root = handle.root.clone();
            Some(
                match spawn_terminal(daemon, &terminal_id, &sid, &root, None) {
                    Ok(()) => Response::ok(json!(terminal_id)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "pty_write" => {
            let key = sp(p, "session_id");
            let data = sp(p, "data");
            write_terminal_input_key(daemon, &key, data.as_bytes());
            Some(Response::ok(json!(null)))
        }
        "pty_resize" => {
            let key = sp(p, "session_id");
            let rows = uparam(p, "rows", 24) as u16;
            let cols = uparam(p, "cols", 80) as u16;
            let terminals = daemon.terminals.lock();
            if let Some(handle) = terminals.get(&key) {
                let _ = handle.master.resize(portable_pty::PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
            Some(Response::ok(json!(null)))
        }
        "pty_kill" => {
            let key = sp(p, "session_id");
            kill_terminal(daemon, &key);
            Some(Response::ok(json!(null)))
        }
        "project_detect" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return Some(r),
            };
            let root = handle.root.clone();
            Some(
                match run_blocking(move || Ok::<_, String>(crate::projects::detect_sync(&root))) {
                    Ok(v) => Response::ok(json!(v)),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "opencode_detect" => {
            let detected = crate::opencode::opencode_detect().await;
            Some(Response::ok(json!(detected)))
        }
        "opencode_serve_status" => {
            // The serve password opens the Host's opencode without the
            // grant ladder; a remote Client reaches that server only
            // through `ai.http` (Full grant, re-checked per read), so the
            // password never leaves this machine.
            let mut serve = daemon.opencode.status();
            if caller.auth_mode != "local" {
                serve.password = None;
            }
            Some(Response::ok(json!(serve)))
        }
        "opencode_serve_start" => {
            // Older Clients still send `cwd`/`force_cwd`; the server runs
            // from a neutral cwd and addresses workspaces per request.
            // Like `opencode_serve_status` above, the password never
            // leaves this machine for a remote Client (`ai.http` adds
            // it daemon-side) — start/stop must not hand it back.
            let registry = daemon.opencode.clone();
            let remote = caller.auth_mode != "local";
            Some(
                match run_blocking(move || Ok::<_, String>(registry.start())) {
                    Ok(mut v) => {
                        if remote {
                            v.password = None;
                        }
                        Response::ok(json!(v))
                    }
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "opencode_serve_stop" => {
            let registry = daemon.opencode.clone();
            let remote = caller.auth_mode != "local";
            Some(
                match run_blocking(move || Ok::<_, String>(registry.stop())) {
                    Ok(mut v) => {
                        if remote {
                            v.password = None;
                        }
                        Response::ok(json!(v))
                    }
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        "detect_editors" => {
            let editors = crate::editors::detect_editors().await;
            Some(match editors {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            })
        }
        "open_with" => {
            // Host-local launch (H class): the editor runs on the Host.
            let root = sp(p, "repo_root");
            let app_id = sp(p, "app_id");
            let found = crate::editors::detect_apps()
                .into_iter()
                .find(|a| a.id == app_id);
            Some(match found {
                Some(entry) => {
                    match crate::editors::open_path_with(&entry, std::path::Path::new(&root)) {
                        Ok(()) => Response::ok(json!({
                            "hostRun": true,
                            "note": "editor launched on the Host (labelled H path, ADR 0006)",
                        })),
                        Err(e) => Response::err("engine", e),
                    }
                }
                None => Response::err("engine", format!("unknown editor app: {app_id}")),
            })
        }
        "open_with_custom" => {
            let root = sp(p, "repo_root");
            let command = sp(p, "command");
            Some(
                match crate::editors::open_custom_with(&command, std::path::Path::new(&root)) {
                    Ok(()) => Response::ok(json!({
                        "hostRun": true,
                        "note": "editor launched on the Host (labelled H path, ADR 0006)",
                    })),
                    Err(e) => Response::err("engine", e),
                },
            )
        }
        // ---- Auth / cancel / diagnostics ----
        "auth_respond" => {
            let op_id = sp(p, "op_id");
            let answer = json!({
                "username": p["username"],
                "password": p["password"],
                "store": bparam(p, "store", false),
            });
            daemon
                .creds_answers
                .lock()
                .insert(op_id, answer.to_string());
            Some(Response::ok(json!(null)))
        }
        "op_cancel" => {
            let op_id = sp(p, "op_id");
            let mut cancelled = false;
            if let Some(flag) = daemon.op_cancels.lock().get(&op_id) {
                flag.store(true, std::sync::atomic::Ordering::Release);
                cancelled = true;
            }
            if let Some(child) = daemon.clones.lock().remove(&op_id) {
                let mut child = child.lock();
                cancelled = child.kill().is_ok() || cancelled;
            }
            Some(Response::ok(json!({"cancelled": cancelled})))
        }
        "diagnostics_bundle" => Some(diagnostics_op(daemon, p)),
        _ => {
            if CLIENT_LOCAL_OPS.contains(&op) {
                Some(Response::err_detail(
                    "capability_missing",
                    format!("op {op} is Client-local by classification (spec 04 C/F) and is never proxied to the daemon"),
                    json!({"op": op, "class": "client-local"}),
                ))
            } else {
                None
            }
        }
    }
}

fn maintenance_op_run(workdir: &Path, git_dir: &Path, op_name: &str) -> Result<String, String> {
    use crate::maintenance::MaintenanceOp;
    let parsed = match op_name {
        "gc" => MaintenanceOp::Gc,
        "prune" => MaintenanceOp::Prune,
        "commit_graph" => MaintenanceOp::CommitGraph,
        "pack_refs" => MaintenanceOp::PackRefs,
        "count_objects" => {
            return crate::maintenance::count_objects(workdir).map(|(loose, packed_kib)| {
                format!("loose objects: {loose}, packed size: {packed_kib} KiB")
            });
        }
        "fsck" => {
            return crate::maintenance::fsck_run(workdir, git_dir).map(|(dangling, samples)| {
                format!(
                    "dangling objects: {dangling}{}",
                    if samples.is_empty() {
                        String::new()
                    } else {
                        format!(" (e.g. {})", samples.first().unwrap_or(&String::new()))
                    }
                )
            });
        }
        other => return Err(format!("unknown maintenance op `{other}`")),
    };
    crate::maintenance::git_run(workdir, parsed.args())
}

fn clean_op_daemon(daemon: &Daemon, p: &Value) -> Response {
    let handle = match repo_handle(daemon, p) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let root = handle.root.clone();
    let paths = vstr(p, "paths");
    let reason = sp(p, "checkpoint_reason");
    let checkpoint = p["checkpoint"].as_bool().unwrap_or(true);
    let handle2 = handle.clone();
    match run_blocking(move || {
        // Validate first (zero side effects on rejection), then checkpoint,
        // then delete — mirroring ipc::mutations::clean_op ordering.
        let mut resolved = Vec::with_capacity(paths.len());
        for path in &paths {
            if path.trim().is_empty() || path.trim() == "." {
                return Err(format!(
                    "clean path must be a non-empty workdir-relative path: `{path}`"
                ));
            }
            let full = crate::workspace::validate_rel_path(&root, path)?;
            if full == root {
                return Err(format!("clean path escapes the repository: `{path}`"));
            }
            resolved.push(full);
        }
        if checkpoint {
            let repo_arc = handle2.repo().map_err(|e| e.to_string())?;
            let repo = repo_arc.lock();
            handle2
                .m3()
                .checkpoint_create_scoped(&repo, &reason, &paths)
                .map_err(|e| e.to_string())?;
        }
        let mut removed = 0u32;
        for full in &resolved {
            let Ok(meta) = std::fs::symlink_metadata(full) else {
                continue;
            };
            let result = if meta.is_dir() {
                std::fs::remove_dir_all(full)
            } else {
                std::fs::remove_file(full)
            };
            result.map_err(|e| format!("removing `{}` failed: {e}", full.display()))?;
            removed += 1;
        }
        handle2
            .generation_shared()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok::<u32, String>(removed)
    }) {
        Ok(n) => Response::ok(json!(n)),
        Err(e) => Response::err("engine", e),
    }
}

fn delete_entry_daemon(daemon: &Daemon, p: &Value) -> Response {
    let handle = match repo_handle(daemon, p) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let root = handle.root.clone();
    let path = sp(p, "path");
    let handle2 = handle.clone();
    match run_blocking(move || {
        // Checkpoint-scoped delete mirrors the desktop ipc lane.
        let paths = vec![path.clone()];
        if let Ok(repo_arc) = handle2.repo() {
            let repo = repo_arc.lock();
            let _ = handle2
                .m3()
                .checkpoint_create_scoped(&repo, "pre-delete-entry", &paths);
        }
        let ws = LocalWorkspaceService::new(root);
        ws.delete_entry(&path).map_err(|e| e.to_string())
    }) {
        Ok(()) => Response::ok(json!(null)),
        Err(e) => Response::err("io", e),
    }
}

fn log_stream_op(
    daemon: &Daemon,
    p: &Value,
    op: &str,
    token: Arc<std::sync::atomic::AtomicBool>,
) -> Response {
    let handle = match repo_handle(daemon, p) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let mut filter: crate::engine::types::LogFilter =
        serde_json::from_value(p["filter"].clone()).unwrap_or_default();
    if op == "repo_file_history" {
        filter.path = Some(sp(p, "path"));
    }
    // Chunked collect: `after` resumes a previous chunk's cursor and
    // `page_budget` (1..=200, default 200) caps pages per response, so
    // framed transports stay under the 16 MiB frame cap and the client
    // loops chunks until the final `next_cursor: null` page.
    let page_budget = p["page_budget"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, 200))
        .unwrap_or(200);
    let initial_after = p["after"].as_str().map(str::to_string);
    match run_blocking(move || {
        let repo_arc = handle.repo().map_err(|e| e.to_string())?;
        let repo = repo_arc.lock();
        let start_generation = handle.generation();
        let mut lanes = crate::graph::types::LaneState::default();
        // Serialize each page to JSON text as it is walked instead of
        // accumulating a `Vec<Value>` tree: a 100k-commit walk retained
        // ~1 GiB of per-page Value nodes (plus allocator retention)
        // before the response was ever sent. The text buffer is bounded
        // by the serialized payload itself; the single `Value` parse at
        // the end is transient.
        let mut buf = String::from("{\"pages\":[");
        let mut first = true;
        let mut after: Option<String> = initial_after;
        for _ in 0..page_budget {
            if token.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let cancel = || token.load(std::sync::atomic::Ordering::Relaxed);
            let result = handle.engine().log_for_consumer(
                &repo,
                &filter,
                500,
                after.as_deref(),
                "",
                Some(&cancel),
            );
            let (commits, next) = match result {
                Ok(v) => v,
                Err(crate::engine::git_engine::EngineError::Cancelled) => break,
                Err(e) => return Err(e.to_string()),
            };
            let rows = crate::graph::types::layout_page(&commits, &mut lanes);
            let done = next.is_none();
            let page = crate::ipc::log::LogPage {
                commits,
                rows,
                next_cursor: next.clone(),
                generation: start_generation,
            };
            let text = serde_json::to_string(&page).map_err(|e| e.to_string())?;
            if !first {
                buf.push(',');
            }
            first = false;
            buf.push_str(&text);
            if done {
                break;
            }
            after = next;
        }
        buf.push_str("]}");
        Ok::<_, String>(buf)
    }) {
        // Raw text straight into the frame: parsing it into a Value
        // tree first cost ~10x the payload in RSS on 100k walks.
        Ok(buf) => Response::ok_raw(buf),
        Err(e) => Response::err("engine", e),
    }
}

fn diff_stream_op(daemon: &Daemon, p: &Value) -> Response {
    let handle = match repo_handle(daemon, p) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let old: crate::engine::types::DiffSide = match serde_json::from_value(p["old"].clone()) {
        Ok(v) => v,
        Err(e) => return Response::err("invalid", e.to_string()),
    };
    let new: crate::engine::types::DiffSide = match serde_json::from_value(p["new"].clone()) {
        Ok(v) => v,
        Err(e) => return Response::err("invalid", e.to_string()),
    };
    let paths: Option<Vec<String>> = p["paths"].as_array().map(|a| {
        a.iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    });
    let ignore_ws = p["query"]["ignore_whitespace"].as_bool().unwrap_or(false);
    match run_blocking(move || {
        let repo_arc = handle.repo().map_err(|e| e.to_string())?;
        let repo = repo_arc.lock();
        handle
            .engine()
            .diff(&repo, &old, &new, paths.as_deref(), ignore_ws)
            .map_err(|e| e.to_string())
    }) {
        Ok(files) => {
            // Same incremental assembly as `log_stream_op`: serialize
            // chunks into one text buffer instead of retaining a
            // `Vec<Value>` tree of every chunk.
            let mut buf = String::from("{\"pages\":[");
            for (i, chunk) in files.chunks(50).enumerate() {
                if i > 0 {
                    buf.push(',');
                }
                match serde_json::to_string(chunk) {
                    Ok(text) => buf.push_str(&text),
                    Err(e) => return Response::err("engine", e.to_string()),
                }
            }
            buf.push_str("]}");
            Response::ok_raw(buf)
        }
        Err(e) => Response::err("engine", e),
    }
}

fn clone_op(
    daemon: &Daemon,
    p: &Value,
    blobless: bool,
    token: Arc<std::sync::atomic::AtomicBool>,
) -> Response {
    let url = sp(p, "url");
    let destination = sp(p, "destination");
    let depth = p["depth"].as_u64();
    let run_id = sp_opt(p, "run_id");
    if url.trim().is_empty() || destination.trim().is_empty() {
        return Response::err("invalid", "clone url and destination are required");
    }
    let dest_path = std::path::PathBuf::from(&destination);
    if dest_path.exists() {
        let empty = dest_path.is_dir()
            && std::fs::read_dir(&dest_path)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
        if !empty {
            return Response::err(
                "invalid",
                format!("clone destination `{destination}` already exists and is not empty"),
            );
        }
    }
    let mut cmd = crate::process::command("git");
    crate::cli::apply_sanitized_env(&mut cmd);
    cmd.arg("clone").arg("--quiet");
    if blobless {
        cmd.arg("--filter=blob:none");
    }
    if let Some(d) = depth {
        cmd.arg("--depth").arg(d.to_string());
    }
    cmd.arg(&url).arg(&destination);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Response::err("engine", format!("spawn git clone: {e}")),
    };
    let child = Arc::new(Mutex::new(child));
    if let Some(id) = &run_id {
        daemon.clones.lock().insert(id.clone(), child.clone());
    }
    let wait_child = child.clone();
    let result = run_blocking(move || {
        // Poll try_wait so op_cancel / clone_cancel (token or child kill)
        // preempts the clone promptly instead of at process exit.
        loop {
            if token.load(std::sync::atomic::Ordering::Relaxed) {
                let mut guard = wait_child.lock();
                let _ = guard.kill();
                return Err("cancelled".to_string());
            }
            {
                let mut guard = wait_child.lock();
                match guard.try_wait() {
                    Ok(Some(status)) => {
                        return if status.success() {
                            Ok(())
                        } else {
                            Err(format!("git clone failed: {status}"))
                        };
                    }
                    Ok(None) => {}
                    Err(e) => return Err(format!("wait git clone: {e}")),
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    if let Some(id) = &run_id {
        daemon.clones.lock().remove(id);
    }
    match result {
        Ok(()) => Response::ok(json!(destination)),
        Err(e) => Response::err("engine", e),
    }
}

// -- Clone-on-target (ADR 0009 Phase 3) ------------------------------------
//
// `host.cloneCheckout`: clone (or adopt) a Repository checkout on THIS
// Host so a Client can add the machine to an existing Repository Tab.
// Sessionless (see SESSIONLESS_HOST_OPS): progress streams to the
// requesting connection as `clone.progress` events, cancellation rides
// runId tokens, and success registers the Checkout so
// `host.listCheckouts` / `session.open` see it immediately.

/// Ignored-env relay caps (ADR 0009 Phase 3; mirrored Client-side in
/// `hostClone.ts`): at most this many files / total decoded bytes ride
/// along with a clone. Exceeding either refuses the RELAY only — the
/// clone itself still succeeds (relay is non-fatal by design).
const CLONE_RELAY_MAX_FILES: usize = 200;
const CLONE_RELAY_MAX_BYTES: usize = 1024 * 1024;

/// What to do about a `host.cloneCheckout` destination, decided before
/// anything is written.
#[derive(Debug, PartialEq)]
enum CloneDestination {
    /// Missing path or empty directory: clone into it.
    Clone,
    /// An existing git repo whose grouping key matches the expected
    /// Repository key: register it as the Checkout instead of cloning.
    Adopt,
}

fn classify_clone_destination(
    dest: &Path,
    repository_key: Option<&str>,
) -> Result<CloneDestination, String> {
    if !dest.exists() {
        return Ok(CloneDestination::Clone);
    }
    if !dest.is_dir() {
        return Err(format!(
            "clone destination `{}` exists and is not a directory",
            dest.display()
        ));
    }
    let empty = std::fs::read_dir(dest)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false);
    if empty {
        return Ok(CloneDestination::Clone);
    }
    // Non-empty: adopt only a verifiably-identical repository (a
    // same-repo unmanaged clone the user made by hand). Anything else
    // — a different repo, a non-repo tree, a repo whose remotes don't
    // normalize — is refused rather than merged into.
    // Identity discovery walks ancestors. Only adopt a checkout root,
    // including a linked worktree whose .git marker is a file.
    if !dest.join(".git").exists() {
        return Err(format!(
            "clone destination `{}` already exists and is not empty",
            dest.display()
        ));
    }
    match super::repository_identity::compute_identity(dest) {
        Some(identity) => {
            let key = identity.grouping_key().to_string();
            match repository_key {
                Some(expected) if expected == key => Ok(CloneDestination::Adopt),
                Some(expected) => Err(format!(
                    "clone destination `{}` is a different repository ({key}), expected {expected}",
                    dest.display()
                )),
                None => Err(format!(
                    "clone destination `{}` already exists and is not empty",
                    dest.display()
                )),
            }
        }
        None => Err(format!(
            "clone destination `{}` already exists and is not empty",
            dest.display()
        )),
    }
}

/// One ignored-env file to relay into a freshly cloned/adopted
/// Checkout (wire: `{path, contentB64}`; path is workdir-relative).
#[derive(Debug, Clone, PartialEq)]
struct RelayFile {
    path: String,
    content_b64: String,
}

fn parse_relay_files(p: &Value) -> Vec<RelayFile> {
    let Some(files) = p["files"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for f in files {
        let (Some(path), Some(content_b64)) = (f["path"].as_str(), f["contentB64"].as_str()) else {
            continue;
        };
        if !path.is_empty() {
            out.push(RelayFile {
                path: path.to_string(),
                content_b64: content_b64.to_string(),
            });
        }
    }
    out
}

/// Writes relay files under `dest`, never overwriting an existing file
/// (a fresh clone's tracked `.env.example` must not be clobbered by
/// the source's copy; an adopted checkout keeps its own `.env`).
/// Returns (relayed, skipped, fatal_error): a cap/base64 violation is
/// fatal to the relay as a whole (nothing written) but never to the
/// clone. Per-file failures skip just that file.
fn write_relay_files(
    dest: &Path,
    files: &[RelayFile],
) -> (Vec<String>, Vec<String>, Option<String>) {
    let all_paths = || files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
    if files.len() > CLONE_RELAY_MAX_FILES {
        return (
            Vec::new(),
            all_paths(),
            Some(format!(
                "relay refused: {} files exceeds the {CLONE_RELAY_MAX_FILES}-file cap",
                files.len()
            )),
        );
    }
    let mut decoded: Vec<Vec<u8>> = Vec::with_capacity(files.len());
    let mut total = 0usize;
    for f in files {
        match super::identity::unb64(&f.content_b64) {
            Ok(bytes) => {
                total += bytes.len();
                decoded.push(bytes);
            }
            Err(e) => {
                return (
                    Vec::new(),
                    all_paths(),
                    Some(format!(
                        "relay refused: `{}` is not valid base64: {e}",
                        f.path
                    )),
                );
            }
        }
    }
    if total > CLONE_RELAY_MAX_BYTES {
        return (
            Vec::new(),
            all_paths(),
            Some(format!(
                "relay refused: {total} total bytes exceeds the {CLONE_RELAY_MAX_BYTES}-byte cap"
            )),
        );
    }
    let mut relayed = Vec::new();
    let mut skipped = Vec::new();
    for (file, bytes) in files.iter().zip(decoded) {
        match write_one_relay_file(dest, &file.path, &bytes) {
            Ok(true) => relayed.push(file.path.clone()),
            _ => skipped.push(file.path.clone()),
        }
    }
    (relayed, skipped, None)
}

fn write_one_relay_file(dest: &Path, rel: &str, bytes: &[u8]) -> Result<bool, String> {
    let full = crate::workspace::validate_rel_path(dest, rel)?;
    if full.exists() {
        return Ok(false);
    }
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&full, bytes).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Emits one `clone.progress` event frame to the requesting connection
/// (the Client's event bridge forwards it as Tauri `clone-progress`).
fn emit_clone_progress(
    tx: &mpsc::Sender<Frame>,
    url: &str,
    run_id: &str,
    stats: &crate::ipc::net::CloneStats,
) {
    let event = Event {
        seq: 0,
        ts: utc_now_iso(),
        kind: "clone.progress".to_string(),
        session_id: None,
        data: json!({
            "url": url,
            "received": stats.received_bytes,
            "total": stats.total_objects,
            "objects": stats.received_objects,
            "run_id": run_id,
        }),
    };
    if let Ok(frame) = frame_json(crate::mgp::kind::EVENT, 0, &event) {
        let _ = tx.try_send(frame);
    }
}

fn host_clone_checkout_inner(
    daemon: &Daemon,
    p: &Value,
    tx: &mpsc::Sender<Frame>,
) -> Result<Response, String> {
    let url = sp(p, "url");
    let destination = sp(p, "destination");
    let repository_key = sp_opt(p, "repositoryKey");
    let run_id = sp_opt(p, "runId").unwrap_or_else(|| format!("clone-{}", uuid::Uuid::new_v4()));
    if url.trim().is_empty() {
        return Ok(Response::err("invalid", "clone url is required"));
    }
    let dest = PathBuf::from(&destination);
    if !dest.is_absolute() {
        return Ok(Response::err(
            "invalid",
            "clone destination must be an absolute path on this Host",
        ));
    }
    let plan = match classify_clone_destination(&dest, repository_key.as_deref()) {
        Ok(plan) => plan,
        Err(e) => return Ok(Response::err("invalid", e)),
    };
    let adopted = plan == CloneDestination::Adopt;
    if !adopted {
        let existed_before = dest.exists();
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        let workdir = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
        daemon
            .clone_tokens
            .lock()
            .insert(run_id.clone(), token.clone());
        let tx_c = tx.clone();
        let url_c = url.clone();
        let run_id_c = run_id.clone();
        let mut stats = crate::ipc::net::CloneStats {
            received_bytes: 0,
            received_objects: 0,
            total_objects: 0,
        };
        let mut last_emit = std::time::Instant::now();
        let args: Vec<String> = vec![
            "clone".into(),
            "--progress".into(),
            url.clone(),
            destination.clone(),
        ];
        let result = crate::cli::git_stream(
            &workdir,
            &args,
            &mut |line: &str| {
                for part in crate::ipc::net::parse_clone_progress_line(line) {
                    let done = match part {
                        crate::ipc::net::CloneProgressPart::Receiving {
                            received_objects,
                            total_objects,
                            received_bytes,
                        } => {
                            stats.received_objects = received_objects;
                            stats.total_objects = total_objects;
                            if let Some(bytes) = received_bytes {
                                stats.received_bytes = bytes;
                            }
                            total_objects > 0 && received_objects >= total_objects
                        }
                        crate::ipc::net::CloneProgressPart::Resolving {
                            done_objects,
                            total_objects,
                        } => {
                            if stats.total_objects == 0 {
                                stats.total_objects = total_objects;
                            }
                            if stats.total_objects > 0 {
                                stats.received_objects = stats.total_objects;
                            }
                            total_objects > 0 && done_objects >= total_objects
                        }
                    };
                    if crate::ipc::net::clone_emit_ready(
                        last_emit.elapsed().as_millis() as u64,
                        done,
                    ) {
                        last_emit = std::time::Instant::now();
                        emit_clone_progress(&tx_c, &url_c, &run_id_c, &stats);
                    }
                }
            },
            Some(&token),
        );
        daemon.clone_tokens.lock().remove(&run_id);
        if let Err(e) = result {
            crate::ipc::net::cleanup_failed_clone(&dest, existed_before);
            return Ok(Response::err("engine", e));
        }
    }
    let canonical = canonicalize_checkout_path(&destination);
    let rec = daemon.sessions.register_checkout(&canonical);
    let files = parse_relay_files(p);
    let (relayed, relay_skipped, relay_error) = if files.is_empty() {
        (Vec::new(), Vec::new(), None)
    } else {
        write_relay_files(&canonical, &files)
    };
    let mut result = json!({
        "path": rec.path,
        "adopted": adopted,
        "checkout": rec,
        "relayed": relayed,
        "relaySkipped": relay_skipped,
    });
    if let Some(e) = relay_error {
        result["relayError"] = json!(e);
    }
    Ok(Response::ok(result))
}

#[cfg(test)]
mod clone_target_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-clone-target-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_repo(dir: &Path, origin_url: Option<&str>) {
        let repo = git2::Repository::init(dir).unwrap();
        if let Some(url) = origin_url {
            repo.remote("origin", url).unwrap();
        }
        std::fs::write(dir.join("README.md"), b"hello\n").unwrap();
    }

    #[test]
    fn classify_missing_and_empty_clone() {
        let base = temp_dir("classify-clone");
        assert_eq!(
            classify_clone_destination(&base.join("missing"), None).unwrap(),
            CloneDestination::Clone
        );
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            classify_clone_destination(&empty, None).unwrap(),
            CloneDestination::Clone
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn classify_adopts_only_the_same_repository() {
        let base = temp_dir("classify-adopt");
        let repo_dir = base.join("jellyplay");
        git_repo(&repo_dir, Some("git@github.com:acme/jellyplay.git"));
        let key = "github.com/acme/jellyplay";
        assert_eq!(
            classify_clone_destination(&repo_dir, Some(key)).unwrap(),
            CloneDestination::Adopt
        );
        assert!(
            classify_clone_destination(&repo_dir, Some("github.com/acme/other"))
                .unwrap_err()
                .contains("different repository")
        );
        let child = repo_dir.join("src");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("main.rs"), "").unwrap();
        assert!(classify_clone_destination(&child, Some(key)).is_err());
        assert!(classify_clone_destination(&repo_dir, None)
            .unwrap_err()
            .contains("already exists"));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn classify_refuses_unrelated_non_empty_dirs() {
        let base = temp_dir("classify-refuse");
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("notes.txt"), b"x").unwrap();
        assert!(classify_clone_destination(&plain, Some("github.com/a/b"))
            .unwrap_err()
            .contains("already exists"));
        let file = base.join("a-file");
        std::fs::write(&file, b"x").unwrap();
        assert!(classify_clone_destination(&file, None)
            .unwrap_err()
            .contains("not a directory"));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn relay_writes_new_files_and_never_overwrites() {
        let base = temp_dir("relay-write");
        let dest = base.join("repo");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join(".env.example"), b"template\n").unwrap();
        let files = vec![
            RelayFile {
                path: ".env".into(),
                content_b64: b64(b"SECRET=1\n"),
            },
            RelayFile {
                path: ".env.example".into(),
                content_b64: b64(b"SECRET=2\n"),
            },
            RelayFile {
                path: "apps/web/.dev.vars".into(),
                content_b64: b64(b"TOKEN=x\n"),
            },
            RelayFile {
                path: "../escape.env".into(),
                content_b64: b64(b"nope\n"),
            },
        ];
        let (relayed, skipped, error) = write_relay_files(&dest, &files);
        assert_eq!(error, None);
        assert_eq!(relayed, vec![".env", "apps/web/.dev.vars"]);
        assert_eq!(skipped, vec![".env.example", "../escape.env"]);
        assert_eq!(std::fs::read(dest.join(".env")).unwrap(), b"SECRET=1\n");
        assert_eq!(
            std::fs::read(dest.join(".env.example")).unwrap(),
            b"template\n"
        );
        assert_eq!(
            std::fs::read(dest.join("apps/web/.dev.vars")).unwrap(),
            b"TOKEN=x\n"
        );
        assert!(!base.join("escape.env").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn relay_caps_refuse_the_whole_relay_but_not_bad_base64_either() {
        let base = temp_dir("relay-caps");
        let dest = base.join("repo");
        std::fs::create_dir_all(&dest).unwrap();
        let too_many: Vec<RelayFile> = (0..(CLONE_RELAY_MAX_FILES + 1))
            .map(|i| RelayFile {
                path: format!(".env{i}"),
                content_b64: b64(b"x"),
            })
            .collect();
        let (relayed, skipped, error) = write_relay_files(&dest, &too_many);
        assert!(relayed.is_empty());
        assert_eq!(skipped.len(), CLONE_RELAY_MAX_FILES + 1);
        assert!(error.unwrap().contains("cap"));

        let too_big = vec![RelayFile {
            path: ".env".into(),
            content_b64: b64(&vec![b'x'; CLONE_RELAY_MAX_BYTES + 1]),
        }];
        let (relayed, _, error) = write_relay_files(&dest, &too_big);
        assert!(relayed.is_empty());
        assert!(error.unwrap().contains("cap"));

        let bad = vec![RelayFile {
            path: ".env".into(),
            content_b64: "!!!not-base64!!!".into(),
        }];
        let (relayed, _, error) = write_relay_files(&dest, &bad);
        assert!(relayed.is_empty());
        assert!(error.unwrap().contains("base64"));
        assert!(!dest.join(".env").exists());
        std::fs::remove_dir_all(&base).ok();
    }
}

#[derive(Clone, Copy)]
enum TransferKind {
    Import,
    Export,
    Copy,
}

fn transfer_sink(
    daemon: &Arc<Daemon>,
    session_id: &Option<String>,
) -> crate::file_transfer::ProgressSink {
    let daemon = daemon.clone();
    let session_id = session_id.clone();
    Arc::new(move |ev| {
        if let Some(sid) = &session_id {
            let _ = daemon.emit_event(sid, "file.transfer.progress", json!(ev));
        }
    })
}

fn transfer_op(
    daemon: &Arc<Daemon>,
    p: &Value,
    session_id: Option<String>,
    kind: TransferKind,
) -> Response {
    let transfer_id = sp(p, "transfer_id");
    if transfer_id.is_empty() {
        return Response::err("invalid", "transfer_id required");
    }
    let policy: crate::file_transfer::ConflictPolicy =
        match serde_json::from_value(p["conflict_policy"].clone()) {
            Ok(v) => v,
            Err(e) => return Response::err("invalid", e.to_string()),
        };
    let cancel = Arc::new(crate::file_transfer::TransferFlags::new());
    daemon
        .transfers
        .lock()
        .insert(transfer_id.clone(), cancel.clone());
    let sink = transfer_sink(daemon, &session_id);
    let daemon_c = daemon.clone();
    let p = p.clone();
    let transfer_id_after = transfer_id.clone();
    let result = run_blocking(
        move || -> Result<crate::file_transfer::FileTransferResult, String> {
            let daemon = &daemon_c;
            let p = &p;
            match kind {
                TransferKind::Import => {
                    let handle = daemon_repos_get(daemon, p["repo_id"].as_str().unwrap_or(""))?;
                    let root = handle.root.clone();
                    let dest_dir = sp(p, "dest_dir");
                    let dest = if dest_dir.is_empty() {
                        root.clone()
                    } else {
                        crate::workspace::validate_rel_path(&root, &dest_dir)?
                    };
                    let sources: Vec<std::path::PathBuf> = vstr(p, "sources")
                        .into_iter()
                        .map(std::path::PathBuf::from)
                        .collect();
                    crate::file_transfer::copy_local_to_local_sync(
                        &sources,
                        &dest,
                        Some(&root),
                        policy,
                        transfer_id.clone(),
                        handle.id.0.clone(),
                        crate::file_transfer::FileTransferDirection::ToRepo,
                        cancel.clone(),
                        sink.clone(),
                    )
                }
                TransferKind::Export => {
                    let handle = daemon_repos_get(daemon, p["repo_id"].as_str().unwrap_or(""))?;
                    let root = handle.root.clone();
                    let dest = std::path::PathBuf::from(sp(p, "dest_dir"));
                    if dest.as_os_str().is_empty() {
                        return Err("destination directory must not be empty".to_string());
                    }
                    let mut sources = Vec::new();
                    for rel in vstr(p, "paths") {
                        if rel.is_empty() {
                            return Err("cannot copy the repository root itself".to_string());
                        }
                        sources.push(crate::workspace::validate_rel_path(&root, &rel)?);
                    }
                    crate::file_transfer::copy_local_to_local_sync(
                        &sources,
                        &dest,
                        None,
                        policy,
                        transfer_id.clone(),
                        handle.id.0.clone(),
                        crate::file_transfer::FileTransferDirection::FromRepo,
                        cancel.clone(),
                        sink.clone(),
                    )
                }
                TransferKind::Copy => {
                    let src = daemon_repos_get(daemon, p["source_repo_id"].as_str().unwrap_or(""))?;
                    let dst = daemon_repos_get(daemon, p["dest_repo_id"].as_str().unwrap_or(""))?;
                    let dest_dir = sp(p, "dest_dir");
                    let dest = if dest_dir.is_empty() {
                        dst.root.clone()
                    } else {
                        crate::workspace::validate_rel_path(&dst.root, &dest_dir)?
                    };
                    let mut sources = Vec::new();
                    for rel in vstr(p, "source_paths") {
                        if rel.is_empty() {
                            return Err("cannot copy the repository root itself".to_string());
                        }
                        sources.push(crate::workspace::validate_rel_path(&src.root, &rel)?);
                    }
                    crate::file_transfer::copy_local_to_local_sync(
                        &sources,
                        &dest,
                        Some(&dst.root),
                        policy,
                        transfer_id.clone(),
                        dst.id.0.clone(),
                        crate::file_transfer::FileTransferDirection::WithinRepo,
                        cancel.clone(),
                        sink.clone(),
                    )
                }
            }
        },
    );
    daemon.transfers.lock().remove(&transfer_id_after);
    match result {
        Ok(r) => Response::ok(json!(r)),
        Err(e) => Response::err("io", e),
    }
}

fn daemon_repos_get(
    daemon: &Daemon,
    repo_id: &str,
) -> Result<Arc<crate::repo::RepoHandle>, String> {
    daemon
        .repos
        .get(&crate::engine::types::RepoId(repo_id.to_string()))
        .ok_or_else(|| format!("repo not open: {repo_id}"))
}

/// `host.createDir` backing logic: create an absolute directory
/// (parents included, idempotent when it already exists as a
/// directory; an existing file errors).
fn host_create_dir(path: &str) -> Result<(), String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(format!("path must be absolute: `{}`", path.display()));
    }
    std::fs::create_dir_all(path).map_err(|e| format!("creating {}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Inter-host file relay backing logic (host.fileRelay.v1): chunked range
// read/write, recursive scan, and guarded remove — the byte lane the
// Client process streams over for cross-machine paste legs.
// ---------------------------------------------------------------------------

/// Per-request cap on one `host.readFileChunk` (1 MiB → ~1.4 MiB of
/// base64 JSON, far inside the 16 MiB MGP frame limit).
const RELAY_READ_MAX: usize = 1024 * 1024;
/// Cap on one `host.scanPaths` manifest (50k entries ≈ 4 MiB of JSON).
const RELAY_SCAN_MAX_ENTRIES: usize = 50_000;
/// Directory nesting cap for scans (mirrors the transfer engine's).
const RELAY_SCAN_MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
struct RelayScanEntry {
    path: String,
    is_dir: bool,
    size: u64,
    mode: Option<u32>,
    modified_ms: u64,
}

fn relay_mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn relay_apply_mode(path: &Path, mode: Option<u32>) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(m))
            .map_err(|e| format!("setting permissions on `{}`: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn relay_require_absolute(path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(format!("path must be absolute: `{path}`"));
    }
    Ok(p.to_path_buf())
}

/// Recursive manifest for `host.scanPaths`: for each top-level path its
/// own entry first, then (for directories) every descendant in sorted
/// order. Symlinks to files are followed (as file entries); symlinked
/// directories are skipped to avoid cycles — mirroring the local copy
/// planner. `skip_git` drops any entry named `.git`.
fn relay_scan_paths(paths: &[String], skip_git: bool) -> Result<Vec<RelayScanEntry>, String> {
    let mut out = Vec::new();
    for top in paths {
        let top_path = relay_require_absolute(top)?;
        relay_scan_one(&top_path, skip_git, 0, &mut out)?;
    }
    Ok(out)
}

fn relay_scan_one(
    path: &Path,
    skip_git: bool,
    depth: usize,
    out: &mut Vec<RelayScanEntry>,
) -> Result<(), String> {
    if out.len() >= RELAY_SCAN_MAX_ENTRIES {
        return Err(format!(
            "tree exceeds {RELAY_SCAN_MAX_ENTRIES} entries — copy a subfolder instead"
        ));
    }
    if depth > RELAY_SCAN_MAX_DEPTH {
        return Err(format!(
            "directory nesting exceeds {RELAY_SCAN_MAX_DEPTH} levels at `{}`",
            path.display()
        ));
    }
    // `metadata` follows symlinks: a symlink-to-file source copies as a
    // file; symlink children are filtered by the caller below.
    let meta = std::fs::metadata(path).map_err(|e| format!("stat `{}`: {e}", path.display()))?;
    let entry_path = path.to_string_lossy().into_owned();
    if meta.is_dir() {
        out.push(RelayScanEntry {
            path: entry_path,
            is_dir: true,
            size: 0,
            mode: relay_mode_of(&meta),
            modified_ms: crate::file_transfer::mtime_ms_of(&meta),
        });
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .map_err(|e| format!("reading `{}`: {e}", path.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("reading `{}`: {e}", path.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= RELAY_SCAN_MAX_ENTRIES {
                return Err(format!(
                    "tree exceeds {RELAY_SCAN_MAX_ENTRIES} entries — copy a subfolder instead"
                ));
            }
            if skip_git && entry.file_name() == ".git" {
                continue;
            }
            if crate::file_transfer::is_partial_name(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let child = entry.path();
            let sym_meta = std::fs::symlink_metadata(&child)
                .map_err(|e| format!("stat `{}`: {e}", child.display()))?;
            if sym_meta.file_type().is_symlink() {
                if let Ok(target) = std::fs::metadata(&child) {
                    if target.is_dir() {
                        // Materialize symlinked dirs as trees (depth-capped).
                        relay_scan_one(&child, skip_git, depth + 1, out)?;
                    } else if target.is_file() {
                        out.push(RelayScanEntry {
                            path: child.to_string_lossy().into_owned(),
                            is_dir: false,
                            size: target.len(),
                            mode: relay_mode_of(&target),
                            modified_ms: crate::file_transfer::mtime_ms_of(&target),
                        });
                    }
                }
                continue;
            }
            relay_scan_one(&child, skip_git, depth + 1, out)?;
        }
        Ok(())
    } else if meta.is_file() {
        out.push(RelayScanEntry {
            path: entry_path,
            is_dir: false,
            size: meta.len(),
            mode: relay_mode_of(&meta),
            modified_ms: crate::file_transfer::mtime_ms_of(&meta),
        });
        Ok(())
    } else {
        Err(format!("unsupported entry type at `{}`", path.display()))
    }
}

/// `host.readFileChunk`: up to `RELAY_READ_MAX` bytes at `offset`
/// (clamped to the file), plus the total file size. Reading at/past
/// EOF yields an empty chunk — the Client's EOF signal.
fn relay_read_chunk(path: &str, offset: u64, length: usize) -> Result<(Vec<u8>, u64), String> {
    use std::io::{Read, Seek, SeekFrom};
    let p = relay_require_absolute(path)?;
    let mut file = std::fs::File::open(&p).map_err(|e| format!("opening `{path}`: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("stat `{path}`: {e}"))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: `{path}`"));
    }
    let size = meta.len();
    if offset >= size || length == 0 {
        return Ok((Vec::new(), size));
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seeking `{path}`: {e}"))?;
    let want = (length.min(RELAY_READ_MAX) as u64).min(size - offset) as usize;
    let mut buf = vec![0u8; want];
    file.read_exact(&mut buf)
        .map_err(|e| format!("reading `{path}`: {e}"))?;
    Ok((buf, size))
}

/// `host.writeFileChunk`: write `bytes` at `offset`, creating the file
/// (and optionally its parents) as needed. `truncate` with offset 0
/// resets the file first — the Client sends it on a file's first
/// chunk. Returns the new file size.
fn relay_write_chunk(
    path: &str,
    offset: u64,
    bytes: &[u8],
    create_parents: bool,
    truncate: bool,
    mode: Option<u32>,
) -> Result<u64, String> {
    use std::io::{Seek, SeekFrom, Write};
    let p = relay_require_absolute(path)?;
    if create_parents {
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating `{}`: {e}", parent.display()))?;
            }
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&p)
        .map_err(|e| format!("opening `{path}` for writing: {e}"))?;
    if truncate && offset == 0 {
        file.set_len(0)
            .map_err(|e| format!("truncating `{path}`: {e}"))?;
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seeking `{path}`: {e}"))?;
    file.write_all(bytes)
        .map_err(|e| format!("writing `{path}`: {e}"))?;
    relay_apply_mode(&p, mode)?;
    let size = file
        .metadata()
        .map_err(|e| format!("stat `{path}`: {e}"))?
        .len();
    Ok(size)
}

/// `host.removePath`: delete a file or symlink, or a directory tree
/// when `recursive`. Guards: absolute only, filesystem roots and
/// `.git` entries are refused, missing paths report `false`.
fn relay_remove_path(path: &str, recursive: bool) -> Result<bool, String> {
    let p = relay_require_absolute(path)?;
    if p.parent().is_none() {
        return Err(format!("refusing to remove filesystem root `{path}`"));
    }
    if p.file_name().map(|n| n == ".git").unwrap_or(false) {
        return Err("refusing to remove `.git`".to_string());
    }
    let meta = match std::fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("stat `{path}`: {e}")),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        std::fs::remove_file(&p).map_err(|e| format!("removing `{path}`: {e}"))?;
        return Ok(true);
    }
    if !recursive {
        return Err(format!(
            "`{path}` is a directory — recursive removal required"
        ));
    }
    std::fs::remove_dir_all(&p).map_err(|e| format!("removing `{path}`: {e}"))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Machine-files backing logic (host.machineFiles.v1, ADR 0011). The
// filesystem operations themselves live in `crate::machine_files`
// (shared with the Client-process Local lane); these helpers add the
// daemon-side guards (`.git` basename refusal, editor commit-write
// mtime check) around them.
// ---------------------------------------------------------------------------

fn machine_delete(path: &str, recursive: bool) -> Result<(), String> {
    let p = crate::machine_files::normalize_absolute(path)?;
    if p.file_name().map(|n| n == ".git").unwrap_or(false) {
        return Err("refusing to remove `.git`".to_string());
    }
    crate::machine_files::local_delete(&p, recursive)
}

/// `host.machineCommitWrite`: land a Client-written temp file at its
/// destination with the editor mtime guard, mirroring the local
/// atomic-write semantics (temp sibling + rename, parents created,
/// optional mode applied). `expected` follows `machine_write_file`:
/// `None` unconditional, `Some(0)` create-only, else must equal the
/// destination's current mtime.
fn machine_commit_write(
    temp: &str,
    dest: &str,
    expected: Option<u64>,
    mode: Option<u32>,
) -> Result<crate::machine_files::MachineEntryInfo, String> {
    let tmp = crate::machine_files::normalize_absolute(temp)?;
    let dst = crate::machine_files::normalize_absolute(dest)?;
    if dst.parent().is_none() {
        return Err("cannot write the filesystem root".to_string());
    }
    match expected {
        Some(0) => {
            if std::fs::symlink_metadata(&dst).is_ok() {
                return Err(format!(
                    "file changed since it was opened: {}",
                    crate::machine_files::display_path(&dst)
                ));
            }
        }
        Some(exp) if crate::machine_files::local_mtime_ms(&dst) != Some(exp) => {
            return Err(format!(
                "file changed on the Host since it was opened: {}",
                crate::machine_files::display_path(&dst)
            ));
        }
        _ => {}
    }
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating `{}`: {e}", parent.display()))?;
        }
    }
    crate::machine_files::rename_replace(&tmp, &dst)?;
    relay_apply_mode(&dst, mode)?;
    crate::machine_files::local_entry_info(&dst)
}

#[cfg(test)]
mod relay_op_tests {
    use super::*;

    fn temp_tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-relay-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
        std::fs::write(dir.join("sub/b.bin"), [7u8; 5]).unwrap();
        std::fs::write(dir.join("sub/deep/c.txt"), b"c").unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/config"), b"x").unwrap();
        dir
    }

    #[test]
    fn scan_lists_tree_sorted_and_skips_git_on_request() {
        let base = temp_tree("scan");
        let top = base.to_string_lossy().into_owned();
        let skipped = relay_scan_paths(std::slice::from_ref(&top), true).unwrap();
        let paths: Vec<&str> = skipped.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.iter().all(|p| !p.contains(".git")), "{paths:?}");
        // Top entry first, then descendants.
        assert_eq!(paths[0], top.as_str());
        assert!(skipped[0].is_dir);
        let a = skipped.iter().find(|e| e.path.ends_with("a.txt")).unwrap();
        assert!(!a.is_dir);
        assert_eq!(a.size, 5);

        let full = relay_scan_paths(std::slice::from_ref(&top), false).unwrap();
        assert!(full
            .iter()
            .any(|e| e.path.replace('\\', "/").contains(".git/config")));

        assert!(relay_scan_paths(&["relative/nope".to_string()], true).is_err());
        assert!(
            relay_scan_paths(&[base.join("missing").to_string_lossy().into_owned()], true).is_err()
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn chunk_write_then_read_roundtrips_at_offsets() {
        let base = temp_tree("chunks");
        let dest = base.join("out/nested/file.bin");
        let dest_s = dest.to_string_lossy().into_owned();
        let size = relay_write_chunk(&dest_s, 0, b"hello ", true, true, None).unwrap();
        assert_eq!(size, 6);
        let size = relay_write_chunk(&dest_s, 6, b"world", false, false, None).unwrap();
        assert_eq!(size, 11);

        let (first, total) = relay_read_chunk(&dest_s, 0, 5).unwrap();
        assert_eq!(first, b"hello");
        assert_eq!(total, 11);
        let (rest, _) = relay_read_chunk(&dest_s, 6, 1024).unwrap();
        assert_eq!(rest, b"world");
        let (eof, _) = relay_read_chunk(&dest_s, 11, 1024).unwrap();
        assert!(eof.is_empty());

        // Truncate on offset 0 resets before writing.
        relay_write_chunk(&dest_s, 0, b"xy", false, true, None).unwrap();
        let (now, total) = relay_read_chunk(&dest_s, 0, 1024).unwrap();
        assert_eq!(now, b"xy");
        assert_eq!(total, 2);

        // Length clamps to the per-op cap.
        let (big, _) = relay_read_chunk(&dest_s, 0, usize::MAX).unwrap();
        assert_eq!(big, b"xy");

        assert!(relay_read_chunk("relative", 0, 1).is_err());
        assert!(relay_write_chunk("relative", 0, b"x", false, false, None).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn chunk_write_applies_unix_mode() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_tree("mode");
        let dest = base.join("script.sh");
        let dest_s = dest.to_string_lossy().into_owned();
        relay_write_chunk(&dest_s, 0, b"#!/bin/sh\n", true, true, Some(0o755)).unwrap();
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn remove_path_guards_root_git_and_directories() {
        let base = temp_tree("remove");
        let file = base.join("a.txt").to_string_lossy().into_owned();
        assert!(relay_remove_path(&file, false).unwrap());
        assert!(!base.join("a.txt").exists());
        // Missing path reports false, not an error.
        assert!(!relay_remove_path(&file, false).unwrap());

        let dir = base.join("sub").to_string_lossy().into_owned();
        assert!(relay_remove_path(&dir, false).is_err());
        assert!(relay_remove_path(&dir, true).unwrap());
        assert!(!base.join("sub").exists());

        assert!(relay_remove_path("/", true).is_err());
        let git = base.join(".git").to_string_lossy().into_owned();
        assert!(relay_remove_path(&git, true).is_err());
        assert!(relay_remove_path("relative/path", true).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn machine_commit_write_mtime_guard_and_landing() {
        let base = temp_tree("commit");
        let dest = base.join("a.txt");
        let dest_s = dest.to_string_lossy().into_owned();
        let tmp = base.join(".a.txt.mygitui-tmp-test");
        let tmp_s = tmp.to_string_lossy().into_owned();
        std::fs::write(&tmp, b"new content").unwrap();

        // Create-only (Some(0)) refuses because a.txt already exists.
        assert!(machine_commit_write(&tmp_s, &dest_s, Some(0), None).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"alpha");

        // Wrong mtime refuses; correct mtime lands atomically.
        let info = crate::machine_files::local_entry_info(&dest).unwrap();
        assert!(machine_commit_write(&tmp_s, &dest_s, Some(1), None).is_err());
        let landed = machine_commit_write(&tmp_s, &dest_s, info.modified_ms, None).unwrap();
        assert_eq!(landed.size, Some(11));
        assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
        assert!(!tmp.exists());

        // Create into a nested folder with parents created.
        let nested_tmp = base.join(".deep.txt.tmp");
        std::fs::write(&nested_tmp, b"deep").unwrap();
        let nested_dest = base.join("x/y/deep.txt");
        machine_commit_write(
            &nested_tmp.to_string_lossy(),
            &nested_dest.to_string_lossy(),
            Some(0),
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read(&nested_dest).unwrap(), b"deep");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn machine_delete_guards_git_and_root() {
        let base = temp_tree("mdelete");
        let git = base.join(".git").to_string_lossy().into_owned();
        assert!(machine_delete(&git, true).is_err());
        assert!(base.join(".git/config").exists());
        assert!(machine_delete("/", true).is_err());
        let file = base.join("a.txt").to_string_lossy().into_owned();
        machine_delete(&file, false).unwrap();
        assert!(!base.join("a.txt").exists());
        let dir = base.join("sub").to_string_lossy().into_owned();
        assert!(machine_delete(&dir, false).is_err());
        machine_delete(&dir, true).unwrap();
        assert!(!base.join("sub").exists());
        std::fs::remove_dir_all(&base).ok();
    }
}

fn transfer_conflicts_op(daemon: &Daemon, p: &Value) -> Response {
    let dest_dir = sp(p, "dest_dir");
    let names = vstr(p, "names");
    // `absolute_dest_dir`: `dest_dir` is an absolute path on this
    // machine (copy-to-machine). `repo_id`, when present, only routed
    // the request here — it must not trigger repo-relative validation
    // or a repo lookup.
    let dest = if p["absolute_dest_dir"].as_bool() == Some(true) {
        std::path::PathBuf::from(&dest_dir)
    } else {
        match p["repo_id"].as_str() {
            Some(repo_id) => {
                let handle = match daemon_repos_get(daemon, repo_id) {
                    Ok(h) => h,
                    Err(e) => return Response::err("engine", e),
                };
                if dest_dir.is_empty() {
                    handle.root.clone()
                } else {
                    match crate::workspace::validate_rel_path(&handle.root, &dest_dir) {
                        Ok(d) => d,
                        Err(e) => return Response::err("invalid", e),
                    }
                }
            }
            None => std::path::PathBuf::from(&dest_dir),
        }
    };
    let conflicts: Vec<String> = names
        .into_iter()
        .filter(|name| dest.join(name).exists())
        .collect();
    Response::ok(json!(conflicts))
}

#[cfg(test)]
mod transfer_conflicts_tests {
    use super::*;

    #[test]
    fn absolute_dest_dir_skips_repo_lookup_and_validation() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-conflicts-data-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let daemon = Daemon::new(&DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        })
        .unwrap();

        let dest = std::env::temp_dir().join(format!(
            "mygitui-conflicts-dest-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("app"), b"x").unwrap();

        // A repo_id that does not exist + an absolute dest outside any
        // repo: only the absolute flag lets this resolve (copy-to-machine
        // sends the tab id purely for routing).
        let resp = transfer_conflicts_op(
            &daemon,
            &json!({
                "repo_id": "repo-that-does-not-exist",
                "dest_dir": dest.to_string_lossy(),
                "names": ["app", "missing"],
                "absolute_dest_dir": true,
            }),
        );
        assert!(resp.ok, "{resp:?}");
        assert_eq!(resp.result, Some(json!(["app"])));

        // Control: without the flag the unknown repo_id errors.
        let control = transfer_conflicts_op(
            &daemon,
            &json!({
                "repo_id": "repo-that-does-not-exist",
                "dest_dir": dest.to_string_lossy(),
                "names": ["app"],
            }),
        );
        assert!(!control.ok, "{control:?}");

        std::fs::remove_dir_all(&dest).ok();
        std::fs::remove_dir_all(&data_dir).ok();
    }
}

#[cfg(test)]
mod host_create_dir_tests {
    use super::*;

    #[test]
    fn creates_nested_absolute_dirs_idempotently() {
        let base = std::env::temp_dir().join(format!(
            "mygitui-create-dir-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let nested = base.join("a/b/c");
        host_create_dir(nested.to_str().unwrap()).expect("create nested");
        assert!(nested.is_dir());
        // Idempotent: existing directory is fine.
        host_create_dir(nested.to_str().unwrap()).expect("create again");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rejects_relative_paths_and_existing_files() {
        assert!(host_create_dir("relative/path").is_err());
        assert!(host_create_dir("").is_err());

        let dir = std::env::temp_dir().join(format!(
            "mygitui-create-dir-file-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(host_create_dir(file.to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}

fn diagnostics_op(daemon: &Daemon, p: &Value) -> Response {
    let scoped_id = p["repo_id"].as_str().map(str::to_string);
    let repos: Vec<Value> = daemon
        .repos
        .all()
        .into_iter()
        .filter(|h| scoped_id.as_deref().is_none_or(|id| h.id.0 == id))
        .map(|h| {
            json!({
                "repo_id": h.id.0,
                "root": h.root.to_string_lossy(),
                "remote": false,
                "device_id": null,
                "watch_mode": null,
                "op_queue_depth": h.ops().depth(),
            })
        })
        .collect();
    let log_path = daemon.data_dir.join("logs/mygitui.log");
    let log_tail: Vec<String> = std::fs::read_to_string(&log_path)
        .map(|text| {
            text.lines()
                .rev()
                .take(50)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Response::ok(json!({
        "app_version": DAEMON_VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "repos": repos,
        "pty_sessions": daemon.terminals.lock().len(),
        "op_panics": crate::ops::panics_caught(),
        "remote_device_ids": [],
        "log_path": log_path.display().to_string(),
        "log_tail": log_tail,
    }))
}

fn write_terminal_input_key(daemon: &Daemon, key: &str, data: &[u8]) {
    let mut terminals = daemon.terminals.lock();
    if let Some(handle) = terminals.get_mut(key) {
        use std::io::Write;
        let _ = handle.writer.write_all(data);
        let _ = handle.writer.flush();
    }
}

enum NetKind {
    Fetch(crate::engine::types::FetchOptions),
    Pull(crate::engine::types::PullOptions),
    Push(crate::engine::types::PushOptions),
}

impl NetKind {
    fn label(&self) -> &'static str {
        match self {
            NetKind::Fetch(_) => "fetch",
            NetKind::Pull(_) => "pull",
            NetKind::Push(_) => "push",
        }
    }
}

/// Cancellation-aware net op run (mirrors ipc::net): the cancel token is
/// polled inside the engine transfer callbacks and the CLI fallbacks, so
/// `op_cancel` preempts mid-transfer, not just at dispatch boundaries.
/// Progress streams to the Session as `op.progress` events; CLI fallback
/// output streams as `op.log`.
fn net_op_run(
    daemon: &Arc<Daemon>,
    handle: &Arc<crate::repo::RepoHandle>,
    kind: NetKind,
    session_id: Option<String>,
    token: Arc<std::sync::atomic::AtomicBool>,
    op_id: String,
) -> Response {
    use crate::engine::git_engine::EngineError;
    let root = handle.root.clone();
    let repo_id = handle.id.clone();
    let repo_id_str = repo_id.0.clone();
    let daemon_c = daemon.clone();
    let label = kind.label();
    let handle_c = handle.clone();
    let token_in = token.clone();
    let result = run_blocking(move || {
        let token = &token_in;
        let workdir = root.clone();
        let net_repo = git2::Repository::open(&workdir).map_err(|e| e.to_string())?;
        let engine = crate::engine::libgit2::Libgit2Engine::new();
        let sid = &session_id;
        let oid = op_id.as_str();
        let rid = repo_id_str.as_str();
        let d = &daemon_c;
        let outcome = crate::auth::with_netop_context(&repo_id, || match &kind {
            NetKind::Fetch(opts) => {
                let mut progress = |fp: crate::engine::git_engine::FetchProgress| {
                    let pct = if fp.objects_total > 0 {
                        Some(fp.objects_received as f64 * 100.0 / fp.objects_total as f64)
                    } else {
                        None
                    };
                    emit_op_progress(
                        d,
                        OpProgressArgs {
                            session_id: sid,
                            op_id: oid,
                            repo_id: rid,
                            kind: "fetch",
                            message: "fetching",
                            pct,
                            done: false,
                            error: None,
                            outcome: None,
                        },
                    );
                };
                match engine.fetch_impl_ext(&net_repo, opts, &mut progress, Some(token)) {
                    Err(EngineError::Unsupported(reason)) => {
                        emit_op_log(
                            d,
                            sid,
                            oid,
                            rid,
                            "fetch",
                            &format!("using git CLI: {reason}"),
                        );
                        crate::cli::fetch_via_cli(
                            &workdir,
                            opts,
                            &mut |line| emit_op_log(d, sid, oid, rid, "fetch", line),
                            Some(token),
                        )
                        .map_err(EngineError::cli)
                    }
                    other => other,
                }
            }
            NetKind::Pull(opts) => {
                let mut progress = |fp: crate::engine::git_engine::FetchProgress| {
                    let pct = if fp.objects_total > 0 {
                        Some(fp.objects_received as f64 * 100.0 / fp.objects_total as f64)
                    } else {
                        None
                    };
                    emit_op_progress(
                        d,
                        OpProgressArgs {
                            session_id: sid,
                            op_id: oid,
                            repo_id: rid,
                            kind: "pull",
                            message: "pulling",
                            pct,
                            done: false,
                            error: None,
                            outcome: None,
                        },
                    );
                };
                engine.pull_impl_ext(&net_repo, opts, &mut progress, Some(token))
            }
            NetKind::Push(opts) => {
                let mut progress = |pp: crate::engine::git_engine::PushProgress| {
                    let pct = if pp.total > 0 {
                        Some(pp.current as f64 * 100.0 / pp.total as f64)
                    } else {
                        None
                    };
                    let msg = if pp.message.is_empty() {
                        "pushing".to_string()
                    } else {
                        pp.message.clone()
                    };
                    emit_op_progress(
                        d,
                        OpProgressArgs {
                            session_id: sid,
                            op_id: oid,
                            repo_id: rid,
                            kind: "push",
                            message: &msg,
                            pct,
                            done: false,
                            error: None,
                            outcome: None,
                        },
                    );
                };
                match engine.push_impl_ext(&net_repo, opts, &mut progress, Some(token)) {
                    Err(EngineError::Unsupported(reason)) => {
                        emit_op_log(
                            d,
                            sid,
                            oid,
                            rid,
                            "push",
                            &format!("using git CLI: {reason}"),
                        );
                        crate::cli::push_via_cli(
                            &workdir,
                            opts,
                            &mut |line| emit_op_log(d, sid, oid, rid, "push", line),
                            Some(token),
                        )
                        .map_err(|e| {
                            crate::engine::failure::hook_aware(
                                reason.starts_with("pre-push hook present"),
                                EngineError::cli(e),
                            )
                        })
                    }
                    other => other,
                }
            }
        });
        outcome.map_err(|e| {
            use crate::engine::failure::OpSubject;
            if matches!(e, EngineError::Cancelled) {
                return crate::ops::CANCELLED_ERR.to_owned();
            }
            let subject = match &kind {
                NetKind::Fetch(opts) => OpSubject::net(&opts.remote, ""),
                NetKind::Pull(opts) => OpSubject::net(&opts.remote, &opts.branch),
                NetKind::Push(opts) => OpSubject::net(&opts.remote, &opts.branch),
            };
            crate::ipc::diagnosed_err(label, e, Some(&net_repo), &subject)
        })
    });
    handle_c
        .generation_shared()
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match result {
        Ok(stats) => Response::ok(json!(stats)),
        Err(e) => {
            if e == crate::ops::CANCELLED_ERR || token.load(std::sync::atomic::Ordering::Relaxed) {
                Response::err("cancelled", "operation cancelled")
            } else {
                Response::err("engine", e)
            }
        }
    }
}

struct OpProgressArgs<'a> {
    session_id: &'a Option<String>,
    op_id: &'a str,
    repo_id: &'a str,
    kind: &'a str,
    message: &'a str,
    pct: Option<f64>,
    done: bool,
    error: Option<String>,
    outcome: Option<&'a str>,
}

fn emit_op_progress(daemon: &Daemon, a: OpProgressArgs<'_>) {
    if let Some(sid) = a.session_id {
        let _ = daemon.emit_event(
            sid,
            "op.progress",
            json!({
                "repo_id": a.repo_id,
                "op_id": a.op_id,
                "kind": a.kind,
                "message": a.message,
                "pct": a.pct,
                "done": a.done,
                "error": a.error,
                "outcome": a.outcome,
            }),
        );
    }
}

fn emit_op_log(
    daemon: &Daemon,
    session_id: &Option<String>,
    op_id: &str,
    repo_id: &str,
    kind: &str,
    line: &str,
) {
    if let Some(sid) = session_id {
        let _ = daemon.emit_event(
            sid,
            "op.log",
            json!({"repo_id": repo_id, "op_id": op_id, "kind": kind, "line": line}),
        );
    }
}

/// Caller identity threaded into engine dispatch (presence gates,
/// mergetool staging): one bundle instead of three loose params.
struct DispatchCaller<'a> {
    client_id: &'a str,
    client_name: Option<&'a str>,
    auth_mode: &'a str,
    /// The connection's in-flight search registry keys (see
    /// `ConnState.active_searches`).
    active_searches: &'a Arc<Mutex<HashSet<String>>>,
}

async fn dispatch_engine_op(
    daemon: &Arc<Daemon>,
    op: &str,
    p: &Value,
    session_id: Option<String>,
    token: Arc<std::sync::atomic::AtomicBool>,
    op_id: String,
    caller: &DispatchCaller<'_>,
) -> Response {
    // Core read/mutation surface through the transport-free EngineService
    // bundle on RepoHandle. Ops not listed here return capability_missing
    // so Clients label the degradation instead of silently failing (spec 04).
    match op {
        "repo_open" => {
            let path = p["path"].as_str().unwrap_or("");
            match daemon.repos.open_unwatched(Path::new(path)) {
                Ok(info) => Response::ok(json!(info)),
                Err(e) => Response::err("engine", e.to_string()),
            }
        }
        "repo_close" => {
            let id_str = p["repo_id"].as_str().unwrap_or("");
            let closed = daemon.repos.close(&crate::engine::types::RepoId(id_str.to_string()));
            Response::ok(json!({"closed": closed}))
        }
        "repo_status" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let paths: Option<Vec<String>> = p["paths"].as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.status(&repo, paths.as_deref()).map_err(|e| e.to_string())
            }) {
                Ok(s) => Response::ok(json!(s)),
                Err(e) => Response::err("engine", e),
            }
        }
        "repo_refs" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().refs(&repo).map_err(|e| e.to_string())
            }) {
                Ok(refs) => Response::ok(json!(refs)),
                Err(e) => Response::err("engine", e),
            }
        }
        "repo_blame" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let path = p["path"].as_str().unwrap_or("").to_string();
            let query: crate::engine::types::BlameQuery =
                serde_json::from_value(p["query"].clone()).unwrap_or_default();
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().blame(&repo, &path, &query).map_err(|e| e.to_string())
            }) {
                Ok(lines) => Response::ok(json!(lines)),
                Err(e) => Response::err("engine", e),
            }
        }
        "repo_summary" => {
            // Payload parity with the in-process command (spec 02.5):
            // serve the shared transient scan (`ipc::status::summarize`)
            // verbatim. The previous arm open/closed a RepoManager
            // handle and answered `{info, status}` — the frontend's
            // `applySummary` reads `RepoSummary` fields directly, so
            // every proxied Overview scan failed and rows read
            // "missing"; closing also dropped a live tab's handle when
            // the scanned repo was already open.
            let path = p["path"].as_str().unwrap_or("").to_string();
            match run_blocking(move || crate::ipc::status::summarize(Path::new(&path))) {
                Ok(summary) => Response::ok(json!(summary)),
                Err(e) => Response::err("engine", e),
            }
        }
        "branches" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().branches(&repo).map_err(|e| e.to_string())
            }) {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "stage" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let request: crate::engine::types::StageRequest = match serde_json::from_value(p["request"].clone()) {
                Ok(r) => r,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            engine_mutation(op, &handle, move |engine, repo| engine.stage(repo, &request))
        }
        "stage_all" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let unstage = p["unstage"].as_bool().unwrap_or(false);
            engine_mutation(op, &handle, move |engine, repo| engine.stage_all(repo, unstage))
        }
        "commit" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let opts: crate::engine::types::CommitOptions = match serde_json::from_value(p["options"].clone()) {
                Ok(o) => o,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            // CLI fallback (QA2-#20): libgit2 cannot run hooks or sign, so
            // `commit_impl` returns `Unsupported` after pre-staging any
            // `paths`. The in-process IPC lane shells out to real git here
            // (ipc/mutations.rs); the daemon must too — otherwise every
            // GUI commit in a repo with hooks or gpgsign fails with
            // "routed to CLI" and no commit is created. The repo lock is
            // dropped before spawning git (cancel token kills hung hooks).
            let root = handle.root.clone();
            let sid = session_id.clone();
            let oid = op_id.clone();
            let rid = p["repo_id"].as_str().unwrap_or("").to_string();
            let token_c = token.clone();
            let daemon_c = daemon.clone();
            let outcome = run_blocking(move || {
                let result = {
                    let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                    let repo = repo_arc.lock();
                    handle.engine().commit(&repo, &opts)
                };
                let result = match result {
                    Err(crate::engine::git_engine::EngineError::Unsupported(reason)) => {
                        emit_op_log(
                            &daemon_c,
                            &sid,
                            &oid,
                            &rid,
                            "commit",
                            &format!("using git CLI: {reason}"),
                        );
                        crate::cli::commit_via_cli(
                            &root,
                            &opts,
                            &mut |line| emit_op_log(&daemon_c, &sid, &oid, &rid, "commit", line),
                            Some(&token_c),
                        )
                        .map_err(|e| crate::engine::failure::hook_aware(reason.starts_with("hooks present"), crate::engine::git_engine::EngineError::cli(e)))
                    }
                    other => other,
                };
                handle
                    .generation_shared()
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                result.map_err(|e| crate::ipc::diagnosed_fresh_err("commit", e, &root, &Default::default()))
            });
            match outcome {
                Ok(sha) => Response::ok(json!(sha)),
                Err(e) => Response::err("engine", e),
            }
        }
        "repo_log" => {
            // One-shot page (streaming latency uses the log.pages stream).
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let filter: crate::engine::types::LogFilter = serde_json::from_value(p["filter"].clone()).unwrap_or_default();
            let limit = p["limit"].as_u64().unwrap_or(500) as usize;
            let after = p["after"].as_str().map(str::to_string);
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().log(&repo, &filter, limit, after.as_deref()).map_err(|e| e.to_string())
            }) {
                Ok((commits, next)) => Response::ok(json!({"commits": commits, "nextCursor": next})),
                Err(e) => Response::err("engine", e),
            }
        }
        "repo_read_file" => {
            let handle = match repo_handle(daemon, p) {
                Ok(h) => h,
                Err(r) => return r,
            };
            let path = p["path"].as_str().unwrap_or("").to_string();
            let root = handle.root.clone();
            match run_blocking(move || {
                let ws = LocalWorkspaceService::new(root);
                // The size comes from metadata alone: a file past the
                // single-response limit is a labelled refusal, never a
                // read that is then thrown away. A missing path has no
                // range and reads as the documented empty content.
                let size = ws.read_range(&path, 0, 0).map_or(0, |(_, size)| size);
                if size > REPO_READ_ONESHOT_MAX {
                    return Ok(RepoRead::TooLarge { size });
                }
                Ok(RepoRead::Bytes(
                    ws.read_file_or_empty(&path, REPO_READ_ONESHOT_MAX as usize)?,
                ))
            }) {
                Ok(read) => read.into_response(),
                Err(e) => Response::err("io", e),
            }
        }
        "repo_list_dir" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let path = p["path"].as_str().unwrap_or("").to_string();
            let include_ignored = p["include_ignored"].as_bool().unwrap_or(false);
            let root = handle.root.clone();
            match run_blocking(move || {
                let ws = LocalWorkspaceService::new(root);
                ws.list_dir(&path, include_ignored).map_err(|e| e.to_string())
            }) {
                Ok(listing) => Response::ok(json!(listing)),
                Err(e) => Response::err("io", e),
            }
        }
        "repo_stat_file" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let path = p["path"].as_str().unwrap_or("").to_string();
            let root = handle.root.clone();
            match run_blocking(move || {
                let ws = LocalWorkspaceService::new(root);
                ws.stat_file(&path).map_err(|e| e.to_string())
            }) {
                Ok(meta) => Response::ok(json!(meta)),
                Err(e) => Response::err("io", e),
            }
        }
        "repo_write_file" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let path = p["path"].as_str().unwrap_or("").to_string();
            let content_b64 = p["content_b64"].as_str().unwrap_or("").to_string();
            let expected = p["expected_mtime_ms"].as_u64().map(|v| v as u128);
            let root = handle.root.clone();
            match run_blocking(move || {
                let ws = LocalWorkspaceService::new(root);
                let bytes = super::identity::unb64(&content_b64).map_err(|e| e.to_string())?;
                ws.write_file(&path, &bytes, expected).map_err(|e| e.to_string())
            }) {
                Ok(meta) => Response::ok(json!(meta)),
                Err(e) => Response::err("io", e),
            }
        }
        "repo_file_index" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let root = handle.root.clone();
            match run_blocking(move || {
                let ws = LocalWorkspaceService::new(root);
                ws.file_index().map_err(|e| e.to_string())
            }) {
                Ok(idx) => Response::ok(json!(idx)),
                Err(e) => Response::err("io", e),
            }
        }
        "repo_search" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let repo_id = p["repo_id"].as_str().unwrap_or("").to_string();
            let search_id = p["search_id"].as_str().unwrap_or("").to_string();
            let query: crate::search::SearchQuery = match serde_json::from_value(p["query"].clone()) {
                Ok(q) => q,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            let key = crate::search::search_key_str(&repo_id, &search_id);
            caller.active_searches.lock().insert(key.clone());
            let guard = crate::search::global_registry().begin(&key);
            let root = handle.root.clone();
            let result = run_blocking(move || {
                let token = guard.token();
                let ws = LocalWorkspaceService::new(root);
                ws.search(&query, &token)
            });
            caller.active_searches.lock().remove(&key);
            match result {
                Ok(v) => Response::ok(json!(v)),
                // Search-body errors are validation failures (invalid
                // pattern/globs — the only "invalid …" prefixed shapes
                // `search_impl` produces) or I/O (missing workdir).
                Err(e) => {
                    let code = if e.starts_with("invalid") {
                        "invalid"
                    } else {
                        "io"
                    };
                    Response::err(code, e)
                }
            }
        }
        "repo_search_cancel" => {
            let repo_id = p["repo_id"].as_str().unwrap_or("");
            let search_id = p["search_id"].as_str().unwrap_or("");
            let key = crate::search::search_key_str(repo_id, search_id);
            let cancelled = crate::search::global_registry().cancel(&key);
            Response::ok(json!(cancelled))
        }
        "forge_status" => {
            let svc = match repo_handle(daemon, p) { Ok(h) => crate::services::LocalForgeService::new(h.root.clone()), Err(r) => return r };
            match svc.status() {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err("engine", e),
            }
        }
        "forge_hosts" => {
            let svc = crate::services::LocalForgeService::new(PathBuf::from("/"));
            match svc.hosts() {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "repo_diff" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let old: crate::engine::types::DiffSide = match serde_json::from_value(p["old"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            let new: crate::engine::types::DiffSide = match serde_json::from_value(p["new"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            let paths: Option<Vec<String>> = p["paths"].as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            let ignore_ws = p["query"]["ignore_whitespace"].as_bool().unwrap_or(false);
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().diff(&repo, &old, &new, paths.as_deref(), ignore_ws).map_err(|e| e.to_string())
            }) {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "tag_list" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().tag_list(&repo).map_err(|e| e.to_string())
            }) {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "remotes" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().remotes(&repo).map_err(|e| e.to_string())
            }) {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "remote_branches" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.engine().remote_branches(&repo).map_err(|e| e.to_string())
            }) {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "branch_create" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let name = p["name"].as_str().unwrap_or("").to_string();
            let from = p["from"].as_str().map(str::to_string);
            let checkout = p["checkout"].as_bool().unwrap_or(false);
            engine_mutation(op, &handle, move |engine, repo| {
                engine.branch_create(repo, &name, from.as_deref(), checkout, &mut |_| {})
            })
        }
        "branch_switch" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let name = p["name"].as_str().unwrap_or("").to_string();
            let force = p["force"].as_bool().unwrap_or(false);
            engine_mutation(op, &handle, move |engine, repo| {
                engine.branch_switch(repo, &name, force, &mut |_| {})
            })
        }
        "branch_delete" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let name = p["name"].as_str().unwrap_or("").to_string();
            let force = p["force"].as_bool().unwrap_or(false);
            engine_mutation(op, &handle, move |engine, repo| engine.branch_delete(repo, &name, force))
        }
        "branch_rename" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let old = p["old"].as_str().unwrap_or("").to_string();
            let new = p["new"].as_str().unwrap_or("").to_string();
            engine_mutation(op, &handle, move |engine, repo| engine.branch_rename(repo, &old, &new))
        }
        "tag_create" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let name = p["name"].as_str().unwrap_or("").to_string();
            let target = p["target"].as_str().filter(|v| !v.is_empty()).map(str::to_string);
            let message = p["message"].as_str().filter(|v| !v.is_empty()).map(str::to_string);
            engine_mutation(op, &handle, move |engine, repo| {
                engine.tag_create(repo, &name, target.as_deref(), message.as_deref())
            })
        }
        "tag_delete" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let name = p["name"].as_str().unwrap_or("").to_string();
            engine_mutation(op, &handle, move |engine, repo| engine.tag_delete(repo, &name))
        }
        "discard" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let targets: Vec<crate::engine::types::StageTarget> = match serde_json::from_value(p["targets"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            let checkpoint = p["checkpoint"].as_bool().unwrap_or(true);
            let whitespace: Option<crate::engine::types::WhitespaceMode> =
                match serde_json::from_value(p["whitespace"].clone()) {
                    Ok(v) => v,
                    Err(e) => return Response::err("invalid", e.to_string()),
                };
            let context_lines: Option<u32> = match serde_json::from_value(p["context_lines"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            let render = crate::engine::types::DiffRenderOptions {
                whitespace: whitespace.unwrap_or_default(),
                context_lines,
            };
            let mut paths: Vec<String> = Vec::new();
            for target in &targets {
                let path = match target {
                    crate::engine::types::StageTarget::File(path) => path,
                    crate::engine::types::StageTarget::Hunk { path, .. }
                    | crate::engine::types::StageTarget::Lines { path, .. } => path,
                };
                if !paths.iter().any(|seen| seen == path) {
                    paths.push(path.clone());
                }
            }
            let handle2 = handle.clone();
            match run_blocking(move || {
                let repo_arc = handle2.repo().map_err(|e| e.to_string())?;
                let result = (|| -> Result<Option<String>, String> {
                    let repo = repo_arc.lock();
                    // The checkpoint precedes the discard and a failed
                    // checkpoint never aborts it (parity with
                    // ipc::mutations::discard_op): the warning travels inside
                    // the success payload for the FE to toast.
                    let warning = if checkpoint {
                        match handle2
                            .m3()
                            .checkpoint_create_scoped(&repo, "discard changes", &paths)
                        {
                            Ok(_) => None,
                            Err(err) => Some(err.to_string()),
                        }
                    } else {
                        None
                    };
                    handle2
                        .engine()
                        .discard_with_options(&repo, &targets, render)
                        .map_err(|e| crate::ipc::diagnosed_err("discard", e, Some(&repo), &Default::default()))?;
                    Ok(warning)
                })();
                handle2
                    .generation_shared()
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                result
            }) {
                Ok(warning) => Response::ok(json!(warning)),
                Err(e) => Response::err("engine", e),
            }
        }
        "stash_list" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            match run_blocking(move || {
                let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                let repo = repo_arc.lock();
                handle.m3().stash_list(&repo).map_err(|e| e.to_string())
            }) {
                Ok(v) => Response::ok(json!(v)),
                Err(e) => Response::err("engine", e),
            }
        }
        "fetch" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let opts: crate::engine::types::FetchOptions = match serde_json::from_value(p["options"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            net_op_run(daemon, &handle, NetKind::Fetch(opts), session_id.clone(), token.clone(), op_id.clone())
        }
        "pull" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let opts: crate::engine::types::PullOptions = match serde_json::from_value(p["options"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            net_op_run(daemon, &handle, NetKind::Pull(opts), session_id.clone(), token.clone(), op_id.clone())
        }
        "push" => {
            let handle = match repo_handle(daemon, p) { Ok(h) => h, Err(r) => return r };
            let opts: crate::engine::types::PushOptions = match serde_json::from_value(p["options"].clone()) {
                Ok(v) => v,
                Err(e) => return Response::err("invalid", e.to_string()),
            };
            net_op_run(daemon, &handle, NetKind::Push(opts), session_id.clone(), token.clone(), op_id.clone())
        }
        _ => match dispatch_engine_op2(
            daemon,
            op,
            p,
            session_id,
            token.clone(),
            caller,
        )
        .await
        {
            Some(resp) => resp,
            None => Response::err_detail(
            "capability_missing",
            format!("op {op} is not served by this daemon build yet; the desktop Client falls back to its local engine for Local-Host repos"),
            json!({"op": op}),
            ),
        },
    }
}

/// Serialized mutation through the repo lock + generation bump (the daemon
/// owns the OpQueue-equivalent serialization Host-side, spec 01.2; the
/// in-process queue remains for the desktop shim path).
fn engine_mutation<T, F>(op: &str, handle: &Arc<crate::repo::RepoHandle>, f: F) -> Response
where
    T: Send + 'static + serde::Serialize,
    F: FnOnce(
            &dyn crate::engine::git_engine::GitEngine,
            &git2::Repository,
        ) -> Result<T, crate::engine::git_engine::EngineError>
        + Send
        + 'static,
{
    let kind = git_op_kind(op);
    let handle = handle.clone();
    match run_blocking(move || {
        let repo_arc = handle.repo().map_err(|e| e.to_string())?;
        let repo = repo_arc.lock();
        let result = f(&*handle.engine(), &repo)
            .map_err(|e| crate::ipc::diagnosed_err(kind, e, Some(&repo), &Default::default()));
        // Generation bump invalidates stream sessions + status caches.
        drop(repo);
        handle
            .generation_shared()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        result
    }) {
        Ok(v) => Response::ok(serde_json::to_value(v).unwrap_or(Value::Null)),
        Err(e) => Response::err("engine", e),
    }
}

fn run_blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    // git2 is synchronous; the daemon connection task is async. Running on
    // a blocking thread keeps the reactor free (same rule as IPC handlers).
    match std::thread::Builder::new()
        .name("mygitui-daemon-op".into())
        .spawn(f)
    {
        Ok(handle) => handle
            .join()
            .map_err(|_| "op thread panicked".to_string())?,
        Err(e) => Err(format!("spawn op thread: {e}")),
    }
}

/// [`run_blocking`] twin for forge ops: keeps the structured
/// `ForgeError` intact so dispatch arms attach it as the response
/// `detail` (full metadata — url, http_status, request id — crosses
/// to the Client instead of the Display-flattened string).
fn forge_blocking<T, F>(f: F) -> Result<T, crate::forge::ForgeError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, crate::forge::ForgeError> + Send + 'static,
{
    match std::thread::Builder::new()
        .name("mygitui-daemon-forge-op".into())
        .spawn(f)
    {
        Ok(handle) => handle
            .join()
            .map_err(|_| crate::forge::ForgeError::other("op thread panicked"))?,
        Err(e) => Err(crate::forge::ForgeError::other(format!(
            "spawn op thread: {e}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Streams: terminal PTY + log pages (spec 02.4)
// ---------------------------------------------------------------------------

async fn handle_stream_open(
    daemon: Arc<Daemon>,
    state: &mut ConnState,
    frame: Frame,
    tx: mpsc::Sender<Frame>,
) {
    let params: Value = serde_json::from_slice(&frame.payload).unwrap_or_else(|_| json!({}));
    let stream_kind = params["streamKind"].as_str().unwrap_or("").to_string();
    let stream_id = frame.id;
    match stream_kind.as_str() {
        "terminal" => {
            // Terminal execution is Full-access only (ADR 0015) and
            // never for repository-restricted grants.
            if state.auth_mode != "local" && !conn_allows_full(&daemon, state) {
                let close = Frame {
                    kind: crate::mgp::kind::STREAM_CLOSE,
                    id: stream_id,
                    payload:
                        br#"{"reason":"error","message":"terminal requires full access grant"}"#
                            .to_vec(),
                };
                let _ = tx.send(close).await;
                return;
            }
            let session_id = params["sessionId"].as_str().unwrap_or("").to_string();
            let root = checkout_root_for_session(&daemon, &session_id)
                .unwrap_or_else(|| PathBuf::from("/"));
            let terminal_key = stream_terminal_key(&state.stream_scope, stream_id);
            match spawn_terminal(
                &daemon,
                &terminal_key,
                &session_id,
                &root,
                Some((tx.clone(), stream_id)),
            ) {
                Ok(()) => {
                    state.terminal_streams.insert(stream_id);
                }
                Err(e) => {
                    let close = Frame {
                        kind: crate::mgp::kind::STREAM_CLOSE,
                        id: stream_id,
                        payload: format!(r#"{{"reason":"error","message":"{e}"}}"#).into_bytes(),
                    };
                    let _ = tx.send(close).await;
                }
            }
        }
        "log.pages" => {
            // Page stream with graph rows (same layout as the desktop
            // log stream): each StreamData carries one LogPage JSON;
            // StreamClose from the client sets the cancel token checked
            // between pages and inside the engine walk. Optional
            // `path` param mirrors `repo_file_history` (follow renames).
            // Grant enforcement mirrors dispatch (ADR 0015): streams
            // bypass the request ladder, so a live grant allowing the
            // read op AND the repo scope is required at open, and the
            // grant is re-checked between pages (a mid-stream revoke
            // closes the walk instead of leaking the remaining history).
            let repo_id_str = params["repo_id"].as_str().unwrap_or("").to_string();
            let mut filter: crate::engine::types::LogFilter =
                serde_json::from_value(params["filter"].clone()).unwrap_or_default();
            if let Some(path) = params["path"].as_str().filter(|p| !p.is_empty()) {
                filter.path = Some(path.to_string());
                filter.follow = true;
            }
            let repos = daemon.repos.clone();
            let repo_id = crate::engine::types::RepoId(repo_id_str);
            if state.auth_mode != "local" {
                let denial: Option<String> = match conn_grant(&daemon, state) {
                    None => Some("remote access grant missing, expired or revoked".into()),
                    Some(grant) if !grant_allows_op(&grant, "repo_log_stream") => {
                        Some("access grant does not permit this operation".into())
                    }
                    Some(grant) if grant.is_restricted_to_repos() => {
                        let in_scope = repos.get(&repo_id).is_some_and(|h| {
                            repo_scope_allows(&grant.repo_paths, Path::new(&h.root))
                        });
                        if in_scope {
                            None
                        } else {
                            Some("repository is outside this client's access grant".into())
                        }
                    }
                    Some(_) => None,
                };
                if let Some(message) = denial {
                    let close = Frame {
                        kind: crate::mgp::kind::STREAM_CLOSE,
                        id: stream_id,
                        payload: serde_json::to_vec(
                            &json!({"reason": "error", "message": message}),
                        )
                        .unwrap_or_default(),
                    };
                    let _ = tx.send(close).await;
                    return;
                }
            }
            let tx2 = tx.clone();
            let cancel_token = register_stream(&daemon, &state.stream_scope, stream_id);
            let scope = state.stream_scope.clone();
            let daemon_c = daemon.clone();
            let client_id_c = state.client_id.clone().unwrap_or_default();
            let auth_local = state.auth_mode == "local";
            tokio::task::spawn_blocking(move || {
                let mut cancelled = false;
                let mut error: Option<String> = None;
                if let Some(handle) = repos.get(&repo_id) {
                    let root_path = PathBuf::from(&handle.root);
                    let start_generation = handle.generation();
                    let mut lanes = crate::graph::types::LaneState::default();
                    let mut after: Option<String> = None;
                    // Same 200-page budget as the collect path
                    // (`log_stream_op`): the cap page ships with
                    // `next_cursor: null` and the stream closes `eof`
                    // (the SSH remote walk's hard-stop semantics).
                    let mut pages_sent = 0usize;
                    loop {
                        if cancel_token.load(std::sync::atomic::Ordering::Relaxed) {
                            cancelled = true;
                            break;
                        }
                        if !auth_local {
                            let allowed =
                                daemon_c.pairing.grant_for(&client_id_c).is_some_and(|g| {
                                    grant_allows_op(&g, "repo_log_stream")
                                        && (!g.is_restricted_to_repos()
                                            || repo_scope_allows(&g.repo_paths, &root_path))
                                });
                            if !allowed {
                                error = Some("access revoked".into());
                                break;
                            }
                        }
                        let cancel = || cancel_token.load(std::sync::atomic::Ordering::Relaxed);
                        let page_result = (|| -> Result<(Vec<crate::engine::types::CommitInfo>, Option<String>), String> {
                            let repo_arc = handle.repo().map_err(|e| e.to_string())?;
                            let repo = repo_arc.lock();
                            handle
                                .engine()
                                .log_for_consumer(&repo, &filter, 500, after.as_deref(), "", Some(&cancel))
                                .map_err(|e| e.to_string())
                        })();
                        match page_result {
                            Ok((commits, next)) => {
                                let rows = crate::graph::types::layout_page(&commits, &mut lanes);
                                pages_sent += 1;
                                let done = next.is_none() || pages_sent >= 200;
                                let page = crate::ipc::log::LogPage {
                                    commits,
                                    rows,
                                    next_cursor: if done { None } else { next.clone() },
                                    generation: start_generation,
                                };
                                let payload =
                                    serde_json::to_vec(&json!({"page": page})).unwrap_or_default();
                                let f = Frame {
                                    kind: crate::mgp::kind::STREAM_DATA,
                                    id: stream_id,
                                    payload,
                                };
                                let txc = tx2.clone();
                                if !send_blocking(&txc, f, None) {
                                    cancelled = true;
                                    break;
                                }
                                if done {
                                    break;
                                }
                                after = next;
                            }
                            Err(e) => {
                                if cancel_token.load(std::sync::atomic::Ordering::Relaxed) {
                                    cancelled = true;
                                } else {
                                    error = Some(e);
                                }
                                break;
                            }
                        }
                    }
                }
                let _ = daemon_c.stream_cancels.lock().remove(&(scope, stream_id));
                let close = Frame {
                    kind: crate::mgp::kind::STREAM_CLOSE,
                    id: stream_id,
                    payload: match error {
                        Some(message) => {
                            serde_json::to_vec(&json!({"reason": "error", "message": message}))
                                .unwrap_or_default()
                        }
                        None => {
                            let reason = if cancelled { "cancelled" } else { "eof" };
                            format!(r#"{{"reason":"{reason}"}}"#).into_bytes()
                        }
                    },
                };
                let txc = tx2.clone();
                let _ = send_blocking(&txc, close, None);
            });
        }
        "ai.http" => {
            // One HTTP request proxied to the daemon-managed opencode
            // serve (`host::ai_proxy`): the assistant runs on this Host
            // for a Client that chose it as its AI machine. An agentic
            // server executes with the Host user's privileges, so this
            // is Full-access only (ADR 0015), never for a
            // repository-restricted grant, and the grant is re-checked
            // between body reads like the log walk does between pages.
            // Frames: `{"head": …}` then `{"chunk": "<base64>"}`.
            if state.auth_mode != "local" && !conn_allows_full(&daemon, state) {
                let close = Frame {
                    kind: crate::mgp::kind::STREAM_CLOSE,
                    id: stream_id,
                    payload: br#"{"reason":"error","message":"running AI on this machine requires a full access grant"}"#
                        .to_vec(),
                };
                let _ = tx.send(close).await;
                return;
            }
            let request = match crate::host::ai_proxy::parse_request(&params) {
                Ok(r) => r,
                Err(message) => {
                    let close = Frame {
                        kind: crate::mgp::kind::STREAM_CLOSE,
                        id: stream_id,
                        payload: serde_json::to_vec(
                            &json!({"reason": "error", "message": message}),
                        )
                        .unwrap_or_default(),
                    };
                    let _ = tx.send(close).await;
                    return;
                }
            };
            let cancel_token = register_stream(&daemon, &state.stream_scope, stream_id);
            let tx2 = tx.clone();
            let daemon_c = daemon.clone();
            let client_id_c = state.client_id.clone().unwrap_or_default();
            let scope = state.stream_scope.clone();
            let auth_local = state.auth_mode == "local";
            tokio::task::spawn_blocking(move || {
                let allowed = || {
                    auth_local
                        || daemon_c
                            .pairing
                            .grant_for(&client_id_c)
                            .is_some_and(|g| g.is_unrestricted_full())
                };
                let mut connected = true;
                let result = crate::host::ai_proxy::serve(
                    &daemon_c.opencode,
                    &request,
                    &cancel_token,
                    &allowed,
                    &mut |event| {
                        let payload = match event {
                            crate::host::ai_proxy::AiHttpEvent::Head {
                                status,
                                status_text,
                                headers,
                            } => serde_json::to_vec(&json!({
                                "head": {
                                    "status": status,
                                    "statusText": status_text,
                                    "headers": headers,
                                }
                            }))
                            .unwrap_or_default(),
                            crate::host::ai_proxy::AiHttpEvent::Chunk(bytes) => serde_json::to_vec(
                                &json!({"chunk": crate::host::identity::b64(&bytes)}),
                            )
                            .unwrap_or_default(),
                        };
                        let frame = Frame {
                            kind: crate::mgp::kind::STREAM_DATA,
                            id: stream_id,
                            payload,
                        };
                        connected = send_blocking(&tx2, frame, None);
                        connected
                    },
                );
                let _ = daemon_c.stream_cancels.lock().remove(&(scope, stream_id));
                if !connected {
                    // The Client went away; nothing to report.
                    return;
                }
                let reason = if cancel_token.load(std::sync::atomic::Ordering::Relaxed) {
                    "cancelled"
                } else if result.is_ok() {
                    "eof"
                } else {
                    "error"
                };
                let close = Frame {
                    kind: crate::mgp::kind::STREAM_CLOSE,
                    id: stream_id,
                    payload: match &result {
                        Err(message) if reason == "error" => {
                            serde_json::to_vec(&json!({"reason": "error", "message": message}))
                                .unwrap_or_default()
                        }
                        _ => format!(r#"{{"reason":"{reason}"}}"#).into_bytes(),
                    },
                };
                let _ = send_blocking(&tx2, close, None);
            });
        }
        _ => {
            let close = Frame {
                kind: crate::mgp::kind::STREAM_CLOSE,
                id: stream_id,
                payload: format!(
                    r#"{{"reason":"error","message":"unknown stream kind: {stream_kind}"}}"#
                )
                .into_bytes(),
            };
            let _ = tx.send(close).await;
        }
    }
}

/// Send a frame from a blocking/std thread onto an async mpsc channel.
fn send_blocking(
    tx: &mpsc::Sender<Frame>,
    frame: Frame,
    handle: Option<&tokio::runtime::Handle>,
) -> bool {
    let fut = async { tx.send(frame).await };
    if let Some(h) = handle {
        return h.block_on(fut).is_ok();
    }
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.block_on(fut).is_ok(),
        Err(_) => false,
    }
}

fn spawn_terminal(
    daemon: &Arc<Daemon>,
    terminal_key: &str,
    session_id: &str,
    cwd: &Path,
    stream: Option<(mpsc::Sender<Frame>, u64)>,
) -> Result<(), String> {
    let pty_system = portable_pty::native_pty_system();
    let pair = pty_system
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("openpty: {e}"))?;
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut cmd = portable_pty::CommandBuilder::new(shell);
    cmd.cwd(cwd);
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("spawn shell: {e}"))?;
    let killer = child.clone_killer();
    let master = pair.master;
    let mut reader = master
        .try_clone_reader()
        .map_err(|e| format!("pty reader: {e}"))?;
    let writer = master
        .take_writer()
        .map_err(|e| format!("pty writer: {e}"))?;
    daemon.terminals.lock().insert(
        terminal_key.to_string(),
        TerminalHandle {
            writer,
            killer,
            master,
        },
    );
    if let Err(e) = daemon.sessions.register_terminal(session_id, terminal_key) {
        // Nothing would read this pty again, and no session lists the
        // key, so not even a session.close would find the shell: end it
        // now instead of leaving it parked in the registry.
        kill_terminal(daemon, terminal_key);
        return Err(e.to_string());
    }
    let rt_handle = tokio::runtime::Handle::try_current().ok();
    // Scrollback replay for reattach.
    let scrollback = daemon.sessions.scrollback(session_id, terminal_key);
    let daemon2 = daemon.clone();
    let session_id_owned = session_id.to_string();
    let key_owned = terminal_key.to_string();
    std::thread::spawn(move || {
        let rt_handle = rt_handle;
        if !scrollback.is_empty() {
            if let Some((txc, sid)) = &stream {
                let f = Frame {
                    kind: crate::mgp::kind::STREAM_DATA,
                    id: *sid,
                    payload: scrollback.clone(),
                };
                let _ = send_blocking(txc, f, rt_handle.as_ref());
            }
        }
        let mut buf = [0u8; 8192];
        loop {
            use std::io::Read;
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = buf[..n].to_vec();
                    daemon2
                        .sessions
                        .append_scrollback(&session_id_owned, &key_owned, &chunk);
                    let _ = daemon2.emit_event(
                        &session_id_owned,
                        "terminal.output",
                        json!({
                            "terminalId": key_owned, "chunkB64": b64(&chunk),
                        }),
                    );
                    if let Some((txc, sid)) = &stream {
                        let f = Frame {
                            kind: crate::mgp::kind::STREAM_DATA,
                            id: *sid,
                            payload: chunk.clone(),
                        };
                        if !send_blocking(txc, f, rt_handle.as_ref()) {
                            break;
                        }
                    }
                }
            }
        }
        daemon2
            .sessions
            .unregister_terminal(&session_id_owned, &key_owned);
        daemon2.terminals.lock().remove(&key_owned);
        if let Some((txc, sid)) = &stream {
            let close = Frame {
                kind: crate::mgp::kind::STREAM_CLOSE,
                id: *sid,
                payload: br#"{"reason":"eof"}"#.to_vec(),
            };
            let _ = send_blocking(txc, close, rt_handle.as_ref());
        }
    });
    Ok(())
}

fn write_terminal_input(daemon: &Daemon, scope: &str, stream_id: u64, data: &[u8]) {
    let key = stream_terminal_key(scope, stream_id);
    // Clone the writer out under the map lock? Box<dyn Write> is not
    // clonable; write while holding the terminals lock (input is small
    // and infrequent relative to output).
    let mut terminals = daemon.terminals.lock();
    if let Some(handle) = terminals.get_mut(&key) {
        use std::io::Write;
        let _ = handle.writer.write_all(data);
        let _ = handle.writer.flush();
    }
}

fn kill_terminal(daemon: &Daemon, terminal_key: &str) {
    if let Some(mut handle) = daemon.terminals.lock().remove(terminal_key) {
        let _ = handle.killer.kill();
    }
}

// ---------------------------------------------------------------------------
// Server surfaces
// ---------------------------------------------------------------------------

/// Longest path (bytes) safe for `sockaddr_un.sun_path` everywhere:
/// macOS allows 104 bytes including the NUL (so ≤103 usable), Linux
/// 108. 100 leaves margin on both and is OS-independent, so the
/// daemon, the GUI client, and the SSH-spawned broker all derive the
/// same answer. The QA-ALIGN-1 run-tag suffix pushed broker paths in
/// long-$TMPDIR environments (macOS `/var/folders/.../T/`) past the
/// limit — bind failed with "path must be shorter than SUN_LEN".
#[cfg(unix)]
const SUN_PATH_SAFE_LEN: usize = 100;

#[cfg(unix)]
fn unix_socket_path(desired: PathBuf) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    if desired.as_os_str().as_bytes().len() <= SUN_PATH_SAFE_LEN {
        return desired;
    }
    // Deterministic short fallback: every local process (daemon, GUI
    // client, SSH broker) hashes the SAME desired path to the SAME
    // fallback. "/tmp" rather than temp_dir(): TMPDIR differs between
    // a launchd GUI session and an SSH login shell, /tmp does not.
    // This never engages for XDG_RUNTIME_DIR paths (short), so a
    // PrivateTmp service sandbox keeps its normal socket.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in desired.as_os_str().as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    PathBuf::from("/tmp").join(format!(
        "mg-{:08x}.sock",
        ((hash ^ (hash >> 32)) & 0xffff_ffff) as u32
    ))
}

#[cfg(all(test, unix))]
mod socket_path_tests {
    use super::*;

    #[test]
    fn short_paths_pass_through_unchanged() {
        let p = PathBuf::from("/run/user/1000/mygitui/host-deadbeef.sock");
        assert_eq!(unix_socket_path(p.clone()), p);
    }

    #[test]
    fn long_paths_fall_back_to_a_short_deterministic_tmp_path() {
        // The macOS CI shape that failed (105 bytes > SUN_LEN 104).
        let broker = PathBuf::from(
            "/var/folders/jn/h2s6tv791h76hrvb66f711gm0000gn/T/mg-proxy-7278-615549000/run/mygitui/broker-30fdac4d.sock",
        );
        let host = PathBuf::from(
            "/var/folders/jn/h2s6tv791h76hrvb66f711gm0000gn/T/mg-proxy-7278-615549000/run/mygitui/host-30fdac4d.sock",
        );
        let b1 = unix_socket_path(broker.clone());
        assert!(b1.starts_with("/tmp"), "{b1:?}");
        assert!(b1.as_os_str().len() <= SUN_PATH_SAFE_LEN, "{b1:?}");
        // Stable across calls (daemon/client/broker all derive it);
        // host and broker desired paths differ -> fallbacks differ.
        assert_eq!(unix_socket_path(broker), b1);
        assert_ne!(unix_socket_path(host), b1);
    }
}

pub fn local_socket_path() -> PathBuf {
    #[cfg(unix)]
    {
        unix_socket_path(super::host_run_dir().join(format!("host-{}.sock", super::host_run_tag())))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(format!(
            r"\\.\pipe\mygitui-host-{}-{}",
            super::identity::user_tag(),
            super::host_run_tag()
        ))
    }
}

/// Broker socket (spec 02.4.3): a SEPARATE local endpoint from the direct
/// GUI socket so the daemon can label Broker-proxied connections
/// `transport="broker"` — Hello mode `local` (auto-pair) is then refused
/// on Broker connections and `paired` challenge-response is required
/// (spec 02 §4.3 / 07 §3a: SSH credentials alone cannot drive the API).
pub fn broker_socket_path() -> PathBuf {
    #[cfg(unix)]
    {
        unix_socket_path(
            super::host_run_dir().join(format!("broker-{}.sock", super::host_run_tag())),
        )
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(format!(
            r"\\.\pipe\mygitui-host-{}-broker-{}",
            super::identity::user_tag(),
            super::host_run_tag()
        ))
    }
}

/// Path of the file naming the registered daemon's pid.
fn daemon_lock_path() -> PathBuf {
    super::host_run_dir().join(format!("daemon-{}.lock", super::host_run_tag()))
}

/// What the running daemon was started as: its build, and the LAN
/// listener it bound. Recorded beside the lockfile, so other processes
/// can tell a daemon from the binary on disk — one still running what
/// an interrupted setup replaced — and from the listener config (which
/// may have changed since it started).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct RunningDaemon {
    pub build: String,
    pub port: u16,
    pub announce_mdns: bool,
}

fn daemon_state_path() -> PathBuf {
    super::host_run_dir().join(format!("daemon-{}.state", super::host_run_tag()))
}

/// The registered daemon's [`RunningDaemon`]: `None` when no daemon
/// runs, or one older than the state file does.
pub fn running_daemon() -> Option<RunningDaemon> {
    if !daemon_running() {
        return None;
    }
    let state = std::fs::read(daemon_state_path()).ok()?;
    serde_json::from_slice(&state).ok()
}

/// Removes what says a daemon is registered — both lockfile names (the
/// untagged one is from builds that wrote it) and the state file — when
/// it still names `pid`. For a daemon that cannot do it itself: killed,
/// or already gone. One registered since then is left alone.
fn forget_registered_daemon(pid: u32) {
    if local_daemon_pid() != Some(pid) {
        return;
    }
    let run = super::host_run_dir();
    for name in [
        "daemon.lock".to_string(),
        format!("daemon-{}.lock", super::host_run_tag()),
    ] {
        let _ = std::fs::remove_file(run.join(name));
    }
    let _ = std::fs::remove_file(daemon_state_path());
}

/// Registers this process as the daemon (refusing when one runs) and
/// records what it was started as. Both lockfile names refuse: a
/// daemon from a build that wrote only the untagged `daemon.lock`
/// (accepted by [`local_daemon_pid`]) must block a second start just
/// like one on the tagged name this build writes.
fn acquire_lockfile(state: &RunningDaemon) -> Result<PathBuf, String> {
    let run = super::host_run_dir();
    std::fs::create_dir_all(&run).map_err(|e| e.to_string())?;
    let lock = daemon_lock_path();
    for name in [
        "daemon.lock".to_string(),
        format!("daemon-{}.lock", super::host_run_tag()),
    ] {
        if let Ok(text) = std::fs::read_to_string(run.join(&name)) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                if pid_alive(pid) && pid_is_own_daemon(pid) {
                    return Err(format!("already-running:{pid}"));
                }
            }
        }
    }
    std::fs::write(&lock, std::process::id().to_string()).map_err(|e| e.to_string())?;
    if let Ok(state) = serde_json::to_vec(state) {
        let _ = std::fs::write(daemon_state_path(), state);
    }
    Ok(lock)
}

/// Spawns the daemon and reaps it on a side thread: dropping the `Child`
/// handle without waiting leaves a zombie while the GUI lives, and a
/// zombie's pid still passes liveness probes — the lockfile would then
/// block every respawn after a daemon crash until the GUI restarts
/// (QA2-#23 companion). The thread ends when the daemon does; if the GUI
/// exits first, the daemon reparents to init, which reaps it there.
fn spawn_daemon(cmd: &mut std::process::Command) {
    if let Ok(mut child) = cmd.spawn() {
        std::thread::Builder::new()
            .name("mygitui-daemon-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            })
            .ok();
    }
}

/// True when `pid` is (very likely) one of our own `host daemon`
/// processes. A bare liveness check misfires when the lockfile pid was
/// minted in a previous pid namespace (daemon-as-PID-1 in Docker: the
/// stored pid `1` is "alive" in every fresh container) or the pid was
/// reused by an unrelated process — both refused the daemon forever
/// (QA-ALIGN-9), and on the stop path a reused pid would be signalled
/// by mistake. Each platform reads the process's own argv: Linux
/// `/proc/<pid>/cmdline`, macOS `ps -o args=`, Windows the CIM
/// `CommandLine` (the image name alone cannot tell our daemon from
/// the GUI — same `mygitui.exe`). Where the argv cannot be read, the
/// answer is false: an unverifiable pid is never signalled.
fn pid_is_own_daemon(pid: u32) -> bool {
    if pid == std::process::id() {
        // Our own pid in a lockfile from a previous namespace/incarnation.
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            return false;
        };
        let text = String::from_utf8_lossy(&cmdline);
        text.contains("mygitui") && text.contains("daemon")
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(out) = crate::process::command("ps")
            .args(["-p", &pid.to_string(), "-o", "args="])
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains("mygitui") && text.contains("daemon")
    }
    #[cfg(windows)]
    {
        let filter =
            format!("(Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}').CommandLine");
        let Ok(out) = crate::process::command("powershell")
            .args(["-NoProfile", "-Command", &filter])
            .output()
        else {
            return false;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains("mygitui") && text.contains("daemon")
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe { libc_kill(pid, 0) == 0 }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // No /proc to read a state from: ask the system, as the shell's
        // `kill -0` does. (Answering "alive" for every pid turned a
        // lockfile left by a killed daemon into a daemon that never
        // starts again.)
        crate::process::command("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        // OpenProcess + GetExitCodeProcess == STILL_ACTIVE(259). Without
        // this a second `host daemon` (autostart task racing the GUI's
        // ensure-or-spawn) always judged the lockfile pid dead, overwrote
        // the lock, and ran a second daemon fighting over the pipe/TCP
        // endpoints with split Session state.
        #[allow(non_snake_case)]
        #[link(name = "kernel32")]
        extern "C" {
            fn OpenProcess(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                dw_process_id: u32,
            ) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
            fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        unsafe {
            CloseHandle(handle);
        }
        ok != 0 && exit_code == STILL_ACTIVE
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Pid of the currently registered local daemon (lockfile), if any. Reads
/// the tagged lockfile [`acquire_lockfile`] writes; the untagged
/// `daemon.lock` is accepted too, from builds that wrote that name.
pub fn local_daemon_pid() -> Option<u32> {
    let run = super::host_run_dir();
    [
        format!("daemon-{}.lock", super::host_run_tag()),
        "daemon.lock".to_string(),
    ]
    .into_iter()
    .find_map(|name| {
        std::fs::read_to_string(run.join(name))
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    })
}

/// True while a daemon process registered in the lockfile is alive.
pub fn daemon_running() -> bool {
    local_daemon_pid().is_some_and(|pid| pid_alive(pid) && pid_is_own_daemon(pid))
}

/// Stop the local daemon recorded in the lockfile (TERM, then KILL after
/// a grace period). Used by the Client when a connect discovers a stale
/// daemon binary (version mismatch in the Hello ack): the long-lived
/// daemon otherwise serves "capability_missing" for newer ops forever
/// because `ensure_daemon_running` only checks liveness. Only a process
/// that is one of our daemons is signalled — a lockfile left by a daemon
/// that died names a pid that may belong to something else by now, and
/// that one is forgotten, not killed. Once the daemon is gone its
/// registration is removed too: one that had to be killed cannot do it.
/// Returns true when no live daemon remains.
pub fn stop_local_daemon() -> bool {
    let Some(pid) = local_daemon_pid() else {
        return true;
    };
    if !pid_is_own_daemon(pid) || !pid_alive(pid) {
        forget_registered_daemon(pid);
        return true;
    }
    #[cfg(windows)]
    {
        let _ = crate::process::command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = crate::process::command("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    for _ in 0..20 {
        if !pid_alive(pid) {
            forget_registered_daemon(pid);
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    #[cfg(unix)]
    {
        let _ = crate::process::command("kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    for _ in 0..20 {
        if !pid_alive(pid) {
            forget_registered_daemon(pid);
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    !pid_alive(pid)
}

#[cfg(target_os = "linux")]
unsafe fn libc_kill(pid: u32, _sig: i32) -> i32 {
    // Avoid a libc dependency: the process's presence and state as
    // /proc shows them.
    // A zombie still has a /proc entry (and passes kill(pid, 0)) but
    // is dead: state field 'Z' in /proc/{pid}/stat (after the comm
    // in parens, which may itself contain spaces/parens).
    let stat_path = format!("/proc/{pid}/stat");
    match std::fs::read_to_string(&stat_path) {
        Ok(stat) => {
            let state = stat
                .rsplit(')')
                .next()
                .and_then(|rest| rest.split_whitespace().next());
            if state == Some("Z") {
                -1
            } else {
                0
            }
        }
        Err(_) => -1,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod pid_alive_tests {
    use super::pid_alive;

    #[test]
    fn self_is_alive() {
        assert!(pid_alive(std::process::id()));
    }

    #[test]
    fn zombie_counts_as_dead() {
        // Spawn a child, kill it, and deliberately do NOT wait() — the
        // parent (this test process) now holds a zombie. Its pid still
        // has a /proc entry, so only the state check can tell it apart
        // from a live daemon; the lockfile must treat it as dead or a
        // crashed daemon blocks respawn forever (QA2-#23 companion).
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        child.kill().expect("kill sleep");
        // Give the kernel a moment to transition it to Z.
        let mut state = String::new();
        for _ in 0..50 {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                state = stat
                    .rsplit(')')
                    .next()
                    .and_then(|rest| rest.split_whitespace().next().map(str::to_string))
                    .unwrap_or_default();
                if state == "Z" {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if state != "Z" {
            // Platform/race quirk (already reaped): nothing to assert.
            let _ = child.wait();
            return;
        }
        assert!(!pid_alive(pid), "zombie pid {pid} must read as dead");
        let _ = child.wait();
    }
}

/// Headless tracing init for CLI modes (daemon/broker/admin/relay):
/// stderr (redirected to <data>/logs by the autostart units / Broker
/// spawner) with the usual env filter.
pub fn init_headless_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// `mygitui host daemon`
pub async fn daemon_main(args: &[String]) -> Result<(), String> {
    init_headless_logging();
    let config = DaemonConfig::default();
    let _ = args;
    // The LAN listener this start binds, from the config and environment
    // now: what gets recorded as what the daemon was started as. An
    // explicit MYGITUI_HOST_TCP_PORT override wins; the local socket
    // surface is unaffected either way.
    let ra_cfg = super::remote_access::load(&config.data_dir);
    let env_port = std::env::var("MYGITUI_HOST_TCP_PORT")
        .ok()
        .and_then(|v| v.parse().ok());
    let tcp_port = super::remote_access::effective_tcp_port(&ra_cfg, env_port);
    let with_mdns = tcp_port != 0 && config.announce_mdns && ra_cfg.announce_mdns;
    let lock_path = acquire_lockfile(&RunningDaemon {
        build: DAEMON_BUILD_ID.to_string(),
        port: tcp_port,
        announce_mdns: with_mdns,
    })?;
    let daemon = Daemon::new(&config)?;
    // Host resources/pressure sampler (ADR 0010): 5 s daemon-resident
    // sampling so `host.resources` reads are cache hits and CPU% is a
    // true interval average.
    daemon.resources.start();
    tracing::info!(
        "mygitui host daemon {} host={} fp={}",
        DAEMON_VERSION,
        daemon.identity.host_id(),
        daemon.identity.fingerprint()
    );
    let mut handles = Vec::new();
    // Local socket surface.
    #[cfg(unix)]
    {
        let sock = local_socket_path();
        if let Some(parent) = sock.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&sock);
        match tokio::net::UnixListener::bind(&sock) {
            Ok(listener) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
                }
                let d = daemon.clone();
                handles.push(tokio::spawn(async move {
                    loop {
                        if let Ok((stream, _)) = listener.accept().await {
                            let d2 = d.clone();
                            tokio::spawn(async move {
                                serve_unix_stream(d2, stream, "local").await;
                            });
                        }
                    }
                }));
                tracing::info!("local socket listening at {}", sock.display());
            }
            Err(e) => tracing::error!("local socket bind failed: {e}"),
        }
        // Broker endpoint: SSH-spawned `host broker` proxies here; the
        // "broker" transport label refuses Hello mode `local` (paired
        // challenge-response required, spec 02 §4.3).
        let bsock = broker_socket_path();
        if let Some(parent) = bsock.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&bsock);
        match tokio::net::UnixListener::bind(&bsock) {
            Ok(listener) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&bsock, std::fs::Permissions::from_mode(0o600));
                }
                let d = daemon.clone();
                handles.push(tokio::spawn(async move {
                    loop {
                        if let Ok((stream, _)) = listener.accept().await {
                            let d2 = d.clone();
                            tokio::spawn(async move {
                                serve_unix_stream(d2, stream, "broker").await;
                            });
                        }
                    }
                }));
                tracing::info!("broker socket listening at {}", bsock.display());
            }
            Err(e) => tracing::error!("broker socket bind failed: {e}"),
        }
    }
    #[cfg(windows)]
    {
        // Named-pipe surface (spec 02.4.1): one pipe instance per
        // connection; the pipe name carries the user tag. Windows ACLs on
        // the user profile are the auth boundary (spec 07.6).
        let pipe_path = local_socket_path();
        let pipe_path_inner = pipe_path.clone();
        let d = daemon.clone();
        handles.push(tokio::spawn(async move {
            let pipe_path = pipe_path_inner;
            loop {
                let server = match tokio::net::windows::named_pipe::ServerOptions::new()
                    .create(&pipe_path)
                {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!("named pipe create failed: {e}");
                        break;
                    }
                };
                if server.connect().await.is_err() {
                    continue;
                }
                let d2 = d.clone();
                tokio::spawn(async move {
                    serve_bidirectional_stream(d2, server, "local").await;
                });
            }
        }));
        tracing::info!("named pipe listening at {}", pipe_path.display());
        // Broker pipe (paired-mode required, see broker_socket_path).
        let bpipe_path = broker_socket_path();
        let bpipe_inner = bpipe_path.clone();
        let d = daemon.clone();
        handles.push(tokio::spawn(async move {
            let pipe_path = bpipe_inner;
            loop {
                let server = match tokio::net::windows::named_pipe::ServerOptions::new()
                    .create(&pipe_path)
                {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!("broker pipe create failed: {e}");
                        break;
                    }
                };
                if server.connect().await.is_err() {
                    continue;
                }
                let d2 = d.clone();
                tokio::spawn(async move {
                    serve_bidirectional_stream(d2, server, "broker").await;
                });
            }
        }));
        tracing::info!("broker pipe listening at {}", bpipe_path.display());
    }
    // Direct TCP/WSS surface + mDNS: gated by the persisted Remote
    // Access config (LAN off until the owner enables it, spec 11), as
    // read before registering.
    if tcp_port != 0 {
        let d = daemon.clone();
        handles.push(tokio::spawn(async move {
            if let Err(e) = serve_tcp_ws(d, tcp_port).await {
                tracing::error!("tcp ws listener failed: {e}");
            }
        }));
        tracing::info!("remote access enabled on port {tcp_port} (remote-access.json)");
    } else {
        tracing::info!("remote access disabled; LAN listeners off (remote-access.json)");
    }
    // mDNS announcement (only when a LAN listener exists).
    if with_mdns {
        let _mdns = announce_mdns(&daemon, tcp_port);
    }
    // Outbound Relay connection (persistent, backoff inside).
    if let Some(url) = &config.relay_url {
        let d = daemon.clone();
        let url = url.clone();
        tokio::spawn(async move {
            super::client::relay_host_loop(d, url).await;
        });
    }
    // Serve until asked to stop: Ctrl-C, or the TERM `host admin stop`
    // and the desktop send. The daemon takes its own registration with
    // it when it ends; one that is killed has it removed by the stopper.
    wait_for_stop_signal().await;
    let _ = daemon.opencode.stop();
    let _ = std::fs::remove_file(&lock_path);
    let _ = std::fs::remove_file(daemon_state_path());
    for h in handles {
        h.abort();
    }
    Ok(())
}

/// Resolves on the first of Ctrl-C and SIGTERM (where SIGTERM exists).
#[cfg(unix)]
async fn wait_for_stop_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signals) => signals,
        Err(e) => {
            tracing::error!("cannot listen for SIGTERM ({e}); only Ctrl-C stops the daemon");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(not(unix))]
async fn wait_for_stop_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

/// mDNS service type for LAN discovery (spec 02.4.6). mdns-sd 0.13
/// requires the trailing-dot `.local.` suffix on BOTH announce and
/// browse — `"_mygitui._tcp"` is rejected by `check_domain_suffix`,
/// which silently disabled discovery in both directions.
pub(crate) const MDNS_SERVICE_TYPE: &str = "_mygitui._tcp.local.";

/// Build the `_mygitui._tcp.local.` service announcement (spec 02.4.6):
/// TXT identity metadata only, never auto-pairs. Addresses start
/// from the primary LAN IPv4 (when present) and auto-update as
/// interfaces change (`enable_addr_auto`) — with an empty address
/// set and addr-auto off, mdns-sd announces no A records at all, so
/// browses resolve a service they cannot connect to.
fn mdns_service_info(daemon: &Daemon, port: u16) -> Result<mdns_sd::ServiceInfo, mdns_sd::Error> {
    let daemon_info = daemon.host_info();
    let host_id = daemon.identity.host_id();
    let fp: String = daemon
        .identity
        .fingerprint()
        .chars()
        .filter(|c| *c != '-')
        .collect();
    let name = format!("mygitui-{}", &fp[..4.min(fp.len())]);
    let properties: Vec<(&str, &str)> = vec![
        (
            "hostId",
            Box::leak(host_id.clone().into_boxed_str()) as &str,
        ),
        ("fp", Box::leak(fp.clone().into_boxed_str()) as &str),
        ("v", "1.0"),
        (
            "name",
            Box::leak(
                daemon_info["displayName"]
                    .as_str()
                    .unwrap_or("mygitui-host")
                    .to_string()
                    .into_boxed_str(),
            ) as &str,
        ),
    ];
    let props: HashMap<String, String> = properties
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let ips: Vec<std::net::IpAddr> = super::identity::primary_lan_ipv4()
        .map(std::net::IpAddr::V4)
        .into_iter()
        .collect();
    let service = mdns_sd::ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        &name,
        &format!("{name}.local."),
        ips.as_slice(),
        port,
        props,
    )?;
    Ok(service.enable_addr_auto())
}

fn announce_mdns(daemon: &Daemon, port: u16) -> Option<()> {
    // Best-effort LAN discovery: failure to announce is non-fatal,
    // but it is LOGGED per stage — silent `.ok()?` here masked a
    // never-announcing daemon behind environmental guesses.
    let service = match mdns_service_info(daemon, port) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "mDNS service info failed; LAN discovery unavailable");
            return None;
        }
    };
    let fullname = service.get_fullname().to_string();
    let mdns = match mdns_sd::ServiceDaemon::new() {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "mDNS daemon failed to start (UDP 5353 unavailable?); LAN discovery unavailable"
            );
            return None;
        }
    };
    match mdns.register(service) {
        Ok(()) => {
            tracing::info!(service = %fullname, port, "mDNS announcing _mygitui._tcp");
        }
        Err(e) => {
            tracing::warn!(error = %e, service = %fullname, "mDNS register failed; LAN discovery unavailable");
            return None;
        }
    }
    // Leak the MdnsSd handle intentionally: the daemon process lifetime is
    // the announcement lifetime; unregister happens at process exit.
    Box::leak(Box::new(mdns));
    Some(())
}

#[cfg(unix)]
async fn serve_unix_stream(
    daemon: Arc<Daemon>,
    stream: tokio::net::UnixStream,
    transport: &'static str,
) {
    serve_bidirectional_stream(daemon, stream, transport).await;
}

/// Shared pump for byte-stream transports (Unix socket, Windows named
/// pipe): length-prefixed MGP frames ⇄ per-connection handler channels.
async fn serve_bidirectional_stream<S>(daemon: Arc<Daemon>, stream: S, transport: &'static str)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (tx, rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    let writer = tokio::spawn(async move {
        let mut rx = rx;
        while let Some(frame) = rx.recv().await {
            match crate::mgp::encode_frame(&frame) {
                Ok(bytes) => {
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, kind = frame.kind, id = frame.id, "dropping unencodable frame");
                }
            }
        }
    });
    let reader = tokio::spawn(async move {
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    dec.feed(&buf[..n]);
                    loop {
                        match dec.next_frame() {
                            Ok(Some(f)) => {
                                tracing::debug!(kind = f.kind, "unix reader forwarded frame");
                                if ctx.send(f).await.is_err() {
                                    return;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                tracing::debug!("unix reader decode error: {e}");
                                return;
                            }
                        }
                    }
                }
            }
        }
    });
    handle_connection(daemon, crx, tx, transport, None).await;
    reader.abort();
    // Grace-drain the writer: a Hello refusal queues its RESPONSE frame
    // and returns immediately; aborting here would drop that frame (and
    // any final events) before it reaches the socket. All senders are
    // dropped once handle_connection returns, so the writer exits after
    // flushing the queue; the timeout bounds a stuck write.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), writer).await;
}

async fn serve_tcp_ws(daemon: Arc<Daemon>, port: u16) -> Result<(), String> {
    let bind = format!("0.0.0.0:{port}");
    let (cert_pem, key_pem, _spki) = super::identity::load_or_create_tls_material()?;
    let certs = rust_pem_certs(&cert_pem)?;
    let key = rustls_pem_key(&key_pem)?;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut server_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("tls config: {e}"))?;
    server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
    let listener = TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("tcp bind {bind}: {e}"))?;
    tracing::info!("direct wss listening on {bind} (TLS 1.3, /mgp)");
    loop {
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let acceptor = acceptor.clone();
        let d = daemon.clone();
        tokio::spawn(async move {
            let tls = match acceptor.accept(stream).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::debug!("tls accept: {e}");
                    return;
                }
            };
            let _ = serve_browser_or_ws(d, tls).await;
        });
    }
}

fn rust_pem_certs(pem: &str) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>, String> {
    let mut out = Vec::new();
    for line in pem.lines() {
        let _ = line;
    }
    // Minimal PEM→DER for CERTIFICATE blocks.
    let mut in_cert = false;
    let mut b64buf = String::new();
    for raw in pem.lines() {
        let line = raw.trim();
        if line == "-----BEGIN CERTIFICATE-----" {
            in_cert = true;
            b64buf.clear();
        } else if line == "-----END CERTIFICATE-----" && in_cert {
            let der = super::identity::unb64(&b64buf).map_err(|e| e.to_string())?;
            out.push(rustls::pki_types::CertificateDer::from(der));
            in_cert = false;
        } else if in_cert {
            b64buf.push_str(line);
        }
    }
    if out.is_empty() {
        return Err("no certificate in PEM".into());
    }
    Ok(out)
}

fn rustls_pem_key(pem: &str) -> Result<rustls::pki_types::PrivateKeyDer<'static>, String> {
    let mut in_key = false;
    let mut b64buf = String::new();
    for raw in pem.lines() {
        let line = raw.trim();
        if line.starts_with("-----BEGIN") && line.contains("PRIVATE KEY") {
            in_key = true;
        } else if line.starts_with("-----END") && in_key {
            break;
        } else if in_key {
            b64buf.push_str(line);
        }
    }
    let der = super::identity::unb64(&b64buf).map_err(|e| e.to_string())?;
    Ok(rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(der),
    ))
}

async fn serve_browser_or_ws(
    daemon: Arc<Daemon>,
    mut tls: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) -> Result<(), String> {
    // Read the first chunk to route: `GET /mgp` (WS upgrade) vs static
    // bundle GETs. The buffered prefix is replayed into the WS handshake
    // through a duplex bridge so no bytes are lost.
    let mut prefix = vec![0u8; 8192];
    let n = match tokio::time::timeout(std::time::Duration::from_secs(5), tls.read(&mut prefix))
        .await
    {
        Ok(Ok(n)) => n,
        _ => return Ok(()),
    };
    prefix.truncate(n);
    let request_line = String::from_utf8_lossy(&prefix)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    if path.starts_with("/mgp") {
        let stream = PrefixStream {
            prefix: std::io::Cursor::new(prefix),
            inner: tls,
        };
        let ws = tokio_tungstenite::accept_async(stream)
            .await
            .map_err(|e| e.to_string())?;
        let (mut sink, mut source) = ws.split();
        let (tx, rx) = mpsc::channel::<Frame>(256);
        let (ctx, crx) = mpsc::channel::<Frame>(256);
        let writer = tokio::spawn(async move {
            let mut rx = rx;
            while let Some(frame) = rx.recv().await {
                match encode_body(&frame) {
                    Ok(body) => {
                        if sink.send(Message::Binary(body.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, kind = frame.kind, id = frame.id, "dropping unencodable frame");
                    }
                }
            }
        });
        let reader = tokio::spawn(async move {
            while let Some(next) = source.next().await {
                match next {
                    Ok(Message::Binary(data)) => {
                        if let Ok(frame) = decode_body(&data) {
                            if ctx.send(frame).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        let f = Frame {
                            kind: crate::mgp::kind::PING,
                            id: 0,
                            payload: p.to_vec(),
                        };
                        let _ = ctx.send(f).await;
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        });
        handle_connection(daemon, crx, tx, "tcp", None).await;
        reader.abort();
        writer.abort();
        return Ok(());
    }
    // Static bundle serving for the one buffered request.
    serve_static_request(&mut tls, &path).await
}

async fn serve_static_request<S>(stream: &mut S, raw_path: &str) -> Result<(), String>
where
    S: tokio::io::AsyncWriteExt + Unpin,
{
    let path = raw_path.split('?').next().unwrap_or("/");
    let rel = if path == "/" {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    if !Path::new(rel)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        if let Some(bytes) = embedded_web_file(rel) {
            let content_type = content_type_for(rel);
            let header = static_response_header(
                200,
                content_type,
                bytes.len(),
                rel,
                &document_headers(content_type, &bytes),
            );
            stream
                .write_all(header.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stream.write_all(&bytes).await.map_err(|e| e.to_string())?;
            let _ = stream.flush().await;
            return Ok(());
        }
    }
    let bundle = web_bundle_dir();
    let (status, content_type, body): (u16, &str, Vec<u8>) = match bundle {
        Some(dir) => {
            let rel = if path == "/" {
                "index.html"
            } else {
                path.trim_start_matches('/')
            };
            let safe = Path::new(rel);
            if safe
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                (403, "text/plain", b"forbidden".to_vec())
            } else {
                match std::fs::read(dir.join(safe)) {
                    Ok(bytes) => (200, content_type_for(rel), bytes),
                    Err(_) => (404, "text/plain", b"not found".to_vec()),
                }
            }
        }
        None => (
            404,
            "application/json",
            br#"{"error":"web bundle not installed on this Host (see spec 05.5)"}"#.to_vec(),
        ),
    };
    let header = static_response_header(
        status,
        content_type,
        body.len(),
        rel,
        &document_headers(content_type, &body),
    );
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).await.map_err(|e| e.to_string())?;
    let _ = stream.flush().await;
    Ok(())
}

/// Cache policy for served bundle files (Milestone 3 PWA): the shell
/// document, the service worker and the web app manifest must
/// revalidate on every load (`no-cache`) so Host updates propagate
/// immediately and browser SW update checks always see fresh bytes;
/// content-hashed bundle assets are immutable.
fn static_cache_control(rel: &str) -> &'static str {
    if rel == "index.html" || rel == "sw.js" || rel == "manifest.webmanifest" {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    }
}

/// `Service-Worker-Allowed: /` line (CRLF-terminated) for the
/// service worker script (its scope is the origin root it is served
/// from); empty otherwise. Carrying its own CRLF keeps the header
/// block free of a stray blank line when absent — an empty line
/// would end the headers early and put `Connection: close` in the
/// body (the Milestone 3 browser-daemon E2E caught exactly that).
fn service_worker_header(rel: &str) -> &'static str {
    if rel == "sw.js" {
        "Service-Worker-Allowed: /\r\n"
    } else {
        ""
    }
}

/// Full response header block for a served bundle file. `extra` carries
/// the per-file-kind headers (the document's CSP) and must be empty or
/// CRLF-terminated lines. The blank line terminating the headers appears
/// exactly once, at the very end, for every file kind (shell, worker,
/// hashed asset, errors).
fn static_response_header(
    status: u16,
    content_type: &str,
    len: usize,
    rel: &str,
    extra: &str,
) -> String {
    format!(
        "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nCache-Control: {}\r\n{}{}Connection: close\r\n\r\n",
        static_cache_control(rel),
        service_worker_header(rel),
        extra,
    )
}

/// Headers only an HTML document carries: its Content-Security-Policy.
/// Scripts, styles and the service worker get none — a policy on those
/// responses would constrain the worker's own fetches, not the page.
fn document_headers(content_type: &str, body: &[u8]) -> String {
    if content_type.starts_with("text/html") {
        format!("Content-Security-Policy: {}\r\n", browser_csp(body))
    } else {
        String::new()
    }
}

/// The Browser Client's Content-Security-Policy (ADR 0020): the desktop
/// webview's `tauri.conf.json` policy, plus the blob media/font sources
/// and the same-origin worker the preview renderers need. Tauri rewrites
/// its policy per document to admit inline scripts; nothing does that
/// here, so the hashes of the document's own inline scripts — its
/// pre-paint boot script — are computed into `script-src` instead.
fn browser_csp(html: &[u8]) -> String {
    let mut script_src = String::from("'self'");
    for hash in inline_script_hashes(html) {
        script_src.push(' ');
        script_src.push_str(&hash);
    }
    script_src.push_str(" 'wasm-unsafe-eval'");
    format!(
        "default-src 'self'; script-src {script_src}; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' blob:; media-src 'self' blob:; worker-src 'self'; connect-src 'self' https://openrouter.ai http://127.0.0.1:* http://localhost:*; object-src 'none'; base-uri 'self'; form-action 'self'"
    )
}

/// `'sha256-…'` source expressions for every inline `<script>` block of
/// an HTML document, in document order. A browser hashes the exact text
/// between the tags, whitespace included; a script with a `src` loads a
/// file and has nothing inline to admit.
fn inline_script_hashes(html: &[u8]) -> Vec<String> {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = find_subslice(rest, b"<script") {
        let after_name = &rest[start + b"<script".len()..];
        let Some(open_end) = find_subslice(after_name, b">") else {
            break;
        };
        let tag = &after_name[..open_end];
        let body = &after_name[open_end + 1..];
        let Some(close) = find_subslice(body, b"</script>") else {
            break;
        };
        let has_src = tag
            .windows(b"src=".len())
            .any(|window| window.eq_ignore_ascii_case(b"src="));
        if !has_src {
            let digest = Sha256::digest(&body[..close]);
            out.push(format!(
                "'sha256-{}'",
                base64::engine::general_purpose::STANDARD.encode(digest)
            ));
        }
        rest = &body[close + b"</script>".len()..];
    }
    out
}

fn content_type_for(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".webmanifest") {
        "application/manifest+json"
    } else if path.ends_with(".js") || path.ends_with(".mjs") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".json") {
        "application/json"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else {
        "application/octet-stream"
    }
}

/// Web bundle search paths (spec 05.5): `<binaryDir>/web`, `<data>/web`,
/// `./build` (dev), embedded-by-sidecar layouts.
/// Web bundle embedded at build time (spec 05.5): `$OUT_DIR/web` is
/// populated by build.rs from the frontend `dist/` build (or a placeholder
/// when the frontend has not been built). The daemon serves this first;
/// filesystem candidates below remain as dev overrides.
static EMBEDDED_WEB: include_dir::Dir<'_> = include_dir::include_dir!("$OUT_DIR/web");

pub fn embedded_web_file(rel: &str) -> Option<Vec<u8>> {
    EMBEDDED_WEB.get_file(rel).map(|f| f.contents().to_vec())
}

pub fn web_bundle_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("web"));
            candidates.push(dir.join("../web"));
        }
    }
    candidates.push(PathBuf::from("build"));
    candidates.push(PathBuf::from("dist"));
    candidates.push(super::host_data_dir().join("web"));
    candidates
        .into_iter()
        .find(|d| d.join("index.html").exists())
}

#[cfg(test)]
mod static_serving_tests {
    use super::*;

    #[test]
    fn pwa_files_revalidate_and_hashed_assets_are_immutable() {
        assert_eq!(static_cache_control("index.html"), "no-cache");
        assert_eq!(static_cache_control("sw.js"), "no-cache");
        assert_eq!(static_cache_control("manifest.webmanifest"), "no-cache");
        assert_eq!(
            static_cache_control("assets/index-abc123.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            static_cache_control("icon-512.png"),
            "public, max-age=31536000, immutable"
        );
    }

    #[test]
    fn service_worker_header_only_for_sw_js() {
        assert_eq!(
            service_worker_header("sw.js"),
            "Service-Worker-Allowed: /\r\n"
        );
        assert_eq!(service_worker_header("index.html"), "");
        assert_eq!(service_worker_header("assets/app.js"), "");
    }

    #[test]
    fn response_header_blank_line_only_terminates_headers() {
        // Regression: an absent service-worker line must not leave a
        // stray CRLF that ends the headers before `Connection: close`
        // (browsers then read the remaining header text as the body).
        for (rel, expect_sw) in [
            ("index.html", false),
            ("manifest.webmanifest", false),
            ("assets/index-abc123.js", false),
            ("sw.js", true),
        ] {
            let header = static_response_header(200, "text/plain", 42, rel, "");
            assert_eq!(
                header.matches("\r\n\r\n").count(),
                1,
                "{rel}: exactly one header terminator in {header:?}"
            );
            assert!(
                header.ends_with("Connection: close\r\n\r\n"),
                "{rel}: {header:?}"
            );
            assert_eq!(
                header.contains("Service-Worker-Allowed: /"),
                expect_sw,
                "{rel}: {header:?}"
            );
            assert!(
                header.contains("Content-Length: 42\r\n"),
                "{rel}: {header:?}"
            );
        }
        // Error responses frame identically.
        let header = static_response_header(404, "text/plain", 9, "index.html", "");
        assert!(header.starts_with("HTTP/1.1 404 X\r\n"), "{header:?}");
        assert_eq!(header.matches("\r\n\r\n").count(), 1, "{header:?}");
    }

    /// The Browser Client's policy (ADR 0020): the document's inline boot
    /// script is admitted by hash — nothing rewrites this policy per
    /// document the way Tauri does — a `src` script adds nothing, and the
    /// only relaxations over the desktop policy are the preview's.
    #[test]
    fn document_csp_admits_its_inline_scripts_by_hash() {
        let html = b"<html><head><script>boot();</script>\
            <script type=\"module\" src=\"/assets/a.js\"></script>\
            <SCRIPT defer SRC=\"/x.js\"></SCRIPT>\
            <script>second()</script></head></html>";
        let csp = browser_csp(html);
        // sha256("boot();"), as a browser computes it over the tag's text.
        assert!(
            csp.contains("'sha256-BoYdILVZAmAQfhxvCgsBo5rtKe9f5WOaIkiGVKr7Y94='"),
            "{csp}"
        );
        assert_eq!(csp.matches("'sha256-").count(), 2, "{csp}");
        for directive in [
            "default-src 'self'",
            "style-src 'self' 'unsafe-inline'",
            "img-src 'self' data: blob: https:",
            "font-src 'self' blob:",
            "media-src 'self' blob:",
            "worker-src 'self'",
            "object-src 'none'",
            "base-uri 'self'",
            "form-action 'self'",
        ] {
            assert!(csp.contains(directive), "{directive} missing from {csp}");
        }
        // Scripts stay hash-pinned: no blanket inline or eval (the wasm
        // opt-in is not either of those).
        let script_src = csp.split("; ").nth(1).unwrap();
        assert!(script_src.starts_with("script-src 'self'"), "{script_src}");
        assert!(!script_src.contains("'unsafe-inline'"), "{script_src}");
        assert!(!script_src.contains("'unsafe-eval'"), "{script_src}");
        assert!(script_src.ends_with("'wasm-unsafe-eval'"), "{script_src}");
        // Only scripts load scripts: a `src` tag contributes no hash.
        assert!(inline_script_hashes(b"<script src=\"/a.js\"></script>").is_empty());

        // The header rides on HTML responses alone.
        let doc = document_headers("text/html; charset=utf-8", html);
        assert!(
            doc.starts_with("Content-Security-Policy: default-src 'self'; "),
            "{doc}"
        );
        assert!(doc.ends_with("\r\n"));
        assert_eq!(document_headers("text/javascript; charset=utf-8", html), "");
        assert_eq!(document_headers("application/javascript", html), "");
        // With it, the response still has exactly one header terminator.
        let header = static_response_header(200, "text/html", 42, "index.html", &doc);
        assert_eq!(header.matches("\r\n\r\n").count(), 1, "{header:?}");
        assert!(header.contains("Content-Security-Policy: "), "{header:?}");
    }

    #[test]
    fn webmanifest_content_type_is_manifest_json() {
        assert_eq!(
            content_type_for("manifest.webmanifest"),
            "application/manifest+json"
        );
        assert_eq!(content_type_for("data.json"), "application/json");
    }
}

#[allow(dead_code)]
fn _unused(_event: &Event, _ts: i64) {
    let _ = format_unix(_ts);
    let _ = b64(b"");
}

/// `mygitui host broker`: stdio ⇄ local socket proxy (spec 02.4.3).
/// Spawns the daemon detached when the socket refuses.
pub async fn broker_main() -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Ensure daemon is up.
    ensure_daemon_running().await;
    #[cfg(unix)]
    {
        let sock_path = broker_socket_path();
        let stream = tokio::net::UnixStream::connect(&sock_path)
            .await
            .map_err(|e| format!("broker connect {}: {e}", sock_path.display()))?;
        let (mut sock_rd, mut sock_wr) = tokio::io::split(stream);
        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let to_sock = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sock_wr.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let to_stdout = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match sock_rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // stdout is block-buffered on pipes (std
                        // Stdout): flush or MGP frames never leave.
                        if stdout.write_all(&buf[..n]).await.is_err()
                            || stdout.flush().await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        let _ = tokio::try_join!(to_sock, to_stdout);
        Ok(())
    }
    #[cfg(all(not(unix), windows))]
    {
        let pipe_path = broker_socket_path();
        let stream = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&pipe_path)
            .map_err(|e| format!("broker connect {}: {e}", pipe_path.display()))?;
        let (mut sock_rd, mut sock_wr) = tokio::io::split(stream);
        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let to_sock = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sock_wr.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let to_stdout = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match sock_rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // Flush: std Stdout is block-buffered on pipes.
                        if stdout.write_all(&buf[..n]).await.is_err()
                            || stdout.flush().await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        let _ = tokio::try_join!(to_sock, to_stdout);
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err("broker local transport unsupported on this platform".into())
    }
}

pub async fn ensure_daemon_running() {
    #[cfg(windows)]
    {
        let pipe_path = local_socket_path();
        if tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&pipe_path)
            .is_ok()
        {
            return;
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mygitui"));
        let log_path = super::host_data_dir().join("logs/mygitui.log");
        let _ = std::fs::create_dir_all(log_path.parent().expect("logs parent"));
        if let Ok(log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["host", "daemon"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(log.try_clone().unwrap()))
                .stderr(std::process::Stdio::from(log));
            use std::os::windows::process::CommandExt;
            // CREATE_NEW_PROCESS_GROUP: survive the SSH session exit.
            // CREATE_NO_WINDOW too: a console flash must never appear for a
            // detached daemon spawn (same exe is GUI-subsystem, but the
            // flag pair is the documented-safe combination).
            cmd.creation_flags(crate::process::CREATE_NO_WINDOW | 0x0000_0200);
            spawn_daemon(&mut cmd);
        }
        for _ in 0..50 {
            if tokio::net::windows::named_pipe::ClientOptions::new()
                .open(&pipe_path)
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    #[cfg(unix)]
    {
        let sock = local_socket_path();
        if tokio::net::UnixStream::connect(&sock).await.is_ok() {
            return;
        }
        // Spawn detached: daemon must survive the SSH session (spec 02.4.3).
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mygitui"));
        let log_path = super::host_data_dir().join("logs/mygitui.log");
        let _ = std::fs::create_dir_all(log_path.parent().expect("logs parent"));
        if let Ok(log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["host", "daemon"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(log.try_clone().unwrap()))
                .stderr(std::process::Stdio::from(log));
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                unsafe {
                    cmd.pre_exec(|| {
                        // setsid via libc syscall is not linked; emulate by
                        // ignoring SIGHUP — daemon is session-detached by
                        // stdio redirection already.
                        Ok(())
                    });
                }
            }
            spawn_daemon(&mut cmd);
        }
        // Wait ≤5s for the socket.
        for _ in 0..50 {
            if tokio::net::UnixStream::connect(&sock).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

/// Local Host supervisor for the desktop app (spec 05.4.3): connect-or-spawn.
pub async fn ensure_local_daemon() -> Result<PathBuf, String> {
    ensure_daemon_running().await;
    Ok(local_socket_path())
}

#[cfg(test)]
mod e2e_tests {
    use super::*;
    use crate::mgp::{FrameDecoder, Hello};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One in-process client end of a daemon connection (duplex pair).
    struct TestClient {
        io: tokio::io::DuplexStream,
        dec: FrameDecoder,
        next_id: u64,
        events: Vec<crate::mgp::Event>,
    }

    impl TestClient {
        async fn send(&mut self, frame: Frame) {
            let bytes = crate::mgp::encode_frame(&frame).unwrap();
            self.io.write_all(&bytes).await.unwrap();
        }
        async fn recv(&mut self) -> Frame {
            loop {
                if let Some(f) = self.dec.next_frame().unwrap() {
                    return f;
                }
                let mut buf = [0u8; 16384];
                let n = tokio::time::timeout(Duration::from_secs(10), self.io.read(&mut buf))
                    .await
                    .expect("timeout waiting for daemon frame")
                    .unwrap();
                assert!(n > 0, "daemon closed connection");
                self.dec.feed(&buf[..n]);
            }
        }
        async fn hello(&mut self, client_id: &str, auth_mode: &str) -> HelloAck {
            self.next_id += 1;
            let hello = Hello {
                protocol: crate::mgp::ProtocolVersion { major: 1, minor: 0 },
                client_id: client_id.into(),
                client_name: client_id.into(),
                auth_mode: auth_mode.into(),
                signature: None,
                pubkey_ed25519: Some(crate::host::identity::b64(&[7u8; 32])),
            };
            self.send(frame_json(crate::mgp::kind::HELLO, self.next_id, &hello).unwrap())
                .await;
            let f = self.recv().await;
            assert_eq!(f.kind, crate::mgp::kind::HELLO);
            serde_json::from_slice(&f.payload).unwrap()
        }
        async fn request(&mut self, op: &str, params: Value) -> Response {
            self.next_id += 1;
            let id = self.next_id;
            let req = Request {
                op: op.into(),
                session_id: None,
                params,
            };
            self.send(frame_json(crate::mgp::kind::REQUEST, id, &req).unwrap())
                .await;
            loop {
                let f = self.recv().await;
                if f.kind == crate::mgp::kind::RESPONSE && f.id == id {
                    return serde_json::from_slice(&f.payload).unwrap();
                }
                if f.kind == crate::mgp::kind::EVENT {
                    if let Ok(ev) = serde_json::from_slice::<crate::mgp::Event>(&f.payload) {
                        self.events.push(ev);
                    }
                }
                // Drain other events (presence etc.) while waiting.
            }
        }
    }

    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-e2e-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        git2::Repository::init(&dir).unwrap();
        std::fs::write(dir.join("README.md"), b"hello\n").unwrap();
        dir
    }

    #[tokio::test]
    async fn hello_session_status_editor_and_resume() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-e2e-data-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let repo_dir = temp_repo("repo");

        // Driver connection over a duplex pair (local mode).
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (srv_rd, srv_wr) = tokio::io::split(server_io);
        let (tx, mut rx) = mpsc::channel::<Frame>(256);
        let (ctx, crx) = mpsc::channel::<Frame>(256);
        let d2 = daemon.clone();
        let server = tokio::spawn(async move {
            let mut rd = srv_rd;
            let mut wr = srv_wr;
            let writer = tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    let bytes = crate::mgp::encode_frame(&frame).unwrap();
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                let mut dec = FrameDecoder::new();
                let mut buf = [0u8; 16384];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n]);
                            loop {
                                match dec.next_frame() {
                                    Ok(Some(f)) => {
                                        if ctx.send(f).await.is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => return,
                                }
                            }
                        }
                    }
                }
            });
            handle_connection(d2, crx, tx, "local", None).await;
            reader.abort();
            writer.abort();
        });

        let mut client = TestClient {
            io: client_io,
            dec: FrameDecoder::new(),
            next_id: 0,
            events: Vec::new(),
        };
        let ack = client.hello("driver-1", "local").await;
        assert_eq!(ack.host_id, daemon.identity.host_id());
        assert!(ack.capabilities.contains(&"sessions.v1".to_string()));

        // session.open → snapshot + repo opened daemon-side.
        let resp = client
            .request("session.open", json!({"path": repo_dir.to_string_lossy()}))
            .await;
        assert!(resp.ok, "session.open failed: {:?}", resp.error);
        let result = resp.result.unwrap();
        let session_id = result["sessionId"].as_str().unwrap().to_string();
        let repo_id = result["repoInfo"]["repo_id"]
            .as_str()
            .unwrap_or(result["repoInfo"]["repoId"].as_str().unwrap_or(""))
            .to_string();
        assert!(!repo_id.is_empty(), "repoInfo: {}", result["repoInfo"]);

        // repo_status through the daemon engine dispatch.
        let resp = client
            .request("repo_status", json!({"repo_id": repo_id}))
            .await;
        assert!(resp.ok, "repo_status failed: {:?}", resp.error);

        // Per-file Follow: presence.set carries the focused file
        // through to the broadcast (asserted in the resume replay below).
        let resp = client
            .request(
                "presence.set",
                json!({
                    "sessionId": session_id,
                    "focusedPath": repo_dir.to_string_lossy(),
                    "focusedFile": "README.md",
                }),
            )
            .await;
        assert!(resp.ok, "presence.set failed: {:?}", resp.error);

        // Editor lock (driver) + held-lock refusal semantics are unit-tested
        // in sessions; here we verify the wire op grants and reports.
        let resp = client
            .request(
                "editor.acquireLock",
                json!({
                    "sessionId": session_id, "path": "README.md"
                }),
            )
            .await;
        assert!(resp.ok, "editor.acquireLock failed: {:?}", resp.error);
        let buf = resp.result.unwrap();
        assert_eq!(buf["path"], "README.md");
        assert_eq!(buf["lock_holder"], "driver-1");

        // Detach + resume: events replay from the log.
        let resp = client
            .request("session.detach", json!({"sessionId": session_id}))
            .await;
        assert!(resp.ok);
        let resp = client
            .request(
                "session.resume",
                json!({"sessionId": session_id, "afterSeq": 0}),
            )
            .await;
        assert!(resp.ok, "resume failed: {:?}", resp.error);
        let events = resp.result.unwrap()["events"].as_array().unwrap().clone();
        assert!(!events.is_empty(), "expected replayable events");
        assert!(events.iter().any(|e| e["kind"] == "presence.changed"));
        assert!(
            events.iter().any(|e| e["kind"] == "presence.changed"
                && e["data"]["focusedFile"] == "README.md"),
            "focusedFile passthrough missing from replay: {events:?}"
        );

        // Unauthenticated op refusal is covered by pairing-mode hello:
        // (second connection, pairing mode, repo_status must be refused).
        let (client2_io, server2_io) = tokio::io::duplex(64 * 1024);
        let (srv2_rd, srv2_wr) = tokio::io::split(server2_io);
        let (tx2, mut rx2) = mpsc::channel::<Frame>(64);
        let (ctx2, crx2) = mpsc::channel::<Frame>(64);
        let d3 = daemon.clone();
        let server2 = tokio::spawn(async move {
            let mut rd = srv2_rd;
            let mut wr = srv2_wr;
            let writer = tokio::spawn(async move {
                while let Some(frame) = rx2.recv().await {
                    let bytes = crate::mgp::encode_frame(&frame).unwrap();
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                let mut dec = FrameDecoder::new();
                let mut buf = [0u8; 16384];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n]);
                            loop {
                                match dec.next_frame() {
                                    Ok(Some(f)) => {
                                        if ctx2.send(f).await.is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => return,
                                }
                            }
                        }
                    }
                }
            });
            handle_connection(d3, crx2, tx2, "tcp", None).await;
            reader.abort();
            writer.abort();
        });
        let mut client2 = TestClient {
            io: client2_io,
            dec: FrameDecoder::new(),
            next_id: 0,
            events: Vec::new(),
        };
        let _ack2 = client2.hello("stranger", "pairing").await;
        let resp = client2
            .request("repo_status", json!({"repo_id": "x"}))
            .await;
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, "unauthenticated");

        client.io.shutdown().await.ok();
        client2.io.shutdown().await.ok();
        server.abort();
        server2.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }
    // Holding the env lock across awaits is the point (see
    // `HOST_ENV_TEST_LOCK`); contenders are other test threads.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn tcp_ws_pairing_then_paired_session() {
        let _env_guard = crate::host::HOST_ENV_TEST_LOCK.lock();
        use crate::host::client::{connect_tcp_ws_pinned, ClientIdentity};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let base = std::env::temp_dir().join(format!(
            "mygitui-tcp-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::env::set_var("MYGITUI_HOST_DATA", base.join("host"));
        std::env::set_var("MYGITUI_CLIENT_DATA", base.join("client"));
        let config = DaemonConfig {
            data_dir: base.join("host"),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        // Free port for the WSS listener.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let d = daemon.clone();
        tokio::spawn(async move {
            let _ = serve_tcp_ws(d, port).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let identity = ClientIdentity::load_or_create().unwrap();
        let stub = |fp: String| crate::host::client::PairedHost {
            host_id: String::new(),
            display_name: "tcp-host".into(),
            fingerprint: fp,
            endpoints: vec![],
            host_pubkey_b64: String::new(),
            tls_spki_pin: None,
            paired_at: crate::mgp::utc_now_iso(),
            relay_url: None,
        };

        // 1) Pairing-mode first contact: capture fingerprint + TLS pin.
        let (conn, pin) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            connect_tcp_ws_pinned(
                &identity,
                stub(String::new()),
                "127.0.0.1",
                port,
                None,
                "pairing",
            ),
        )
        .await
        .expect("pairing connect timeout")
        .expect("pairing connect");
        assert_eq!(conn.hello_ack.fingerprint, daemon.identity.fingerprint());
        assert!(pin.is_some(), "tls pin captured");
        let started = conn
            .request(
                "pair.begin",
                None,
                json!({
                    "clientId": identity.client_id,
                    "clientName": "tcp-e2e",
                    "pubkeyEd25519": identity.public_key_b64(),
                    "transport": "tcp",
                }),
            )
            .await
            .unwrap();
        assert_eq!(started["started"], true);
        let (name, code) = daemon
            .pairing
            .pending_display()
            .expect("code displayed host-side");
        assert_eq!(name, "tcp-e2e");
        assert_eq!(code.len(), 6);

        // 2) Confirm on a fresh pairing-mode connection (pin enforced now).
        let (conn2, _pin2) = connect_tcp_ws_pinned(
            &identity,
            stub(conn.hello_ack.fingerprint.clone()),
            "127.0.0.1",
            port,
            pin.clone(),
            "pairing",
        )
        .await
        .expect("confirm connect");
        let confirmed = conn2
            .request("pair.confirm", None, json!({"code": code}))
            .await
            .unwrap();
        assert_eq!(confirmed["paired"], true);
        assert!(daemon.pairing.is_paired(&identity.client_id));

        // 3) Paired-mode connection with the pin: challenge-response.
        let (conn3, _pin3) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            connect_tcp_ws_pinned(
                &identity,
                stub(conn.hello_ack.fingerprint.clone()),
                "127.0.0.1",
                port,
                pin.clone(),
                "paired",
            ),
        )
        .await
        .expect("paired connect timeout")
        .expect("paired connect (challenge-response)");
        let info = conn3.request("host.info", None, json!({})).await.unwrap();
        assert_eq!(info["hostId"], daemon.identity.host_id());

        // 3b) Sessionless host.resources (ADR 0010): sampled reply with
        // pressure levels, advertised as a Hello capability.
        assert!(
            conn3
                .hello_ack
                .capabilities
                .iter()
                .any(|c| c == "host.resources.v1"),
            "host.resources.v1 capability advertised"
        );
        let resources = conn3
            .request("host.resources", None, json!({"path": "/"}))
            .await
            .unwrap();
        assert!(
            resources["sampledAtMs"].as_u64().unwrap_or(0) > 0,
            "sampledAtMs present: {resources}"
        );
        assert!(resources["pressure"]["cpu"].is_string(), "{resources}");
        assert!(resources["os"].is_string(), "{resources}");

        // 3c) Production connect path (`connect_host` → `connect_tcp_ws`):
        // regression for the auth_mode mix-up that made every direct-TCP
        // paired session fail the Hello handshake (the pinned-helper
        // steps above bypass `connect_tcp_ws`).
        let prod_host = crate::host::client::PairedHost {
            host_id: daemon.identity.host_id(),
            display_name: "tcp-host".into(),
            fingerprint: conn.hello_ack.fingerprint.clone(),
            endpoints: vec![crate::host::client::Endpoint {
                transport: crate::host::client::TransportKind::Tcp,
                address: Some("127.0.0.1".into()),
                port: Some(port),
                socket_path: None,
                ssh_host: None,
                ssh_user: None,
                broker_path: None,
                ssh_alias: None,
            }],
            host_pubkey_b64: String::new(),
            tls_spki_pin: pin.clone(),
            paired_at: crate::mgp::utc_now_iso(),
            relay_url: None,
        };
        let conn4 = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::host::client::connect_host(&identity, &prod_host),
        )
        .await
        .expect("production connect timeout")
        .expect("production connect_host (direct TCP paired session)");
        let info4 = conn4.request("host.info", None, json!({})).await.unwrap();
        assert_eq!(info4["hostId"], daemon.identity.host_id());

        // 3d) Access-grant ladder (ADR 0015): the freshly paired Client
        // holds the default Viewer grant — terminal execution and
        // arbitrary-Host-path ops are refused Host-side, even though
        // the connection is fully authenticated.
        let denied = conn4
            .request("pty_create", None, json!({}))
            .await
            .unwrap_err();
        assert!(denied.contains("forbidden_access"), "pty_create: {denied}");
        let denied = conn4
            .request("host.machineListDir", None, json!({"path": "/"}))
            .await
            .unwrap_err();
        assert!(
            denied.contains("forbidden_access"),
            "machineListDir: {denied}"
        );
        // Raising the grant to Developer (owner approval) still does
        // not unlock Full-only operations.
        assert!(daemon.pairing.set_grant(
            &identity.client_id,
            AccessGrant::new(AccessLevel::Developer)
        ));
        let denied = conn4
            .request("pty_create", None, json!({}))
            .await
            .unwrap_err();
        assert!(
            denied.contains("forbidden_access"),
            "developer pty_create: {denied}"
        );
        // Mutating machine ops stay Full-only under Developer, and a
        // Full grant must pass the Observer-only pre-check when the
        // Client holds only an Observer repo Session (the relay lane
        // dials sessionless; device-verified SAF share-import finish
        // was refused `forbidden_role` before the exemption).
        let denied = conn4
            .request(
                "host.machineCommitWrite",
                None,
                json!({"tempPath": "/tmp/nope", "destPath": "/tmp/nope2", "expectedMtimeMs": 0}),
            )
            .await
            .unwrap_err();
        assert!(
            denied.contains("forbidden_access"),
            "developer machineCommitWrite: {denied}"
        );
        assert!(daemon
            .pairing
            .set_grant(&identity.client_id, AccessGrant::new(AccessLevel::Full)));
        let relay_repo = temp_repo("relayfinish");
        let opened = conn4
            .request(
                "session.open",
                None,
                json!({"path": relay_repo.to_string_lossy(), "rolePreference": "observer"}),
            )
            .await
            .unwrap();
        let opened_sid = opened["sessionId"].as_str().unwrap();
        assert_eq!(
            daemon.sessions.role_of(opened_sid, &identity.client_id),
            Some(Role::Observer)
        );
        let tmp = relay_repo.join(".relay-tmp");
        std::fs::write(&tmp, b"data").unwrap();
        let landed = relay_repo.join("landed.txt");
        let resp = conn4
            .request(
                "host.machineCommitWrite",
                None,
                json!({
                    "tempPath": tmp.to_string_lossy(),
                    "destPath": landed.to_string_lossy(),
                    // 0 = create-new guard (dest must not exist), as
                    // the relay lane sends for fresh destinations.
                    "expectedMtimeMs": 0,
                }),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&landed).unwrap(), b"data");
        let _ = resp;
        // Live revocation: revoke-all cuts the already-authenticated
        // connection on its next frame.
        assert_eq!(daemon.pairing.revoke_all_remote(), 1);
        let revoked = conn4.request("host.info", None, json!({})).await;
        assert!(
            revoked.is_err(),
            "revoked connection must not serve further ops: {revoked:?}"
        );

        // 4) Static bundle route answers (404 JSON until a bundle is
        // installed on the Host — spec 05.5 — but the TLS HTTP surface
        // must respond correctly, never hang).
        let (config_tls, _cap) = crate::host::client::pinned_client_config(None);
        let connector = tokio_rustls::TlsConnector::from(config_tls);
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut tls = connector
            .connect("localhost".try_into().unwrap(), tcp)
            .await
            .unwrap();
        tls.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), tls.read(&mut buf)).await
            {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => resp.push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
        assert!(
            resp.starts_with("HTTP/1.1 200") && resp.contains("mygitui"),
            "embedded bundle route: {resp:.120}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
    /// Security gates (spec review): a Broker-labelled connection cannot
    /// use Hello mode `local` (auto-pair bypass), and RESUME from an
    /// unauthenticated connection is refused instead of replaying the
    /// event log.
    #[tokio::test]
    async fn broker_local_hello_and_unauthenticated_resume_refused() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-sec-data-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();

        // 1) Broker transport + Hello mode=local → refused, never paired.
        let (client_tx, server_rx) = mpsc::channel::<Frame>(16);
        let (server_tx, mut client_rx) = mpsc::channel::<Frame>(16);
        let server = tokio::spawn(handle_connection(
            daemon.clone(),
            server_rx,
            server_tx,
            "broker",
            None,
        ));
        let hello = json!({
            "protocol": {"major": 1, "minor": 0},
            "client_id": "broker-attacker",
            "client_name": "attacker",
            "auth_mode": "local",
            "signature": null,
            "pubkey_ed25519": crate::host::identity::b64(&[7u8; 32]),
        });
        client_tx
            .send(crate::mgp::frame_json(crate::mgp::kind::HELLO, 0, &hello).unwrap())
            .await
            .unwrap();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), client_rx.recv())
            .await
            .expect("hello response")
            .expect("response frame");
        let body: Value = serde_json::from_slice(&resp.payload).unwrap();
        assert_eq!(body["error"]["code"], "unauthenticated");
        assert!(
            !daemon.pairing.is_paired("broker-attacker"),
            "broker local hello must not auto-pair"
        );
        let _ = server.await;
        drop(client_tx);

        // 2) RESUME without an authenticated Hello → refused, no replay.
        let (client_tx, server_rx) = mpsc::channel::<Frame>(16);
        let (server_tx, mut client_rx) = mpsc::channel::<Frame>(16);
        let server = tokio::spawn(handle_connection(
            daemon.clone(),
            server_rx,
            server_tx,
            "tcp",
            None,
        ));
        let resume = json!({"session_id": "whatever", "after_seq": 0});
        client_tx
            .send(crate::mgp::frame_json(crate::mgp::kind::RESUME, 9, &resume).unwrap())
            .await
            .unwrap();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), client_rx.recv())
            .await
            .expect("resume response")
            .expect("response frame");
        let body: Value = serde_json::from_slice(&resp.payload).unwrap();
        assert_eq!(body["error"]["code"], "unauthenticated");
        drop(client_tx);
        let _ = server.await;

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// `log.pages` StreamOpen walk: pages arrive as STREAM_DATA
    /// frames (`{"page": LogPage}`) and the stream closes `eof` after
    /// the final `next_cursor: null` page — the framing the browser
    /// transport's `openStream` consumes.
    #[tokio::test]
    async fn log_pages_stream_e2e() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-e2e-logstream-data-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let repo_dir = temp_repo("logstream");
        {
            let repo = git2::Repository::open(&repo_dir).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "E2E").unwrap();
            cfg.set_str("user.email", "e2e@example.com").unwrap();
        }
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (srv_rd, srv_wr) = tokio::io::split(server_io);
        let (tx, rx) = mpsc::channel::<Frame>(256);
        let (ctx, crx) = mpsc::channel::<Frame>(256);
        let d2 = daemon.clone();
        let server = tokio::spawn(async move {
            let mut rd = srv_rd;
            let mut wr = srv_wr;
            let writer = tokio::spawn(async move {
                let mut rx = rx;
                while let Some(frame) = rx.recv().await {
                    let bytes = crate::mgp::encode_frame(&frame).unwrap();
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                let mut dec = FrameDecoder::new();
                let mut buf = [0u8; 16384];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n]);
                            loop {
                                match dec.next_frame() {
                                    Ok(Some(f)) => {
                                        if ctx.send(f).await.is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => return,
                                }
                            }
                        }
                    }
                }
            });
            handle_connection(d2, crx, tx, "local", None).await;
            reader.abort();
            writer.abort();
        });
        let mut c = TestClient {
            io: client_io,
            dec: FrameDecoder::new(),
            next_id: 0,
            events: Vec::new(),
        };
        let _ack = c.hello("driver-logstream", "local").await;
        let resp = c
            .request("session.open", json!({"path": repo_dir.to_string_lossy()}))
            .await;
        assert!(resp.ok, "session.open: {:?}", resp.error);
        let repo_id = resp.result.unwrap()["repoInfo"]["repo_id"]
            .as_str()
            .unwrap()
            .to_string();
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
            (
                "commit",
                json!({"repo_id": repo_id, "options": {"message": "init", "amend": false, "no_verify": false, "allow_empty": false}}),
            ),
        ] {
            let r = c.request(op, params).await;
            assert!(r.ok, "{op}: {:?}", r.error);
        }

        // Open the log.pages stream and collect frames until close.
        let stream_id = 9001u64;
        c.send(
            frame_json(
                crate::mgp::kind::STREAM_OPEN,
                stream_id,
                &json!({"streamKind": "log.pages", "repo_id": repo_id, "filter": {}}),
            )
            .unwrap(),
        )
        .await;
        let mut pages = Vec::new();
        let close_reason: Option<String> = loop {
            let f = c.recv().await;
            if f.id != stream_id {
                continue; // events / progress noise
            }
            match f.kind {
                k if k == crate::mgp::kind::STREAM_DATA => {
                    let body: Value = serde_json::from_slice(&f.payload).unwrap();
                    pages.push(body["page"].clone());
                }
                k if k == crate::mgp::kind::STREAM_CLOSE => {
                    let body: Value = serde_json::from_slice(&f.payload).unwrap();
                    break body["reason"].as_str().map(str::to_string);
                }
                _ => {}
            }
        };
        assert_eq!(close_reason.as_deref(), Some("eof"));
        assert_eq!(pages.len(), 1, "one-commit repo streams one page");
        assert_eq!(pages[0]["commits"].as_array().unwrap().len(), 1);
        assert!(pages[0]["next_cursor"].is_null());

        drop(c);
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }

    /// An oversized response must never be dropped silently (the
    /// client would hang on that frame id forever): `send_response`
    /// falls back to a small `frame_too_large` error frame.
    #[tokio::test]
    async fn send_response_oversized_falls_back_to_frame_too_large() {
        let (tx, mut rx) = mpsc::channel::<Frame>(4);
        let big = "x".repeat(crate::mgp::MAX_FRAME_BYTES + 1024);
        send_response(&tx, 42, Response::ok(json!({"blob": big}))).await;
        let f = rx.recv().await.expect("fallback frame sent");
        assert_eq!(f.id, 42);
        let resp: Response = serde_json::from_slice(&f.payload).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, "frame_too_large");
    }

    /// mDNS announcement construction (discovery target): the service
    /// must carry the `_mygitui._tcp` type, `mygitui-*` name and
    /// auto-updating addresses — an empty static address set with
    /// addr-auto off announces no A records for clients to dial.
    #[test]
    fn mdns_service_info_carries_identity_and_auto_addresses() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-mdns-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let info = mdns_service_info(&daemon, 19441).unwrap();
        assert!(info.is_addr_auto(), "addresses must auto-update");
        assert!(
            info.get_type().starts_with("_mygitui._tcp"),
            "{}",
            info.get_type()
        );
        assert!(
            info.get_fullname().starts_with("mygitui-")
                && info.get_fullname().ends_with("._tcp.local."),
            "{}",
            info.get_fullname()
        );
        assert!(
            info.get_hostname().ends_with(".local."),
            "{}",
            info.get_hostname()
        );
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// Protocol version-skew drill (Q59): a peer major outside the
    /// accepted window is refused at Hello with `protocol_version`
    /// (and the connection closes); the previous major and any minor
    /// are accepted and answered with the daemon's own version.
    #[tokio::test]
    async fn protocol_version_skew_e2e() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-e2e-skew-data-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();

        async fn connect(
            daemon: Arc<Daemon>,
            major: u32,
            minor: u32,
        ) -> (TestClient, tokio::task::JoinHandle<()>) {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let (srv_rd, srv_wr) = tokio::io::split(server_io);
            let (tx, rx) = mpsc::channel::<Frame>(256);
            let (ctx, crx) = mpsc::channel::<Frame>(256);
            let server = tokio::spawn(async move {
                let mut rd = srv_rd;
                let mut wr = srv_wr;
                let writer = tokio::spawn(async move {
                    let mut rx = rx;
                    while let Some(frame) = rx.recv().await {
                        let bytes = crate::mgp::encode_frame(&frame).unwrap();
                        if wr.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                });
                let reader = tokio::spawn(async move {
                    let mut dec = FrameDecoder::new();
                    let mut buf = [0u8; 16384];
                    loop {
                        match rd.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                dec.feed(&buf[..n]);
                                loop {
                                    match dec.next_frame() {
                                        Ok(Some(f)) => {
                                            if ctx.send(f).await.is_err() {
                                                return;
                                            }
                                        }
                                        Ok(None) => break,
                                        Err(_) => return,
                                    }
                                }
                            }
                        }
                    }
                });
                handle_connection(daemon, crx, tx, "local", None).await;
                // Let the writer drain queued frames (the Hello-refusal
                // response races task teardown otherwise), then stop
                // the reader.
                let _ = writer.await;
                reader.abort();
            });
            let mut c = TestClient {
                io: client_io,
                dec: FrameDecoder::new(),
                next_id: 0,
                events: Vec::new(),
            };
            let hello = Hello {
                protocol: crate::mgp::ProtocolVersion { major, minor },
                client_id: format!("skew-{major}-{minor}"),
                client_name: "skew".into(),
                auth_mode: "local".into(),
                signature: None,
                pubkey_ed25519: Some(crate::host::identity::b64(&[7u8; 32])),
            };
            c.next_id += 1;
            c.send(frame_json(crate::mgp::kind::HELLO, c.next_id, &hello).unwrap())
                .await;
            (c, server)
        }

        // Future major: refused at Hello, connection closed by daemon.
        {
            let (mut c, server) = connect(daemon.clone(), 99, 0).await;
            let f = c.recv().await;
            assert_eq!(f.kind, crate::mgp::kind::RESPONSE);
            let resp: Response = serde_json::from_slice(&f.payload).unwrap();
            assert!(!resp.ok);
            assert_eq!(resp.error.unwrap().code, "protocol_version");
            drop(c);
            let _ = server.await;
        }
        // Previous major + arbitrary minor: accepted (window is
        // `MIN_ACCEPTED_MAJOR..=PROTOCOL_MAJOR`, minor ignored).
        for (major, minor) in [(0u32, 0u32), (1u32, 99u32)] {
            let (mut c, server) = connect(daemon.clone(), major, minor).await;
            let f = c.recv().await;
            assert_eq!(
                f.kind,
                crate::mgp::kind::HELLO,
                "major={major} minor={minor}"
            );
            let ack: HelloAck = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(ack.protocol.major, PROTOCOL_MAJOR);
            assert!(!ack.host_id.is_empty());
            drop(c);
            let _ = server.await;
        }
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn extended_dispatch_ops_e2e() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-e2e2-data-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let repo_dir = temp_repo("repo2");
        {
            let repo = git2::Repository::open(&repo_dir).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "E2E").unwrap();
            cfg.set_str("user.email", "e2e@example.com").unwrap();
        }

        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (srv_rd, srv_wr) = tokio::io::split(server_io);
        let (tx, rx) = mpsc::channel::<Frame>(256);
        let (ctx, crx) = mpsc::channel::<Frame>(256);
        let d2 = daemon.clone();
        let server = tokio::spawn(async move {
            let mut rd = srv_rd;
            let mut wr = srv_wr;
            let writer = tokio::spawn(async move {
                let mut rx = rx;
                while let Some(frame) = rx.recv().await {
                    let bytes = crate::mgp::encode_frame(&frame).unwrap();
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                let mut dec = FrameDecoder::new();
                let mut buf = [0u8; 16384];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n]);
                            loop {
                                match dec.next_frame() {
                                    Ok(Some(f)) => {
                                        if ctx.send(f).await.is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => return,
                                }
                            }
                        }
                    }
                }
            });
            handle_connection(d2, crx, tx, "local", None).await;
            reader.abort();
            writer.abort();
        });

        let mut c = TestClient {
            io: client_io,
            dec: FrameDecoder::new(),
            next_id: 0,
            events: Vec::new(),
        };
        let _ack = c.hello("driver-2", "local").await;
        let resp = c
            .request("session.open", json!({"path": repo_dir.to_string_lossy()}))
            .await;
        assert!(resp.ok, "session.open: {:?}", resp.error);
        let repo_id = resp.result.unwrap()["repoInfo"]["repo_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Workspace + stage + commit through the extended dispatch.
        let r = c
            .request(
                "repo_create_entry",
                json!({"repo_id": repo_id, "path": "a.txt", "kind": "file"}),
            )
            .await;
        assert!(r.ok, "create_entry: {:?}", r.error);
        let r = c
            .request(
                "repo_write_file",
                json!({"repo_id": repo_id, "path": "a.txt", "content_b64": crate::host::identity::b64(b"hello\n"), "expected_mtime_ms": null}),
            )
            .await;
        assert!(r.ok, "write_file: {:?}", r.error);
        let r = c
            .request("stage_all", json!({"repo_id": repo_id, "unstage": false}))
            .await;
        assert!(r.ok, "stage_all: {:?}", r.error);
        let r = c
            .request(
                "commit",
                json!({"repo_id": repo_id, "options": {"message": "init", "amend": false, "no_verify": false, "allow_empty": false}}),
            )
            .await;
        assert!(r.ok, "commit: {:?}", r.error);

        // Log stream as request op.
        let r = c
            .request("repo_log_stream", json!({"repo_id": repo_id, "filter": {}}))
            .await;
        assert!(r.ok, "log_stream: {:?}", r.error);
        let pages = r.result.unwrap()["pages"].as_array().unwrap().clone();
        assert!(!pages.is_empty());
        assert_eq!(pages[0]["commits"].as_array().unwrap().len(), 1);
        // Graph rows are laid out (not empty placeholders).
        assert_eq!(
            pages[0]["rows"].as_array().unwrap().len(),
            pages[0]["commits"].as_array().unwrap().len(),
            "log page rows: {}",
            pages[0]
        );
        // Reads emit NO wrapper op.progress (in-process parity, QA2-#21):
        // `repo_log_stream` is a read, so no started/done pair — and no
        // status-bar chip can ever get stuck on it.
        let progress: Vec<&crate::mgp::Event> = c
            .events
            .iter()
            .filter(|e| e.kind == "op.progress" && e.data["kind"] == "repo_log_stream")
            .collect();
        assert_eq!(
            progress.len(),
            0,
            "reads must not emit wrapper op.progress: {:?}",
            c.events
        );
        // Mutations still emit the started+done pair (the first commit).
        let commit_progress: Vec<&crate::mgp::Event> = c
            .events
            .iter()
            .filter(|e| e.kind == "op.progress" && e.data["kind"] == "commit")
            .collect();
        assert_eq!(
            commit_progress.len(),
            2,
            "commit op.progress pair: {:?}",
            c.events
        );
        let started_id = commit_progress[0].data["op_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            commit_progress[1].data["op_id"].as_str().unwrap(),
            started_id
        );
        assert_eq!(commit_progress[1].data["outcome"], "completed");

        // A failed daemon commit carries the same typed actions as direct IPC.
        let empty = c
            .request(
                "commit",
                json!({"repo_id": repo_id, "options": {
                    "message": "empty", "amend": false, "no_verify": false, "allow_empty": false
                }}),
            )
            .await;
        let error = empty.error.expect("empty commit refused");
        let wire = crate::host::client::format_response_error(&error);
        let envelope: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(envelope["message"], error.message);
        assert_eq!(envelope["recovery"]["kind"], "nothing_to_commit");
        assert_eq!(
            envelope["recovery"]["actions"][0]["action"]["retry_with"]["overrides"]["allow_empty"],
            true
        );

        // Hooks really run on daemon commits (QA2-#20): with a runnable
        // pre-commit hook the engine returns `Unsupported` and the daemon
        // must fall back to the git CLI (signing takes the same path)
        // instead of surfacing "routed to CLI" with no commit created.
        #[cfg(unix)]
        {
            let marker = repo_dir.join("hook-ran.marker");
            let hook_path = repo_dir.join(".git").join("hooks").join("pre-commit");
            std::fs::write(
                &hook_path,
                format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            )
            .unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let r = c
                .request(
                    "repo_write_file",
                    json!({"repo_id": repo_id, "path": "a.txt", "content_b64": crate::host::identity::b64(b"hooked\n"), "expected_mtime_ms": null}),
                )
                .await;
            assert!(r.ok, "write hooked: {:?}", r.error);
            let r = c
                .request("stage_all", json!({"repo_id": repo_id, "unstage": false}))
                .await;
            assert!(r.ok, "stage hooked: {:?}", r.error);
            let r = c
                .request(
                    "commit",
                    json!({"repo_id": repo_id, "options": {"message": "hooked commit", "amend": false, "no_verify": false, "allow_empty": false}}),
                )
                .await;
            assert!(r.ok, "hooked commit via CLI fallback: {:?}", r.error);
            assert!(marker.exists(), "pre-commit hook must have run");
        }

        // Tags + branches.
        let r = c
            .request("tag_create", json!({"repo_id": repo_id, "name": "v1"}))
            .await;
        assert!(r.ok, "tag_create: {:?}", r.error);
        let r = c.request("tag_list", json!({"repo_id": repo_id})).await;
        assert!(r.ok);
        let tags = r.result.unwrap();
        assert!(
            tags.as_array().unwrap().iter().any(|t| t["name"] == "v1"),
            "{tags}"
        );

        let r = c
            .request(
                "branch_create",
                json!({"repo_id": repo_id, "name": "feature", "checkout": false}),
            )
            .await;
        assert!(r.ok, "branch_create: {:?}", r.error);
        let r = c.request("branches", json!({"repo_id": repo_id})).await;
        assert!(r.ok);
        let branches = r.result.unwrap();
        assert!(
            branches
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["name"] == "feature"),
            "{branches}"
        );

        // gitignore lane.
        let r = c
            .request(
                "gitignore_add",
                json!({"repo_id": repo_id, "pattern": "*.log"}),
            )
            .await;
        assert!(r.ok, "gitignore_add: {:?}", r.error);
        assert!(std::fs::read_to_string(repo_dir.join(".gitignore"))
            .unwrap()
            .contains("*.log"));

        // Stash round-trip.
        let r = c
            .request(
                "repo_write_file",
                json!({"repo_id": repo_id, "path": "a.txt", "content_b64": crate::host::identity::b64(b"changed\n"), "expected_mtime_ms": null}),
            )
            .await;
        assert!(r.ok, "write2: {:?}", r.error);
        let r = c
            .request(
                "stash_push",
                json!({"repo_id": repo_id, "message": "wip", "keep_index": false, "include_untracked": false}),
            )
            .await;
        assert!(r.ok, "stash_push: {:?}", r.error);
        let r = c.request("stash_list", json!({"repo_id": repo_id})).await;
        assert!(r.ok);
        assert!(!r.result.unwrap().as_array().unwrap().is_empty());
        let r = c
            .request(
                "stash_apply",
                json!({"repo_id": repo_id, "index": 0, "pop": true}),
            )
            .await;
        assert!(r.ok, "stash_apply: {:?}", r.error);

        // Diagnostics + forge probe serve daemon-side.
        let r = c.request("diagnostics_bundle", json!({})).await;
        assert!(r.ok, "diagnostics: {:?}", r.error);
        let diag = r.result.unwrap();
        assert_eq!(diag["repos"].as_array().unwrap().len(), 1);
        let r = c.request("forge_status", json!({"repo_id": repo_id})).await;
        assert!(r.ok, "forge_status: {:?}", r.error);

        // Client-local ops are labelled, never silently proxied.
        let r = c.request("clipboard_read_files", json!({})).await;
        assert!(!r.ok);
        let err = r.error.unwrap();
        assert_eq!(err.code, "capability_missing");
        assert_eq!(err.detail.unwrap()["class"], "client-local");

        client_shutdown(&mut c).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }

    async fn client_shutdown(c: &mut TestClient) {
        use tokio::io::AsyncWriteExt as _;
        let _ = c.io.shutdown().await;
    }
    #[tokio::test]
    async fn op_cancel_token_preempts_log_and_clone() {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-cancel-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let repo_dir = temp_repo("cancelrepo");
        let info = daemon.repos.open_unwatched(&repo_dir).unwrap();

        // Log stream with a pre-set cancel token returns no pages.
        let (_op_id, token) = daemon.register_op();
        token.store(true, std::sync::atomic::Ordering::Relaxed);
        let resp = log_stream_op(
            &daemon,
            &json!({"repo_id": info.repo_id.0}),
            "repo_log_stream",
            token.clone(),
        );
        assert!(
            resp.ok,
            "cancelled log stream should still answer: {:?}",
            resp.error
        );
        // Raw-result responses carry pre-serialized JSON; round-trip
        // through serde to read the pages (wire peers always parse).
        let wire = serde_json::to_value(&resp).unwrap();
        let pages = wire["result"]["pages"].as_array().unwrap().clone();
        assert!(
            pages.is_empty(),
            "cancelled walk yields no pages: {pages:?}"
        );

        // Clone with a pre-set token is killed promptly with `cancelled`.
        let dest = data_dir.join("clone-dest");
        std::fs::create_dir_all(&dest).unwrap();
        let resp = clone_op(
            &daemon,
            &json!({"url": repo_dir.to_string_lossy(), "destination": dest.to_string_lossy(), "run_id": "clone-cancel-test"}),
            false,
            token.clone(),
        );
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert!(
            err.message.contains("cancelled"),
            "clone cancel message: {}",
            err.message
        );

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }
    #[tokio::test]
    async fn ai_job_run_blocking_reports_serve_failure_without_provider() {
        // Daemon-hosted AI job execution mechanics: serve start is attempted
        // Host-side; without a configured opencode binary/provider the job
        // fails with an actionable error instead of hanging or panicking.
        // (In environments WITH opencode + provider auth this same path
        // returns the assistant text; see run_ai_job_blocking.)
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-aijob-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let repo_dir = temp_repo("aijob");
        let token = std::sync::atomic::AtomicBool::new(false);
        let result = tokio::task::spawn_blocking({
            let daemon = daemon.clone();
            let repo_dir = repo_dir.clone();
            move || run_ai_job_blocking(&daemon, "test", "Reply with: OK", &repo_dir, &token)
        })
        .await
        .expect("job task");
        match result {
            Ok(answer) => {
                assert!(!answer.is_empty(), "provider answered");
            }
            Err(e) => {
                assert!(
                    e.contains("opencode"),
                    "failure should name opencode serve/provider: {e}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }

    #[tokio::test]
    async fn host_clone_checkout_clones_adopts_and_relays() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-e2e-clone-data-{}-{}",
            std::process::id(),
            stamp
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();

        // Source repo (unborn HEAD is fine for a local-path clone) with
        // a normalizing origin so identity/adoption can be verified.
        let source = temp_repo("clone-src");
        {
            let repo = git2::Repository::open(&source).unwrap();
            repo.remote("origin", "git@github.com:acme/jellyplay.git")
                .unwrap();
        }
        let dest = data_dir.join("cloned/jellyplay");
        let key = "github.com/acme/jellyplay";

        // Duplex server wiring (same shape as the other e2e tests).
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (srv_rd, srv_wr) = tokio::io::split(server_io);
        let (tx, mut rx) = mpsc::channel::<Frame>(256);
        let (ctx, crx) = mpsc::channel::<Frame>(256);
        let d2 = daemon.clone();
        tokio::spawn(async move {
            let mut rd = srv_rd;
            let mut wr = srv_wr;
            let writer = tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    let bytes = crate::mgp::encode_frame(&frame).unwrap();
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                let mut dec = FrameDecoder::new();
                let mut buf = [0u8; 16384];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n]);
                            loop {
                                match dec.next_frame() {
                                    Ok(Some(f)) => {
                                        if ctx.send(f).await.is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => return,
                                }
                            }
                        }
                    }
                }
            });
            handle_connection(d2, crx, tx, "local", None).await;
            reader.abort();
            writer.abort();
        });

        let mut client = TestClient {
            io: client_io,
            dec: FrameDecoder::new(),
            next_id: 0,
            events: Vec::new(),
        };
        client.hello("cloner-1", "local").await;

        // Clone + relay: fresh destination (parents created), checkout
        // registered with identity, .env written from the relay.
        let resp = client
            .request(
                "host.cloneCheckout",
                json!({
                    "url": source.to_string_lossy(),
                    "destination": dest.to_string_lossy(),
                    "repositoryKey": key,
                    "runId": "clone-test-1",
                    "files": [{"path": ".env", "contentB64": b64(b"SECRET=1\n")}]
                }),
            )
            .await;
        assert!(resp.ok, "cloneCheckout failed: {:?}", resp.error);
        let result = resp.result.clone().unwrap();
        assert_eq!(result["adopted"], json!(false));
        assert_eq!(result["relayed"], json!([".env"]));
        assert_eq!(std::fs::read(dest.join(".env")).unwrap(), b"SECRET=1\n");

        // The new Checkout is enumerable host-side right away.
        let resp = client.request("host.listCheckouts", json!({})).await;
        assert!(resp.ok, "listCheckouts failed: {:?}", resp.error);
        let checkouts = resp.result.unwrap()["checkouts"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            checkouts.iter().any(|c| c["path"] == result["path"]),
            "cloned checkout missing from listCheckouts: {checkouts:?}"
        );

        // Point the clone's origin at the canonical remote (a real
        // clone-on-target uses the https/ssh URL directly; this local
        // clone's origin is the source path, which never normalizes).
        // The adopt call below then simulates a hand-cloned checkout.
        {
            let repo = git2::Repository::open(&dest).unwrap();
            repo.remote_set_url("origin", "git@github.com:acme/jellyplay.git")
                .unwrap();
        }

        // Second call at the same destination adopts instead of failing.
        let resp = client
            .request(
                "host.cloneCheckout",
                json!({
                    "url": source.to_string_lossy(),
                    "destination": dest.to_string_lossy(),
                    "repositoryKey": key,
                    "runId": "clone-test-2"
                }),
            )
            .await;
        assert!(resp.ok, "adopt failed: {:?}", resp.error);
        assert_eq!(resp.result.unwrap()["adopted"], json!(true));

        // An unrelated non-empty directory is refused.
        let other = data_dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("notes.txt"), b"x").unwrap();
        let resp = client
            .request(
                "host.cloneCheckout",
                json!({
                    "url": source.to_string_lossy(),
                    "destination": other.to_string_lossy(),
                    "repositoryKey": key,
                    "runId": "clone-test-3"
                }),
            )
            .await;
        assert!(!resp.ok, "unrelated destination must be refused");
        let message = resp.error.unwrap().message;
        assert!(message.contains("already exists"), "{message}");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&source);
    }

    /// ADR 0020 on the Host lane: stat and blob-info name the content
    /// kind, every read answers the base64 envelope, a file past the
    /// one-shot limit is a labelled `too_large` that the range op then
    /// pages through, and the workdir symlink guard holds here too.
    #[tokio::test]
    async fn repo_file_kind_ops_over_mgp() {
        let base = std::env::temp_dir().join(format!(
            "mygitui-filekind-e2e-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let repo_dir = base.join("repo");
        let data_dir = base.join("data");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let data: Vec<u8> = (0u8..=99).collect();
        {
            let repo = git2::Repository::init(&repo_dir).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "E2E").unwrap();
            cfg.set_str("user.email", "e2e@example.com").unwrap();
            std::fs::write(repo_dir.join("notes.md"), b"# hi").unwrap();
            std::fs::write(
                repo_dir.join("logo.png"),
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
            )
            .unwrap();
            std::fs::write(repo_dir.join("data.bin"), &data).unwrap();
            let mut index = repo.index().unwrap();
            for path in ["notes.md", "logo.png", "data.bin"] {
                index.add_path(std::path::Path::new(path)).unwrap();
            }
            index.write().unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let sig = repo.signature().unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        // Uncommitted worktree files: a draft, and a file past the limit.
        std::fs::write(repo_dir.join("draft.txt"), b"draft").unwrap();
        let big: Vec<u8> = (0..REPO_READ_ONESHOT_MAX as usize + 1000)
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(repo_dir.join("big.bin"), &big).unwrap();
        #[cfg(unix)]
        {
            std::fs::write(base.join("outside.txt"), b"secret").unwrap();
            std::os::unix::fs::symlink("../outside.txt", repo_dir.join("escape")).unwrap();
        }

        let daemon = Daemon::new(&DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        })
        .unwrap();
        let mut client = connect_client(&daemon, "filekind-1", "local").await;

        let resp = client.request("host.info", json!({})).await;
        let caps = resp.result.unwrap()["capabilities"].clone();
        assert!(
            caps.as_array()
                .unwrap()
                .iter()
                .any(|c| c == "files.kinds.v1"),
            "files.kinds.v1 not advertised: {caps}"
        );

        let resp = client
            .request("session.open", json!({"path": repo_dir.to_string_lossy()}))
            .await;
        assert!(resp.ok, "session.open failed: {:?}", resp.error);
        let repo_id = resp.result.unwrap()["repoInfo"]["repo_id"]
            .as_str()
            .unwrap()
            .to_string();
        /// `request` with the session's repo attached to the params.
        async fn ask(
            client: &mut TestClient,
            repo_id: &str,
            op: &str,
            mut params: Value,
        ) -> Response {
            params["repo_id"] = json!(repo_id);
            client.request(op, params).await
        }
        let unb64 = |body: &Value| {
            crate::host::identity::unb64(body["contentB64"].as_str().unwrap()).unwrap()
        };

        // Stat names the kind from content, on the worktree file.
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_stat_file",
            json!({"path": "draft.txt"}),
        )
        .await;
        assert!(resp.ok, "repo_stat_file failed: {:?}", resp.error);
        let meta = resp.result.unwrap();
        assert_eq!(meta["kind"], json!("text"));
        assert_eq!(meta["mime"], json!("text/plain"));

        // Blob info on both a worktree and a stored side.
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_blob_info",
            json!({"side": "worktree", "path": "draft.txt"}),
        )
        .await;
        assert!(resp.ok, "repo_blob_info failed: {:?}", resp.error);
        assert_eq!(
            resp.result.unwrap(),
            json!({"size": 5, "kind": "text", "mime": "text/plain", "link_target": null})
        );
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_blob_info",
            json!({"side": "head", "path": "logo.png"}),
        )
        .await;
        assert!(resp.ok, "repo_blob_info failed: {:?}", resp.error);
        let info = resp.result.unwrap();
        assert_eq!(
            (info["kind"].clone(), info["mime"].clone()),
            (json!("image"), json!("image/png"))
        );

        // One-shot reads answer the base64 envelope on every side.
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_read_file",
            json!({"path": "notes.md"}),
        )
        .await;
        assert!(resp.ok, "repo_read_file failed: {:?}", resp.error);
        assert_eq!(unb64(&resp.result.unwrap()), b"# hi");
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_blob",
            json!({"side": "head", "path": "data.bin"}),
        )
        .await;
        assert!(resp.ok, "repo_blob failed: {:?}", resp.error);
        let body = resp.result.unwrap();
        assert!(body.get("contentB64").is_some(), "blob envelope: {body}");
        assert_eq!(unb64(&body), data);

        // A range names the total size beside its slice.
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_read_range",
            json!({"side": "head", "path": "data.bin", "offset": 10, "length": 5}),
        )
        .await;
        assert!(resp.ok, "repo_read_range failed: {:?}", resp.error);
        let body = resp.result.unwrap();
        assert_eq!(body["size"], json!(100));
        assert_eq!(unb64(&body), data[10..15]);

        // Past the one-shot limit: labelled, then paged in chunks.
        let resp = ask(
            &mut client,
            &repo_id,
            "repo_read_file",
            json!({"path": "big.bin"}),
        )
        .await;
        assert!(!resp.ok, "an oversized one-shot must be refused");
        assert_eq!(resp.error.unwrap().code, "too_large");
        let mut assembled = Vec::new();
        let mut offset = 0u64;
        loop {
            let resp = ask(
                &mut client,
                &repo_id,
                "repo_read_range",
                json!({"side": "worktree", "path": "big.bin", "offset": offset, "length": 1 << 22}),
            )
            .await;
            assert!(resp.ok, "chunk at {offset} failed: {:?}", resp.error);
            let body = resp.result.unwrap();
            assert_eq!(body["size"], json!(big.len()));
            let chunk = unb64(&body);
            if chunk.is_empty() {
                break;
            }
            assembled.extend_from_slice(&chunk);
            offset += chunk.len() as u64;
        }
        assert_eq!(assembled, big);

        // The workdir symlink guard holds on the daemon lane.
        #[cfg(unix)]
        for op in ["repo_read_file", "repo_read_range"] {
            let mut params = json!({"path": "escape", "offset": 0, "length": 16});
            if op == "repo_read_range" {
                params["side"] = json!("worktree");
            }
            let resp = ask(&mut client, &repo_id, op, params).await;
            assert!(!resp.ok, "{op} must refuse a link that escapes the workdir");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Spawn one in-process daemon connection and complete Hello;
    /// returns the ready TestClient (shared plumbing for the relay
    /// round-trip below).
    async fn connect_client(daemon: &Arc<Daemon>, client_id: &str, auth_mode: &str) -> TestClient {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (srv_rd, srv_wr) = tokio::io::split(server_io);
        let (tx, mut rx) = mpsc::channel::<Frame>(256);
        let (ctx, crx) = mpsc::channel::<Frame>(256);
        let d2 = daemon.clone();
        tokio::spawn(async move {
            let mut rd = srv_rd;
            let mut wr = srv_wr;
            let writer = tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    let bytes = crate::mgp::encode_frame(&frame).unwrap();
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                let mut dec = FrameDecoder::new();
                let mut buf = [0u8; 16384];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            dec.feed(&buf[..n]);
                            loop {
                                match dec.next_frame() {
                                    Ok(Some(f)) => {
                                        if ctx.send(f).await.is_err() {
                                            return;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => return,
                                }
                            }
                        }
                    }
                }
            });
            handle_connection(d2, crx, tx, "local", None).await;
            reader.abort();
            writer.abort();
        });
        let mut client = TestClient {
            io: client_io,
            dec: FrameDecoder::new(),
            next_id: 0,
            events: Vec::new(),
        };
        let _ack = client.hello(client_id, auth_mode).await;
        client
    }

    #[tokio::test]
    async fn file_relay_ops_roundtrip_over_mgp() {
        let base = std::env::temp_dir().join(format!(
            "mygitui-relay-e2e-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let data_dir = base.join("data");
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::write(tree.join("a.bin"), vec![0xABu8; 70_000]).unwrap();
        std::fs::write(tree.join("sub/b.txt"), b"beta").unwrap();
        std::fs::write(tree.join(".git/config"), b"x").unwrap();

        let daemon = Daemon::new(&DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        })
        .unwrap();
        let mut client = connect_client(&daemon, "relay-1", "local").await;

        // Capability advertised for the Client-side relay gate.
        let resp = client.request("host.info", json!({})).await;
        assert!(resp.ok, "host.info failed: {:?}", resp.error);
        let caps = resp.result.unwrap()["capabilities"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            caps.iter().any(|c| c == "host.fileRelay.v1"),
            "host.fileRelay.v1 not advertised: {caps:?}"
        );

        // Sessionless scan: tree entry first, .git skipped.
        let resp = client
            .request(
                "host.scanPaths",
                json!({"paths": [tree.to_string_lossy()], "skipGit": true}),
            )
            .await;
        assert!(resp.ok, "scanPaths failed: {:?}", resp.error);
        let entries = resp.result.unwrap()["entries"].as_array().unwrap().clone();
        let paths: Vec<String> = entries
            .iter()
            .map(|e| e["path"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(paths[0], tree.to_string_lossy());
        assert!(paths.iter().any(|p| p.ends_with("a.bin")), "{paths:?}");
        assert!(
            paths
                .iter()
                .any(|p| p.replace('\\', "/").ends_with("sub/b.txt")),
            "{paths:?}"
        );
        assert!(paths.iter().all(|p| !p.contains(".git")), "{paths:?}");

        // Chunked write at offsets, then chunked read-back.
        let dest = base.join("out.bin");
        let dest_s = dest.to_string_lossy().into_owned();
        let resp = client
            .request(
                "host.writeFileChunk",
                json!({"path": dest_s, "offset": 0, "contentB64": super::super::identity::b64(b"hello "), "createParents": true, "truncate": true}),
            )
            .await;
        assert!(resp.ok, "writeFileChunk(0) failed: {:?}", resp.error);
        let resp = client
            .request(
                "host.writeFileChunk",
                json!({"path": dest_s, "offset": 6, "contentB64": super::super::identity::b64(b"world")}),
            )
            .await;
        assert!(resp.ok, "writeFileChunk(6) failed: {:?}", resp.error);
        assert_eq!(resp.result.unwrap()["size"], json!(11));

        let resp = client
            .request(
                "host.readFileChunk",
                json!({"path": dest_s, "offset": 0, "length": 5}),
            )
            .await;
        assert!(resp.ok, "readFileChunk failed: {:?}", resp.error);
        let first = resp.result.unwrap();
        assert_eq!(first["size"], json!(11));
        assert_eq!(
            super::super::identity::unb64(first["contentB64"].as_str().unwrap()).unwrap(),
            b"hello"
        );

        let resp = client
            .request(
                "host.readFileChunk",
                json!({"path": dest_s, "offset": 11, "length": 100}),
            )
            .await;
        assert!(resp.ok);
        assert_eq!(resp.result.unwrap()["contentB64"], json!(""));

        // Bad base64 is refused as invalid, nothing written.
        let resp = client
            .request(
                "host.writeFileChunk",
                json!({"path": dest_s, "offset": 0, "contentB64": "!!!not-base64!!!"}),
            )
            .await;
        assert!(!resp.ok, "bad base64 must be refused");

        // Remove: file, missing (false), dir needs recursive, root refused.
        let resp = client
            .request("host.removePath", json!({"path": dest_s}))
            .await;
        assert!(resp.ok && resp.result.unwrap()["removed"] == json!(true));
        let resp = client
            .request("host.removePath", json!({"path": dest_s}))
            .await;
        assert!(resp.ok && resp.result.unwrap()["removed"] == json!(false));
        let resp = client
            .request(
                "host.removePath",
                json!({"path": tree.to_string_lossy(), "recursive": false}),
            )
            .await;
        assert!(!resp.ok, "directory without recursive must be refused");
        let resp = client
            .request("host.removePath", json!({"path": "/"}))
            .await;
        assert!(!resp.ok, "filesystem root must be refused");
        let resp = client
            .request(
                "host.removePath",
                json!({"path": tree.to_string_lossy(), "recursive": true}),
            )
            .await;
        assert!(resp.ok && resp.result.unwrap()["removed"] == json!(true));
        assert!(!tree.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn machine_files_ops_roundtrip_over_mgp() {
        let base = std::env::temp_dir().join(format!(
            "mygitui-machine-e2e-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let data_dir = base.join("data");
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::write(tree.join("sub/b.txt"), b"beta").unwrap();
        std::fs::write(tree.join(".git/config"), b"x").unwrap();

        let daemon = Daemon::new(&DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        })
        .unwrap();
        let mut client = connect_client(&daemon, "machine-1", "local").await;

        // Capability advertised.
        let resp = client.request("host.info", json!({})).await;
        assert!(resp.ok, "host.info failed: {:?}", resp.error);
        let caps = resp.result.unwrap()["capabilities"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            caps.iter().any(|c| c == "host.machineFiles.v1"),
            "host.machineFiles.v1 not advertised: {caps:?}"
        );

        // Rich listing: dirs first, size/mtime/kind present.
        let tree_s = tree.to_string_lossy().into_owned();
        let resp = client
            .request("host.machineListDir", json!({"path": tree_s}))
            .await;
        assert!(resp.ok, "machineListDir failed: {:?}", resp.error);
        let listing = resp.result.unwrap();
        let entries = listing["entries"].as_array().unwrap().clone();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0]["kind"], json!("dir"));
        let b_entry = entries
            .iter()
            .find(|e| e["name"] == json!("sub"))
            .unwrap()
            .clone();
        assert!(b_entry["path"].as_str().unwrap().ends_with("sub"));

        // Stat + hash on the nested file.
        let b_path = tree.join("sub/b.txt").to_string_lossy().into_owned();
        let resp = client
            .request("host.machineStat", json!({"path": b_path}))
            .await;
        assert!(resp.ok, "machineStat failed: {:?}", resp.error);
        let stat = resp.result.unwrap();
        assert_eq!(stat["size"], json!(4));
        // ADR 0020: stat names the content kind from the file's bytes;
        // a listing never reads entry content, so its kinds stay null.
        assert_eq!(stat["file_kind"], json!("text"));
        assert_eq!(stat["mime"], json!("text/plain"));
        assert!(entries.iter().all(|e| e["file_kind"].is_null()));
        let mtime = stat["modified_ms"].as_u64().unwrap();
        let resp = client
            .request("host.machineHash", json!({"path": b_path}))
            .await;
        assert!(resp.ok, "machineHash failed: {:?}", resp.error);
        let direct = crate::machine_files::local_hash(&tree.join("sub/b.txt")).unwrap();
        assert_eq!(resp.result.unwrap()["sha256"], json!(direct));

        // Create + rename + delete refuse `.git`.
        let resp = client
            .request(
                "host.machineCreateEntry",
                json!({"path": tree.join("made.txt").to_string_lossy(), "kind": "file"}),
            )
            .await;
        assert!(resp.ok, "machineCreateEntry failed: {:?}", resp.error);
        let resp = client
            .request(
                "host.machineRename",
                json!({
                    "path": tree.join("made.txt").to_string_lossy(),
                    "newPath": tree.join("renamed.txt").to_string_lossy(),
                    "overwrite": false,
                }),
            )
            .await;
        assert!(resp.ok, "machineRename failed: {:?}", resp.error);
        assert!(tree.join("renamed.txt").exists());
        let resp = client
            .request(
                "host.machineDelete",
                json!({"path": tree.join(".git").to_string_lossy(), "recursive": true}),
            )
            .await;
        assert!(!resp.ok, "deleting .git must be refused");
        assert!(tree.join(".git/config").exists());

        // Commit-write: chunked temp write, then atomic landing guarded
        // by the stat mtime; a stale guard refuses.
        let tmp = tree.join("sub/.b.txt.mygitui-tmp-x");
        let resp = client
            .request(
                "host.writeFileChunk",
                json!({
                    "path": tmp.to_string_lossy(),
                    "offset": 0,
                    "contentB64": super::super::identity::b64(b"gamma"),
                    "truncate": true,
                }),
            )
            .await;
        assert!(resp.ok, "temp write failed: {:?}", resp.error);
        let resp = client
            .request(
                "host.machineCommitWrite",
                json!({
                    "tempPath": tmp.to_string_lossy(),
                    "destPath": b_path,
                    "expectedMtimeMs": 1,
                }),
            )
            .await;
        assert!(!resp.ok, "stale mtime guard must refuse");
        let resp = client
            .request(
                "host.machineCommitWrite",
                json!({
                    "tempPath": tmp.to_string_lossy(),
                    "destPath": b_path,
                    "expectedMtimeMs": mtime,
                }),
            )
            .await;
        assert!(resp.ok, "machineCommitWrite failed: {:?}", resp.error);
        assert_eq!(std::fs::read(tree.join("sub/b.txt")).unwrap(), b"gamma");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Two-daemon proof (ADR 0011 Q19, protocol level): a tree is
    /// copied Host A → Host B by streaming scan/read/write chunks
    /// between two real `Daemon` instances over MGP (the same ops
    /// the browser host→host lane and the relay engines use), landed
    /// via temp-sibling + rename, verified by daemon-side SHA-256 on
    /// both ends, then the source is cut-deleted on A.
    #[tokio::test]
    async fn two_daemons_cross_copy_move_over_mgp() {
        let base = std::env::temp_dir().join(format!(
            "mygitui-two-daemons-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let tree_a = base.join("a/tree");
        std::fs::create_dir_all(tree_a.join("sub")).unwrap();
        let payload: Vec<u8> = (0..600_000u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(tree_a.join("big.bin"), &payload).unwrap();
        std::fs::write(tree_a.join("sub/note.txt"), b"cross-daemon").unwrap();
        let dest_b = base.join("b/dest");
        std::fs::create_dir_all(&dest_b).unwrap();

        let mk_daemon = |data: &std::path::Path| {
            Daemon::new(&DaemonConfig {
                data_dir: data.to_path_buf(),
                tcp_port: 0,
                announce_mdns: false,
                relay_url: None,
            })
            .unwrap()
        };
        let daemon_a = mk_daemon(&base.join("data-a"));
        let daemon_b = mk_daemon(&base.join("data-b"));
        let mut client_a = connect_client(&daemon_a, "two-daemon-a", "local").await;
        let mut client_b = connect_client(&daemon_b, "two-daemon-b", "local").await;

        for client in [&mut client_a, &mut client_b] {
            let resp = client.request("host.info", json!({})).await;
            assert!(resp.ok, "host.info failed: {:?}", resp.error);
            let caps = resp.result.unwrap()["capabilities"]
                .as_array()
                .unwrap()
                .clone();
            assert!(caps.iter().any(|c| c == "host.machineFiles.v1"), "{caps:?}");
            assert!(caps.iter().any(|c| c == "host.fileRelay.v1"), "{caps:?}");
        }

        // Scan the source tree on A.
        let top_a = tree_a.to_string_lossy().into_owned();
        let dest_b_s = dest_b.to_string_lossy().into_owned();
        let resp = client_a
            .request(
                "host.scanPaths",
                json!({"paths": [top_a], "skipGit": false}),
            )
            .await;
        assert!(resp.ok, "scanPaths failed: {:?}", resp.error);
        let entries = resp.result.unwrap()["entries"].as_array().unwrap().clone();

        let mut copied_files = 0u32;
        for entry in &entries {
            let src_path = entry["path"].as_str().unwrap().to_string();
            let rel = src_path
                .strip_prefix(&top_a)
                .unwrap_or("")
                .trim_start_matches('/')
                .to_string();
            let dest_final = if rel.is_empty() {
                dest_b_s.clone()
            } else {
                format!("{dest_b_s}/{rel}")
            };
            if entry["isDir"].as_bool().unwrap_or(false) {
                if dest_final == dest_b_s {
                    continue; // the destination root itself already exists
                }
                let resp = client_b
                    .request(
                        "host.machineCreateEntry",
                        json!({"path": dest_final, "kind": "dir"}),
                    )
                    .await;
                assert!(resp.ok, "createDir {dest_final} failed: {:?}", resp.error);
                continue;
            }
            let size = entry["size"].as_u64().unwrap_or(0);
            let modified_ms = entry["modifiedMs"].as_u64().unwrap_or(0);
            let file_name = src_path.rsplit('/').next().unwrap_or("file");
            let parent = dest_final
                .rsplit_once('/')
                .map(|(p, _)| p.to_string())
                .unwrap_or_default();
            let tmp = format!("{parent}/.{file_name}.mygitui-partial-{size}-{modified_ms}");
            let mut offset: u64 = 0;
            loop {
                let resp = client_a
                    .request(
                        "host.readFileChunk",
                        json!({"path": src_path, "offset": offset, "length": 262144}),
                    )
                    .await;
                assert!(resp.ok, "readFileChunk failed: {:?}", resp.error);
                let chunk = resp.result.unwrap();
                let b64 = chunk["contentB64"].as_str().unwrap_or("");
                if b64.is_empty() {
                    break;
                }
                let bytes = super::super::identity::unb64(b64).unwrap();
                let resp = client_b
                    .request(
                        "host.writeFileChunk",
                        json!({
                            "path": tmp,
                            "offset": offset,
                            "contentB64": b64,
                            "createParents": true,
                            "truncate": offset == 0,
                            "mode": entry["mode"],
                        }),
                    )
                    .await;
                assert!(resp.ok, "writeFileChunk failed: {:?}", resp.error);
                offset += bytes.len() as u64;
            }
            let resp = client_b
                .request(
                    "host.machineRename",
                    json!({"path": tmp, "newPath": dest_final, "overwrite": false}),
                )
                .await;
            assert!(resp.ok, "machineRename landing failed: {:?}", resp.error);
            copied_files += 1;
        }
        assert_eq!(copied_files, 2);

        // Daemon-side SHA-256 verification on both ends.
        for rel in ["big.bin", "sub/note.txt"] {
            let pa = format!("{top_a}/{rel}");
            let pb = format!("{dest_b_s}/{rel}");
            let ra = client_a
                .request("host.machineHash", json!({"path": pa}))
                .await;
            let rb = client_b
                .request("host.machineHash", json!({"path": pb}))
                .await;
            assert!(
                ra.ok && rb.ok,
                "machineHash failed: {:?} / {:?}",
                ra.error,
                rb.error
            );
            assert_eq!(
                ra.result.unwrap()["sha256"],
                rb.result.unwrap()["sha256"],
                "{rel}"
            );
        }
        assert_eq!(std::fs::read(dest_b.join("big.bin")).unwrap(), payload);
        assert_eq!(
            std::fs::read(dest_b.join("sub/note.txt")).unwrap(),
            b"cross-daemon"
        );

        // Cut: delete the source tree on A only after verification.
        let resp = client_a
            .request(
                "host.machineDelete",
                json!({"path": top_a, "recursive": true}),
            )
            .await;
        assert!(resp.ok, "machineDelete source failed: {:?}", resp.error);
        assert!(!tree_a.exists());
        assert!(dest_b.join("big.bin").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn grant_ladder_by_preset() {
        let viewer = AccessGrant::viewer();
        let developer = AccessGrant::new(AccessLevel::Developer);
        let full = AccessGrant::full();
        // Reads: any grant.
        for g in [&viewer, &developer, &full] {
            assert!(grant_allows_op(g, "repo_status"), "{g:?}");
            assert!(grant_allows_op(g, "host.resources"), "{g:?}");
            assert!(grant_allows_op(g, "host.info"), "{g:?}");
        }
        // Mutations (edit/commit/AI): Developer+.
        for op in ["repo_stage", "ai.job.start", "editor.writeBuffer"] {
            assert!(!grant_allows_op(&viewer, op), "viewer must not {op}");
            assert!(grant_allows_op(&developer, op), "developer {op}");
            assert!(grant_allows_op(&full, op), "full {op}");
        }
        // Terminals, arbitrary Host files, administration: Full only.
        for op in [
            "pty_create",
            "pty_write",
            "host.machineListDir",
            "host.machineDelete",
            "host.readFileChunk",
            "host.cloneCheckout",
            "pair.setGrant",
            "pair.revokeAll",
            // Remote ADB (Q47): sessionless Full class, on top of the
            // per-arm adb_remote_enabled opt-in gate.
            "host.adbSnapshot",
            "host.adbHistory",
            "host.adbDaemon",
            "host.adbConnect",
            "host.adbPair",
            "host.adbTcpip",
            "host.adbReboot",
            "host.adbPromptRsa",
            "host.adbScrcpyStart",
            "host.adbScrcpyStop",
        ] {
            assert!(!grant_allows_op(&viewer, op), "viewer must not {op}");
            assert!(!grant_allows_op(&developer, op), "developer must not {op}");
            assert!(grant_allows_op(&full, op), "full {op}");
        }
    }

    #[test]
    fn restricted_grant_never_allows_full_ops() {
        let mut grant = AccessGrant::full();
        grant.repo_paths = vec!["/work/only-this".to_string()];
        assert!(!grant_allows_op(&grant, "pty_create"));
        assert!(!grant_allows_op(&grant, "host.machineDelete"));
        assert!(!grant_allows_op(&grant, "host.cloneCheckout"));
        // Reads/mutations inside the ladder still work (scope is
        // enforced separately against the target Checkout).
        assert!(grant_allows_op(&grant, "repo_status"));
        assert!(grant_allows_op(&grant, "repo_stage"));
    }

    /// The assistant runs with the Host user's privileges, so nothing
    /// under a repository-scoped grant may start it (ADR 0015/0019).
    #[test]
    fn running_ai_on_the_host_is_full_only() {
        assert!(op_requires_full("ai.job.run"));
        assert!(!grant_allows_op(
            &AccessGrant::new(AccessLevel::Developer),
            "ai.job.run"
        ));
        let mut restricted = AccessGrant::full();
        restricted.repo_paths = vec!["/work/only-this".to_string()];
        assert!(!grant_allows_op(&restricted, "ai.job.run"));
        assert!(grant_allows_op(&AccessGrant::full(), "ai.job.run"));
        // Asking which Hosts can serve is a read at every grant level.
        for op in ["opencode_detect", "opencode_serve_status"] {
            assert!(grant_allows_op(&AccessGrant::viewer(), op), "{op}");
            assert!(grant_allows_op(&restricted, op), "{op}");
        }
        assert!(op_requires_full("opencode_serve_start"));
        assert!(op_requires_full("opencode_serve_stop"));
    }

    #[test]
    fn repo_scope_contains_paths_and_rejects_escape() {
        let root = std::env::temp_dir().join(format!(
            "mygitui-scope-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let inside = root.join("repo");
        let sibling = root.join("repo-other");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let allowed = vec![inside.to_string_lossy().into_owned()];
        assert!(repo_scope_allows(&allowed, &inside));
        assert!(repo_scope_allows(&allowed, &inside.join("src/main.rs")));
        assert!(!repo_scope_allows(&allowed, &sibling));
        assert!(!repo_scope_allows(&allowed, &inside.join("../repo-other")));
        assert!(repo_scope_allows(&[], &sibling), "empty scope = whole host");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod netop_cancel_tests {
    use super::*;

    #[test]
    fn fetch_with_preset_cancel_token_fails_cancelled() {
        let base = std::env::temp_dir().join(format!(
            "mygitui-netcancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let origin = base.join("origin");
        let work = base.join("work");
        std::fs::create_dir_all(&origin).unwrap();
        {
            let repo = git2::Repository::init(&origin).unwrap();
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "E2E").unwrap();
            cfg.set_str("user.email", "e2e@example.com").unwrap();
            std::fs::write(origin.join("a.txt"), b"hi\n").unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("a.txt")).unwrap();
            index.write().unwrap();
            let oid = index.write_tree().unwrap();
            let sig = repo.signature().unwrap();
            let tree = repo.find_tree(oid).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        let clone_status = std::process::Command::new("git")
            .args([
                "clone",
                "--quiet",
                origin.to_string_lossy().as_ref(),
                work.to_string_lossy().as_ref(),
            ])
            .status()
            .expect("git clone");
        assert!(clone_status.success());

        let data_dir = base.join("hostdata");
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = Daemon::new(&config).unwrap();
        let info = daemon.repos.open_unwatched(&work).unwrap();

        // Pre-set cancel token: fetch must fail cancelled, not complete.
        let token = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let active_searches = Arc::new(Mutex::new(HashSet::new()));
        let resp = rt.block_on(dispatch_engine_op(
            &daemon,
            "fetch",
            &json!({"repo_id": info.repo_id.0, "options": {"remote": "origin", "prune": false, "refs": [], "depth": null, "unshallow": null}}),
            None,
            token,
            "dop-cancel-test".into(),
            &DispatchCaller {
                client_id: "test-client",
                client_name: None,
                auth_mode: "local",
                active_searches: &active_searches,
            },
        ));
        assert!(!resp.ok, "preset-cancel fetch should fail: {resp:?}");
        assert_eq!(resp.error.unwrap().code, "cancelled");

        // Uncancelled fetch succeeds.
        let token2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resp2 = rt.block_on(dispatch_engine_op(
            &daemon,
            "fetch",
            &json!({"repo_id": info.repo_id.0, "options": {"remote": "origin", "prune": false, "refs": [], "depth": null, "unshallow": null}}),
            None,
            token2,
            "dop-ok-test".into(),
            &DispatchCaller {
                client_id: "test-client",
                client_name: None,
                auth_mode: "local",
                active_searches: &active_searches,
            },
        ));
        assert!(resp2.ok, "fetch should succeed: {:?}", resp2.error);

        let _ = std::fs::remove_dir_all(&base);
    }
}

/// Stream ownership (see `StreamKey`) and the `ai.http` grant ladder:
/// a stream belongs to the connection that opened it, a connection's
/// end cancels what it left in flight, and the assistant tunnel is
/// Full-only at open and for as long as it runs.
#[cfg(test)]
mod stream_tests {
    use super::*;
    #[cfg(unix)]
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    /// One daemon connection over bare channels. Dropping the inbound
    /// end is a client going away mid-stream.
    struct Conn {
        to_server: Option<mpsc::Sender<Frame>>,
        from_server: mpsc::Receiver<Frame>,
        next_id: u64,
        // Held so `disconnect` can await the connection's end. Off
        // Unix nothing awaits it (the handle keeps the task alive by
        // existing), which `-D warnings` would flag as never read.
        #[cfg_attr(not(unix), allow(dead_code))]
        task: tokio::task::JoinHandle<()>,
    }

    impl Conn {
        fn open(daemon: Arc<Daemon>, transport: &'static str) -> Self {
            let (ctx, crx) = mpsc::channel::<Frame>(256);
            let (tx, rx) = mpsc::channel::<Frame>(256);
            let task = tokio::spawn(handle_connection(daemon, crx, tx, transport, None));
            Self {
                to_server: Some(ctx),
                from_server: rx,
                next_id: 0,
                task,
            }
        }

        async fn send(&self, frame: Frame) {
            self.to_server
                .as_ref()
                .unwrap()
                .send(frame)
                .await
                .expect("daemon connection gone");
        }

        async fn recv(&mut self) -> Frame {
            tokio::time::timeout(Duration::from_secs(10), self.from_server.recv())
                .await
                .expect("timeout waiting for a daemon frame")
                .expect("daemon closed the connection")
        }

        fn hello_frame(
            &mut self,
            client_id: &str,
            auth_mode: &str,
            signature: Option<String>,
        ) -> Frame {
            self.next_id += 1;
            let hello = crate::mgp::Hello {
                protocol: crate::mgp::ProtocolVersion { major: 1, minor: 0 },
                client_id: client_id.into(),
                client_name: client_id.into(),
                auth_mode: auth_mode.into(),
                signature,
                pubkey_ed25519: Some(crate::host::identity::b64(&[7u8; 32])),
            };
            frame_json(crate::mgp::kind::HELLO, self.next_id, &hello).unwrap()
        }

        /// Same-machine trusted connection.
        async fn hello_local(&mut self, client_id: &str) {
            let frame = self.hello_frame(client_id, "local", None);
            self.send(frame).await;
            assert_eq!(self.recv().await.kind, crate::mgp::kind::HELLO);
        }
        #[cfg(unix)]
        async fn request(&mut self, op: &str, params: Value) -> Response {
            self.next_id += 1;
            let id = self.next_id;
            let req = Request {
                op: op.into(),
                session_id: None,
                params,
            };
            self.send(frame_json(crate::mgp::kind::REQUEST, id, &req).unwrap())
                .await;
            loop {
                let f = self.recv().await;
                if f.kind == crate::mgp::kind::RESPONSE && f.id == id {
                    return serde_json::from_slice(&f.payload).unwrap();
                }
            }
        }

        async fn stream_open(&mut self, kind: &str, params: Value) -> u64 {
            self.next_id += 1;
            let id = self.next_id;
            let mut params = params;
            params["streamKind"] = json!(kind);
            self.send(frame_json(crate::mgp::kind::STREAM_OPEN, id, &params).unwrap())
                .await;
            id
        }

        #[cfg(unix)]
        async fn stream_close(&mut self, id: u64) {
            self.send(Frame {
                kind: crate::mgp::kind::STREAM_CLOSE,
                id,
                payload: vec![],
            })
            .await;
        }

        /// The next data or close frame of stream `id`.
        async fn stream_frame(&mut self, id: u64) -> Frame {
            loop {
                let f = self.recv().await;
                if f.id == id
                    && matches!(
                        f.kind,
                        k if k == crate::mgp::kind::STREAM_DATA
                            || k == crate::mgp::kind::STREAM_CLOSE
                    )
                {
                    return f;
                }
            }
        }

        /// `(payloads, reason, message)` of stream `id` up to its close.
        #[cfg(unix)]
        async fn stream_to_close(&mut self, id: u64) -> (Vec<Value>, String, Option<String>) {
            let mut payloads = Vec::new();
            loop {
                let f = self.stream_frame(id).await;
                if f.kind == crate::mgp::kind::STREAM_CLOSE {
                    let body: Value = serde_json::from_slice(&f.payload).unwrap();
                    return (
                        payloads,
                        body["reason"].as_str().unwrap_or("").to_string(),
                        body["message"].as_str().map(str::to_string),
                    );
                }
                payloads.push(serde_json::from_slice(&f.payload).unwrap());
            }
        }

        /// Blocks until the daemon has handled everything sent so far
        /// (frames are handled in order): a PING round-trip.
        #[cfg(unix)]
        async fn ping_round_trip(&mut self) {
            self.next_id += 1;
            let id = self.next_id;
            self.send(Frame {
                kind: crate::mgp::kind::PING,
                id,
                payload: vec![],
            })
            .await;
            loop {
                let f = self.recv().await;
                if f.kind == crate::mgp::kind::PONG && f.id == id {
                    return;
                }
            }
        }

        /// True when no stream frame for `id` arrives within `ms`.
        #[cfg(unix)]
        async fn stream_quiet(&mut self, id: u64, ms: u64) -> bool {
            match tokio::time::timeout(Duration::from_millis(ms), self.from_server.recv()).await {
                Err(_) => true,
                Ok(None) => false,
                Ok(Some(f)) => !(f.id == id && f.kind != crate::mgp::kind::STREAM_DATA),
            }
        }

        /// The client goes away; the connection's cleanup has run once
        /// this returns.
        #[cfg(unix)]
        async fn disconnect(mut self) {
            drop(self.to_server.take());
            tokio::time::timeout(Duration::from_secs(10), self.task)
                .await
                .expect("connection task did not end")
                .expect("connection task panicked");
        }
    }

    /// Waits for `condition`, failing with `what` after 10 s.
    #[cfg(unix)]
    async fn settles(what: &str, mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    fn test_daemon(tag: &str) -> (Arc<Daemon>, PathBuf) {
        let data_dir = std::env::temp_dir().join(format!(
            "mygitui-streams-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        (Daemon::new(&config).unwrap(), data_dir)
    }

    /// Pairs `key` with the daemon out of band, then opens an
    /// authenticated remote connection carrying `grant`.
    #[cfg(unix)]
    async fn paired(
        daemon: &Arc<Daemon>,
        key: &Ed25519Identity,
        client_id: &str,
        grant: AccessGrant,
    ) -> Conn {
        let code = daemon
            .pairing
            .begin(client_id, client_id, &key.public_key_b64())
            .unwrap();
        daemon.pairing.confirm(client_id, &code).unwrap();
        assert!(daemon.pairing.set_grant(client_id, grant));
        let mut conn = Conn::open(daemon.clone(), "tcp");
        let frame = conn.hello_frame(client_id, "paired", None);
        conn.send(frame).await;
        let f = conn.recv().await;
        assert_eq!(f.kind, crate::mgp::kind::HELLO);
        let ack: HelloAck = serde_json::from_slice(&f.payload).unwrap();
        let nonce = super::super::identity::unhex(&ack.auth_challenge.expect("challenge")).unwrap();
        let frame = conn.hello_frame(client_id, "paired", Some(key.sign_hex(&nonce)));
        conn.send(frame).await;
        assert_eq!(
            conn.recv().await.kind,
            crate::mgp::kind::HELLO,
            "signed Hello refused"
        );
        conn
    }

    #[cfg(unix)]
    type Seen = Arc<Mutex<Vec<String>>>;

    /// A stand-in for the Host's opencode serve: accepts one proxied
    /// connection, records the request it received, answers `respond`,
    /// and sets `hung_up` once the proxy hangs up. With `hold` the
    /// connection stays open until then; otherwise the serve closes
    /// first. Returns the base URL.
    #[cfg(unix)]
    fn fake_serve(
        respond: &[u8],
        hold: bool,
    ) -> (String, Seen, Arc<std::sync::atomic::AtomicBool>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::default();
        let hung_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen2, hung_up2) = (seen.clone(), hung_up.clone());
        let respond = respond.to_vec();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 8192];
            socket
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            loop {
                match socket.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
                let complete = request
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .is_some_and(|end| {
                        let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                        let body = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        request.len() >= end + 4 + body
                    });
                if complete {
                    break;
                }
            }
            seen2
                .lock()
                .push(String::from_utf8_lossy(&request).to_string());
            let _ = socket.write_all(&respond);
            if hold {
                let _ = socket.set_read_timeout(None);
                while let Ok(n) = socket.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                }
            }
            hung_up2.store(true, Ordering::Relaxed);
        });
        (url, seen, hung_up)
    }

    /// A live child for the attached registry (reaped when the daemon
    /// goes away).
    #[cfg(unix)]
    fn sleeper() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep")
    }

    /// Runs a stream test on a multi-thread runtime whose shutdown does
    /// not wait for blocking tasks. A tunnel that fails to end when its
    /// client goes away must fail its test, not hang the suite on the
    /// daemon task it left behind (a runtime's `Drop` waits for those).
    fn run_stream_test(test: impl std::future::Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(test)));
        rt.shutdown_background();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(unix)]
    const HELD_SSE: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[cfg(unix)]
    fn ai_event_params() -> Value {
        json!({"method": "GET", "path": "/api/event"})
    }

    #[test]
    fn the_transfer_stream_is_not_served() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("transfer");
            let mut conn = Conn::open(daemon.clone(), "local");
            conn.hello_local("owner").await;
            let stream = conn
                .stream_open("transfer", json!({"path": "/etc/hostname"}))
                .await;
            let f = conn.stream_frame(stream).await;
            assert_eq!(
                f.kind,
                crate::mgp::kind::STREAM_CLOSE,
                "no data frame first"
            );
            let body: Value = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(body["reason"], "error");
            assert!(
                body["message"]
                    .as_str()
                    .unwrap()
                    .contains("unknown stream kind"),
                "{}",
                body["message"]
            );
            drop(conn);
            let _ = std::fs::remove_dir_all(&data_dir);
        })
    }

    #[cfg(unix)]
    #[test]
    fn ai_http_needs_an_unrestricted_full_grant() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("aigrant");
            // Nothing listens here: a stream that got past the gate would
            // fail on the connect instead of on the grant.
            let port = {
                let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                probe.local_addr().unwrap().port()
            };
            daemon
                .opencode
                .attach_for_tests(sleeper(), format!("http://127.0.0.1:{port}"), None);
            let key = Ed25519Identity::generate().unwrap();
            let mut restricted = AccessGrant::full();
            restricted.repo_paths.push("/".into());
            let refusals = [
                (AccessGrant::viewer(), "viewer"),
                (AccessGrant::new(AccessLevel::Developer), "developer"),
                (restricted, "repository-restricted full"),
            ];
            for (grant, label) in refusals {
                let client_id = format!("client-{label}");
                let mut conn = paired(&daemon, &key, &client_id, grant).await;
                let stream = conn.stream_open("ai.http", ai_event_params()).await;
                let f = conn.stream_frame(stream).await;
                assert_eq!(f.kind, crate::mgp::kind::STREAM_CLOSE, "{label}");
                let body: Value = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(body["reason"], "error", "{label}");
                assert!(
                    body["message"]
                        .as_str()
                        .unwrap()
                        .contains("full access grant"),
                    "{label}: {}",
                    body["message"]
                );
                assert!(
                    daemon.stream_cancels.lock().is_empty(),
                    "{label}: refused at open, so nothing is left in flight"
                );
                drop(conn);
            }
            let _ = std::fs::remove_dir_all(&data_dir);
        })
    }

    #[cfg(unix)]
    #[test]
    fn ai_http_runs_for_a_full_grant_with_the_serves_own_credentials() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("aiok");
            let (url, seen, _) = fake_serve(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 8\r\n\r\n{\"ok\":1}",
            false,
        );
            daemon
                .opencode
                .attach_for_tests(sleeper(), url, Some("serve-secret".into()));
            let key = Ed25519Identity::generate().unwrap();
            let mut conn = paired(&daemon, &key, "client-full", AccessGrant::full()).await;
            let stream = conn
            .stream_open(
                "ai.http",
                json!({
                    "method": "POST",
                    "path": "/api/session?x=1",
                    "headers": [["content-type", "application/json"], ["authorization", "Basic Y2xpZW50"]],
                    "bodyB64": crate::host::identity::b64(b"{}"),
                }),
            )
            .await;
            let (payloads, reason, message) = conn.stream_to_close(stream).await;
            assert_eq!((reason.as_str(), message), ("eof", None));
            assert_eq!(payloads[0]["head"]["status"], 200);
            let mut body = Vec::new();
            for payload in &payloads[1..] {
                body.extend(
                    crate::host::identity::unb64(payload["chunk"].as_str().unwrap()).unwrap(),
                );
            }
            assert_eq!(body, b"{\"ok\":1}");

            // The serve saw the daemon's credentials and framing, never the
            // Client's.
            let request = seen.lock()[0].clone();
            assert!(
                request.starts_with("POST /api/session?x=1 HTTP/1.1\r\n"),
                "{request:?}"
            );
            let expected = crate::host::identity::b64(b"opencode:serve-secret");
            assert!(
                request.contains(&format!("Authorization: Basic {expected}\r\n")),
                "{request:?}"
            );
            assert!(!request.contains("Y2xpZW50"), "{request:?}");
            assert!(
                request.contains("content-type: application/json\r\n"),
                "{request:?}"
            );
            assert!(request.ends_with("\r\n\r\n{}"), "{request:?}");

            // The serve password itself stays on the Host — on every
            // op that reports serve state, not just status.
            let status = conn.request("opencode_serve_status", json!({})).await;
            assert!(status.ok, "{:?}", status.error);
            assert_eq!(status.result.unwrap()["password"], Value::Null);
            let started = conn.request("opencode_serve_start", json!({})).await;
            assert!(started.ok, "{:?}", started.error);
            assert_eq!(started.result.unwrap()["password"], Value::Null);

            drop(conn);
            let mut owner = Conn::open(daemon.clone(), "local");
            owner.hello_local("owner").await;
            let status = owner.request("opencode_serve_status", json!({})).await;
            assert_eq!(status.result.unwrap()["password"], "serve-secret");
            let started = owner.request("opencode_serve_start", json!({})).await;
            assert_eq!(started.result.unwrap()["password"], "serve-secret");
            drop(owner);

            // Stop is sessionless too: a remote Full Client must be
            // able to stop the serve (it was refused `forbidden_role`
            // alongside start before both joined SESSIONLESS_HOST_OPS).
            let mut conn = paired(&daemon, &key, "client-full", AccessGrant::full()).await;
            let stopped = conn.request("opencode_serve_stop", json!({})).await;
            assert!(stopped.ok, "{:?}", stopped.error);
            let stopped = stopped.result.unwrap();
            assert_eq!(stopped["running"], false);
            assert_eq!(stopped["password"], Value::Null);
            drop(conn);
            let _ = std::fs::remove_dir_all(&data_dir);
        })
    }

    #[cfg(unix)]
    #[test]
    fn revoking_the_grant_ends_a_running_ai_tunnel() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("airevoke");
            let (url, _, hung_up) = fake_serve(HELD_SSE, true);
            daemon.opencode.attach_for_tests(sleeper(), url, None);
            let key = Ed25519Identity::generate().unwrap();
            let mut conn = paired(&daemon, &key, "client-revoked", AccessGrant::full()).await;
            let stream = conn.stream_open("ai.http", ai_event_params()).await;
            let f = conn.stream_frame(stream).await;
            assert_eq!(f.kind, crate::mgp::kind::STREAM_DATA);
            assert_eq!(
                daemon.stream_cancels.lock().len(),
                1,
                "the tunnel is in flight"
            );

            // Still an authorized Client — just no longer allowed to run AI
            // here, which the tunnel re-checks between reads.
            assert!(daemon
                .pairing
                .set_grant("client-revoked", AccessGrant::viewer()));
            let (_, reason, message) = conn.stream_to_close(stream).await;
            assert_eq!(
                (reason.as_str(), message.as_deref()),
                ("error", Some("access revoked"))
            );
            settles("the serve connection to hang up", move || {
                hung_up.load(Ordering::Relaxed)
            })
            .await;
            assert!(daemon.stream_cancels.lock().is_empty());
            drop(conn);
            let _ = std::fs::remove_dir_all(&data_dir);
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_client_going_away_ends_its_ai_tunnel() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("aigone");
            let (url, _, hung_up) = fake_serve(HELD_SSE, true);
            daemon.opencode.attach_for_tests(sleeper(), url, None);
            let mut conn = Conn::open(daemon.clone(), "local");
            conn.hello_local("owner").await;
            let stream = conn.stream_open("ai.http", ai_event_params()).await;
            let f = conn.stream_frame(stream).await;
            assert_eq!(f.kind, crate::mgp::kind::STREAM_DATA);
            assert_eq!(daemon.stream_cancels.lock().len(), 1);

            conn.disconnect().await;
            settles("the tunnel to end", || {
                daemon.stream_cancels.lock().is_empty()
            })
            .await;
            settles("the serve connection to hang up", move || {
                hung_up.load(Ordering::Relaxed)
            })
            .await;
            let _ = std::fs::remove_dir_all(&data_dir);
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_stream_belongs_to_the_connection_that_opened_it() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("scope");
            let (url, _, hung_up) = fake_serve(HELD_SSE, true);
            daemon.opencode.attach_for_tests(sleeper(), url, None);
            let mut a = Conn::open(daemon.clone(), "local");
            a.hello_local("a").await;
            let mut b = Conn::open(daemon.clone(), "local");
            b.hello_local("b").await;

            let a_stream = a.stream_open("ai.http", ai_event_params()).await;
            assert_eq!(
                a.stream_frame(a_stream).await.kind,
                crate::mgp::kind::STREAM_DATA
            );
            let flag_of_a = daemon
                .stream_cancels
                .lock()
                .values()
                .next()
                .cloned()
                .unwrap();
            let not_cancelled =
                || !flag_of_a.load(Ordering::Relaxed) && !hung_up.load(Ordering::Relaxed);

            // Stream ids are each connection's own counter, so B naming
            // A's id — whether closing it or by going away — touches
            // nothing of A's.
            b.stream_close(a_stream).await;
            b.ping_round_trip().await;
            assert!(not_cancelled());
            assert!(
                a.stream_quiet(a_stream, 300).await,
                "A's stream was closed from outside"
            );

            b.disconnect().await;
            assert!(not_cancelled());
            assert!(
                a.stream_quiet(a_stream, 300).await,
                "B going away ended A's stream"
            );

            // A closing its own stream is what ends it.
            a.stream_close(a_stream).await;
            let (_, reason, _) = a.stream_to_close(a_stream).await;
            assert_eq!(reason, "cancelled");
            settles("the serve connection to hang up", move || {
                hung_up.load(Ordering::Relaxed)
            })
            .await;
            assert!(daemon.stream_cancels.lock().is_empty());
            drop(a);
            let _ = std::fs::remove_dir_all(&data_dir);
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_connection_going_away_ends_its_stream_terminal() {
        run_stream_test(async {
            let (daemon, data_dir) = test_daemon("terminal");
            let repo = std::env::temp_dir().join(format!(
                "mygitui-streams-repo-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&repo).unwrap();
            git2::Repository::init(&repo).unwrap();
            let mut conn = Conn::open(daemon.clone(), "local");
            conn.hello_local("owner").await;
            let opened = conn
                .request("session.open", json!({"path": repo.to_string_lossy()}))
                .await;
            assert!(opened.ok, "session.open: {:?}", opened.error);
            let session_id = opened.result.unwrap()["sessionId"]
                .as_str()
                .unwrap()
                .to_string();

            let stream = conn
                .stream_open("terminal", json!({"sessionId": session_id}))
                .await;
            settles("the shell to start", || {
                !daemon.sessions.terminal_ids(&session_id).is_empty()
            })
            .await;
            let keys = daemon.terminals.lock().keys().cloned().collect::<Vec<_>>();
            assert_eq!(keys.len(), 1, "{keys:?}");
            assert!(
                keys[0].starts_with("stream-") && keys[0].ends_with(&format!("-{stream}")),
                "the terminal is keyed by its connection and stream: {:?}",
                keys[0]
            );
            let f = conn.stream_frame(stream).await;
            assert_ne!(
                f.kind,
                crate::mgp::kind::STREAM_CLOSE,
                "shell exited at once"
            );

            conn.disconnect().await;
            settles("the terminal to be killed", || {
                daemon.terminals.lock().is_empty()
                    && daemon.sessions.terminal_ids(&session_id).is_empty()
            })
            .await;
            let _ = std::fs::remove_dir_all(&data_dir);
            let _ = std::fs::remove_dir_all(&repo);
        })
    }
}
