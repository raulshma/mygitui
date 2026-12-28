//! Desktop ProtocolClient (spec 01.4): transport pool trying endpoints in
//! order TCP → SSH → Relay (Local always first on its own machine), paired
//! challenge-response, session resume on reconnect. Events fan out to the
//! existing Tauri event names via the host_commands bridge.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use ts_rs::TS;

use super::daemon::Daemon;
use super::identity::host_data_dir_client;
use super::identity::Ed25519Identity;
use crate::mgp::{
    decode_body, encode_body, encode_frame, frame_json, parse_json, Frame, FrameDecoder, Hello,
    HelloAck, Request, Response, PROTOCOL_MAJOR, PROTOCOL_MINOR,
};

/// Endpoint transport kind (spec 02.4). Serializes lowercase on the wire
/// and in persisted `hosts.json` — identical strings to the previous
/// free-form field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    Local,
    Tcp,
    Ssh,
    Relay,
}

impl TransportKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Tcp => "tcp",
            Self::Ssh => "ssh",
            Self::Relay => "relay",
        }
    }
}

/// Paired Host record persisted Client-side (`hosts.json`, spec 07.2.3).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PairedHost {
    pub host_id: String,
    pub display_name: String,
    pub fingerprint: String,
    pub endpoints: Vec<Endpoint>,
    pub host_pubkey_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_spki_pin: Option<String>,
    pub paired_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Endpoint {
    pub transport: TransportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_alias: Option<String>,
}

impl PairedHost {
    /// Endpoint try-order (spec 00.2): Local first on own machine, then
    /// TCP → SSH → Relay.
    pub fn ordered_endpoints(&self, is_local_host: bool) -> Vec<Endpoint> {
        let rank = |t: TransportKind| match t {
            TransportKind::Local => 0,
            TransportKind::Tcp => 1,
            TransportKind::Ssh => 2,
            TransportKind::Relay => 3,
        };
        let mut eps: Vec<Endpoint> = self.endpoints.clone();
        eps.sort_by_key(|e| rank(e.transport));
        if !is_local_host {
            eps.retain(|e| e.transport != TransportKind::Local);
        }
        eps
    }
}

pub fn hosts_json_path() -> PathBuf {
    host_data_dir_client().join("hosts.json")
}

pub fn load_hosts() -> Vec<PairedHost> {
    super::read_json(&hosts_json_path())
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

pub fn save_hosts(hosts: &[PairedHost]) -> Result<(), String> {
    let v = serde_json::to_value(hosts).map_err(|e| e.to_string())?;
    super::write_json_atomic(&hosts_json_path(), &v, true)
}

/// Held across every load-change-save of `hosts.json` in this process.
/// Pairing, unpairing and discovery's endpoint refresh each rewrite the
/// whole file from what it read a moment earlier; two of them
/// interleaved, one change is silently lost.
static HOSTS_EDIT: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// `load_hosts`, `edit`, `save_hosts` as one step: no other writer's
/// change lands between the read and the write. Nothing is saved unless
/// `edit` changed something, which it says by returning `true`.
pub fn edit_hosts(edit: impl FnOnce(&mut Vec<PairedHost>) -> bool) -> Result<bool, String> {
    let _edit = HOSTS_EDIT.lock();
    let mut hosts = load_hosts();
    if !edit(&mut hosts) {
        return Ok(false);
    }
    save_hosts(&hosts)?;
    Ok(true)
}

/// `load_hosts` under the same lock, for a reader that must not see a
/// half-applied sequence of edits.
pub fn with_hosts<R>(read: impl FnOnce(&[PairedHost]) -> R) -> R {
    let _edit = HOSTS_EDIT.lock();
    read(&load_hosts())
}

pub fn upsert_host(host: PairedHost) {
    let _ = edit_hosts(|hosts| {
        hosts.retain(|h| h.host_id != host.host_id);
        hosts.push(host);
        true
    });
}

/// Forgets a paired Host Client-side (spec Q63 unpair): removes its
/// record from `hosts.json`. Returns false when no such record existed.
/// The Host-side pairing record is untouched — the owner revokes that
/// Host-side (`pair.revoke` / Remote Access) independently.
pub fn remove_host(host_id: &str) -> bool {
    edit_hosts(|hosts| {
        let before = hosts.len();
        hosts.retain(|h| h.host_id != host_id);
        hosts.len() != before
    })
    .unwrap_or(false)
}

/// Client identity (spec 07.2.2): Ed25519 keypair per desktop install,
/// stored `0600` under the client data dir; the SSH password (if any) stays
/// in the OS keyring via the existing secrets store, never here.
pub struct ClientIdentity {
    pub client_id: String,
    inner: Ed25519Identity,
}

impl ClientIdentity {
    pub fn load_or_create() -> Result<Self, String> {
        let dir = host_data_dir_client().join("identity");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let id_path = dir.join("client.json");
        if id_path.exists() {
            if let Ok(v) = super::read_json(&id_path) {
                if let Some(cid) = v["clientId"].as_str() {
                    // Load the persisted keypair file written by load_or_create.
                    let inner = Ed25519Identity::load_or_create(&dir, "mygitui-client")?;
                    return Ok(Self {
                        client_id: cid.to_string(),
                        inner,
                    });
                }
            }
        }
        let inner = Ed25519Identity::load_or_create(&dir, "mygitui-client")?;
        let client_id = format!("client_{}", uuid::Uuid::new_v4());
        let v = json!({
            "clientId": client_id,
            "pubkeyB64": inner.public_key_b64(),
            "createdAt": crate::mgp::utc_now_iso(),
        });
        super::write_json_atomic(&id_path, &v, true)?;
        Ok(Self { client_id, inner })
    }

    pub fn public_key_b64(&self) -> String {
        self.inner.public_key_b64()
    }
    pub fn sign_hex(&self, msg: &[u8]) -> String {
        self.inner.sign_hex(msg)
    }
    pub fn name(&self) -> String {
        std::env::var("HOSTNAME").unwrap_or_else(|_| "mygitui-client".into())
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Live per-stream sinks keyed by frame id (see `ProtocolConnection::open_stream`).
type StreamMap = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<StreamEvent>>>>;

/// One frame of a Host stream, routed by frame id.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// STREAM_DATA payload (parsed JSON).
    Data(Value),
    /// STREAM_CLOSE: `reason` is `eof`, `cancelled` or `error`; `error`
    /// carries a message. Also emitted when the connection drops
    /// mid-stream (`reason: "error"`).
    Close {
        reason: String,
        message: Option<String>,
    },
}

impl StreamEvent {
    fn parse(frame: &Frame) -> Option<StreamEvent> {
        let payload: Value = parse_json(frame).unwrap_or(Value::Null);
        if frame.kind == crate::mgp::kind::STREAM_DATA {
            return Some(StreamEvent::Data(payload));
        }
        if frame.kind == crate::mgp::kind::STREAM_CLOSE {
            return Some(StreamEvent::Close {
                reason: payload["reason"].as_str().unwrap_or("eof").to_string(),
                message: payload["message"].as_str().map(str::to_string),
            });
        }
        None
    }
}

/// One live MGP connection to a Host with request/response correlation.
pub struct ProtocolConnection {
    tx: mpsc::Sender<Frame>,
    pending: PendingMap,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    pub hello_ack: HelloAck,
    pub host: PairedHost,
    event_rx: Mutex<Option<mpsc::Receiver<crate::mgp::Event>>>,
    streams: StreamMap,
}

impl ProtocolConnection {
    pub async fn request(
        &self,
        op: &str,
        session_id: Option<&str>,
        params: Value,
    ) -> Result<Value, String> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let req = Request {
            op: op.to_string(),
            session_id: session_id.map(str::to_string),
            params,
        };
        let frame = frame_json(crate::mgp::kind::REQUEST, id, &req).map_err(|e| e.to_string())?;
        // Connection writers skip frames that fail the size-capped
        // encode; sending an oversized request would hang the pending
        // id forever. Refuse up front instead.
        if frame.payload.len() + 9 > crate::mgp::MAX_FRAME_BYTES {
            return Err(format!(
                "frame_too_large: request `{op}` is {} bytes (max {})",
                frame.payload.len() + 9,
                crate::mgp::MAX_FRAME_BYTES
            ));
        }
        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().insert(id, resp_tx);
        self.tx
            .send(frame)
            .await
            .map_err(|_| "connection closed".to_string())?;
        let resp = resp_rx
            .await
            .map_err(|_| "connection dropped mid-request".to_string())??;
        Ok(resp)
    }

    /// RESUME frame (spec 03.4): replay events with seq > `after_seq`.
    /// Replayed EVENT frames arrive on the event channel in order; the
    /// RESPONSE resolves with `{replayed: n}`.
    pub async fn resume(&self, session_id: &str, after_seq: u64) -> Result<Value, String> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().insert(id, resp_tx);
        let params = crate::mgp::ResumeParams {
            session_id: session_id.to_string(),
            after_seq,
        };
        let frame = frame_json(crate::mgp::kind::RESUME, id, &params).map_err(|e| e.to_string())?;
        self.tx
            .send(frame)
            .await
            .map_err(|_| "connection closed".to_string())?;
        let resp = resp_rx
            .await
            .map_err(|_| "connection dropped mid-request".to_string())??;
        Ok(resp)
    }

    /// True once the writer task has exited (peer closed the connection
    /// — e.g. the daemon restarted). `connection_for` uses this to evict
    /// stale cached connections instead of handing callers a dead one
    /// whose every request fails "connection closed" (QA-ALIGN-8).
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Take the live Session-event stream (once). Events are parsed
    /// `crate::mgp::Event`s in arrival order; the desktop bridge forwards
    /// them to Tauri listeners (host_commands).
    pub fn take_events(&self) -> Option<mpsc::Receiver<crate::mgp::Event>> {
        self.event_rx.lock().take()
    }

    pub async fn send_frame(&self, frame: Frame) -> Result<(), String> {
        self.tx
            .send(frame)
            .await
            .map_err(|_| "connection closed".to_string())
    }

    /// Opens a Host stream on this connection (spec 02.4; kinds
    /// `terminal`, `log.pages`, `transfer`, `ai.http`). Data frames and
    /// the closing frame arrive on the returned receiver; it ends after
    /// the close (or with an error close when the connection drops).
    pub async fn open_stream(
        &self,
        kind: &str,
        params: Value,
    ) -> Result<(u64, mpsc::UnboundedReceiver<StreamEvent>), String> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut params = match params {
            Value::Object(_) | Value::Null => params,
            _ => Value::Null,
        };
        params["streamKind"] = Value::String(kind.to_string());
        let frame =
            frame_json(crate::mgp::kind::STREAM_OPEN, id, &params).map_err(|e| e.to_string())?;
        if frame.payload.len() + 9 > crate::mgp::MAX_FRAME_BYTES {
            return Err(format!(
                "frame_too_large: `{kind}` stream params are {} bytes (max {})",
                frame.payload.len() + 9,
                crate::mgp::MAX_FRAME_BYTES
            ));
        }
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        self.streams.lock().insert(id, event_tx);
        if let Err(e) = self.tx.send(frame).await {
            self.streams.lock().remove(&id);
            return Err(format!("connection closed: {e}"));
        }
        Ok((id, event_rx))
    }

    /// Ends a stream opened with `open_stream`: sends STREAM_CLOSE (the
    /// daemon sets the stream's cancel token) and stops routing its
    /// frames here. The Host's own close frame is then ignored.
    pub async fn close_stream(&self, id: u64) {
        self.streams.lock().remove(&id);
        let _ = self
            .send_frame(Frame {
                kind: crate::mgp::kind::STREAM_CLOSE,
                id,
                payload: Vec::new(),
            })
            .await;
    }
}

