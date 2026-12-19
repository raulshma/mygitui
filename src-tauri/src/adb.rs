//! Native ADB backend for the footer Android mini menu (parity with
//! adb_helper's mini mode, reimplemented on mygitui seams).
//!
//! Two lanes, chosen per operation:
//! - Wire host queries (`host:version`, `host:devices-l`, `host:connect`,
//!   `host:kill`) over one short TCP round-trip each. Warm status polls
//!   spawn nothing, and — critically — no autostart side effect: the `adb`
//!   CLI starts the server on almost any invocation, which would make a
//!   stopped daemon read as running. This is the same reason adb_helper
//!   speaks the protocol for polling.
//! - CLI argv (never a shell) for the operations the wire protocol cannot
//!   express here: `start-server`, `pair` (TLS/SPAKE handshake), `tcpip`,
//!   `reboot`, `shell getprop` enrichment, and detached `scrcpy`.
//!   Every CLI run is timeout-bounded and its output capped.
//!
//! Resource posture: snapshot polls are one version query + one
//! devices-l query (milliseconds, no fork when warm); `getprop` metadata
//! is fetched once per online serial and cached (re-fetched only while
//! empty, the adb_helper `describe` rule; cold misses enrich in one
//! parallel wave of at most 4 shells); logcat/deploy do NOT run here —
//! the FE drives them through the existing action runner. A command
//! history ring (cap 50) backs the dialog's last-command footer/overlay.
//! All user-supplied serials/addresses/codes are validated before use.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use ts_rs::TS;

// ---------------------------------------------------------------------------
// Wire types (ts-rs exported; snake_case end to end)
// ---------------------------------------------------------------------------

/// Connection state of one ADB target (`devices-l` state token mapped).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum AdbDeviceState {
    /// `device` — authorized and online.
    Online,
    /// `offline` (or any unrecognized state token).
    Offline,
    /// `unauthorized` — waiting on the on-device RSA dialog.
    Unauthorized,
}

/// How a target reaches the daemon (mirrors adb_helper's classification).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum AdbTransport {
    Usb,
    WifiTcpIp,
    WifiMdns,
    Emulator,
}

impl AdbTransport {
    /// adb_helper's canonical sub-labels.
    fn label(self) -> &'static str {
        match self {
            AdbTransport::Usb => "USB-C · Direct",
            AdbTransport::WifiMdns => "Wi-Fi · mDNS",
            AdbTransport::WifiTcpIp => "Wi-Fi · TCP/IP",
            AdbTransport::Emulator => "Local AVD · QEMU",
        }
    }
}

/// One Android target as the mini dialog renders it.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct AdbTarget {
    pub serial: String,
    pub model: String,
    pub state: AdbDeviceState,
    pub transport: AdbTransport,
    /// `Android 15 (API 35)`-style label; unauthorized targets carry the
    /// `· Pending RSA key` suffix (adb_helper `transport_label` rule,
    /// folded into the one label the row shows).
    pub transport_label: String,
    pub api_level: u32,
    pub android_version: String,
    pub abi: String,
}

/// One poll's worth of daemon + device truth (no autostart side effects).
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct AdbSnapshot {
    /// The `adb` CLI binary resolved (wire queries work even without it,
    /// but start-server/pair need it).
    pub available: bool,
    pub adb_path: Option<String>,
    /// `host:port` of the server endpoint this backend talks to.
    pub endpoint: String,
    pub daemon_running: bool,
    /// `devices-l` round-trip in ms (`None` while the daemon is down).
    pub latency_ms: Option<f64>,
    pub devices: Vec<AdbTarget>,
    /// Serials with a live scrcpy child spawned by this backend.
    pub scrcpy_running: Vec<String>,
}

/// Result of one user-invoked adb operation (also its history entry).
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct AdbCommandResult {
    /// Console-style label, e.g. `adb -s emulator-5554 reboot`.
    pub label: String,
    pub duration_ms: f64,
    pub failed: bool,
    /// Combined output, char-capped (the history overlay's response text).
    pub output: String,
}

/// One recorded daemon-side operation for the history overlay/footer.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct AdbHistoryEntry {
    pub label: String,
    pub response: String,
    pub duration_ms: f64,
    pub failed: bool,
}

// ---------------------------------------------------------------------------
// Constants / static state
// ---------------------------------------------------------------------------

