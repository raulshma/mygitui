//! SSH session pool over russh: one multiplexed [`DeviceSession`] per
//! device, shared by every repo/panel working against that device.
//!
//! Threading model: the backend engines are synchronous (they run on
//! blocking threads under the per-repo op queue, exactly like the git2
//! engine) and bridge into the async russh world with
//! `tauri::async_runtime::block_on`.
//!
//! Concurrency: a russh `Handle` is not `Clone`, so the session's handle
//! lives behind an async RwLock — opening a channel only takes a shared
//! read lock (so any number of channel opens proceed at once), while a
//! re-dial or disconnect takes the write lock. Channels are independent
//! once opened, so a long `git log` never blocks the terminal or an SFTP
//! read on the same device. How many reads may be in flight per device is
//! bounded by [`DeviceSession::read_permits`], keeping the session's open
//! channels under the server's per-connection session cap.
//!
//! Reconnect: operations that fail to open a channel drop the cached handle
//! and re-dial once (full auth + host-key flow — a trusted host never
//! re-prompts). Auth secrets live in the OS keyring; a missing secret
//! prompts the FE through [`prompts`], with an optional "remember" that
//! writes back to the keyring.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::PrivateKeyWithHashAlg;
use russh::{Channel, ChannelMsg, Disconnect};
use serde::Serialize;
use tokio::sync::{watch, Mutex, RwLock, Semaphore};
use ts_rs::TS;

use super::hostkeys::{HostKeyStatus, HostKeyStore};
use super::profiles::{get_secret, set_secret, AuthKind, DeviceAuth, DeviceProfile};
use super::prompts::{
    self, describe_host_key, DeviceAuthRequestEvent, HostKeyRequestEvent, KIND_DEVICE_PASSWORD,
    KIND_SSH_PASSPHRASE,
};
use super::quoting::shell_quote;

/// Hard cap on a single dial (TCP + KEX + auth).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default cap for one remote command (git status/diff/log scale).
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(120);
/// Cap for network ops (fetch/pull/push) and big archives.
pub const LONG_EXEC_TIMEOUT: Duration = Duration::from_secs(900);
/// SSH-level keepalive probe interval.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Missed keepalives before the session is considered dead.
const KEEPALIVE_MAX: usize = 4;
/// Hard cap on buffered exec output (archive-scale responses); a command
/// producing more fails instead of exhausting host memory.
pub const MAX_EXEC_BYTES: usize = 256 * 1024 * 1024;
/// Per-line buffer cap when `capture_output` is false (`exec_stream_uncaptured`):
/// keeps newline-free or `\r`-only progress output from growing line buffers
/// without bound.
const MAX_UNCAPTURED_LINE_BYTES: usize = 64 * 1024;

/// Liveness watchdog hysteresis: consecutive closed observations (one per
/// [`WATCHDOG_TICK`]) required before the status flips to Disconnected.
/// A single blip — a tick racing an op's transparent re-dial — must not
/// flap the chip while every operation would reconnect successfully anyway.
const WATCHDOG_CLOSED_TICKS: u32 = 2;
/// Watchdog tick interval (one liveness probe per tick).
const WATCHDOG_TICK: Duration = Duration::from_secs(5);

/// Automatic reconnection: delay (seconds) before reconnect attempt
/// `attempt` (0-based). After the schedule is exhausted the cadence caps at
/// [`RECONNECT_BACKOFF_CAP_SECS`] forever — a powered-off device probes
/// every 30 s until it answers, the user disconnects or the device is
/// removed.
const RECONNECT_BACKOFF_SECS: [u64; 4] = [1, 2, 5, 10];
const RECONNECT_BACKOFF_CAP_SECS: u64 = 30;

/// Whether `consecutive_closed` watchdog observations (one per tick) flip
/// the session to Disconnected. Exposed as a pure function for tests.
fn should_mark_disconnected(consecutive_closed: u32) -> bool {
    consecutive_closed >= WATCHDOG_CLOSED_TICKS
}

/// Backoff before reconnect attempt `attempt` (0-based). Pure for tests.
fn reconnect_backoff_secs(attempt: u32) -> u64 {
    match RECONNECT_BACKOFF_SECS.get(usize::try_from(attempt).unwrap_or(usize::MAX)) {
        Some(secs) => *secs,
        None => RECONNECT_BACKOFF_CAP_SECS,
    }
}

/// Error string for a caller-aborted `exec_stream`: the caller returned
/// `false` from `on_line`, so the channel is dropped without draining.
const EXEC_CANCELLED: &str = "remote command cancelled";

/// Connection state of one device, mirrored to the FE as `device-status`.
/// Serialized snake_case over the wire (the same strings the FE's
/// generated union has always carried) — typed end to end, no stringly
/// boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum DeviceStatus {
    Disconnected,
    Connecting,
    Connected,
}

impl DeviceStatus {
    /// Headless/textual consumers (logs, tests). The wire uses the enum.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn as_str(&self) -> &'static str {
        match self {
            DeviceStatus::Disconnected => "disconnected",
            DeviceStatus::Connecting => "connecting",
            DeviceStatus::Connected => "connected",
        }
    }
}

/// `device-status` event payload.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct DeviceStatusEvent {
    pub device_id: String,
    pub status: DeviceStatus,
}

/// Completed remote command execution.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub exit_code: u32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ExecOutput {
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Turn a non-zero exit into an `Err` carrying the remote stderr tail
    /// (git's actual error message lives there, not in stdout).
    pub fn checked(self, what: &str) -> Result<ExecOutput, String> {
        if self.exit_code == 0 {
            Ok(self)
        } else {
            let mut tail = self.stderr_str();
            tail = tail.trim().to_string();
            if tail.len() > 400 {
                tail = format!("…{}", &tail[tail.len() - 400..]);
            }
            Err(format!("{what} failed (exit {}): {tail}", self.exit_code))
        }
    }
}

/// Per-connection russh handler: host-key verification (TOFU) + nothing
/// else — every channel is opened client-side.
struct ClientHandler {
    device_id: String,
    host: String,
    port: u16,
    host_key_store: Arc<HostKeyStore>,
}

impl ClientHandler {
    fn host_port(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let (algo, fingerprint) = describe_host_key(server_public_key);
        let host_port = self.host_port();
        let status = self.host_key_store.status(&host_port, &algo, &fingerprint);
        match status {
            HostKeyStatus::Trusted => Ok(true),
            HostKeyStatus::Unknown | HostKeyStatus::Changed => {
                let pinned = self.host_key_store.known(&host_port);
                let status_str = match status {
                    HostKeyStatus::Unknown => "unknown",
                    _ => "changed",
                };
                let event = HostKeyRequestEvent {
                    request_id: format!("hk-{}", uuid::Uuid::new_v4()),
                    device_id: self.device_id.clone(),
                    host: self.host.clone(),
                    port: self.port,
                    algo: algo.clone(),
                    fingerprint: fingerprint.clone(),
                    status: status_str.to_string(),
                    pinned_fingerprint: pinned.as_ref().map(|k| k.fingerprint.clone()),
                };
                let accepted = prompts::ask_host_key(event).await.unwrap_or(false);
                if accepted {
                    // Persist on accept (first trust AND explicit re-pin).
                    let _ = self.host_key_store.trust(&host_port, &algo, &fingerprint);
                }
                Ok(accepted)
            }
        }
    }
}

/// One device's live SSH session (or its absence).
pub struct DeviceSession {
    pub device_id: String,
    pub device_name: String,
    host: String,
    port: u16,
    username: String,
    auth: DeviceAuth,
    host_key_store: Arc<HostKeyStore>,
    /// Not-Clone russh handle behind an async RwLock: channel opens take
    /// a shared read lock, only dial / disconnect take the write lock (see
    /// module docs).
    handle: RwLock<Option<Handle<ClientHandler>>>,
    /// Bounds the remote reads in flight for this device (see
    /// [`Self::read_permits`]).
    read_permits: Arc<Semaphore>,
    status: watch::Sender<DeviceStatus>,
    /// One shared SFTP session (one channel per device, reused by every
    /// file op — some servers refuse a burst of channel opens). Stored with
    /// the epoch it was opened under: [`Self::sftp_invalidate`] bumps the
    /// epoch, so a populated entry stops matching immediately and the next
    /// call re-opens.
    sftp_cache: Mutex<Option<(u64, Arc<russh_sftp::client::SftpSession>)>>,
    sftp_epoch: std::sync::atomic::AtomicU64,
    /// Single-flight gate for the SFTP open itself: without it, N callers
    /// that all miss the (empty) cache at once each open their own channel
    /// — a burst of opens that servers with a small per-connection session
    /// limit refuse outright (observed: 13 concurrent opens → all
    /// `ConnectFailed`). Holders wait, then re-check the cache.
    sftp_open_lock: Mutex<()>,
    /// Unix-millis deadline during which further SFTP opens fail fast after
    /// the device refused twice in a row — one refusal must cost at most
    /// two opens, not two per waiting caller. Cleared on success and on
    /// [`Self::sftp_invalidate`].
    sftp_fail_until: std::sync::atomic::AtomicU64,
    /// Liveness watchdog state: consecutive ticks that saw a closed handle
    /// (reset by any tick seeing a live handle or no handle at all). The
    /// status flips to Disconnected only after
    /// [`WATCHDOG_CLOSED_TICKS`] of these (hysteresis — a single blip must
    /// not flap the chip).
    consecutive_closed: AtomicU32,
    /// Set by a user-initiated disconnect or a registry removal: the
    /// watchdog must NOT auto-reconnect this session afterwards. Cleared by
    /// a successful dial (the session is wanted again).
    no_reconnect: AtomicBool,
    /// Single-flight gate for the auto-reconnect loop: the 5 s watchdog
    /// ticks must not stack reconnect tasks for one death episode.
    reconnecting: AtomicBool,
    /// Cached SFTP home directory for this session.
    home_dir: tokio::sync::OnceCell<String>,
    /// Cached POSIX-shell support (native shell vs Git Bash bridge).
    posix_support: tokio::sync::OnceCell<PosixSupport>,
}