/// Connect over the machine-local transport (Local Host / Broker-style):
/// a Unix socket on Unix, a named pipe on Windows (the daemon's
/// `local_socket_path` names `\\.\pipe\mygitui-host-<user>` there).
pub async fn connect_local(
    identity: &ClientIdentity,
    host_stub: PairedHost,
) -> Result<ProtocolConnection, String> {
    #[cfg(unix)]
    {
        let sock = super::daemon::local_socket_path();
        let stream = tokio::net::UnixStream::connect(&sock)
            .await
            .map_err(|e| format!("connect local socket {}: {e}", sock.display()))?;
        connect_over_byte_stream(identity, host_stub, stream).await
    }
    #[cfg(windows)]
    {
        let pipe_path = super::daemon::local_socket_path();
        let stream = open_local_pipe(&pipe_path).await?;
        connect_over_byte_stream(identity, host_stub, stream).await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (identity, host_stub);
        Err("local socket transport is unsupported on this platform; use TCP".into())
    }
}

/// Shared length-prefixed-frame pump for the local byte-stream transports
/// (Unix socket / Windows named pipe), then the usual Hello handshake in
/// `local` (same-user auto-pair) mode.
#[cfg(any(unix, windows))]
async fn connect_over_byte_stream<S>(
    identity: &ClientIdentity,
    host_stub: PairedHost,
    stream: S,
) -> Result<ProtocolConnection, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Ok(bytes) = encode_frame(&frame) {
                if wr.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    dec.feed(&buf[..n]);
                    loop {
                        match dec.next_frame() {
                            Ok(Some(frame)) => {
                                if ctx.send(frame).await.is_err() {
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
    connect_over_channels(identity, host_stub, tx, crx, "local").await
}

/// Open the daemon's named pipe, retrying briefly on ERROR_PIPE_BUSY
/// (231: the server creates one pipe instance at a time and is
/// momentarily between instances). Other errors (pipe absent = daemon
/// not running) fail fast so the caller's transport fallback to the
/// in-process engine stays responsive.
#[cfg(windows)]
async fn open_local_pipe(
    path: &std::path::Path,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(231) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(format!("connect local pipe {}: {e}", path.display())),
        }
    }
}

/// The URL of a Host's direct-TCP endpoint. `address` is a hostname or
/// an IP literal; an IPv6 literal goes in brackets, since a URL cannot
/// carry one bare. Anything a URL would read differently is refused —
/// a path, a query, or a userinfo part, where `user@host` dials a
/// machine other than the one shown: the address comes from a typed
/// field or a scanned QR, and the dial must go to exactly what was
/// shown.
pub(crate) fn tcp_ws_url(address: &str, port: u16) -> Result<String, String> {
    let literal = address
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(address);
    if literal.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(format!("wss://[{literal}]:{port}/mgp"));
    }
    let is_name = !literal.is_empty()
        && literal
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if is_name {
        return Ok(format!("wss://{literal}:{port}/mgp"));
    }
    Err(format!(
        "{address:?} is not a Host address (a name or an IP, an IPv6 one in brackets; the port is given separately)"
    ))
}

/// Connect over direct TCP/WSS with pinned-cert verification (desktop).
/// `tls_config` is built by the caller from the pinned SPKI (hard-fail on
/// change, spec 07.3); here we accept a prebuilt rustls client config.
pub async fn connect_tcp_ws(
    identity: &ClientIdentity,
    host_stub: PairedHost,
    address: &str,
    port: u16,
    tls_config: Option<Arc<rustls::ClientConfig>>,
) -> Result<ProtocolConnection, String> {
    let url = tcp_ws_url(address, port)?;
    let ws = match tls_config {
        Some(config) => {
            let connector = tokio_tungstenite::Connector::Rustls(config.clone());
            let (stream, _) =
                tokio_tungstenite::connect_async_tls_with_config(&url, None, true, Some(connector))
                    .await
                    .map_err(|e| format!("connect {url}: {e}"))?;
            stream
        }
        None => {
            // Unpinned fallback is ONLY for first-contact fingerprint
            // display during pairing; never for paired traffic.
            let (stream, _) = tokio_tungstenite::connect_async(&url)
                .await
                .map_err(|e| format!("connect {url}: {e}"))?;
            stream
        }
    };
    let (mut sink, mut source) = ws.split();
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Ok(body) = encode_body(&frame) {
                if sink.send(Message::Binary(body.into())).await.is_err() {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some(next) = source.next().await {
            match next {
                Ok(Message::Binary(data)) => {
                    if let Ok(frame) = decode_body(&data) {
                        if ctx.send(frame).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    });
    connect_over_channels(identity, host_stub, tx, crx, "paired").await
}

/// SSH-carried transport: russh exec channel running the Broker, stdio
/// framed MGP (spec 02.4.3). Reuses the existing device transport for auth
/// (keyring passwords, known-hosts TOFU) — see `remote::transport`.
pub async fn connect_ssh_broker(
    identity: &ClientIdentity,
    host_stub: PairedHost,
    endpoint: &Endpoint,
) -> Result<ProtocolConnection, String> {
    let _ = identity;
    let broker = endpoint
        .broker_path
        .clone()
        .unwrap_or_else(|| "mygitui".into());
    // The russh channel plumbing lives in remote::transport::DeviceSession;
    // opening a raw exec channel outside a Device profile needs the same
    // auth material. We spawn the system ssh client as a documented
    // fallback when available, which honors the user's ssh-agent/config.
    let host = endpoint
        .ssh_host
        .clone()
        .ok_or("ssh endpoint needs ssh_host")?;
    let user = endpoint.ssh_user.clone();
    let target = match &user {
        Some(u) => format!("{u}@{host}"),
        None => host,
    };
    let mut cmd = crate::process::tokio_command("ssh");
    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
        &target,
        &broker,
        "host",
        "broker",
    ])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("spawn ssh: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("ssh stdin")?;
    let mut stdout = child.stdout.take().ok_or("ssh stdout")?;
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Ok(bytes) = encode_frame(&frame) {
                if stdin.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    dec.feed(&buf[..n]);
                    loop {
                        match dec.next_frame() {
                            Ok(Some(frame)) => {
                                if ctx.send(frame).await.is_err() {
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
    connect_over_channels(identity, host_stub, tx, crx, "paired").await
}

async fn connect_over_channels(
    identity: &ClientIdentity,
    host_stub: PairedHost,
    tx: mpsc::Sender<Frame>,
    mut rx: mpsc::Receiver<Frame>,
    auth_mode: &str,
) -> Result<ProtocolConnection, String> {
    // Handshake runs on the raw channel first (Hello/HELLO acks must not go
    // through the Response router).
    let hello = Hello {
        protocol: crate::mgp::ProtocolVersion {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        },
        client_id: identity.client_id.clone(),
        client_name: identity.name(),
        auth_mode: auth_mode.to_string(),
        signature: None,
        pubkey_ed25519: Some(identity.public_key_b64()),
    };
    let ack_frame = frame_json(crate::mgp::kind::HELLO, 0, &hello).map_err(|e| e.to_string())?;
    tx.send(ack_frame)
        .await
        .map_err(|_| "connection closed during handshake".to_string())?;
    let mut ack = recv_hello_ack(&mut rx).await?;
    if let Some(nonce_hex) = ack.auth_challenge.clone() {
        // Paired mode: sign the host nonce, retry Hello with signature.
        let nonce = super::identity::unhex(&nonce_hex)?;
        let sig = identity.sign_hex(&nonce);
        let hello2 = Hello {
            signature: Some(sig),
            ..hello.clone()
        };
        let f2 = frame_json(crate::mgp::kind::HELLO, 0, &hello2).map_err(|e| e.to_string())?;
        tx.send(f2)
            .await
            .map_err(|_| "connection closed during handshake".to_string())?;
        ack = recv_hello_ack(&mut rx).await?;
    }
    // Fingerprint hard-check against the pin (spec 07.3): a changed Host key
    // fingerprint blocks until re-pair.
    if !host_stub.fingerprint.is_empty() && ack.fingerprint != host_stub.fingerprint {
        return Err(format!(
            "host fingerprint changed (pinned {}, got {}); re-pair required",
            host_stub.fingerprint, ack.fingerprint
        ));
    }
    // Response router for the rest of the connection lifetime.
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let pending2 = pending.clone();
    let streams: StreamMap = Arc::new(Mutex::new(HashMap::new()));
    let streams2 = streams.clone();
    let (ev_tx, ev_rx) = mpsc::channel::<crate::mgp::Event>(1024);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if frame.kind == crate::mgp::kind::EVENT {
                if let Ok(event) = parse_json::<crate::mgp::Event>(&frame) {
                    let _ = ev_tx.try_send(event);
                }
                continue;
            }
            if frame.kind == crate::mgp::kind::STREAM_DATA
                || frame.kind == crate::mgp::kind::STREAM_CLOSE
            {
                let closing = frame.kind == crate::mgp::kind::STREAM_CLOSE;
                let sink = if closing {
                    streams2.lock().remove(&frame.id)
                } else {
                    streams2.lock().get(&frame.id).cloned()
                };
                if let (Some(sink), Some(event)) = (sink, StreamEvent::parse(&frame)) {
                    let _ = sink.send(event);
                }
                continue;
            }
            if frame.kind == crate::mgp::kind::RESPONSE {
                let resp: Response = match parse_json(&frame) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                if let Some(sender) = pending2.lock().remove(&frame.id) {
                    let value = if resp.ok {
                        Ok(resp.result.unwrap_or(Value::Null))
                    } else {
                        let e = resp.error.unwrap_or(crate::mgp::ResponseErr {
                            code: "engine".into(),
                            message: "error".into(),
                            detail: None,
                        });
                        Err(format_response_error(&e))
                    };
                    let _ = sender.send(value);
                }
            }
            // Other frame kinds (Ping/Pong) need no client action.
        }
        let mut map = pending2.lock();
        for (_, sender) in map.drain() {
            let _ = sender.send(Err("connection closed".into()));
        }
        drop(map);
        for (_, sink) in streams2.lock().drain() {
            let _ = sink.send(StreamEvent::Close {
                reason: "error".into(),
                message: Some("connection closed".into()),
            });
        }
    });
    Ok(ProtocolConnection {
        tx,
        pending,
        next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        hello_ack: ack,
        host: host_stub,
        event_rx: Mutex::new(Some(ev_rx)),
        streams,
    })
}

/// Formats a daemon error for the Tauri boundary: errors carrying
/// structured `detail` (forge pass-through) cross as the standard
/// `mygitui_error` envelope JSON — the FE rebuilds typed errors from
/// it, detail included — while everything else keeps the legacy
/// `"{code}: {message}"` string.
pub(crate) fn format_response_error(e: &crate::mgp::ResponseErr) -> String {
    match &e.detail {
        Some(detail) if detail["mygitui_error"] == 1 && detail["recovery"].is_object() => {
            detail.to_string()
        }
        Some(detail) => {
            let detail = match detail {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let code = match e.code.as_str() {
                "forge" => crate::engine::types::ErrCode::Forge,
                "cancelled" => crate::engine::types::ErrCode::Cancelled,
                "cli" => crate::engine::types::ErrCode::Cli,
                "invalid" => crate::engine::types::ErrCode::Invalid,
                "not_found" => crate::engine::types::ErrCode::NotFound,
                "unsupported" => crate::engine::types::ErrCode::Unsupported,
                "timeout" => crate::engine::types::ErrCode::Timeout,
                "io" => crate::engine::types::ErrCode::Io,
                _ => crate::engine::types::ErrCode::Engine,
            };
            crate::engine::types::IpcErrorEnvelope::new(code, e.message.clone())
                .with_detail(detail)
                .to_json()
        }
        None => format!("{}: {}", e.code, e.message),
    }
}

async fn recv_hello_ack(rx: &mut mpsc::Receiver<Frame>) -> Result<HelloAck, String> {
    let frame = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .map_err(|_| "handshake timeout".to_string())?
        .ok_or_else(|| "connection closed during handshake".to_string())?;
    if frame.kind == crate::mgp::kind::RESPONSE {
        let resp: Response = parse_json(&frame).map_err(|e| e.to_string())?;
        let msg = resp
            .error
            .map(|e| format!("{}: {}", e.code, e.message))
            .unwrap_or_else(|| "hello refused".into());
        return Err(msg);
    }
    parse_json::<HelloAck>(&frame).map_err(|e| e.to_string())
}

/// Try all endpoints of a paired Host in spec order; first success wins.
/// Mid-Session switch = new connection + `session.resume` (03.4).
pub async fn connect_host(
    identity: &ClientIdentity,
    host: &PairedHost,
) -> Result<ProtocolConnection, String> {
    let mut last_err = String::new();
    for ep in host.ordered_endpoints(false) {
        let attempt = match ep.transport {
            TransportKind::Local => connect_local(identity, host.clone()).await,
            TransportKind::Tcp => {
                let addr = ep.address.clone().unwrap_or_else(|| "127.0.0.1".into());
                let port = ep.port.unwrap_or(crate::host::daemon::DEFAULT_TCP_PORT);
                // SPKI pin hard-fail when a pin was captured at pairing
                // (spec 02 §4.2/07 §6); capture-only on first contact.
                let (cfg, _captured) = pinned_client_config(host.tls_spki_pin.clone());
                connect_tcp_ws(identity, host.clone(), &addr, port, Some(cfg)).await
            }
            TransportKind::Ssh => connect_ssh_broker(identity, host.clone(), &ep).await,
            TransportKind::Relay => connect_relay(identity, host.clone()).await,
        };
        match attempt {
            Ok(conn) => return Ok(conn),
            Err(e) => last_err = e,
        }
    }
    Err(format!(
        "host {} unreachable on all endpoints: {last_err}",
        host.display_name
    ))
}

/// Relay client: WSS control + join, then Noise XX over the forwarded
/// binary pipe, then MGP inside (spec 02.4.4). Desktop only.
pub async fn connect_relay(
    identity: &ClientIdentity,
    host: PairedHost,
) -> Result<ProtocolConnection, String> {
    let relay_url = host
        .relay_url
        .clone()
        .ok_or("relay endpoint needs relay_url")?;
    let host_pubkey = super::identity::unb64(&host.host_pubkey_b64)?;
    let rendezvous = super::relay::rendezvous_id(&host_pubkey);
    let (stream, _) = tokio_tungstenite::connect_async(&relay_url)
        .await
        .map_err(|e| format!("relay connect: {e}"))?;
    let (mut sink, mut source) = stream.split();
    let join = format!(
        r#"{{"t":"join","role":"client","rendezvousId":"{rendezvous}","clientId":"{}"}}"#,
        identity.client_id
    );
    sink.send(Message::Text(join.into()))
        .await
        .map_err(|e| e.to_string())?;
    // Wait for introduce.
    let mut conn_id: Option<String> = None;
    while let Some(next) = source.next().await {
        if let Ok(Message::Text(text)) = next {
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if v["t"] == "introduce" {
                conn_id = v["connId"].as_str().map(str::to_string);
                break;
            }
            if v["t"] == "error" {
                return Err(format!(
                    "relay: {}",
                    v["error"].as_str().unwrap_or("host_offline")
                ));
            }
        }
    }
    let conn_id = conn_id.ok_or("relay did not introduce a connection")?;
    // Noise XX handshake over the binary pipe.
    let client_seed = identity_seed(identity)?;
    let mut initiator = super::relay::NoiseTunnel::initiator(&client_seed, &host_pubkey)
        .map_err(|e| format!("noise: {e}"))?;
    // msg1
    let mut hs_buf = vec![0u8; 65535];
    let n = initiator
        .write_handshake(b"", &mut hs_buf)
        .map_err(|e| e.to_string())?;
    sink.send(Message::Binary(
        super::relay::envelope(&conn_id, &hs_buf[..n]).into(),
    ))
    .await
    .map_err(|e| e.to_string())?;
    // msg2 (enveloped by the Relay's routing layer)
    let mut in_buf = vec![0u8; 65535];
    let msg2_raw = next_binary(&mut source).await?;
    let (_env_conn, msg2) = super::relay::unwrap_envelope(&msg2_raw)
        .ok_or("relay envelope missing on handshake message")?;
    let msg2 = msg2.to_vec();
    initiator
        .read_handshake(&msg2, &mut in_buf)
        .map_err(|e| e.to_string())?;
    // msg3
    let n = initiator
        .write_handshake(b"", &mut hs_buf)
        .map_err(|e| e.to_string())?;
    sink.send(Message::Binary(
        super::relay::envelope(&conn_id, &hs_buf[..n]).into(),
    ))
    .await
    .map_err(|e| e.to_string())?;
    if !initiator.is_handshake_finished() {
        return Err("noise handshake did not finish".into());
    }
    initiator
        .verify_pinned()
        .map_err(|e| format!("relay impersonation suspected: {e}"))?;
    // MGP frames inside Noise transport messages (chunked ≤65,535 B).
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    let tunnel = Arc::new(Mutex::new(initiator));
    let tunnel_w = tunnel.clone();
    let _conn_id_w = conn_id.clone();
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Ok(body) = encode_frame(&frame) {
                for chunk in body.chunks(60_000) {
                    let mut enc = vec![0u8; 65535];
                    let res = {
                        let mut t = tunnel_w.lock();
                        t.encrypt(chunk, &mut enc)
                    };
                    if let Ok(n) = res {
                        let wrapped = super::relay::envelope(&_conn_id_w, &enc[..n]);
                        if sink.send(Message::Binary(wrapped.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    let tunnel_r = tunnel.clone();
    tokio::spawn(async move {
        let mut dec = FrameDecoder::new();
        while let Some(next) = source.next().await {
            match next {
                Ok(Message::Binary(data)) => {
                    let Some((_c, payload)) = super::relay::unwrap_envelope(&data) else {
                        continue;
                    };
                    let mut plain = vec![0u8; 65535];
                    let res = {
                        let mut t = tunnel_r.lock();
                        t.decrypt(payload, &mut plain)
                    };
                    if let Ok(n) = res {
                        dec.feed(&plain[..n]);
                        loop {
                            match dec.next_frame() {
                                Ok(Some(frame)) => {
                                    if ctx.send(frame).await.is_err() {
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => return,
                            }
                        }
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    });
    connect_over_channels(identity, host, tx, crx, "paired").await
}

async fn next_binary<S>(source: &mut S) -> Result<Vec<u8>, String>
where
    S: futures_util::StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    while let Some(next) = source.next().await {
        match next {
            Ok(Message::Binary(data)) => return Ok(data.to_vec()),
            Ok(Message::Close(_)) | Err(_) => break,
            _ => continue,
        }
    }
    Err("relay stream ended during handshake".into())
}

fn identity_seed(identity: &ClientIdentity) -> Result<[u8; 32], String> {
    identity.inner.raw_seed()
}

/// Host-side outbound Relay loop (spec 02.4.4): register rendezvous, accept
/// introductions, run Noise responder + daemon connection handling.
pub async fn relay_host_loop(daemon: Arc<Daemon>, relay_url: String) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match relay_host_once(daemon.clone(), &relay_url).await {
            Ok(()) => {}
            Err(e) => tracing::debug!("relay host loop: {e}"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn relay_host_once(daemon: Arc<Daemon>, relay_url: &str) -> Result<(), String> {
    let rendezvous = super::relay::rendezvous_id(daemon.identity.public_key());
    let (stream, _) = tokio_tungstenite::connect_async(relay_url)
        .await
        .map_err(|e| format!("relay connect: {e}"))?;
    let (sink, mut source) = stream.split();
    let sink = Arc::new(tokio::sync::Mutex::new(sink));
    {
        let mut guard = sink.lock().await;
        let reg =
            format!(r#"{{"t":"register","role":"host","rendezvousId":"{rendezvous}","proto":1}}"#);
        guard
            .send(Message::Text(reg.into()))
            .await
            .map_err(|e| e.to_string())?;
    }
    // Multi-introduction serving (spec 02.4.4): the control socket stays
    // registered while any number of client sessions run concurrently.
    // Data-plane messages arrive enveloped by connId and are demultiplexed
    // to per-session inbound channels; each introduction runs its own
    // Noise handshake + daemon connection handler task.
    let mut conns: HashMap<String, mpsc::Sender<Vec<u8>>> = HashMap::new();
    while let Some(next) = source.next().await {
        match next {
            Ok(Message::Text(text)) => {
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                match v["t"].as_str() {
                    Some("introduce") => {
                        let conn_id = v["connId"].as_str().unwrap_or("").to_string();
                        let client_id = v["clientId"].as_str().unwrap_or("").to_string();
                        if conn_id.is_empty() {
                            continue;
                        }
                        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(128);
                        conns.insert(conn_id.clone(), in_tx);
                        let daemon2 = daemon.clone();
                        let sink2 = sink.clone();
                        tokio::spawn(async move {
                            let _ = serve_relay_session(daemon2, conn_id, client_id, sink2, in_rx)
                                .await;
                        });
                    }
                    Some("close") => {
                        if let Some(cid) = v["connId"].as_str() {
                            conns.remove(cid);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Message::Binary(data)) => {
                if let Some((conn_id, payload)) = super::relay::unwrap_envelope(&data) {
                    if let Some(tx) = conns.get(&conn_id) {
                        let _ = tx.try_send(payload.to_vec());
                    }
                }
            }
            Ok(Message::Close(_)) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(())
}

type RelaySinkArc = Arc<
    tokio::sync::Mutex<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
    >,
>;

async fn relay_send(sink: &RelaySinkArc, conn_id: &str, payload: &[u8]) -> Result<(), String> {
    // Stamp the routing envelope: the Relay routes host->client by it
    // (metadata only; the Noise payload stays opaque).
    let wrapped = super::relay::envelope(conn_id, payload);
    let mut guard = sink.lock().await;
    guard
        .send(Message::Binary(wrapped.into()))
        .await
        .map_err(|e| e.to_string())
}

async fn next_chunk(rx: &mut mpsc::Receiver<Vec<u8>>) -> Result<Vec<u8>, String> {
    rx.recv()
        .await
        .ok_or_else(|| "relay session channel closed".to_string())
}

/// One Relay-introduced client session: Noise XX handshake (pinned when
/// the client is already paired, unpinned+pair.begin-bound otherwise),
/// then MGP frames inside Noise transport messages bridged into the
/// daemon connection handler (spec 02.4.4). Runs concurrently with other
/// introductions on the same control socket.
async fn serve_relay_session(
    daemon: Arc<Daemon>,
    conn_id: String,
    client_id: String,
    sink: RelaySinkArc,
    mut inbound: mpsc::Receiver<Vec<u8>>,
) -> Result<(), String> {
    let local_seed = daemon.identity.raw_seed()?;
    let pinned_pubkey = daemon
        .pairing
        .get(&client_id)
        .and_then(|rec| super::identity::unb64(&rec.pubkey_b64).ok())
        .filter(|b| b.len() == 32);
    let mut responder = match &pinned_pubkey {
        Some(pubkey) => super::relay::NoiseTunnel::responder(&local_seed, pubkey)?,
        None => super::relay::NoiseTunnel::responder_unpinned(&local_seed)?,
    };
    // XX: msg1 (initiator -> responder)
    let msg1 = next_chunk(&mut inbound).await?;
    let mut hs_buf = vec![0u8; 65535];
    responder.read_handshake(&msg1, &mut hs_buf)?;
    // msg2 (responder -> initiator)
    let n = responder.write_handshake(b"", &mut hs_buf)?;
    relay_send(&sink, &conn_id, &hs_buf[..n]).await?;
    // msg3 (initiator -> responder)
    let msg3 = next_chunk(&mut inbound).await?;
    responder.read_handshake(&msg3, &mut hs_buf)?;
    if !responder.is_handshake_finished() {
        return Err("relay noise handshake did not finish".into());
    }
    if pinned_pubkey.is_some() {
        responder.verify_pinned()?;
    }
    let peer_x = responder.remote_pubkey();
    let tunnel = Arc::new(Mutex::new(responder));
    // MGP length-prefixed frames inside Noise transport messages,
    // chunked to <=65,000-byte plaintexts (Noise message limit).
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    let tunnel_w = tunnel.clone();
    let sink_w = sink.clone();
    let conn_w = conn_id.clone();
    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let Ok(bytes) = encode_frame(&frame) else {
                continue;
            };
            for chunk in bytes.chunks(65_000) {
                let mut enc = vec![0u8; 65535];
                let res = {
                    let mut t = tunnel_w.lock();
                    t.encrypt(chunk, &mut enc)
                };
                match res {
                    Ok(n) => {
                        if relay_send(&sink_w, &conn_w, &enc[..n]).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        }
    });
    let tunnel_r = tunnel.clone();
    let reader = tokio::spawn(async move {
        let mut dec = FrameDecoder::new();
        while let Some(data) = inbound.recv().await {
            let mut plain = vec![0u8; 65535];
            let res = {
                let mut t = tunnel_r.lock();
                t.decrypt(&data, &mut plain)
            };
            if let Ok(n) = res {
                dec.feed(&plain[..n]);
                loop {
                    match dec.next_frame() {
                        Ok(Some(frame)) => {
                            if ctx.send(frame).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => return,
                    }
                }
            }
        }
    });
    crate::host::daemon::handle_connection(daemon, crx, tx, "relay", peer_x).await;
    reader.abort();
    writer.abort();
    Ok(())
}

// ---------------------------------------------------------------------------
// Pinned-cert TLS for direct-TCP pairing (spec 02.4.2/07.3): first contact
// captures the SPKI fingerprint for out-of-band comparison; paired traffic
// hard-fails on any change until re-pair.
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct PinnedCertVerifier {
    pub expected_pin: Option<String>,
    pub captured: Arc<Mutex<Option<String>>>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let pin = super::identity::sha256_hex(end_entity.as_ref());
        *self.captured.lock() = Some(pin.clone());
        if let Some(expected) = &self.expected_pin {
            if !expected.is_empty() && expected != &pin {
                return Err(rustls::Error::General(format!(
                    "tls pin mismatch: expected {expected}, got {pin}"
                )));
            }
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_handshake_signature(message, cert.as_ref(), dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_handshake_signature(message, cert.as_ref(), dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        use rustls::SignatureScheme::*;
        vec![
            ED25519,
            ECDSA_NISTP256_SHA256,
            ECDSA_NISTP384_SHA384,
            RSA_PSS_SHA256,
            RSA_PSS_SHA384,
            RSA_PSS_SHA512,
            RSA_PKCS1_SHA256,
            RSA_PKCS1_SHA384,
            RSA_PKCS1_SHA512,
        ]
    }
}

/// Verify a TLS handshake signature against the cert's SPKI public key.
/// The daemon issues ECDSA P-256 certs; Ed25519/RSA schemes are handled for
/// completeness (public-key bytes extracted from the SPKI BIT STRING).
fn verify_handshake_signature(
    message: &[u8],
    cert_der: &[u8],
    dss: &rustls::DigitallySignedStruct,
) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
    use rustls::SignatureScheme;
    let pubkey = extract_spki_pubkey(cert_der).ok_or(rustls::Error::InvalidCertificate(
        rustls::CertificateError::BadEncoding,
    ))?;
    // TLS 1.3 ECDSA signatures are raw P1363; TLS 1.2 carries DER. Try
    // the representation matching the scheme, then the other.
    let (fixed, asn1): (
        &'static dyn ring::signature::VerificationAlgorithm,
        Option<&'static dyn ring::signature::VerificationAlgorithm>,
    ) = match dss.scheme {
        SignatureScheme::ED25519 => (&ring::signature::ED25519, None),
        SignatureScheme::ECDSA_NISTP256_SHA256 => (
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            Some(&ring::signature::ECDSA_P256_SHA256_ASN1),
        ),
        SignatureScheme::ECDSA_NISTP384_SHA384 => (
            &ring::signature::ECDSA_P384_SHA384_FIXED,
            Some(&ring::signature::ECDSA_P384_SHA384_ASN1),
        ),
        SignatureScheme::RSA_PSS_SHA256 => (&ring::signature::RSA_PSS_2048_8192_SHA256, None),
        SignatureScheme::RSA_PSS_SHA384 => (&ring::signature::RSA_PSS_2048_8192_SHA384, None),
        SignatureScheme::RSA_PSS_SHA512 => (&ring::signature::RSA_PSS_2048_8192_SHA512, None),
        SignatureScheme::RSA_PKCS1_SHA256 => (&ring::signature::RSA_PKCS1_2048_8192_SHA256, None),
        SignatureScheme::RSA_PKCS1_SHA384 => (&ring::signature::RSA_PKCS1_2048_8192_SHA384, None),
        SignatureScheme::RSA_PKCS1_SHA512 => (&ring::signature::RSA_PKCS1_2048_8192_SHA512, None),
        _ => {
            return Err(rustls::Error::General(
                "unsupported signature scheme".into(),
            ))
        }
    };
    let key = ring::signature::UnparsedPublicKey::new(fixed, &pubkey);
    let signature = dss.signature();
    let verified = key.verify(message, signature).is_ok()
        || asn1
            .map(|a| {
                ring::signature::UnparsedPublicKey::new(a, &pubkey)
                    .verify(message, signature)
                    .is_ok()
            })
            .unwrap_or(false);
    if !verified {
        return Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadSignature,
        ));
    }
    Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
}

/// Minimal DER walk: Certificate → tbsCertificate → subjectPublicKeyInfo →
/// BIT STRING contents (skipping the unused-bits byte).
fn extract_spki_pubkey(der: &[u8]) -> Option<Vec<u8>> {
    let tbs = first_child_content(der)?;
    // Scan tbsCertificate children for the subjectPublicKeyInfo SEQ: it is
    // the SEQ whose second child is a BIT STRING (signature/issuer/subject
    // SEQUENCEs never have that shape). Index-based walking breaks on the
    // optional [0] version field.
    let mut offset = 0usize;
    while let Some((tag, start, len)) = next_tlv(tbs, offset) {
        if tag == 0x30 {
            if let Some(bitstr) = bit_string_content(&tbs[start..start + len]) {
                return Some(bitstr);
            }
        }
        offset = start + len;
        if offset >= tbs.len() {
            break;
        }
    }
    None
}

fn bit_string_content(seq_content: &[u8]) -> Option<Vec<u8>> {
    let mut offset = 0usize;
    let mut second = false;
    while let Some((tag, start, len)) = next_tlv(seq_content, offset) {
        if second && tag == 0x03 {
            let content = &seq_content[start..start + len];
            if !content.is_empty() && content[0] == 0 {
                return Some(content[1..].to_vec());
            }
            return None;
        }
        second = true;
        offset = start + len;
    }
    None
}

/// Content bytes of the first child TLV inside a DER SEQUENCE.
fn first_child_content(der: &[u8]) -> Option<&[u8]> {
    let (_tag, start, len) = next_tlv(der, 0)?;
    let inner = &der[start..start + len];
    let (_t2, s2, l2) = next_tlv(inner, 0)?;
    Some(&inner[s2..s2 + l2])
}

/// Parse one DER TLV at `offset`: (tag, content_start, content_len).
fn next_tlv(buf: &[u8], offset: usize) -> Option<(u8, usize, usize)> {
    if offset + 2 > buf.len() {
        return None;
    }
    let tag = buf[offset];
    let mut pos = offset + 1;
    let first_len = buf[pos];
    pos += 1;
    let len = if first_len & 0x80 == 0 {
        first_len as usize
    } else {
        let nbytes = (first_len & 0x7f) as usize;
        if nbytes == 0 || nbytes > 4 || pos + nbytes > buf.len() {
            return None;
        }
        let mut v = 0usize;
        for i in 0..nbytes {
            v = (v << 8) | buf[pos + i] as usize;
        }
        pos += nbytes;
        v
    };
    if pos + len > buf.len() {
        return None;
    }
    Some((tag, pos, len))
}

pub fn pinned_client_config(
    expected_pin: Option<String>,
) -> (Arc<rustls::ClientConfig>, Arc<Mutex<Option<String>>>) {
    let captured = Arc::new(Mutex::new(None));
    let verifier = Arc::new(PinnedCertVerifier {
        expected_pin,
        captured: captured.clone(),
    });
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls provider protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    (Arc::new(config), captured)
}

/// Connect with SPKI pinning; returns (connection, captured pin). When
/// `expected_pin` is None the cert is accepted and its pin returned for
/// out-of-band comparison (pairing first contact).
pub async fn connect_tcp_ws_pinned(
    identity: &ClientIdentity,
    host_stub: PairedHost,
    address: &str,
    port: u16,
    expected_pin: Option<String>,
    auth_mode: &str,
) -> Result<(ProtocolConnection, Option<String>), String> {
    let (config, captured) = pinned_client_config(expected_pin);
    let url = tcp_ws_url(address, port)?;
    let connector = tokio_tungstenite::Connector::Rustls(config.clone());
    let (stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(&url, None, true, Some(connector))
            .await
            .map_err(|e| format!("connect {url}: {e}"))?;
    let (mut sink, mut source) = stream.split();
    let (tx, mut rx) = mpsc::channel::<Frame>(256);
    let (ctx, crx) = mpsc::channel::<Frame>(256);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if let Ok(body) = encode_body(&frame) {
                if sink.send(Message::Binary(body.into())).await.is_err() {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some(next) = source.next().await {
            match next {
                Ok(Message::Binary(data)) => {
                    if let Ok(frame) = decode_body(&data) {
                        if ctx.send(frame).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    });
    let conn = connect_over_channels(identity, host_stub, tx, crx, auth_mode).await?;
    let pin = captured.lock().clone();
    Ok((conn, pin))
}

/// True when the machine at `address:port` completes a TLS handshake
/// presenting the certificate `pin` names; nothing is sent over the
/// connection and no identity is needed. An announcement on the LAN is
/// anyone's to make, the certificate is not: this is what discovery
/// checks before re-pointing a paired Host's endpoint at an address.
pub async fn presents_pinned_certificate(address: &str, port: u16, pin: &str) -> bool {
    if pin.is_empty() {
        return false;
    }
    let (config, _captured) = pinned_client_config(Some(pin.to_string()));
    let handshake = async {
        let tcp = tokio::net::TcpStream::connect((address, port))
            .await
            .map_err(|e| e.to_string())?;
        let server_name = rustls::pki_types::ServerName::try_from(address.to_string())
            .map_err(|e| e.to_string())?;
        tokio_rustls::TlsConnector::from(config)
            .connect(server_name, tcp)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    match tokio::time::timeout(super::discovery::VERIFY_TIMEOUT, handshake).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::debug!(address, port, error = %e, "pinned certificate check refused");
            false
        }
        Err(_) => false,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Loopback stand-ins for a Host on the LAN, for the tests that
    //! check a certificate before trusting an address.

    use std::sync::Arc;

    /// A loopback TLS server on `bind`, presenting a freshly generated
    /// certificate; answers handshakes only. Returns its port and the pin
    /// Clients would hold for it.
    pub(crate) async fn tls_host_on(bind: std::net::IpAddr) -> (u16, String) {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(&key_pair)
            .unwrap();
        let pin = super::super::identity::tls_spki_fingerprint(&cert.pem());
        // Named provider: the daemon installs the process default only
        // when it serves, which these tests do not wait for.
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(
                cert.der().as_ref().to_vec(),
            )],
            rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
                key_pair.serialize_der(),
            )),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind((bind, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = acceptor.accept(stream).await;
            }
        });
        (port, pin)
    }

    /// [`tls_host_on`] on the IPv4 loopback.
    pub(crate) async fn tls_host() -> (u16, String) {
        tls_host_on(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)).await
    }

    /// A loopback port that accepts TCP connections and then closes them,
    /// offering no certificate.
    pub(crate) async fn plain_listener() -> u16 {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        port
    }

    /// A loopback port nothing listens on.
    pub(crate) fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    /// `hosts.json` resolves through the environment: a scratch dir, held
    /// under the env lock (`HOST_ENV_TEST_LOCK`) for as long as this lives.
    pub(crate) struct ScratchHosts {
        dir: std::path::PathBuf,
        _env: parking_lot::MutexGuard<'static, ()>,
    }

    impl ScratchHosts {
        pub(crate) fn new(tag: &str) -> Self {
            let env = crate::host::HOST_ENV_TEST_LOCK.lock();
            let dir =
                std::env::temp_dir().join(format!("mygitui-hosts-{tag}-{}", std::process::id()));
            std::env::set_var("MYGITUI_CLIENT_DATA", &dir);
            ScratchHosts { dir, _env: env }
        }
    }

    impl Drop for ScratchHosts {
        fn drop(&mut self) {
            std::env::remove_var("MYGITUI_CLIENT_DATA");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) fn paired(host_id: &str) -> super::PairedHost {
        super::PairedHost {
            host_id: host_id.into(),
            display_name: "Paired".into(),
            fingerprint: "AB12-CD34-EF56-0078".into(),
            endpoints: Vec::new(),
            host_pubkey_b64: String::new(),
            tls_spki_pin: None,
            paired_at: String::new(),
            relay_url: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[tokio::test]
    async fn a_pinned_check_passes_only_for_the_certificate_it_names() {
        let (port, pin) = tls_host().await;
        assert!(presents_pinned_certificate("127.0.0.1", port, &pin).await);
        assert!(!presents_pinned_certificate("127.0.0.1", port, &"0".repeat(64)).await);
        // No pin: nothing to check the certificate against.
        assert!(!presents_pinned_certificate("127.0.0.1", port, "").await);
    }

    #[tokio::test]
    async fn a_pinned_check_refuses_an_address_that_is_not_the_host() {
        let other_pin = "1".repeat(64);
        let plain = plain_listener().await;
        assert!(!presents_pinned_certificate("127.0.0.1", plain, &other_pin).await);
        assert!(!presents_pinned_certificate("127.0.0.1", closed_port(), &other_pin).await);
    }

    #[test]
    fn a_tcp_url_brackets_ipv6_and_refuses_what_a_url_would_read_differently() {
        assert_eq!(
            tcp_ws_url("192.168.1.10", 9410).unwrap(),
            "wss://192.168.1.10:9410/mgp"
        );
        assert_eq!(
            tcp_ws_url("my-pc.local.", 9410).unwrap(),
            "wss://my-pc.local.:9410/mgp"
        );
        // Bare or bracketed, the dial is the same.
        assert_eq!(
            tcp_ws_url("fd00::5", 9410).unwrap(),
            "wss://[fd00::5]:9410/mgp"
        );
        assert_eq!(
            tcp_ws_url("[fd00::5]", 9410).unwrap(),
            tcp_ws_url("fd00::5", 9410).unwrap()
        );
        for not_an_address in [
            "",
            "a b",
            "host/path",
            "host?x",
            "host#f",
            // A URL dials the machine after the `@`, not the one shown.
            "shown@other",
            "[::1",
            "::1]",
            "user@[::1]",
        ] {
            assert!(
                tcp_ws_url(not_an_address, 9410).is_err(),
                "{not_an_address:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_host_at_an_ipv6_literal_is_reached_through_its_bracketed_url() {
        // A machine without an IPv6 loopback has nothing to test here.
        let Ok(probe) = tokio::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).await
        else {
            return;
        };
        drop(probe);
        let (port, pin) = tls_host_on(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)).await;
        let (config, captured) = pinned_client_config(Some(pin));
        let url = tcp_ws_url("::1", port).unwrap();
        assert_eq!(url, format!("wss://[::1]:{port}/mgp"));
        // The server answers handshakes only, so the WebSocket upgrade
        // fails after it — but past the URL parse, the TCP connect and
        // the pinned TLS handshake, which is what the bracketing is for.
        let upgrade = tokio_tungstenite::connect_async_tls_with_config(
            &url,
            None,
            true,
            Some(tokio_tungstenite::Connector::Rustls(config)),
        )
        .await;
        assert!(
            upgrade.is_err(),
            "a handshake-only server completes no upgrade"
        );
        assert!(
            captured.lock().is_some(),
            "the TLS handshake did not complete against the pinned certificate"
        );
    }

    #[test]
    fn hosts_edits_are_one_load_change_save() {
        let _scratch = ScratchHosts::new("edit");
        upsert_host(paired("h1"));
        upsert_host(paired("h2"));
        let removed = edit_hosts(|hosts| {
            hosts.retain(|h| h.host_id != "h2");
            true
        });
        assert_eq!(removed, Ok(true));
        assert_eq!(
            with_hosts(|hosts| hosts.iter().map(|h| h.host_id.clone()).collect::<Vec<_>>()),
            ["h1"]
        );
        // An edit that changes nothing saves nothing.
        assert_eq!(edit_hosts(|_| false), Ok(false));
        assert!(remove_host("h1"));
        assert!(!remove_host("h1"));
        assert!(load_hosts().is_empty());
    }

    #[test]
    fn concurrent_edits_each_land() {
        let _scratch = ScratchHosts::new("concurrent");
        upsert_host(paired("base"));
        let edits: Vec<_> = (0..8)
            .map(|i| std::thread::spawn(move || upsert_host(paired(&format!("h{i}")))))
            .collect();
        for edit in edits {
            edit.join().unwrap();
        }
        assert_eq!(load_hosts().len(), 9);
    }

    #[test]
    fn endpoint_order_local_tcp_ssh_relay() {
        let host = PairedHost {
            host_id: "h1".into(),
            display_name: "H".into(),
            fingerprint: "F".into(),
            endpoints: vec![
                Endpoint {
                    transport: TransportKind::Relay,
                    address: None,
                    port: None,
                    socket_path: None,
                    ssh_host: None,
                    ssh_user: None,
                    broker_path: None,
                    ssh_alias: None,
                },
                Endpoint {
                    transport: TransportKind::Ssh,
                    address: None,
                    port: None,
                    socket_path: None,
                    ssh_host: Some("h".into()),
                    ssh_user: None,
                    broker_path: None,
                    ssh_alias: None,
                },
                Endpoint {
                    transport: TransportKind::Tcp,
                    address: Some("192.0.2.10".into()),
                    port: Some(9410),
                    socket_path: None,
                    ssh_host: None,
                    ssh_user: None,
                    broker_path: None,
                    ssh_alias: None,
                },
                Endpoint {
                    transport: TransportKind::Local,
                    address: None,
                    port: None,
                    socket_path: Some("/run/host.sock".into()),
                    ssh_host: None,
                    ssh_user: None,
                    broker_path: None,
                    ssh_alias: None,
                },
            ],
            host_pubkey_b64: crate::host::identity::b64(&[1u8; 32]),
            tls_spki_pin: None,
            paired_at: crate::mgp::utc_now_iso(),
            relay_url: None,
        };
        let ordered: Vec<TransportKind> = host
            .ordered_endpoints(true)
            .iter()
            .map(|e| e.transport)
            .collect();
        assert_eq!(
            ordered,
            vec![
                TransportKind::Local,
                TransportKind::Tcp,
                TransportKind::Ssh,
                TransportKind::Relay
            ]
        );
        let remote: Vec<TransportKind> = host
            .ordered_endpoints(false)
            .iter()
            .map(|e| e.transport)
            .collect();
        assert_eq!(
            remote,
            vec![TransportKind::Tcp, TransportKind::Ssh, TransportKind::Relay]
        );
    }
}

/// LAN mDNS discovery lives in [`super::discovery`].
pub use super::discovery::DiscoveredHost;

#[cfg(test)]
mod relay_e2e_tests {
    use super::*;
    use std::time::Duration;

    // Holding the env lock across awaits is the point (see
    // `HOST_ENV_TEST_LOCK`); contenders are other test threads.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn relay_end_to_end_paired_session() {
        let _env_guard = crate::host::HOST_ENV_TEST_LOCK.lock();
        // Isolated dirs (identity/client stores resolve via env).
        let base = std::env::temp_dir().join(format!(
            "mygitui-relay-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let host_dir = base.join("host");
        let client_dir = base.join("client");
        std::env::set_var("MYGITUI_HOST_DATA", &host_dir);
        std::env::set_var("MYGITUI_CLIENT_DATA", &client_dir);

        // Relay server on a free port.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let bind = format!("127.0.0.1:{port}");
        let relay = super::super::relay::RelayServer::new();
        let bind2 = bind.clone();
        tokio::spawn(async move {
            let _ = relay.serve(&bind2).await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let relay_url = format!("ws://{bind}/v1");

        // Daemon with TCP off; identity under host_dir via env.
        let config = crate::host::daemon::DaemonConfig {
            data_dir: host_dir.clone(),
            tcp_port: 0,
            announce_mdns: false,
            relay_url: None,
        };
        let daemon = crate::host::daemon::Daemon::new(&config).unwrap();
        let daemon_for_relay = daemon.clone();
        let url_for_relay = relay_url.clone();
        tokio::spawn(async move {
            relay_host_loop(daemon_for_relay, url_for_relay).await;
        });
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Client identity + pre-paired record on the daemon (pinned path).
        let identity = ClientIdentity::load_or_create().unwrap();
        daemon
            .pairing
            .ensure_local(&identity.client_id, "relay-e2e", &identity.public_key_b64());

        let host_stub = PairedHost {
            host_id: daemon.identity.host_id(),
            display_name: "relay-host".into(),
            fingerprint: daemon.identity.fingerprint(),
            endpoints: vec![],
            host_pubkey_b64: daemon.identity.public_key_b64(),
            tls_spki_pin: None,
            paired_at: crate::mgp::utc_now_iso(),
            relay_url: Some(relay_url.clone()),
        };
        let conn =
            tokio::time::timeout(Duration::from_secs(15), connect_relay(&identity, host_stub))
                .await
                .expect("relay connect timeout")
                .expect("relay connect");
        let info = tokio::time::timeout(
            Duration::from_secs(10),
            conn.request("host.info", None, json!({})),
        )
        .await
        .expect("host.info timeout")
        .unwrap();
        assert_eq!(info["fingerprint"], daemon.identity.fingerprint());

        // Session open over the Noise tunnel.
        let repo_dir = std::env::temp_dir().join(format!(
            "mygitui-relay-repo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&repo_dir).unwrap();
        git2::Repository::init(&repo_dir).unwrap();
        let opened = conn
            .request(
                "session.open",
                None,
                json!({"path": repo_dir.to_string_lossy()}),
            )
            .await
            .unwrap();
        assert!(
            opened["sessionId"].as_str().is_some(),
            "session.open over relay: {opened}"
        );

        // Multi-introduction: a SECOND client connects over the same
        // daemon control socket while the first session stays live.
        let identity2 = {
            let dir2 = base.join("client2");
            std::env::set_var("MYGITUI_CLIENT_DATA", &dir2);
            let id2 = ClientIdentity::load_or_create().unwrap();
            std::env::set_var("MYGITUI_CLIENT_DATA", &client_dir);
            id2
        };
        assert_ne!(identity2.client_id, identity.client_id);
        daemon.pairing.ensure_local(
            &identity2.client_id,
            "relay-e2e-2",
            &identity2.public_key_b64(),
        );
        let host_stub2 = PairedHost {
            host_id: daemon.identity.host_id(),
            display_name: "relay-host".into(),
            fingerprint: daemon.identity.fingerprint(),
            endpoints: vec![],
            host_pubkey_b64: daemon.identity.public_key_b64(),
            tls_spki_pin: None,
            paired_at: crate::mgp::utc_now_iso(),
            relay_url: Some(relay_url.clone()),
        };
        let conn2 = tokio::time::timeout(
            Duration::from_secs(15),
            connect_relay(&identity2, host_stub2),
        )
        .await
        .expect("second relay connect timeout")
        .expect("second relay connect");
        let info2 = tokio::time::timeout(
            Duration::from_secs(10),
            conn2.request("host.info", None, json!({})),
        )
        .await
        .expect("host.info2 timeout")
        .unwrap();
        assert_eq!(info2["hostId"], daemon.identity.host_id());
        let info1_again = tokio::time::timeout(
            Duration::from_secs(10),
            conn.request("host.info", None, json!({})),
        )
        .await
        .expect("host.info1 again timeout")
        .unwrap();
        assert_eq!(info1_again["hostId"], daemon.identity.host_id());

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }
}

#[cfg(test)]
mod response_error_format_tests {
    use super::*;

    fn forge_detail() -> Value {
        json!({
            "kind": "RateLimited",
            "message": "slow down",
            "url": null,
            "http_status": 403,
            "request_id": "r1",
            "retry_after_seconds": 42,
            "rate_limit_reset_at": null,
        })
    }

    #[test]
    fn detail_bearing_errors_cross_as_envelope_json() {
        let err = crate::mgp::ResponseErr {
            code: "forge".into(),
            message: "RateLimited: slow down".into(),
            detail: Some(forge_detail()),
        };
        let wire = format_response_error(&err);
        let parsed: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed["mygitui_error"], json!(1));
        assert_eq!(parsed["code"], json!("forge"));
        assert_eq!(parsed["message"], json!("RateLimited: slow down"));
        let detail: Value = serde_json::from_str(parsed["detail"].as_str().unwrap()).unwrap();
        assert_eq!(detail["kind"], json!("RateLimited"));
        assert_eq!(detail["http_status"], json!(403));
        assert_eq!(detail["retry_after_seconds"], json!(42));
    }

    #[test]
    fn string_detail_passes_through_unchanged() {
        let raw = forge_detail().to_string();
        let err = crate::mgp::ResponseErr {
            code: "forge".into(),
            message: "RateLimited: slow down".into(),
            detail: Some(Value::String(raw.clone())),
        };
        let wire = format_response_error(&err);
        let parsed: Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed["detail"], json!(raw));
    }

    #[test]
    fn detail_less_errors_keep_legacy_format() {
        let err = crate::mgp::ResponseErr {
            code: "engine".into(),
            message: "boom".into(),
            detail: None,
        };
        assert_eq!(format_response_error(&err), "engine: boom");
    }
}