const DEFAULT_PORT: u16 = 5037;
const WIRE_VERSION_TIMEOUT: Duration = Duration::from_millis(400);
const WIRE_DEVICES_TIMEOUT: Duration = Duration::from_millis(1_500);
const WIRE_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const CLI_START_TIMEOUT: Duration = Duration::from_secs(10);
const CLI_PAIR_TIMEOUT: Duration = Duration::from_secs(20);
const CLI_TCPIP_TIMEOUT: Duration = Duration::from_secs(6);
const CLI_REBOOT_TIMEOUT: Duration = Duration::from_secs(6);
const CLI_GETPROP_TIMEOUT: Duration = Duration::from_millis(1_500);
const CLI_RSA_TIMEOUT: Duration = Duration::from_secs(3);
const TCPIP_PORT: u16 = 5555;
/// History ring depth (mini overlay depth; bounded memory).
const HISTORY_CAP: usize = 50;
/// Output retained in one history entry / command result.
const OUTPUT_CAP_CHARS: usize = 4_000;
/// CLI stdout/stderr retained per run (devices/getprop/pair outputs are
/// small; the cap only guards a pathological binary).
const CLI_OUTPUT_CAP_BYTES: u64 = 1 << 20;
/// Online devices enriched with getprop per snapshot, fetched in
/// parallel (the rest wait for the next poll; cached serials cost
/// nothing). Bounds a cold-cache snapshot's shell-outs to one short
/// wave instead of a sequential chain.
const MAX_ENRICH_PER_SNAPSHOT: usize = 4;

#[derive(Default)]
struct AdbState {
    /// `(android_version, api_level, abi)` per serial, learned once.
    props_cache: HashMap<String, (String, u32, String)>,
    history: VecDeque<AdbHistoryEntry>,
    scrcpy: HashMap<String, Child>,
}

static STATE: std::sync::OnceLock<Mutex<AdbState>> = std::sync::OnceLock::new();

fn state() -> &'static Mutex<AdbState> {
    STATE.get_or_init(|| Mutex::new(AdbState::default()))
}

fn endpoint() -> (String, u16) {
    let host = std::env::var("ANDROID_ADB_SERVER_HOST")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = std::env::var("ANDROID_ADB_SERVER_PORT")
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    (host, port)
}

fn endpoint_string() -> String {
    let (host, port) = endpoint();
    format!("{host}:{port}")
}

// ---------------------------------------------------------------------------
// Binary resolution (PATH + SDK platform-tools; GUI PATHs miss shells)
// ---------------------------------------------------------------------------

fn exe_name(bin: &str) -> String {
    if cfg!(windows) {
        format!("{bin}.exe")
    } else {
        bin.to_string()
    }
}

fn is_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Resolves `adb` from SDK installs first (the reliable GUI-launch
/// locations), then PATH. Cheap stat calls; called per snapshot.
fn which_adb() -> Option<PathBuf> {
    let exe = exe_name("adb");
    let mut candidates: Vec<PathBuf> = Vec::new();
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(root) = std::env::var(var) {
            if !root.trim().is_empty() {
                candidates.push(PathBuf::from(root).join("platform-tools").join(&exe));
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join("Library/Android/sdk/platform-tools").join(&exe));
        candidates.push(home.join("Android/Sdk/platform-tools").join(&exe));
    }
    if cfg!(windows) {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local)
                    .join("Android/Sdk/platform-tools")
                    .join(&exe),
            );
        }
    }
    if let Some(found) = candidates.into_iter().find(|p| is_file(p)) {
        return Some(found);
    }
    which_on_path("adb")
}

/// Resolves `scrcpy` on PATH plus the usual macOS package-manager dirs a
/// GUI-launched process may miss from PATH.
fn which_scrcpy() -> Option<PathBuf> {
    if let Some(found) = which_on_path("scrcpy") {
        return Some(found);
    }
    let exe = exe_name("scrcpy");
    ["/opt/homebrew/bin", "/usr/local/bin"]
        .iter()
        .map(|dir| PathBuf::from(dir).join(&exe))
        .find(|p| is_file(p))
}

fn which_on_path(bin: &str) -> Option<PathBuf> {
    let exe = exe_name(bin);
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let candidate = dir.join(&exe);
            candidate.is_file().then_some(candidate)
        })
    })
}

// ---------------------------------------------------------------------------
// Input validation (serials/addresses/codes arrive from the FE)
// ---------------------------------------------------------------------------