/// How POSIX shell command strings reach this device's login shell.
#[derive(Clone)]
enum PosixSupport {
    /// The device's login shell parses POSIX shell syntax directly
    /// (Linux/macOS SSH devices).
    Native,
    /// A Windows device with Git for Windows: OpenSSH's default shell is
    /// usually cmd.exe or PowerShell, neither of which parses POSIX quoting
    /// or compound commands, so POSIX commands run through the bundled Git
    /// Bash (`bash.exe`).
    Bridge(Arc<PosixBridge>),
}

/// Git Bash bridge state for a Windows SSH device.
struct PosixBridge {
    /// Space-free invocation path for Git Bash (`C:/PROGRA~1/Git/bin/bash.exe`):
    /// parses identically in cmd.exe, PowerShell, and Git Bash.
    bash: String,
    /// SFTP spelling of the device temp directory (`/C:/Users/…/Temp`).
    temp_sftp: String,
    /// Space-free native spelling of the same directory used as the script
    /// argument (`C:/Users/…/Temp`).
    temp_native: String,
    /// Per-bridge random token so concurrent app processes sharing the
    /// device temp directory never collide.
    tag: String,
    /// Monotonic counter for unique script names.
    seq: AtomicU64,
}

impl PosixBridge {
    fn next_script_name(&self) -> String {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("mygitui-exec-{}-{seq}.sh", self.tag)
    }

    fn script_invocation(&self, name: &str) -> String {
        format!("{} {}/{}", self.bash, self.temp_native, name)
    }

    fn stdin_invocation(&self) -> String {
        format!("{} -s", self.bash)
    }
}