/// adb serials: USB ids, `emulator-NNNN`, `host:port`, mDNS service names.
/// Anything outside this alphabet (whitespace, quotes, shell metachars,
/// option dashes) is rejected before it can become an argv element.
fn valid_serial(serial: &str) -> bool {
    !serial.is_empty()
        && serial.len() <= 160
        && !serial.starts_with('-')
        && serial
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// `host[:port]` for connect/pair: DNS names, IPv4, mDNS `*.local`.
/// Bracketed IPv6 is rejected (the dialog's field targets LAN pairing).
fn valid_address(address: &str) -> bool {
    if address.is_empty() || address.len() > 253 || address.starts_with('-') {
        return false;
    }
    if !address
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
    {
        return false;
    }
    if let Some((_, port)) = address.rsplit_once(':') {
        if port.parse::<u16>().is_err() {
            return false;
        }
    }
    true
}

/// Wireless pairing codes are exactly six digits.
fn valid_pair_code(code: &str) -> bool {
    code.len() == 6 && code.chars().all(|c| c.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Wire protocol (host services only — the poll/connect/kill surface)
// ---------------------------------------------------------------------------

/// Frames one service request: 4-hex length prefix + service string.
fn frame(service: &str) -> Vec<u8> {
    format!("{:04x}{service}", service.len()).into_bytes()
}

fn connect_wire(timeout: Duration) -> Result<TcpStream, String> {
    let (host, port) = endpoint();
    let host = if host == "localhost" {
        "127.0.0.1".to_string()
    } else {
        host
    };
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("adb endpoint {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("adb endpoint {host}:{port} did not resolve"))?;
    let stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("adb daemon unreachable at {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    Ok(stream)
}

fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> Result<(), String> {
    stream
        .read_exact(buf)
        .map_err(|e| format!("adb wire read: {e}"))
}

/// Sends one host service and reads its `OKAY` + length-prefixed payload.
fn wire_query(service: &str, timeout: Duration) -> Result<String, String> {
    let mut stream = connect_wire(timeout)?;
    stream
        .write_all(&frame(service))
        .map_err(|e| format!("adb wire write: {e}"))?;
    let mut status = [0u8; 4];
    read_exact(&mut stream, &mut status)?;
    if &status != b"OKAY" {
        // `FAIL` + length-prefixed reason (when the server sends one).
        let mut len_buf = [0u8; 4];
        let reason = read_exact(&mut stream, &mut len_buf)
            .ok()
            .and_then(|()| {
                let len = usize::from_str_radix(std::str::from_utf8(&len_buf).ok()?, 16).ok()?;
                let mut payload = vec![0u8; len];
                stream.read_exact(&mut payload).ok()?;
                Some(String::from_utf8_lossy(&payload).into_owned())
            })
            .unwrap_or_else(|| "daemon rejected the request".to_string());
        return Err(reason);
    }
    let mut len_buf = [0u8; 4];
    read_exact(&mut stream, &mut len_buf)?;
    let len = usize::from_str_radix(
        std::str::from_utf8(&len_buf).map_err(|_| "adb wire: bad length".to_string())?,
        16,
    )
    .map_err(|_| "adb wire: bad length".to_string())?;
    let mut payload = vec![0u8; len];
    read_exact(&mut stream, &mut payload)?;
    Ok(String::from_utf8_lossy(&payload).into_owned())
}

/// `host:kill` fire-and-status: the server closes the connection as it
/// exits, so a read error after a successful write still means "killed"
/// (adb_helper's kill_server rule). Connect failure also reads as a no-op
/// success — killing a stopped daemon is not an error.
fn wire_kill(timeout: Duration) -> Result<String, String> {
    let mut stream = match connect_wire(timeout) {
        Ok(stream) => stream,
        Err(_) => return Ok("adb kill-server".to_string()),
    };
    let _ = stream.write_all(&frame("host:kill"));
    let mut status = [0u8; 4];
    match stream.read_exact(&mut status) {
        Ok(()) if &status == b"OKAY" => Ok("adb kill-server".to_string()),
        _ => Ok("adb kill-server".to_string()),
    }
}

// ---------------------------------------------------------------------------
// CLI runner (bounded, capped, no-window)
// ---------------------------------------------------------------------------

struct CliOutput {
    stdout: String,
    stderr: String,
    code: i32,
}

fn cli_run(
    binary: &std::path::Path,
    args: &[&str],
    timeout: Duration,
) -> Result<CliOutput, String> {
    let mut child = crate::process::command(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run {}: {e}", binary.display()))?;
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    let mut handles = Vec::new();
    fn spawn_reader<R: Read + Send + 'static>(
        pipe: Option<R>,
        is_out: bool,
        tx: std::sync::mpsc::Sender<(bool, Vec<u8>)>,
    ) -> Option<std::thread::JoinHandle<()>> {
        pipe.map(|pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut limited = pipe.take(CLI_OUTPUT_CAP_BYTES);
                let _ = limited.read_to_end(&mut buf);
                let _ = tx.send((is_out, buf));
            })
        })
    }
    if let Some(h) = spawn_reader(child.stdout.take(), true, tx.clone()) {
        handles.push(h);
    }
    if let Some(h) = spawn_reader(child.stderr.take(), false, tx.clone()) {
        handles.push(h);
    }
    drop(tx);
    let started = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} timed out after {}s",
                        binary.display(),
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("waiting on {}: {e}", binary.display())),
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for (is_out, buf) in rx {
        if is_out {
            stdout = buf;
        } else {
            stderr = buf;
        }
    }
    for handle in handles {
        let _ = handle.join();
    }
    Ok(CliOutput {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        code,
    })
}

/// `adb` present-and-runnable test used by every CLI lane.
fn require_adb() -> Result<PathBuf, String> {
    which_adb().ok_or_else(|| {
        "adb was not found. Install Android platform-tools (or set ANDROID_HOME) so `adb` is on PATH."
            .to_string()
    })
}

// ---------------------------------------------------------------------------
// Parsing (pure; fixtures mirror real `devices -l` output)
// ---------------------------------------------------------------------------

fn classify_transport(serial: &str, usb: &str, dns: &str) -> AdbTransport {
    if serial.starts_with("emulator-") {
        return AdbTransport::Emulator;
    }
    if is_ipv4_serial(serial) {
        return if dns.is_empty() {
            AdbTransport::WifiTcpIp
        } else {
            AdbTransport::WifiMdns
        };
    }
    if !dns.is_empty() {
        return AdbTransport::WifiMdns;
    }
    if !usb.is_empty() {
        return AdbTransport::Usb;
    }
    if serial.contains("_adb") || serial.contains(".local") || serial.contains("-adb-") {
        AdbTransport::WifiMdns
    } else {
        AdbTransport::Usb
    }
}

fn is_ipv4_serial(serial: &str) -> bool {
    let Some((host, port)) = serial.rsplit_once(':') else {
        return false;
    };
    host.parse::<std::net::Ipv4Addr>().is_ok() && port.parse::<u16>().is_ok()
}

fn prettify_model(serial: &str) -> String {
    if let Some(rest) = serial.strip_prefix("emulator-") {
        return format!("Android Emulator {rest}");
    }
    serial.chars().take(12).collect()
}

fn transport_label(state: AdbDeviceState, transport: AdbTransport) -> String {
    if state == AdbDeviceState::Unauthorized {
        let prefix = match transport {
            AdbTransport::Usb => "USB-C",
            AdbTransport::WifiMdns | AdbTransport::WifiTcpIp => "Wi-Fi",
            AdbTransport::Emulator => "Local AVD",
        };
        return format!("{prefix} · Pending RSA key");
    }
    transport.label().to_string()
}

/// Parses `adb devices -l` text (the wire `host:devices-l` payload has no
/// header line; the CLI's does — both are accepted).
fn parse_devices(text: &str) -> Vec<AdbTarget> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        let Some(state) = fields.next() else { continue };
        if serial == "daemon" || state == "not found" {
            continue;
        }
        let mut kv: Vec<(String, String)> = Vec::new();
        let mut pending_key: Option<String> = None;
        for token in fields {
            if let Some((k, v)) = token.split_once(':') {
                if v.is_empty() {
                    pending_key = Some(k.to_string());
                } else {
                    kv.push((k.to_string(), v.to_string()));
                }
            } else if let Some(key) = pending_key.take() {
                kv.push((key, token.to_string()));
            }
        }
        let get = |key: &str| {
            kv.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let model_raw = get("model");
        let model = if model_raw.is_empty() {
            prettify_model(serial)
        } else {
            model_raw.replace('_', " ")
        };
        let state = match state {
            "device" => AdbDeviceState::Online,
            "unauthorized" => AdbDeviceState::Unauthorized,
            _ => AdbDeviceState::Offline,
        };
        let transport = classify_transport(serial, &get("usb"), &get("dns"));
        out.push(AdbTarget {
            serial: serial.to_string(),
            model,
            state,
            transport,
            transport_label: transport_label(state, transport),
            api_level: 0,
            android_version: String::new(),
            abi: String::new(),
        });
    }
    out
}