/// Current time as unix millis (for the SFTP cooldown deadline).
fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Loads a PEM/OpenSSH private key on a blocking thread (key parsing is
/// CPU work the async runtime must not absorb). `passphrase: None` suits
/// unencrypted keys; encrypted keys fail and the caller retries with the
/// stored/prompted passphrase.
async fn load_key_file(
    path: &str,
    passphrase: Option<&str>,
) -> Result<russh::keys::PrivateKey, String> {
    let key_path = path.to_string();
    let pass = passphrase.map(str::to_string);
    tokio::task::spawn_blocking(move || russh::keys::load_secret_key(&key_path, pass.as_deref()))
        .await
        .map_err(|e| format!("key load task failed: {e}"))?
        .map_err(|e| format!("failed to load key {path}: {e}"))
}

impl DeviceSession {
    fn new(profile: &DeviceProfile, host_key_store: Arc<HostKeyStore>) -> Arc<Self> {
        let (status, _rx) = watch::channel(DeviceStatus::Disconnected);
        let session = Arc::new(Self {
            device_id: profile.id.clone(),
            device_name: profile.name.clone(),
            host: profile.host.clone(),
            port: profile.port,
            username: profile.username.clone(),
            auth: profile.auth.clone(),
            host_key_store,
            handle: RwLock::new(None),
            read_permits: Arc::new(Semaphore::new(Self::READ_PERMITS)),
            status,
            sftp_cache: Mutex::new(None),
            sftp_epoch: std::sync::atomic::AtomicU64::new(0),
            sftp_open_lock: Mutex::new(()),
            sftp_fail_until: std::sync::atomic::AtomicU64::new(0),
            consecutive_closed: AtomicU32::new(0),
            no_reconnect: AtomicBool::new(false),
            reconnecting: AtomicBool::new(false),
            home_dir: tokio::sync::OnceCell::new(),
            posix_support: tokio::sync::OnceCell::new(),
        });
        session.spawn_liveness_watchdog();
        session
    }

    /// Mirror a dead connection into the FE status: russh kills its
    /// connection actor silently on keepalive/inactivity timeouts, and
    /// without this the chip would keep saying "connected" while every
    /// command quietly re-dials. Runs while anyone else holds the session;
    /// exits when only the watchdog itself remains (throwaway probes).
    ///
    /// Hysteresis: the flip to Disconnected needs
    /// [`WATCHDOG_CLOSED_TICKS`] consecutive closed observations, and once
    /// it fires the session also spawns the auto-reconnect loop (unless a
    /// user disconnect / removal disabled that — see
    /// [`Self::spawn_reconnect_loop`]).
    fn spawn_liveness_watchdog(self: &Arc<Self>) {
        let session = Arc::downgrade(self);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(WATCHDOG_TICK).await;
                let Some(session) = session.upgrade() else {
                    break; // session dropped: nothing to watch
                };
                if Arc::strong_count(&session) <= 1 {
                    break; // only the watchdog holds it (probe session)
                }
                let handle = session.handle.read().await;
                match handle.as_ref() {
                    Some(handle) if handle.is_closed() => {
                        let closed_ticks =
                            session.consecutive_closed.fetch_add(1, Ordering::SeqCst) + 1;
                        if should_mark_disconnected(closed_ticks) {
                            session.set_status(DeviceStatus::Disconnected);
                            session.spawn_reconnect_loop();
                        }
                    }
                    // Live handle (re-dialed by an op or the reconnect
                    // loop) or no handle (never connected / user
                    // disconnect): the blip window resets.
                    _ => session.consecutive_closed.store(0, Ordering::SeqCst),
                }
            }
        });
    }

    /// Automatic reconnection: spawned by the liveness watchdog when a
    /// session dies without a user-requested disconnect. Waits
    /// [`reconnect_backoff_secs`] between attempts, re-dials through
    /// [`Self::ensure_connected`] (so each attempt mirrors a user op: it
    /// sets Connecting, then Connected/Disconnected — the FE chip shows
    /// "connecting…" with the existing status, no new wire variant) and
    /// stops when the session is live again, the user disconnects or the
    /// device is removed. Single-flighted via `reconnecting` so the 5 s
    /// watchdog ticks never stack loops for one death episode.
    fn spawn_reconnect_loop(self: &Arc<Self>) {
        if self.no_reconnect.load(Ordering::SeqCst) {
            return;
        }
        if self.reconnecting.swap(true, Ordering::SeqCst) {
            return; // a loop is already running for this death episode
        }
        let session = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            for attempt in 0u32.. {
                if session.no_reconnect.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(reconnect_backoff_secs(attempt))).await;
                if session.no_reconnect.load(Ordering::SeqCst) {
                    break; // user disconnect / device removal won the race
                }
                if session.ensure_connected().await.is_ok() {
                    break;
                }
            }
            session.reconnecting.store(false, Ordering::SeqCst);
        });
    }

    pub fn status(&self) -> DeviceStatus {
        *self.status.borrow()
    }

    /// The `host:port` this session dials (as stored on the Device; the
    /// host is a name or address, never an ssh-config alias).
    pub fn endpoint(&self) -> (String, u16) {
        (self.host.clone(), self.port)
    }

    fn set_status(&self, status: DeviceStatus) {
        if *self.status.borrow() != status {
            let _ = self.status.send_replace(status);
            prompts::emit_status(&DeviceStatusEvent {
                device_id: self.device_id.clone(),
                status,
            });
        }
    }

    /// Dial + authenticate. Returns the fresh (unstored) handle.
    async fn establish(&self) -> Result<Handle<ClientHandler>, String> {
        self.set_status(DeviceStatus::Connecting);
        let result = self.establish_inner().await;
        match &result {
            Ok(_) => self.set_status(DeviceStatus::Connected),
            Err(_) => self.set_status(DeviceStatus::Disconnected),
        }
        result
    }

    async fn establish_inner(&self) -> Result<Handle<ClientHandler>, String> {
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(60 * 30)),
            keepalive_interval: Some(KEEPALIVE_INTERVAL),
            keepalive_max: KEEPALIVE_MAX,
            ..client::Config::default()
        });
        let addr = format!("{}:{}", self.host, self.port);
        let handler = ClientHandler {
            device_id: self.device_id.clone(),
            host: self.host.clone(),
            port: self.port,
            host_key_store: self.host_key_store.clone(),
        };
        let mut handle = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client::connect(config, addr.as_str(), handler),
        )
        .await
        .map_err(|_| format!("connect to {addr} timed out"))?
        .map_err(|e| format!("connect to {addr} failed: {e}"))?;
        self.authenticate(&mut handle).await?;
        Ok(handle)
    }

    async fn authenticate(&self, handle: &mut Handle<ClientHandler>) -> Result<(), String> {
        match self.auth.kind {
            AuthKind::KeyFile => {
                let path = self
                    .auth
                    .key_path
                    .clone()
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| "key file path is not set".to_string())?;
                // Unencrypted keys load with no passphrase at all — only
                // fall back to the stored passphrase / prompt when the key
                // actually needs one. Prompting unconditionally made
                // passphrase-less keys unusable (an empty submit in the
                // dialog reads as cancel) (QA-ALIGN-3).
                let mut key = load_key_file(&path, None).await.ok();
                if key.is_none() {
                    let mut passphrase = get_secret_async(&self.device_id, "passphrase").await?;
                    if passphrase.is_none() {
                        let answer = prompts::ask_secret(DeviceAuthRequestEvent {
                            request_id: format!("ak-{}", uuid::Uuid::new_v4()),
                            device_id: self.device_id.clone(),
                            kind: KIND_SSH_PASSPHRASE.to_string(),
                            prompt: format!("Passphrase for key {path}"),
                        })
                        .await?;
                        match answer {
                            Some(answer) => {
                                if answer.store {
                                    let _ = set_secret_async(
                                        &self.device_id,
                                        "passphrase",
                                        &answer.password,
                                    )
                                    .await;
                                }
                                passphrase = Some(answer.password);
                            }
                            None => return Err("key passphrase prompt was cancelled".to_string()),
                        }
                    }
                    key = Some(load_key_file(&path, passphrase.as_deref()).await?);
                }
                let key = key.expect("key resolved above");
                let result = handle
                    .authenticate_publickey(
                        &self.username,
                        PrivateKeyWithHashAlg::new(Arc::new(key), None),
                    )
                    .await
                    .map_err(|e| format!("public key auth failed: {e}"))?;
                if !result.success() {
                    return Err("public key authentication was rejected".to_string());
                }
            }
            AuthKind::Password => {
                let mut password = get_secret_async(&self.device_id, "password").await?;
                if password.is_none() {
                    let answer = prompts::ask_secret(DeviceAuthRequestEvent {
                        request_id: format!("ak-{}", uuid::Uuid::new_v4()),
                        device_id: self.device_id.clone(),
                        kind: KIND_DEVICE_PASSWORD.to_string(),
                        prompt: format!("Password for {}@{}", self.username, self.host),
                    })
                    .await?;
                    match answer {
                        Some(answer) => {
                            if answer.store {
                                let _ =
                                    set_secret_async(&self.device_id, "password", &answer.password)
                                        .await;
                            }
                            password = Some(answer.password);
                        }
                        None => return Err("password prompt was cancelled".to_string()),
                    }
                }
                let result = handle
                    .authenticate_password(&self.username, &password.unwrap_or_default())
                    .await
                    .map_err(|e| format!("password auth failed: {e}"))?;
                if !result.success() {
                    return Err("password authentication was rejected".to_string());
                }
            }
        }
        Ok(())
    }

    /// Connect when not already connected. No-op when live (a closed but
    /// still-cached handle is re-dialed, not reported as connected). A
    /// successful dial re-enables the watchdog's auto-reconnect: an
    /// explicit connect (or an op healing the session) means the device is
    /// wanted again, whatever tore it down before.
    pub async fn ensure_connected(&self) -> Result<(), String> {
        let mut guard = self.handle.write().await;
        if let Some(handle) = guard.as_ref() {
            if !handle.is_closed() {
                return Ok(());
            }
            tracing::info!(device = %self.device_id, "cached connection is closed; redialing");
        }
        self.sftp_invalidate();
        let handle = self.establish().await?;
        *guard = Some(handle);
        self.no_reconnect.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// One attempt to open a session channel on `handle`, with a hard
    /// timeout: a half-open TCP connection (network drop, laptop sleep)
    /// would otherwise hang the open until the keepalive decay (up to a
    /// minute) with no error at all.
    const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

    /// Remote reads allowed in flight per device. OpenSSH's default
    /// `MaxSessions` is 10 per connection; this leaves headroom for the
    /// SFTP channel, interactive shells, the poller and mutations while
    /// still letting a repo's parallel open (~10 reads) overlap.
    pub const READ_PERMITS: usize = 3;

    /// The permit pool bounding remote reads for this device (handed to
    /// `OpQueue::enqueue_read_pool`).
    pub fn read_permits(&self) -> Arc<Semaphore> {
        Arc::clone(&self.read_permits)
    }

    /// Pause between the two SFTP open attempts: a device that refuses
    /// opens because its per-connection session cap is momentarily full
    /// clears the cap once another channel closes; an instant retry
    /// replays into the same refusal.
    const SFTP_RETRY_DELAY: Duration = Duration::from_millis(300);

    /// After a double refusal, SFTP opens fail fast for this long instead
    /// of queueing behind the single-flight gate (the device is refusing
    /// channel opens; waiting callers would each retry otherwise).
    const SFTP_FAIL_COOLDOWN: Duration = Duration::from_secs(5);

    async fn try_open_channel(
        handle: &Handle<ClientHandler>,
    ) -> Result<Channel<russh::client::Msg>, russh::Error> {
        match tokio::time::timeout(Self::CHANNEL_OPEN_TIMEOUT, handle.channel_open_session()).await
        {
            Ok(result) => result,
            Err(_) => Err(russh::Error::ConnectionTimeout),
        }
    }

    /// Open a fresh session channel, reconnecting transparently when the
    /// cached handle is dead or half-open. The session lock is held only
    /// while opening.
    ///
    /// A server REFUSAL (`ChannelOpenFailure` — the connection is alive and
    /// the server actively rejected this channel, e.g. a session/process
    /// limit) is NOT a dead connection: the handle stays cached and the
    /// error is surfaced without re-dialing, so the FE status chip doesn't
    /// churn through connecting/connected on every command.
    async fn open_session_channel(&self) -> Result<Channel<russh::client::Msg>, String> {
        // Fast path: live handle, channel opens under a shared read lock,
        // so concurrent opens never queue behind one another.
        {
            let guard = self.handle.read().await;
            if let Some(handle) = guard.as_ref() {
                if handle.is_closed() {
                    tracing::info!(device = %self.device_id, "cached connection is closed; reconnecting");
                } else {
                    match Self::try_open_channel(handle).await {
                        Ok(channel) => return Ok(channel),
                        Err(russh::Error::ChannelOpenFailure(reason)) => {
                            return Err(format!("device refused the session channel ({reason:?})"));
                        }
                        Err(err) => {
                            tracing::warn!(
                                device = %self.device_id,
                                error = %err,
                                "channel open failed; reconnecting"
                            );
                        }
                    }
                }
            }
        }
        // Reconnect path: exclusive (write lock). Double-check — another
        // task may have re-dialed while we waited for the lock.
        let mut guard = self.handle.write().await;
        if let Some(handle) = guard.as_ref() {
            if !handle.is_closed() {
                match Self::try_open_channel(handle).await {
                    Ok(channel) => return Ok(channel),
                    Err(russh::Error::ChannelOpenFailure(reason)) => {
                        return Err(format!("device refused the session channel ({reason:?})"));
                    }
                    Err(_) => {}
                }
            }
        }
        *guard = None;
        // The old SFTP session (if any) rode on the dead connection.
        self.sftp_invalidate();
        let handle = self.establish().await?;
        let channel = Self::try_open_channel(&handle)
            .await
            .map_err(|e| format!("channel open failed after reconnect: {e}"))?;
        *guard = Some(handle);
        Ok(channel)
    }

    /// Close the session (idempotent). Marks the session as deliberately
    /// torn down so the liveness watchdog does NOT auto-reconnect it
    /// afterwards (device removal goes through the same gate via
    /// [`DeviceRegistry::remove`]).
    pub async fn disconnect(&self) {
        self.no_reconnect.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.write().await.take() {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "english")
                .await;
        }
        self.sftp_invalidate();
        self.set_status(DeviceStatus::Disconnected);
    }

    /// Drive one exec channel to completion, optionally feeding stdin
    /// (`git commit -F -`, `git apply -`).
    async fn drive_exec(
        channel: &mut Channel<russh::client::Msg>,
        command: &str,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<ExecOutput, String> {
        channel
            .exec(true, command.as_bytes().to_vec())
            .await
            .map_err(|e| format!("exec failed: {e}"))?;
        if let Some(input) = stdin {
            channel
                .data(&input[..])
                .await
                .map_err(|e| format!("stdin write failed: {e}"))?;
            channel
                .eof()
                .await
                .map_err(|e| format!("eof signal failed: {e}"))?;
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code: Option<u32> = None;
        let mut exit_signal: Option<russh::Sig> = None;
        loop {
            match tokio::time::timeout(timeout, channel.wait()).await {
                Ok(None) => break, // channel closed by the server
                Ok(Some(ChannelMsg::Data { data })) => {
                    if stdout.len() + data.len() > MAX_EXEC_BYTES {
                        return Err("remote command output exceeded 256 MiB".to_string());
                    }
                    stdout.extend_from_slice(&data);
                }
                Ok(Some(ChannelMsg::ExtendedData { data, .. })) => {
                    if stderr.len() + data.len() > MAX_EXEC_BYTES {
                        return Err("remote command output exceeded 256 MiB".to_string());
                    }
                    stderr.extend_from_slice(&data);
                }
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) => exit_code = Some(exit_status),
                Ok(Some(ChannelMsg::ExitSignal { signal_name, .. })) => {
                    exit_signal = Some(signal_name)
                }
                Ok(Some(ChannelMsg::Eof)) => {}
                Ok(Some(ChannelMsg::Close)) => break,
                Ok(Some(_)) => {}
                Err(_) => return Err("remote command timed out".to_string()),
            }
        }
        Ok(ExecOutput {
            exit_code: exec_exit_code(exit_code, exit_signal)?,
            stdout,
            stderr,
        })
    }

    /// Run one remote command. Transport-level failures while OPENING the
    /// channel reconnect transparently (a trusted host re-dials silently);
    /// a failure AFTER the command was sent is returned as-is.
    pub async fn exec(&self, command: &str, timeout: Duration) -> Result<ExecOutput, String> {
        self.exec_with_stdin(command, None, timeout).await
    }

    /// Run one remote command with optional stdin payload.
    ///
    /// No automatic re-run: once `exec` has been sent, a timeout or a
    /// mid-flight channel failure says nothing about whether the command
    /// completed on the device, and transparently re-running a
    /// non-idempotent one (`commit`, `stash drop`, `push`) would execute it
    /// twice. Only channel-OPEN failures retry (inside
    /// [`Self::open_session_channel`], which runs before any command is
    /// sent).
    pub async fn exec_with_stdin(
        &self,
        command: &str,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<ExecOutput, String> {
        let mut channel = self.open_session_channel().await?;
        Self::drive_exec(&mut channel, command, stdin, timeout).await
    }

    /// Run one remote command, streaming complete stdout/stderr LINES to
    /// `on_line` as they arrive (progress bars, live op logs). `should_abort`
    /// is polled between output waits, so a quiet command (no newline for a
    /// while) still honours Cancel promptly; `on_line` returning `false`
    /// aborts with the same effect: the channel is dropped (the remote
    /// process gets the connection-closed SIGHUP). Like [`Self::exec`],
    /// failures after the command was sent are NOT retried — a partially-seen
    /// `git push` may have completed on the device.
    pub async fn exec_stream(
        &self,
        command: &str,
        timeout: Duration,
        should_abort: impl Fn() -> bool + Send,
        mut on_line: impl FnMut(bool, &str) -> bool + Send,
    ) -> Result<ExecOutput, String> {
        let mut channel = self.open_session_channel().await?;
        Self::drive_stream(
            &mut channel,
            command,
            timeout,
            should_abort,
            &mut on_line,
            true,
        )
        .await
    }

    /// Like [`Self::exec_stream`], but does not retain stdout/stderr in memory
    /// (for streaming callers like remote actions that consume lines via
    /// `on_line` and only need the exit code).
    pub async fn exec_stream_uncaptured(
        &self,
        command: &str,
        timeout: Duration,
        should_abort: impl Fn() -> bool + Send,
        mut on_line: impl FnMut(bool, &str) -> bool + Send,
    ) -> Result<ExecOutput, String> {
        let mut channel = self.open_session_channel().await?;
        Self::drive_stream(
            &mut channel,
            command,
            timeout,
            should_abort,
            &mut on_line,
            false,
        )
        .await
    }

    /// Execute `command` and stream raw stdout chunks directly to `on_chunk`
    /// without buffering stdout in memory (used by large binary transfers such
    /// as `git archive` and `git bundle create -`). `on_chunk` may return an
    /// error to abort the transfer early (e.g. cap exceeded or invalid header).
    /// Returns `(exit_code, stderr)`. Rejects channels killed by signal or
    /// closed without an `ExitStatus` so mid-transfer drops never look like
    /// exit 0.
    pub async fn exec_to_writer(
        &self,
        command: &str,
        timeout: Duration,
        mut on_chunk: impl FnMut(&[u8]) -> Result<(), String> + Send,
    ) -> Result<(u32, Vec<u8>), String> {
        let mut channel = self.open_session_channel().await?;
        channel
            .exec(true, command.as_bytes().to_vec())
            .await
            .map_err(|e| format!("exec failed: {e}"))?;
        let mut stderr = Vec::new();
        let mut exit_code: Option<u32> = None;
        loop {
            match tokio::time::timeout(timeout, channel.wait()).await {
                Err(_) => return Err("remote command timed out".to_string()),
                Ok(None) => break,
                Ok(Some(msg)) => {
                    if matches!(
                        handle_exec_to_writer_msg(msg, &mut stderr, &mut exit_code, &mut on_chunk)?,
                        WriterMsgAction::Break
                    ) {
                        break;
                    }
                }
            }
        }
        finish_exec_to_writer(exit_code, stderr)
    }

    // ---------- POSIX command lane (Git Bash bridge on Windows) ----------

    /// Run a POSIX shell command line on the device. POSIX devices receive
    /// it unchanged; Windows devices run it through the bundled Git Bash
    /// (see [`PosixSupport`]) so shell quoting and compound commands behave
    /// like they do on Linux/macOS.
    pub async fn exec_posix(&self, command: &str, timeout: Duration) -> Result<ExecOutput, String> {
        match self.posix_support().await {
            Some(PosixSupport::Bridge(bridge)) => {
                // No payload: feed the script to `bash -s` over stdin — no
                // temp file or SFTP round trip needed.
                self.exec_with_stdin(
                    &bridge.stdin_invocation(),
                    Some(command.as_bytes().to_vec()),
                    timeout,
                )
                .await
            }
            _ => self.exec(command, timeout).await,
        }
    }

    /// POSIX command with a stdin payload for the wrapped command. On a
    /// Windows bridge the script is written to a temp file over SFTP so
    /// stdin stays free for the command inside the script (`git commit -F -`,
    /// `git apply -`).
    pub async fn exec_posix_with_stdin(
        &self,
        command: &str,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<ExecOutput, String> {
        match self.posix_support().await {
            Some(PosixSupport::Bridge(bridge)) => {
                let (name, sftp_path) = self.write_bridge_script(&bridge, command).await?;
                let invocation = bridge.script_invocation(&name);
                let result = self.exec_with_stdin(&invocation, stdin, timeout).await;
                self.remove_bridge_script(&sftp_path).await;
                result
            }
            _ => self.exec_with_stdin(command, stdin, timeout).await,
        }
    }

    /// Streaming variant of [`Self::exec_posix`] (fetch/push progress).
    pub async fn exec_posix_stream(
        &self,
        command: &str,
        timeout: Duration,
        should_abort: impl Fn() -> bool + Send,
        on_line: impl FnMut(bool, &str) -> bool + Send,
    ) -> Result<ExecOutput, String> {
        match self.posix_support().await {
            Some(PosixSupport::Bridge(bridge)) => {
                let (name, sftp_path) = self.write_bridge_script(&bridge, command).await?;
                let invocation = bridge.script_invocation(&name);
                let result = self
                    .exec_stream(&invocation, timeout, should_abort, on_line)
                    .await;
                self.remove_bridge_script(&sftp_path).await;
                result
            }
            _ => {
                self.exec_stream(command, timeout, should_abort, on_line)
                    .await
            }
        }
    }

    /// Raw-stdout writer variant of [`Self::exec_posix`] (archive/bundle).
    pub async fn exec_posix_to_writer(
        &self,
        command: &str,
        timeout: Duration,
        on_chunk: impl FnMut(&[u8]) -> Result<(), String> + Send,
    ) -> Result<(u32, Vec<u8>), String> {
        match self.posix_support().await {
            Some(PosixSupport::Bridge(bridge)) => {
                let (name, sftp_path) = self.write_bridge_script(&bridge, command).await?;
                let invocation = bridge.script_invocation(&name);
                let result = self.exec_to_writer(&invocation, timeout, on_chunk).await;
                self.remove_bridge_script(&sftp_path).await;
                result
            }
            _ => self.exec_to_writer(command, timeout, on_chunk).await,
        }
    }

    /// The device's POSIX shell support, probed once per session. A probe
    /// transport failure is not cached (the next call retries) and falls
    /// back to the plain login shell.
    async fn posix_support(&self) -> Option<PosixSupport> {
        match self
            .posix_support
            .get_or_try_init(|| self.resolve_posix_support())
            .await
        {
            Ok(support) => Some(support.clone()),
            Err(err) => {
                tracing::warn!(
                    device = %self.device_id,
                    error = %err,
                    "POSIX shell probe failed; using the login shell"
                );
                None
            }
        }
    }

    /// Decide whether this device needs the Git Bash bridge and resolve its
    /// paths. Uses only shell-neutral probes: `git --exec-path` and a
    /// PowerShell `-EncodedCommand` (a bare base64 token parses identically
    /// through cmd.exe, PowerShell, and Git Bash).
    async fn resolve_posix_support(&self) -> Result<PosixSupport, String> {
        let out = self.exec("git --exec-path", DEFAULT_EXEC_TIMEOUT).await?;
        if out.exit_code != 0 {
            return Ok(PosixSupport::Native);
        }
        let raw = out.stdout_str().trim().to_string();
        let Some(exec_path) = windows_native_path(&raw) else {
            return Ok(PosixSupport::Native);
        };
        let candidates = posix_bridge_bash_candidates(&exec_path);
        let sftp = self.sftp().await?;
        let mut bash_long: Option<String> = None;
        for candidate in candidates {
            let Some(sftp_path) = windows_sftp_path(&candidate) else {
                continue;
            };
            if let Ok(meta) = sftp.metadata(&sftp_path).await {
                if !meta.file_type().is_dir() {
                    bash_long = Some(candidate);
                    break;
                }
            }
        }
        let Some(bash_long) = bash_long else {
            tracing::warn!(
                device = %self.device_id,
                exec_path = %exec_path,
                "Git Bash not found on Windows device; POSIX remote commands will use the login shell"
            );
            return Ok(PosixSupport::Native);
        };
        let probe = self
            .exec(
                &windows_bridge_paths_probe(&bash_long),
                DEFAULT_EXEC_TIMEOUT,
            )
            .await?;
        if probe.exit_code != 0 {
            tracing::warn!(
                device = %self.device_id,
                stderr = %probe.stderr_str().trim(),
                "failed to resolve Git Bash short paths; using the login shell"
            );
            return Ok(PosixSupport::Native);
        }
        let probe_text = probe.stdout_str();
        let mut lines = probe_text
            .lines()
            .map(|line| line.trim_start_matches('\u{feff}').trim().to_string())
            .filter(|line| !line.is_empty());
        let (Some(bash_short), Some(temp_short), Some(temp_long)) =
            (lines.next(), lines.next(), lines.next())
        else {
            tracing::warn!(
                device = %self.device_id,
                "unexpected Git Bash path probe output; using the login shell"
            );
            return Ok(PosixSupport::Native);
        };
        let bash = normalize_bridge_path(&bash_short);
        let temp_native = normalize_bridge_path(&temp_short);
        let temp_long = normalize_bridge_path(&temp_long);
        let Some(temp_sftp) = windows_sftp_path(&temp_long) else {
            tracing::warn!(
                device = %self.device_id,
                temp = %temp_long,
                "device temp directory is not a Windows drive path; using the login shell"
            );
            return Ok(PosixSupport::Native);
        };
        if !is_bridge_safe_path(&bash) || !is_bridge_safe_path(&temp_native) {
            tracing::warn!(
                device = %self.device_id,
                bash = %bash,
                temp = %temp_native,
                "Git Bash or temp path contains spaces; using the login shell"
            );
            return Ok(PosixSupport::Native);
        }
        let tag: String = uuid::Uuid::new_v4()
            .to_string()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect();
        Ok(PosixSupport::Bridge(Arc::new(PosixBridge {
            bash,
            temp_sftp,
            temp_native,
            tag,
            seq: AtomicU64::new(0),
        })))
    }

    /// Write one bridge script into the device temp directory over SFTP
    /// (the SFTP session is the same one the file browser uses).
    async fn write_bridge_script(
        &self,
        bridge: &PosixBridge,
        script: &str,
    ) -> Result<(String, String), String> {
        use tokio::io::AsyncWriteExt;
        let sftp = self.sftp().await?;
        let name = bridge.next_script_name();
        let path = format!("{}/{name}", bridge.temp_sftp.trim_end_matches('/'));
        let mut file = sftp
            .create(&path)
            .await
            .map_err(|err| format!("write remote bridge script {name}: {err}"))?;
        file.write_all(script.as_bytes())
            .await
            .map_err(|err| format!("write remote bridge script {name}: {err}"))?;
        file.flush()
            .await
            .map_err(|err| format!("flush remote bridge script {name}: {err}"))?;
        drop(file);
        Ok((name, path))
    }

    /// Best-effort cleanup of a bridge script after its command completes.
    /// (A failed remove — e.g. a timed-out bash still holding the file on
    /// Windows — leaves a small temp script behind, never a failure.)
    async fn remove_bridge_script(&self, sftp_path: &str) {
        if let Ok(sftp) = self.sftp().await {
            let _ = sftp.remove_file(sftp_path).await;
        }
    }

    /// Use the server's SFTP working directory. Shell HOME can refer to a
    /// different namespace (e.g. Git Bash), or be unavailable in cmd.exe.
    pub async fn home_dir(&self) -> Result<String, String> {
        self.home_dir
            .get_or_try_init(|| async {
                let sftp = self.sftp().await?;
                let home = sftp.canonicalize(".").await.map_err(|err| {
                    if !matches!(err, russh_sftp::client::error::Error::Status(_)) {
                        self.sftp_invalidate();
                    }
                    format!("resolve SFTP home: {err}")
                })?;
                let home = windows_sftp_path(&home).unwrap_or(home);
                if !home.starts_with('/') {
                    return Err(format!("SFTP returned a relative home directory: {home}"));
                }
                Ok(home)
            })
            .await
            .cloned()
    }

    async fn drive_stream(
        channel: &mut Channel<russh::client::Msg>,
        command: &str,
        timeout: Duration,
        should_abort: impl Fn() -> bool + Send,
        on_line: &mut impl FnMut(bool, &str) -> bool,
        capture_output: bool,
    ) -> Result<ExecOutput, String> {
        // How often a quiet stream re-checks `should_abort`.
        const CANCEL_POLL: Duration = Duration::from_millis(100);
        channel
            .exec(true, command.as_bytes().to_vec())
            .await
            .map_err(|e| format!("exec failed: {e}"))?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut out_buf: Vec<u8> = Vec::new();
        let mut err_buf: Vec<u8> = Vec::new();
        let mut exit_code: Option<u32> = None;
        let mut exit_signal: Option<russh::Sig> = None;
        let mut idle = Duration::ZERO;
        loop {
            if should_abort() {
                return Err(EXEC_CANCELLED.to_string());
            }
            // Slice the idle wait so Cancel is noticed even while the
            // command produces no output; `idle` keeps the original
            // "no message for `timeout`" semantics across slices.
            let wait = CANCEL_POLL.min(timeout.saturating_sub(idle));
            match tokio::time::timeout(wait, channel.wait()).await {
                Err(_) => {
                    idle += wait;
                    if idle >= timeout {
                        return Err("remote command timed out".to_string());
                    }
                }
                Ok(None) => break,
                Ok(Some(ChannelMsg::Data { data })) => {
                    idle = Duration::ZERO;
                    if !feed_stream_lines(
                        &mut out_buf,
                        &data,
                        false,
                        &mut stdout,
                        capture_output,
                        on_line,
                    ) {
                        return Err(EXEC_CANCELLED.to_string());
                    }
                }
                Ok(Some(ChannelMsg::ExtendedData { data, .. })) => {
                    idle = Duration::ZERO;
                    if !feed_stream_lines(
                        &mut err_buf,
                        &data,
                        true,
                        &mut stderr,
                        capture_output,
                        on_line,
                    ) {
                        return Err(EXEC_CANCELLED.to_string());
                    }
                }
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) => {
                    idle = Duration::ZERO;
                    exit_code = Some(exit_status);
                }
                Ok(Some(ChannelMsg::ExitSignal { signal_name, .. })) => {
                    idle = Duration::ZERO;
                    exit_signal = Some(signal_name);
                }
                Ok(Some(ChannelMsg::Eof)) => idle = Duration::ZERO,
                Ok(Some(ChannelMsg::Close)) => break,
                Ok(Some(_)) => idle = Duration::ZERO,
            }
        }
        // Flush trailing partial lines.
        if !out_buf.is_empty() {
            let line = String::from_utf8_lossy(&out_buf).into_owned();
            if !on_line(false, &line) {
                return Err(EXEC_CANCELLED.to_string());
            }
        }
        if !err_buf.is_empty() {
            let line = String::from_utf8_lossy(&err_buf).into_owned();
            if !on_line(true, &line) {
                return Err(EXEC_CANCELLED.to_string());
            }
        }
        Ok(ExecOutput {
            exit_code: exec_exit_code(exit_code, exit_signal)?,
            stdout,
            stderr,
        })
    }

    /// The device's shared SFTP session, opened once per connection epoch
    /// and reused by every file op (each op used to open its own channel,
    /// which some servers refuse under bursts). [`Self::sftp_invalidate`]
    /// bumps the epoch, which makes the cached entry stale: the next call
    /// re-opens instead of handing out the invalidated session.
    ///
    /// Concurrent callers are single-flighted: one opens the channel while
    /// the rest wait on [`Self::sftp_open_lock`] and then hit the cache.
    /// After two consecutive refusals a short cooldown makes further calls
    /// fail fast (the device has capped or wedged session channels; hammering
    /// it only prolongs the wedge).
    pub async fn sftp(&self) -> Result<Arc<russh_sftp::client::SftpSession>, String> {
        let epoch = self.sftp_epoch.load(std::sync::atomic::Ordering::SeqCst);
        {
            let cache = self.sftp_cache.lock().await;
            if let Some((cached_epoch, sftp)) = cache.as_ref() {
                // The stored epoch must match: an invalidate keeps the Arc
                // alive for in-flight users but must stop new hand-outs.
                // Read the epoch again after taking the lock so an
                // invalidate racing the lock is still honored.
                if *cached_epoch == epoch
                    && self.sftp_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch
                {
                    return Ok(sftp.clone());
                }
            }
        }
        // Cooldown: a recent double-refusal means the device is refusing
        // channel opens — fail fast instead of queueing more opens behind
        // the single-flight gate.
        let now = unix_millis();
        let fail_until = self
            .sftp_fail_until
            .load(std::sync::atomic::Ordering::SeqCst);
        if now < fail_until {
            return Err(format!(
                "device is refusing sftp channels (retrying after {}s cooldown)",
                Self::SFTP_FAIL_COOLDOWN.as_secs()
            ));
        }
        let _open_gate = self.sftp_open_lock.lock().await;
        // Re-check everything after the gate: a concurrent caller may have
        // opened (or the session may have been invalidated) while we waited.
        let epoch = self.sftp_epoch.load(std::sync::atomic::Ordering::SeqCst);
        {
            let cache = self.sftp_cache.lock().await;
            if let Some((cached_epoch, sftp)) = cache.as_ref() {
                if *cached_epoch == epoch
                    && self.sftp_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch
                {
                    return Ok(sftp.clone());
                }
            }
        }
        // Second cooldown check: callers that queued on the gate must not
        // each fire their own open when the winner just got refused twice.
        if unix_millis()
            < self
                .sftp_fail_until
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(format!(
                "device is refusing sftp channels (retrying after {}s cooldown)",
                Self::SFTP_FAIL_COOLDOWN.as_secs()
            ));
        }
        let open = || async {
            let channel = self.open_session_channel().await?;
            channel
                .request_subsystem(true, "sftp")
                .await
                .map_err(|e| format!("sftp subsystem request failed: {e}"))?;
            russh_sftp::client::SftpSession::new(channel.into_stream())
                .await
                .map_err(|e| format!("sftp init failed: {e}"))
                .map(Arc::new)
        };
        let sftp = match open().await {
            Ok(sftp) => sftp,
            Err(first) => {
                tracing::warn!(
                    device = %self.device_id,
                    error = %first,
                    "sftp open failed; retrying once"
                );
                // Brief pause before the retry: refusals from a full
                // per-connection session cap clear once another channel
                // closes; an immediate retry just fails the same way.
                tokio::time::sleep(Self::SFTP_RETRY_DELAY).await;
                match open().await {
                    Ok(sftp) => sftp,
                    Err(second) => {
                        self.sftp_fail_until.store(
                            unix_millis() + Self::SFTP_FAIL_COOLDOWN.as_millis() as u64,
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        return Err(second);
                    }
                }
            }
        };
        self.sftp_fail_until
            .store(0, std::sync::atomic::Ordering::SeqCst);
        let mut cache = self.sftp_cache.lock().await;
        // Store only when still current — a concurrent invalidate (or a
        // fresher open) wins.
        if self.sftp_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch {
            *cache = Some((epoch, sftp.clone()));
        }
        Ok(sftp)
    }

    /// Drop the cached SFTP session (connection re-dialed, or a file op
    /// failed — the cached channel may be dead). The next [`Self::sftp`]
    /// opens a fresh one.
    pub fn sftp_invalidate(&self) {
        self.sftp_fail_until
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.sftp_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Best-effort eviction: the epoch bump alone guarantees the dead
        // session is never handed out again; dropping the Arc here just lets
        // its channel close promptly when uncontended.
        if let Ok(mut cache) = self.sftp_cache.try_lock() {
            *cache = None;
        }
    }

    /// Open an interactive shell channel (terminal panel). The channel is
    /// owned by the caller; dropping it closes the remote shell.
    ///
    /// `cwd` starts the shell in that directory (the repo root on the
    /// device): on POSIX devices the channel execs
    /// `cd <cwd> && exec "${SHELL:-/bin/sh}"` (where `cwd` MUST pass
    /// through [`shell_quote`]) instead of a plain shell request — the
    /// SSH server would otherwise start the shell in the user's home dir.
    /// On Windows devices (drive paths), the channel runs a shell-neutral
    /// encoded PowerShell command with `-NoLogo -NoProfile -NoExit` so it
    /// works regardless of whether OpenSSH's default shell is cmd.exe,
    /// PowerShell, pwsh, or Git Bash without double-sourcing `$PROFILE`.
    pub async fn shell(
        &self,
        rows: u32,
        cols: u32,
        cwd: Option<&str>,
    ) -> Result<Channel<russh::client::Msg>, String> {
        let channel = self.open_session_channel().await?;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .map_err(|e| format!("pty request failed: {e}"))?;
        match cwd {
            None => {
                channel
                    .request_shell(true)
                    .await
                    .map_err(|e| format!("shell request failed: {e}"))?;
            }
            Some(dir) => {
                let cmd = if let Some(native) = windows_native_path(dir) {
                    windows_shell_command(&native)
                } else {
                    format!("cd {} && exec \"${{SHELL:-/bin/sh}}\"", shell_quote(dir))
                };
                channel
                    .exec(true, cmd.as_bytes().to_vec())
                    .await
                    .map_err(|e| format!("shell request failed: {e}"))?;
            }
        }
        Ok(channel)
    }

    /// Whether this SSH device is Windows (cached SFTP home shaped like a
    /// drive path). Falls back to the Git Bash bridge probe only when SFTP
    /// home resolution fails.
    pub(super) async fn is_windows(&self) -> bool {
        if let Ok(home) = self.home_dir().await {
            return windows_sftp_path(&home).is_some();
        }
        self.posix_bridge_ready().await
    }

    /// Whether the Git Bash bridge is resolved and ready for POSIX scripts
    /// on this session (cached in `posix_support`).
    pub(super) async fn posix_bridge_ready(&self) -> bool {
        matches!(self.posix_support().await, Some(PosixSupport::Bridge(_)))
    }

    /// Change the pty size of an existing shell channel.
    pub async fn resize(
        channel: &mut Channel<russh::client::Msg>,
        rows: u32,
        cols: u32,
    ) -> Result<(), String> {
        channel
            .window_change(cols, rows, 0, 0)
            .await
            .map_err(|e| format!("window change failed: {e}"))
    }
}

/// Offload synchronous OS keyring lookup onto a blocking thread.
async fn get_secret_async(device_id: &str, kind: &'static str) -> Result<Option<String>, String> {
    let device_id = device_id.to_string();
    tauri::async_runtime::spawn_blocking(move || get_secret(&device_id, kind))
        .await
        .map_err(|e| format!("keyring lookup task failed: {e}"))?
}

/// Offload synchronous OS keyring write onto a blocking thread.
async fn set_secret_async(device_id: &str, kind: &'static str, secret: &str) -> Result<(), String> {
    let device_id = device_id.to_string();
    let secret = secret.to_string();
    tauri::async_runtime::spawn_blocking(move || set_secret(&device_id, kind, &secret))
        .await
        .map_err(|e| format!("keyring write task failed: {e}"))?
}

#[derive(Debug, PartialEq, Eq)]
enum WriterMsgAction {
    Continue,
    Break,
}

fn handle_exec_to_writer_msg(
    msg: ChannelMsg,
    stderr: &mut Vec<u8>,
    exit_code: &mut Option<u32>,
    on_chunk: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<WriterMsgAction, String> {
    match msg {
        ChannelMsg::Data { data } => {
            on_chunk(&data)?;
            Ok(WriterMsgAction::Continue)
        }
        ChannelMsg::ExtendedData { data, .. } => {
            if stderr.len() < 64 * 1024 {
                stderr.extend_from_slice(&data);
            }
            Ok(WriterMsgAction::Continue)
        }
        ChannelMsg::ExitStatus { exit_status } => {
            *exit_code = Some(exit_status);
            Ok(WriterMsgAction::Continue)
        }
        ChannelMsg::ExitSignal { signal_name, .. } => {
            Err(format!("remote command killed by signal {signal_name:?}"))
        }
        ChannelMsg::Close => Ok(WriterMsgAction::Break),
        _ => Ok(WriterMsgAction::Continue),
    }
}

fn finish_exec_to_writer(
    exit_code: Option<u32>,
    stderr: Vec<u8>,
) -> Result<(u32, Vec<u8>), String> {
    Ok((exec_exit_code(exit_code, None)?, stderr))
}

/// How an exec channel's command ended, as an exit code. A command
/// killed by a signal, or a channel that closed without a status (the
/// connection dropped: whether the command ran to its end is unknown),
/// is an error rather than exit 0 — `ExecOutput::checked` would pass
/// for work that never finished, on every lane alike.
fn exec_exit_code(exit_code: Option<u32>, exit_signal: Option<russh::Sig>) -> Result<u32, String> {
    if let Some(signal) = exit_signal {
        return Err(format!("remote command killed by signal {signal:?}"));
    }
    exit_code.ok_or_else(|| "remote command ended without exit status".to_string())
}

#[cfg(test)]
mod exit_status_tests {
    use super::exec_exit_code;

    #[test]
    fn a_command_that_ended_reports_its_exit_code() {
        assert_eq!(exec_exit_code(Some(0), None).unwrap(), 0);
        assert_eq!(exec_exit_code(Some(124), None).unwrap(), 124);
    }

    #[test]
    fn a_command_killed_by_a_signal_or_left_without_a_status_never_reads_as_exit_0() {
        // Should a status and a signal both arrive, the signal wins.
        let killed = exec_exit_code(Some(0), Some(russh::Sig::KILL)).unwrap_err();
        assert!(killed.contains("killed by signal KILL"), "got: {killed}");
        let dropped = exec_exit_code(None, None).unwrap_err();
        assert!(dropped.contains("without exit status"), "got: {dropped}");
    }
}

/// Feed one chunk of stream data into `buf`, emitting complete lines via
/// `on_line` using a single `start` cursor and one `buf.drain(..start)` after
/// the loop (O(N) instead of O(N²) per-line drains). When `capture_output` is
/// false, `total` is left untouched and each pending line in `buf` is capped at
/// [`MAX_UNCAPTURED_LINE_BYTES`] so runaway newline-free or `\r`-only output
/// cannot exhaust host memory.
fn feed_stream_lines(
    buf: &mut Vec<u8>,
    data: &[u8],
    is_stderr: bool,
    total: &mut Vec<u8>,
    capture_output: bool,
    on_line: &mut impl FnMut(bool, &str) -> bool,
) -> bool {
    if !capture_output {
        let mut pos = 0usize;
        while pos < data.len() {
            match data[pos..].iter().position(|&b| b == b'\n') {
                Some(rel) => {
                    let piece = &data[pos..pos + rel];
                    pos += rel + 1;
                    if buf.is_empty() && piece.len() <= MAX_UNCAPTURED_LINE_BYTES {
                        let line = String::from_utf8_lossy(piece);
                        if !on_line(is_stderr, line.trim_end_matches('\r')) {
                            return false;
                        }
                    } else {
                        let avail = MAX_UNCAPTURED_LINE_BYTES.saturating_sub(buf.len());
                        if avail > 0 {
                            buf.extend_from_slice(&piece[..piece.len().min(avail)]);
                        }
                        let line = String::from_utf8_lossy(buf);
                        let keep_going = on_line(is_stderr, line.trim_end_matches('\r'));
                        buf.clear();
                        if !keep_going {
                            return false;
                        }
                    }
                }
                None => {
                    let piece = &data[pos..];
                    let avail = MAX_UNCAPTURED_LINE_BYTES.saturating_sub(buf.len());
                    if avail > 0 {
                        buf.extend_from_slice(&piece[..piece.len().min(avail)]);
                    }
                    break;
                }
            }
        }
        return true;
    }
    if total.len() + data.len() > MAX_EXEC_BYTES {
        return true; // capped: drop further bytes, keep draining
    }
    total.extend_from_slice(data);
    buf.extend_from_slice(data);
    let mut start = 0usize;
    let mut keep_going = true;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let end = start + rel;
        let line = String::from_utf8_lossy(&buf[start..end]);
        start = end + 1;
        if !on_line(is_stderr, line.trim_end_matches('\r')) {
            keep_going = false;
            break;
        }
    }
    if start > 0 {
        buf.drain(..start);
    }
    keep_going
}

/// Keep drive paths absolute in the slash-based device browser and SSH URIs.
/// Detect the remote path format independently of the client OS.
pub(super) fn windows_sftp_path(path: &str) -> Option<String> {
    let drive = path.strip_prefix('/').unwrap_or(path);
    match drive.as_bytes() {
        [b'a'..=b'z' | b'A'..=b'Z', b':', b'/' | b'\\', ..] => {
            Some(format!("/{}", drive.replace('\\', "/")))
        }
        [b'a'..=b'z' | b'A'..=b'Z', b':'] => Some(format!("/{drive}/")),
        _ => None,
    }
}

/// The native form of a Windows drive path (`/G:/Code/X` or `G:\\Code\\X` →
/// `G:/Code/X`): what cmd.exe, PowerShell, Git Bash, and Windows git all
/// accept on an exec channel. Forward slashes throughout — every one of
/// those consumers takes them.
pub(super) fn windows_native_path(path: &str) -> Option<String> {
    windows_sftp_path(path).map(|sftp| sftp.strip_prefix('/').unwrap_or(&sftp).to_string())
}

/// Candidate Git Bash executables for a Windows device, derived from
/// `git --exec-path` (e.g. `C:/Program Files/Git/ucrt64/libexec/git-core`)
/// plus the standard Git for Windows install locations.
fn posix_bridge_bash_candidates(exec_path: &str) -> Vec<String> {
    let normalized = exec_path.replace('\\', "/");
    let mut roots: Vec<String> = Vec::new();
    if let Some(prefix) = normalized.strip_suffix("/libexec/git-core") {
        let mut base = prefix.trim_end_matches('/').to_string();
        for sub in ["/ucrt64", "/mingw64", "/mingw32"] {
            if let Some(stripped) = base.strip_suffix(sub) {
                base = stripped.to_string();
                break;
            }
        }
        roots.push(base);
    }
    roots.push("C:/Program Files/Git".to_string());
    roots.push("C:/Program Files (x86)/Git".to_string());
    let mut out: Vec<String> = Vec::new();
    for root in roots {
        let root = root.trim_end_matches('/');
        for rel in ["/bin/bash.exe", "/usr/bin/bash.exe"] {
            let candidate = format!("{root}{rel}");
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Encode a PowerShell script as a shell-neutral `-EncodedCommand` line
/// (bare UTF-16LE base64 token, passed unchanged by cmd.exe, PowerShell,
/// pwsh, and Git Bash).
pub(super) fn powershell_encoded_command(script: &str, flags: &[&str]) -> String {
    use base64::Engine as _;
    let utf16: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    format!("powershell {} -EncodedCommand {encoded}", flags.join(" "))
}

#[cfg(test)]
pub(super) fn decode_powershell_encoded_command(cmd: &str, prefix: &str) -> String {
    use base64::Engine as _;
    let encoded = cmd
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("expected prefix {prefix:?} in {cmd:?}"));
    assert!(is_bridge_safe_path(encoded), "token safe: {encoded}");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    String::from_utf16(&units).unwrap()
}

/// Build a shell-neutral command that opens an interactive PowerShell
/// session rooted at `native_dir` on a Windows SSH device. `-NoProfile`
/// avoids double-sourcing `$PROFILE` when OpenSSH's default shell is
/// already PowerShell.
fn windows_shell_command(native_dir: &str) -> String {
    let ps_dir = native_dir.replace('/', "\\").replace('\'', "''");
    let script = format!("Set-Location -LiteralPath '{ps_dir}'");
    powershell_encoded_command(&script, &["-NoLogo", "-NoProfile", "-NoExit"])
}

/// Build the shell-neutral probe that reports three lines: Git Bash's
/// short path, the device temp directory's short path, and the temp
/// directory's long path. `-EncodedCommand` carries the PowerShell script
/// as a bare base64 token, which cmd.exe, PowerShell, and Git Bash all
/// pass through unchanged.
fn windows_bridge_paths_probe(bash_long: &str) -> String {
    let ps_bash = bash_long.replace('/', "\\").replace('\'', "''");
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         $fso = New-Object -ComObject Scripting.FileSystemObject; \
         $fso.GetFile('{ps_bash}').ShortPath; \
         $t = [System.IO.Path]::GetTempPath(); \
         $fso.GetFolder($t).ShortPath; \
         Write-Output $t"
    );
    powershell_encoded_command(&script, &["-NoProfile"])
}

/// Normalize a path reported by the Windows probe to forward slashes and
/// no trailing slash (`C:/PROGRA~1/Git/bin/bash.exe`).
fn normalize_bridge_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

/// Whether a path can appear unquoted in a command line that must parse
/// identically under cmd.exe, PowerShell, and Git Bash.
fn is_bridge_safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '`'
                        | '$'
                        | '&'
                        | '|'
                        | '<'
                        | '>'
                        | ';'
                        | '('
                        | ')'
                        | '%'
                        | '!'
                        | '^'
                )
        })
}

/// Check both Git execution and the SFTP home used by the device browser.
pub async fn test_connect(
    profile: &DeviceProfile,
    host_key_store: &Arc<HostKeyStore>,
) -> Result<String, String> {
    let session = DeviceSession::new(profile, host_key_store.clone());
    session.ensure_connected().await?;
    let result = async {
        let home = session.home_dir().await?;
        session
            .sftp()
            .await?
            .read_dir(&home)
            .await
            .map_err(|e| format!("cannot browse {home}: {e}"))?;
        let out = session
            .exec("git --version", DEFAULT_EXEC_TIMEOUT)
            .await?
            .checked("git --version")?;
        Ok(out.stdout_str().trim().to_string())
    }
    .await;
    session.disconnect().await;
    result
}

/// Pool of live sessions keyed by device id.
#[derive(Default)]
pub struct DeviceRegistry {
    sessions: parking_lot::Mutex<std::collections::HashMap<String, Arc<DeviceSession>>>,
}

impl DeviceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The session for `profile`, connected. Reuses a live session.
    pub async fn session_for(
        &self,
        profile: &DeviceProfile,
        host_key_store: &Arc<HostKeyStore>,
    ) -> Result<Arc<DeviceSession>, String> {
        let existing = self.sessions.lock().get(&profile.id).cloned();
        if let Some(session) = existing {
            session.ensure_connected().await?;
            return Ok(session);
        }
        let session = DeviceSession::new(profile, host_key_store.clone());
        session.ensure_connected().await?;
        // Another caller may have dialed the same device concurrently:
        // the first insert wins and the loser disconnects its (fully
        // authenticated) session. Overwriting instead would leak the
        // winner's live connection and duplicate the `device-status`
        // event stream for this device. Check + insert are one lock
        // scope (atomic against other dialers); the guard never spans
        // the disconnect await below.
        let winner = {
            let mut slots = self.sessions.lock();
            match slots.get(&profile.id).cloned() {
                Some(winner) => Some(winner),
                None => {
                    slots.insert(profile.id.clone(), session.clone());
                    None
                }
            }
        };
        match winner {
            Some(winner) => {
                session.disconnect().await;
                Ok(winner)
            }
            None => Ok(session),
        }
    }

    /// Live session without connecting (None when never connected).
    pub fn peek(&self, device_id: &str) -> Option<Arc<DeviceSession>> {
        self.sessions.lock().get(device_id).cloned()
    }

    /// Ids of devices with a live (pooled) session, unordered —
    /// diagnostics (`diagnostics_bundle`).
    pub fn connected_device_ids(&self) -> Vec<String> {
        self.sessions.lock().keys().cloned().collect()
    }

    /// Current status without connecting.
    pub fn status(&self, device_id: &str) -> DeviceStatus {
        self.peek(device_id)
            .map(|s| s.status())
            .unwrap_or(DeviceStatus::Disconnected)
    }

    /// Take the session out (e.g. before forgetting a device). Cancels any
    /// running auto-reconnect loop for it — a removed device must not keep
    /// dialing.
    pub fn remove(&self, device_id: &str) -> Option<Arc<DeviceSession>> {
        let session = self.sessions.lock().remove(device_id);
        if let Some(session) = session.as_ref() {
            session.no_reconnect.store(true, Ordering::SeqCst);
        }
        session
    }
}