/// Parses a full `getprop` dump (`[key]: [value]` lines).
fn parse_getprop_dump(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            if let Some((key, value)) = rest.split_once("]: [") {
                out.insert(key.to_string(), value.trim_end_matches(']').to_string());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Snapshot (poll path: wire-only + cached getprop enrichment)
// ---------------------------------------------------------------------------

fn shell_getprop(binary: &std::path::Path, serial: &str) -> HashMap<String, String> {
    let args = ["-s", serial, "shell", "getprop"];
    match cli_run(binary, &args, CLI_GETPROP_TIMEOUT) {
        Ok(out) if out.code == 0 => parse_getprop_dump(&out.stdout),
        _ => HashMap::new(),
    }
}

/// Enriches online targets from the per-serial props cache: a getprop
/// shell runs only on a cache miss (and only while it keeps answering
/// empty), at most `MAX_ENRICH_PER_SNAPSHOT` per call, in parallel.
/// Warm polls therefore spawn nothing; a cold poll pays one short wave.
/// Entries for vanished serials are pruned.
fn describe(binary: Option<&std::path::Path>, devices: &mut [AdbTarget]) {
    {
        let live: std::collections::HashSet<&str> =
            devices.iter().map(|d| d.serial.as_str()).collect();
        let mut state = state().lock().expect("adb state poisoned");
        state
            .props_cache
            .retain(|serial, _| live.contains(serial.as_str()));
    }
    // Fill from cache; collect the misses worth one shell wave.
    let mut misses: Vec<usize> = Vec::new();
    {
        let state = state().lock().expect("adb state poisoned");
        for (index, device) in devices.iter_mut().enumerate() {
            if device.state != AdbDeviceState::Online {
                continue;
            }
            match state.props_cache.get(&device.serial) {
                Some((version, api, abi)) => {
                    if device.android_version.is_empty() {
                        device.android_version = version.clone();
                    }
                    if device.api_level == 0 {
                        device.api_level = *api;
                    }
                    if device.abi.is_empty() {
                        device.abi = abi.clone();
                    }
                }
                None => {
                    if misses.len() < MAX_ENRICH_PER_SNAPSHOT {
                        misses.push(index);
                    }
                }
            }
        }
    }
    let Some(binary) = binary else { return };
    if misses.is_empty() {
        return;
    }
    let fetched: Vec<(usize, HashMap<String, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = misses
            .iter()
            .map(|&index| {
                let serial = devices[index].serial.as_str();
                scope.spawn(move || (index, shell_getprop(binary, serial)))
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    });
    for (index, props) in fetched {
        let version = props
            .get("ro.build.version.release")
            .cloned()
            .unwrap_or_default();
        let api: u32 = props
            .get("ro.build.version.sdk")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let abi = props.get("ro.product.cpu.abi").cloned().unwrap_or_default();
        if version.is_empty() && api == 0 && abi.is_empty() {
            continue; // retried next poll; an empty answer caches nothing
        }
        let serial = devices[index].serial.clone();
        {
            let mut state = state().lock().expect("adb state poisoned");
            state
                .props_cache
                .insert(serial, (version.clone(), api, abi.clone()));
        }
        let device = &mut devices[index];
        device.android_version = version;
        device.api_level = api;
        device.abi = abi;
    }
}

/// Reaps exited scrcpy children; returns the still-running serials.
fn scrcpy_running() -> Vec<String> {
    let mut state = state().lock().expect("adb state poisoned");
    state
        .scrcpy
        .retain(|_, child| matches!(child.try_wait(), Ok(None)));
    let mut serials: Vec<String> = state.scrcpy.keys().cloned().collect();
    serials.sort();
    serials
}

pub(crate) fn snapshot_sync() -> AdbSnapshot {
    let adb_path = which_adb();
    let started = Instant::now();
    let version_ok = wire_query("host:version", WIRE_VERSION_TIMEOUT).is_ok();
    let (running, latency_ms, mut devices) = if version_ok {
        match wire_query("host:devices-l", WIRE_DEVICES_TIMEOUT) {
            Ok(text) => (
                true,
                Some(started.elapsed().as_secs_f64() * 1000.0),
                parse_devices(&text),
            ),
            Err(_) => (true, None, Vec::new()),
        }
    } else {
        (false, None, Vec::new())
    };
    if running {
        describe(adb_path.as_deref(), &mut devices);
    }
    AdbSnapshot {
        available: adb_path.is_some(),
        adb_path: adb_path.map(|p| p.display().to_string()),
        endpoint: endpoint_string(),
        daemon_running: running,
        latency_ms,
        devices,
        scrcpy_running: scrcpy_running(),
    }
}

// ---------------------------------------------------------------------------
// History recording
// ---------------------------------------------------------------------------

fn cap_output(text: &str) -> String {
    if text.chars().count() <= OUTPUT_CAP_CHARS {
        return text.to_string();
    }
    let mut out = String::with_capacity(OUTPUT_CAP_CHARS);
    for ch in text.chars().take(OUTPUT_CAP_CHARS) {
        out.push(ch);
    }
    out.push('…');
    out
}

fn record(label: String, started: Instant, output: String, failed: bool) -> AdbCommandResult {
    let output = cap_output(output.trim());
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let result = AdbCommandResult {
        label: label.clone(),
        duration_ms,
        failed,
        output: output.clone(),
    };
    let mut state = state().lock().expect("adb state poisoned");
    state.history.push_back(AdbHistoryEntry {
        label,
        response: output,
        duration_ms,
        failed,
    });
    while state.history.len() > HISTORY_CAP {
        state.history.pop_front();
    }
    result
}

pub(crate) fn history() -> Vec<AdbHistoryEntry> {
    state()
        .lock()
        .expect("adb state poisoned")
        .history
        .iter()
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Operations (each records its history entry; durations are wall-clock)
// ---------------------------------------------------------------------------

pub(crate) fn op_daemon_start() -> AdbCommandResult {
    let label = "adb start-server".to_string();
    let started = Instant::now();
    match require_adb().and_then(|bin| cli_run(&bin, &["start-server"], CLI_START_TIMEOUT)) {
        Ok(out) => {
            let text = format!("{}{}", out.stdout, out.stderr);
            record(label, started, text, out.code != 0)
        }
        Err(e) => record(label, started, e, true),
    }
}

pub(crate) fn op_daemon_kill() -> AdbCommandResult {
    let label = "adb kill-server".to_string();
    let started = Instant::now();
    match wire_kill(Duration::from_secs(3)) {
        Ok(out) => record(label, started, out, false),
        Err(e) => record(label, started, e, true),
    }
}

pub(crate) fn op_daemon_restart() -> AdbCommandResult {
    // Sequential on one thread: concurrent start can land before kill and
    // leave the daemon down (adb_helper's restart rule). Two history
    // entries, like the source: kill then start.
    let _ = op_daemon_kill();
    op_daemon_start()
}

pub(crate) fn op_connect(address: &str) -> AdbCommandResult {
    let label = format!("adb connect {address}");
    let started = Instant::now();
    if !valid_address(address) {
        return record(label, started, format!("invalid address: {address}"), true);
    }
    match wire_query(&format!("host:connect:{address}"), WIRE_CONNECT_TIMEOUT) {
        Ok(reply) => {
            let failed =
                reply.to_lowercase().contains("failed") || reply.to_lowercase().contains("cannot");
            record(label, started, reply, failed)
        }
        Err(e) => record(label, started, e, true),
    }
}

pub(crate) fn op_pair(address: &str, code: &str) -> AdbCommandResult {
    let label = format!("adb pair {address} {code}");
    let started = Instant::now();
    if !valid_address(address) {
        return record(label, started, format!("invalid address: {address}"), true);
    }
    if !valid_pair_code(code) {
        return record(
            label,
            started,
            "pairing code must be exactly 6 digits".into(),
            true,
        );
    }
    let args = ["pair", address, code];
    match require_adb().and_then(|bin| cli_run(&bin, &args, CLI_PAIR_TIMEOUT)) {
        Ok(out) => {
            let text = format!("{}{}", out.stdout, out.stderr);
            let failed = out.code != 0 || text.to_lowercase().contains("failed");
            record(label, started, text, failed)
        }
        Err(e) => record(label, started, e, true),
    }
}

pub(crate) fn op_tcpip(serial: &str) -> AdbCommandResult {
    let label = format!("adb -s {serial} tcpip {TCPIP_PORT}");
    let started = Instant::now();
    if !valid_serial(serial) {
        return record(label, started, format!("invalid serial: {serial}"), true);
    }
    let port = TCPIP_PORT.to_string();
    let args = ["-s", serial, "tcpip", port.as_str()];
    match require_adb().and_then(|bin| cli_run(&bin, &args, CLI_TCPIP_TIMEOUT)) {
        Ok(out) => {
            let text = format!("{}{}", out.stdout, out.stderr);
            record(label, started, text, out.code != 0)
        }
        Err(e) => record(label, started, e, true),
    }
}

pub(crate) fn op_reboot(serial: &str) -> AdbCommandResult {
    let label = format!("adb -s {serial} reboot");
    let started = Instant::now();
    if !valid_serial(serial) {
        return record(label, started, format!("invalid serial: {serial}"), true);
    }
    let args = ["-s", serial, "reboot"];
    match require_adb().and_then(|bin| cli_run(&bin, &args, CLI_REBOOT_TIMEOUT)) {
        Ok(out) => {
            let text = format!("{}{}", out.stdout, out.stderr);
            record(label, started, text, out.code != 0)
        }
        Err(e) => record(label, started, e, true),
    }
}

pub(crate) fn op_prompt_rsa(serial: &str) -> AdbCommandResult {
    let label = format!("adb -s {serial} shell getprop ro.build.version.sdk");
    let started = Instant::now();
    if !valid_serial(serial) {
        return record(label, started, format!("invalid serial: {serial}"), true);
    }
    let args = ["-s", serial, "shell", "getprop", "ro.build.version.sdk"];
    match require_adb().and_then(|bin| cli_run(&bin, &args, CLI_RSA_TIMEOUT)) {
        Ok(out) => {
            // An unauthorized target exits nonzero with "device
            // unauthorized" — that IS the prompt having been triggered;
            // the FE phrases it from the output text.
            let text = format!("{}{}", out.stdout, out.stderr);
            record(label, started, text, out.code != 0)
        }
        Err(e) => record(label, started, e, true),
    }
}

fn scrcpy_display(serial: &str) -> String {
    format!("scrcpy -s {serial} --video-bit-rate 8M --max-fps 60 --stay-awake")
}

pub(crate) fn op_scrcpy_start(serial: &str) -> AdbCommandResult {
    let label = scrcpy_display(serial);
    let started = Instant::now();
    if !valid_serial(serial) {
        return record(label, started, format!("invalid serial: {serial}"), true);
    }
    let already_running = {
        let mut state = state().lock().expect("adb state poisoned");
        state
            .scrcpy
            .retain(|_, child| matches!(child.try_wait(), Ok(None)));
        state.scrcpy.contains_key(serial)
    };
    if already_running {
        return record(
            label,
            started,
            format!("scrcpy already running for {serial}"),
            false,
        );
    }
    let Some(binary) = which_scrcpy() else {
        return record(
            label,
            started,
            "scrcpy was not found on PATH. Install scrcpy v2+ (e.g. `brew install scrcpy` or your distro package).".into(),
            true,
        );
    };
    let args = [
        "-s",
        serial,
        "--video-bit-rate",
        "8M",
        "--max-fps",
        "60",
        "--stay-awake",
    ];
    match crate::process::command(&binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            // Drop the guard before `record()` re-locks STATE: std
            // Mutex is non-reentrant, so holding it across the call
            // deadlocks this command (and wedges every later snapshot
            // and op behind the same mutex) forever.
            {
                let mut state = state().lock().expect("adb state poisoned");
                state.scrcpy.insert(serial.to_string(), child);
            }
            record(
                label,
                started,
                format!("scrcpy attached to {serial}"),
                false,
            )
        }
        Err(e) => record(
            label,
            started,
            format!("failed to launch scrcpy for {serial}: {e}"),
            true,
        ),
    }
}

pub(crate) fn op_scrcpy_stop(serial: &str) -> AdbCommandResult {
    let label = format!("kill scrcpy (-s {serial})");
    let started = Instant::now();
    if !valid_serial(serial) {
        return record(label, started, format!("invalid serial: {serial}"), true);
    }
    let child = {
        let mut state = state().lock().expect("adb state poisoned");
        state.scrcpy.remove(serial)
    };
    match child {
        Some(mut child) => {
            let _ = child.kill();
            let _ = child.wait();
            record(
                label,
                started,
                format!("scrcpy stopped for {serial}"),
                false,
            )
        }
        None => record(
            label,
            started,
            format!("scrcpy is not running for {serial}"),
            true,
        ),
    }
}

// ---------------------------------------------------------------------------
// Tauri commands (async + spawn_blocking: subprocess/wire work off-thread)
// ---------------------------------------------------------------------------

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_snapshot() -> Result<AdbSnapshot, String> {
    tauri::async_runtime::spawn_blocking(snapshot_sync)
        .await
        .map_err(|e| format!("adb_snapshot task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_history() -> Result<Vec<AdbHistoryEntry>, String> {
    Ok(history())
}

macro_rules! adb_op_command {
    ($name:ident, $op:expr) => {
        #[tauri::command(rename_all = "snake_case")]
        pub async fn $name() -> Result<AdbCommandResult, String> {
            tauri::async_runtime::spawn_blocking($op)
                .await
                .map_err(|e| format!("{} task failed: {e}", stringify!($name)))
        }
    };
}

adb_op_command!(adb_daemon_start, op_daemon_start);
adb_op_command!(adb_daemon_restart, op_daemon_restart);
adb_op_command!(adb_daemon_kill, op_daemon_kill);

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_connect(address: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_connect(&address))
        .await
        .map_err(|e| format!("adb_connect task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_pair(address: String, code: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_pair(&address, &code))
        .await
        .map_err(|e| format!("adb_pair task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_tcpip(serial: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_tcpip(&serial))
        .await
        .map_err(|e| format!("adb_tcpip task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_reboot(serial: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_reboot(&serial))
        .await
        .map_err(|e| format!("adb_reboot task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_prompt_rsa(serial: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_prompt_rsa(&serial))
        .await
        .map_err(|e| format!("adb_prompt_rsa task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_scrcpy_start(serial: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_scrcpy_start(&serial))
        .await
        .map_err(|e| format!("adb_scrcpy_start task failed: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn adb_scrcpy_stop(serial: String) -> Result<AdbCommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || op_scrcpy_stop(&serial))
        .await
        .map_err(|e| format!("adb_scrcpy_stop task failed: {e}"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_service_requests() {
        assert_eq!(frame("host:version"), b"000chost:version".to_vec());
        assert_eq!(frame("host:devices-l").len(), 4 + "host:devices-l".len());
    }

    #[test]
    fn parses_devices_l_shapes() {
        let text = "\
42191FDKD0018A\tdevice usb:1-1.4 product:tokamak model:Pixel_9_Pro device:tokamak transport_id:3
192.168.1.42:5555\tdevice product:soc model:Galaxy_S24 device:e3q transport_id:2
emulator-5554\tdevice product:sdk_gphone model:sdk_gphone64_arm64 device:emu64a transport_id:1
R58M20ABC\tunauthorized usb:2-1 product:panther model:Pixel_7 device:panther transport_id:4
ZY22\t offline
";
        let out = parse_devices(text);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0].serial, "42191FDKD0018A");
        assert_eq!(out[0].state, AdbDeviceState::Online);
        assert_eq!(out[0].transport, AdbTransport::Usb);
        assert_eq!(out[0].model, "Pixel 9 Pro");
        assert_eq!(out[0].transport_label, "USB-C · Direct");
        assert_eq!(out[1].transport, AdbTransport::WifiTcpIp);
        assert_eq!(out[1].model, "Galaxy S24");
        assert_eq!(out[2].transport, AdbTransport::Emulator);
        assert_eq!(out[2].model, "sdk gphone64 arm64");
        assert_eq!(out[3].state, AdbDeviceState::Unauthorized);
        assert_eq!(out[3].transport_label, "USB-C · Pending RSA key");
        assert_eq!(out[4].state, AdbDeviceState::Offline);
    }

    #[test]
    fn parses_cli_devices_header_and_mdns_serial() {
        let text = "List of devices attached\nadb-9SX8._adb-tls-connect._tcp\tdevice product:x model:Y device:z\n";
        let out = parse_devices(text);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].transport, AdbTransport::WifiMdns);
    }

    #[test]
    fn parses_getprop_dump() {
        let dump = "[ro.build.version.sdk]: [35]\n[ro.build.version.release]: [15]\n[ro.product.cpu.abi]: [arm64-v8a]\n[ro.product.model]: [Pixel 9]\n";
        let props = parse_getprop_dump(dump);
        assert_eq!(
            props.get("ro.build.version.sdk").map(String::as_str),
            Some("35")
        );
        assert_eq!(
            props.get("ro.product.cpu.abi").map(String::as_str),
            Some("arm64-v8a")
        );
    }

    #[test]
    fn validates_serials_addresses_and_codes() {
        assert!(valid_serial("42191FDKD0018A"));
        assert!(valid_serial("emulator-5554"));
        assert!(valid_serial("192.168.1.42:5555"));
        assert!(valid_serial("adb-123._adb-tls-connect._tcp"));
        assert!(!valid_serial(""));
        assert!(!valid_serial("-s"));
        assert!(!valid_serial("a b"));
        assert!(!valid_serial("a;rm -rf /"));
        assert!(!valid_serial("a|b"));

        assert!(valid_address("192.168.1.42:37123"));
        assert!(valid_address("pixel.local:5555"));
        assert!(valid_address("192.168.1.42"));
        assert!(!valid_address(""));
        assert!(!valid_address("-h"));
        assert!(!valid_address("host:notaport"));
        assert!(!valid_address("host:99999"));
        assert!(!valid_address("a b:5555"));

        assert!(valid_pair_code("123456"));
        assert!(!valid_pair_code("12345"));
        assert!(!valid_pair_code("12345a"));
        assert!(!valid_pair_code(""));
    }

    #[test]
    fn caps_output_on_char_boundaries() {
        let long = "é".repeat(OUTPUT_CAP_CHARS + 10);
        let capped = cap_output(&long);
        assert_eq!(capped.chars().count(), OUTPUT_CAP_CHARS + 1);
        assert!(capped.ends_with('…'));
        assert_eq!(cap_output("short"), "short");
    }

    /// Regression: the spawn path must drop the STATE guard before
    /// `record()` re-locks it (std Mutex is non-reentrant — holding the
    /// guard across `record()` deadlocks the command forever, which
    /// wedged the whole mini menu: busy button stuck, polls frozen).
    #[cfg(unix)]
    #[test]
    fn scrcpy_start_records_without_deadlocking_on_state_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mygitui-fake-scrcpy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fake scrcpy dir");
        let script = dir.join("scrcpy");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").expect("fake scrcpy script");
        let mut perms = std::fs::metadata(&script)
            .expect("fake scrcpy meta")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("fake scrcpy chmod");

        let prev_path = std::env::var_os("PATH");
        let joined = match &prev_path {
            Some(prev) => format!("{}:{}", dir.display(), prev.to_string_lossy()),
            None => dir.display().to_string(),
        };
        std::env::set_var("PATH", &joined);

        let started = op_scrcpy_start("ser1");
        let running = scrcpy_running();
        let stopped = op_scrcpy_stop("ser1");

        match prev_path {
            Some(prev) => std::env::set_var("PATH", prev),
            None => std::env::remove_var("PATH"),
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!started.failed, "start failed: {}", started.output);
        assert!(running.contains(&"ser1".to_string()));
        assert!(!stopped.failed, "stop failed: {}", stopped.output);
        assert!(scrcpy_running().is_empty());
    }

    #[test]
    fn snapshot_without_daemon_is_honest() {
        // Point the endpoint at a port nothing listens on: the snapshot
        // must report stopped (never fabricate lines, never autostart).
        std::env::set_var("ANDROID_ADB_SERVER_PORT", "1");
        let snap = snapshot_sync();
        std::env::remove_var("ANDROID_ADB_SERVER_PORT");
        assert!(!snap.daemon_running);
        assert!(snap.devices.is_empty());
        assert_eq!(snap.latency_ms, None);
    }
}