// ---------------------------------------------------------------------------
// Tests: the watchdog hysteresis and backoff schedules are pure decisions,
// unit-tested here (session-level behavior is covered end-to-end by
// tests/remote_status_churn.rs against an in-process SSH server).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_device_paths_use_sftp_drive_syntax() {
        for path in [
            r"C:\Users\Test User",
            "C:/Users/Test User",
            "/C:/Users/Test User",
        ] {
            assert_eq!(
                windows_sftp_path(path).as_deref(),
                Some("/C:/Users/Test User")
            );
        }
        assert_eq!(windows_sftp_path("/d:").as_deref(), Some("/d:/"));
        assert_eq!(windows_sftp_path("/home/user"), None);
        assert_eq!(windows_sftp_path("C:relative"), None);
    }

    #[test]
    fn windows_native_paths_drop_the_sftp_leading_slash() {
        for path in [
            r"C:\Users\Test User",
            "C:/Users/Test User",
            "/C:/Users/Test User",
        ] {
            assert_eq!(
                windows_native_path(path).as_deref(),
                Some("C:/Users/Test User")
            );
        }
        assert_eq!(windows_native_path("/d:").as_deref(), Some("d:/"));
        assert_eq!(windows_native_path("/home/user"), None);
        assert_eq!(windows_native_path("C:relative"), None);
    }

    #[test]
    fn posix_bridge_candidates_cover_git_install_layouts() {
        let candidates =
            posix_bridge_bash_candidates("C:/Program Files/Git/ucrt64/libexec/git-core");
        assert_eq!(
            candidates.first().map(String::as_str),
            Some("C:/Program Files/Git/bin/bash.exe")
        );
        assert!(candidates.contains(&"C:/Program Files/Git/usr/bin/bash.exe".to_string()));

        let legacy = posix_bridge_bash_candidates("C:/Program Files/Git/mingw64/libexec/git-core");
        assert_eq!(
            legacy.first().map(String::as_str),
            Some("C:/Program Files/Git/bin/bash.exe")
        );

        let custom = posix_bridge_bash_candidates("D:/Tools/Git/libexec/git-core");
        assert_eq!(
            custom.first().map(String::as_str),
            Some("D:/Tools/Git/bin/bash.exe")
        );
        assert!(posix_bridge_bash_candidates("/usr/libexec/git-core")
            .contains(&"C:/Program Files/Git/bin/bash.exe".to_string()));
    }

    #[test]
    fn bridge_paths_probe_is_encoded_and_shell_neutral() {
        let cmd = windows_bridge_paths_probe("C:/Program Files/Git/bin/bash.exe");
        let script =
            decode_powershell_encoded_command(&cmd, "powershell -NoProfile -EncodedCommand ");
        assert!(script.contains("ShortPath"), "{script}");
        assert!(script.contains("GetTempPath"), "{script}");
        assert!(
            script.contains(r"C:\Program Files\Git\bin\bash.exe"),
            "{script}"
        );
    }

    #[test]
    fn windows_shell_command_is_encoded_and_escapes_quotes() {
        let cmd = windows_shell_command("G:/Code/O'Brien Repo");
        let script = decode_powershell_encoded_command(
            &cmd,
            "powershell -NoLogo -NoProfile -NoExit -EncodedCommand ",
        );
        assert_eq!(script, r"Set-Location -LiteralPath 'G:\Code\O''Brien Repo'");
    }

    #[test]
    fn bridge_path_helpers_normalize_and_gate() {
        assert_eq!(
            normalize_bridge_path(r"C:\PROGRA~1\Git\bin\bash.exe"),
            "C:/PROGRA~1/Git/bin/bash.exe"
        );
        assert_eq!(
            normalize_bridge_path(" C:/Users/raulshma/AppData/Local/Temp/ "),
            "C:/Users/raulshma/AppData/Local/Temp"
        );
        assert!(is_bridge_safe_path("C:/PROGRA~1/Git/bin/bash.exe"));
        assert!(is_bridge_safe_path("C:/Users/raulshma/AppData/Local/Temp"));
        assert!(!is_bridge_safe_path("C:/Program Files/Git/bin/bash.exe"));
        assert!(!is_bridge_safe_path("C:/tmp/a&b"));
        assert!(!is_bridge_safe_path("C:/tmp/a;b"));
        assert!(!is_bridge_safe_path("C:/tmp/\"x\""));
        assert!(!is_bridge_safe_path(""));
    }

    #[test]
    fn watchdog_hysteresis_needs_two_consecutive_closed_ticks() {
        assert!(!should_mark_disconnected(0));
        assert!(
            !should_mark_disconnected(1),
            "a single blip (tick racing an op's re-dial) must not flip"
        );
        assert!(should_mark_disconnected(2));
        assert!(
            should_mark_disconnected(3),
            "stays flipped on later closed ticks"
        );
    }

    #[test]
    fn reconnect_backoff_follows_the_schedule_then_caps() {
        assert_eq!(reconnect_backoff_secs(0), 1);
        assert_eq!(reconnect_backoff_secs(1), 2);
        assert_eq!(reconnect_backoff_secs(2), 5);
        assert_eq!(reconnect_backoff_secs(3), 10);
        assert_eq!(reconnect_backoff_secs(4), 30, "cap after the schedule");
        assert_eq!(reconnect_backoff_secs(40), 30, "caps forever");
    }

    #[test]
    fn feed_stream_lines_cursor_and_capture_flag() {
        let mut buf = Vec::new();
        let mut total = Vec::new();
        let mut seen = Vec::new();
        let ok = feed_stream_lines(
            &mut buf,
            b"line1\r\nline2\npartial",
            false,
            &mut total,
            true,
            &mut |is_err, line| {
                seen.push((is_err, line.to_string()));
                true
            },
        );
        assert!(ok);
        assert_eq!(
            seen,
            vec![(false, "line1".to_string()), (false, "line2".to_string())]
        );
        assert_eq!(buf, b"partial");
        assert_eq!(total, b"line1\r\nline2\npartial");

        // Uncaptured mode delivers lines but does not retain bytes in `total`.
        let mut uncaptured_total = Vec::new();
        seen.clear();
        let ok = feed_stream_lines(
            &mut buf,
            b"-end\nnext\n",
            true,
            &mut uncaptured_total,
            false,
            &mut |is_err, line| {
                seen.push((is_err, line.to_string()));
                true
            },
        );
        assert!(ok);
        assert_eq!(
            seen,
            vec![
                (true, "partial-end".to_string()),
                (true, "next".to_string())
            ]
        );
        assert!(buf.is_empty());
        assert!(uncaptured_total.is_empty());

        // Returning false from `on_line` stops processing early.
        let mut abort_buf = Vec::new();
        let mut abort_total = Vec::new();
        let mut count = 0;
        let ok = feed_stream_lines(
            &mut abort_buf,
            b"a\nb\nc\n",
            false,
            &mut abort_total,
            false,
            &mut |_, _| {
                count += 1;
                false
            },
        );
        assert!(!ok);
        assert_eq!(count, 1);
    }

    #[test]
    fn feed_stream_lines_caps_uncaptured_newline_free_chunks() {
        let mut buf = Vec::new();
        let mut total = Vec::new();
        let mut seen = Vec::new();

        // Feed multiple huge newline-free chunks (e.g. `\r`-only progress bar)
        // exceeding MAX_UNCAPTURED_LINE_BYTES several times over.
        let chunk = vec![b'x'; 32 * 1024];
        for _ in 0..8 {
            let ok = feed_stream_lines(&mut buf, &chunk, false, &mut total, false, &mut |_, l| {
                seen.push(l.to_string());
                true
            });
            assert!(ok);
            assert!(
                buf.len() <= MAX_UNCAPTURED_LINE_BYTES,
                "buf grew beyond cap: {}",
                buf.len()
            );
            assert!(total.is_empty());
        }
        assert_eq!(buf.len(), MAX_UNCAPTURED_LINE_BYTES);
        assert!(seen.is_empty(), "no newline yet");

        // When `\n` finally arrives, the truncated line flushes cleanly and
        // subsequent normal lines arrive intact.
        let ok = feed_stream_lines(
            &mut buf,
            b"dropped-tail\nnormal-line\n",
            false,
            &mut total,
            false,
            &mut |_, l| {
                seen.push(l.to_string());
                true
            },
        );
        assert!(ok);
        assert!(buf.is_empty());
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].len(), MAX_UNCAPTURED_LINE_BYTES);
        assert_eq!(seen[1], "normal-line");

        // A single chunk bigger than the cap containing `\n` also stays bounded.
        seen.clear();
        let mut big = vec![b'y'; MAX_UNCAPTURED_LINE_BYTES + 10_000];
        big.extend_from_slice(b"\nafter-big\n");
        let ok = feed_stream_lines(&mut buf, &big, false, &mut total, false, &mut |_, l| {
            seen.push(l.to_string());
            true
        });
        assert!(ok);
        assert!(buf.is_empty());
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].len(), MAX_UNCAPTURED_LINE_BYTES);
        assert_eq!(seen[1], "after-big");
    }

    #[test]
    fn exec_to_writer_rejects_exit_signal_and_missing_exit_status() {
        let mut stderr = Vec::new();
        let mut exit_code = None;
        let mut received = Vec::new();

        // Data chunk followed by ExitSignal must return Err.
        let action = handle_exec_to_writer_msg(
            ChannelMsg::Data {
                data: b"partial".to_vec().into(),
            },
            &mut stderr,
            &mut exit_code,
            &mut |chunk| {
                received.extend_from_slice(chunk);
                Ok(())
            },
        )
        .expect("data chunk ok");
        assert!(matches!(action, WriterMsgAction::Continue));
        assert_eq!(received, b"partial");

        let sig_err = handle_exec_to_writer_msg(
            ChannelMsg::ExitSignal {
                signal_name: russh::Sig::KILL,
                core_dumped: false,
                error_message: String::new(),
                lang_tag: String::new(),
            },
            &mut stderr,
            &mut exit_code,
            &mut |_| Ok(()),
        )
        .expect_err("ExitSignal must fail");
        assert!(
            sig_err.contains("killed by signal") && sig_err.contains("KILL"),
            "got: {sig_err}"
        );

        // Channel close without ExitStatus must fail instead of returning exit 0.
        let missing_err =
            finish_exec_to_writer(None, stderr.clone()).expect_err("missing exit status must fail");
        assert!(
            missing_err.contains("without exit status"),
            "got: {missing_err}"
        );

        // Explicit ExitStatus succeeds with the reported exit code.
        let action = handle_exec_to_writer_msg(
            ChannelMsg::ExitStatus { exit_status: 0 },
            &mut stderr,
            &mut exit_code,
            &mut |_| Ok(()),
        )
        .expect("ExitStatus ok");
        assert!(matches!(action, WriterMsgAction::Continue));
        let (code, _) = finish_exec_to_writer(exit_code, stderr).expect("complete ok");
        assert_eq!(code, 0);
    }
}
