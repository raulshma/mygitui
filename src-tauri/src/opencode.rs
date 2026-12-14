//! Managed opencode server lifecycle (AI: detect → enable → it just works).
//!
//! Detection resolves `opencode` through PATH (Windows: PATH × PATHEXT scan
//! in PATHEXT priority order, because `Command::new("opencode")` never finds
//! `.cmd`/`.bat` npm shims) and runs `opencode --version` for the installed
//! version. Misses are never cached: an opencode installed while mygitui
//! runs is found on the next detect.
//!
//! Managed serve spawns `opencode serve --hostname=127.0.0.1 --port=<free>`
//! as a child owned by [`OpenCodeServerRegistry`]: readiness is confirmed by
//! a TCP connect, the announced listening URL is parsed from the child's
//! stdout when available, and the registry's `Drop` kills every remaining
//! child on app exit (same contract as the pty registry). The frontend talks
//! to the server over HTTP as before; this module only owns the process
//! lifecycle.
//!
//! Child environments go through [`crate::cli::apply_sanitized_env`] (PATH
//! stays — opencode needs it to locate runtimes/shims; its config/auth under
//! HOME/APPDATA/XDG_CONFIG_HOME passes through the same allowlist).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use regex::Regex;
use serde::Serialize;
use ts_rs::TS;

use crate::cli::apply_sanitized_env;

/// How long `opencode --version` may take before we declare it broken.
const VERSION_TIMEOUT: Duration = Duration::from_secs(4);
/// How long `serve_start` waits for the child to accept connections.
/// 30s (t3's server timeout): a cold npm-shim start on a slow disk can
/// easily exceed 10s.
const SERVE_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Poll interval for managed server readiness wait.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Adaptive poll backoff for short-lived `--version` probes (`5 → 15 → 50 ms`).
const VERSION_POLL_BACKOFF: [Duration; 3] = [
    Duration::from_millis(5),
    Duration::from_millis(15),
    Duration::from_millis(50),
];
const STARTUP_OUTPUT_LINES: usize = 4;
const STARTUP_OUTPUT_LINE_CHARS: usize = 180;

/// Result of probing the machine for a local opencode CLI.
#[derive(Serialize, Clone, Debug, TS)]
#[ts(export)]
pub struct OpencodeDetection {
    pub installed: bool,
    /// Resolved binary path (first PATH hit), when installed.
    pub path: Option<String>,
    /// `x.y.z` parsed from `--version` output, when parseable.
    pub version: Option<String>,
    /// Major version (`1` for 1.x, `2` for 2.x), when parseable.
    pub major: Option<u32>,
}

impl OpencodeDetection {
    fn not_installed() -> Self {
        Self {
            installed: false,
            path: None,
            version: None,
            major: None,
        }
    }
}

/// Live state of the managed `opencode serve` child.
#[derive(Serialize, Clone, Debug, Default, TS)]
#[ts(export)]
pub struct OpencodeServeState {
    pub running: bool,
    /// Base URL of the managed server (`http://127.0.0.1:<port>`).
    pub url: Option<String>,
    pub port: Option<u16>,
    /// Failure description when not running (spawn error, child exit, …).
    pub error: Option<String>,
    /// Generated `OPENCODE_PASSWORD` of a running managed 2.x server
    /// (in-memory only, never persisted; `None` on 1.x servers).
    pub password: Option<String>,
    /// The requested workspace the server could NOT run inside (it sits
    /// on an untrusted mount point — Windows ERROR_UNTRUSTED_MOUNT_POINT
    /// through a junction/subst/WSL mount the runtime won't traverse),
    /// when the server fell back to a scratch workspace instead. The
    /// frontend uses this to offer a one-time "run inside this folder"
    /// trust prompt; `None` when the server runs in the workspace (or
    /// no workspace was requested).
    pub untrusted_workspace: Option<String>,
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Visits candidate paths for `name` across a PATH-style string in PATH
/// order, then (Windows) PATHEXT priority order — matching CreateProcess
/// lookup semantics, so a real `.exe` beats a `.cmd` npm shim in the same
/// directory. Stops early as soon as `on_match` returns `false`.
fn visit_candidates(
    path_var: &str,
    pathext_var: &str,
    name: &str,
    mut on_match: impl FnMut(PathBuf) -> bool,
) {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let extensions: Vec<String> = if cfg!(windows) {
        pathext_var
            .split(';')
            .map(|ext| ext.trim().trim_start_matches('.').to_lowercase())
            .filter(|ext| !ext.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    for dir in path_var.split(separator) {
        let dir = Path::new(dir.trim());
        if dir.as_os_str().is_empty() {
            continue;
        }
        // Windows: extensionless files are not executable; elsewhere the
        // bare name is the normal layout.
        if !cfg!(windows) {
            let candidate = dir.join(name);
            if candidate.is_file() && !on_match(candidate) {
                return;
            }
        }
        for ext in &extensions {
            let candidate = dir.join(format!("{name}.{ext}"));
            if candidate.is_file() && !on_match(candidate) {
                return;
            }
        }
    }
}

/// First existing candidate path for `name` across PATH × PATHEXT,
/// short-circuiting on the first hit so later PATH directories are not stat'd.
pub(crate) fn find_first_candidate(
    path_var: &str,
    pathext_var: &str,
    name: &str,
) -> Option<PathBuf> {
    let mut found = None;
    visit_candidates(path_var, pathext_var, name, |candidate| {
        found = Some(candidate);
        false
    });
    found
}

/// Pure: candidate paths for `name` across a PATH-style string, ordered by
/// PATH entry, then (Windows) PATHEXT entry in declared priority order —
/// matching CreateProcess lookup semantics, so a real `.exe` beats a
/// `.cmd` npm shim in the same directory. Only existing files are returned,
/// so the first hit is spawnable.
#[cfg(test)]
pub(crate) fn scan_candidates(path_var: &str, pathext_var: &str, name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    visit_candidates(path_var, pathext_var, name, |candidate| {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
        true
    });
    out
}

/// Poll interval for `probe_version` step `step` (`5 → 15 → 50 ms`).
fn version_poll_interval(step: usize) -> Duration {
    VERSION_POLL_BACKOFF[step.min(VERSION_POLL_BACKOFF.len() - 1)]
}

/// Extracts `x.y.z` + major from CLI output (`1.18.35`, `opencode v2.0.18`).
fn parse_version(text: &str) -> Option<(String, u32)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"v?(\d+)\.(\d+)\.(\d+)").expect("version regex"));
    let caps = re.captures(text)?;
    let major: u32 = caps.get(1)?.as_str().parse().ok()?;
    let matched = caps.get(0)?.as_str();
    Some((matched.trim_start_matches('v').to_string(), major))
}

/// Builds the spawn `Command` for a resolved binary. `.bat`/`.cmd` shims
/// need `cmd /C` on Windows (CreateProcess cannot execute them directly).
fn build_command(binary: &Path, args: &[&str]) -> Command {
    let needs_shell = cfg!(windows)
        && binary
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"));
    let mut command = if needs_shell {
        let mut cmd = crate::process::command("cmd");
        cmd.arg("/C").arg(binary);
        cmd
    } else {
        crate::process::command(binary)
    };
    command.args(args);
    apply_sanitized_env(&mut command);
    // PATH only: prepend the binary's own directory over the login
    // shell's PATH (nvm/bun PATHs a GUI/daemon process never
    // inherited) so launcher shims (npm `.cmd`, bun) find their
    // runtimes. The rest of the sanitized environment deliberately
    // stays sanitized — overlaying the full login-shell env would
    // re-admit every profile-exported secret the allowlist drops.
    if let Some(parent) = binary.parent() {
        let separator = if cfg!(windows) { ';' } else { ':' };
        let base = crate::shell_env::shell_path()
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let path_key = if cfg!(windows) { "Path" } else { "PATH" };
        let value = if base.is_empty() {
            parent.display().to_string()
        } else {
            format!("{}{separator}{base}", parent.display())
        };
        command.env(path_key, value);
    }
    command
}

/// Terminates a spawned child. Guarded by a liveness check first: a child
/// that already exited must NOT be killed again — its PID is freed and may
/// have been reused by Windows (e.g. by the very next spawn), and the
/// tree-kill would murder that unrelated process tree. When alive, the
/// child's PID is pinned by our open handle, so the Windows tree-kill is
/// safe — and necessary, because installed launchers (`~/.bun/bin`,
/// npm `.cmd` shims) spawn the real server as a grandchild that would
/// otherwise outlive the kill.
fn kill_child(child: &mut Child) {
    let alive = matches!(child.try_wait(), Ok(None));
    if !alive {
        let _ = child.wait();
        return;
    }
    #[cfg(windows)]
    {
        let pid = child.id();
        let _ = crate::process::command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `<binary> --version` (bounded); resolves `x.y.z` + major.
fn probe_version(binary: &Path) -> Option<(String, u32)> {
    let mut command = build_command(binary, &["--version"]);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    // Drain both streams independently or a full pipe can block the other.
    let (stdout_tx, stdout_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        let _ = stdout_tx.send(text);
    });
    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        let _ = stderr_tx.send(text);
    });
    let deadline = Instant::now() + VERSION_TIMEOUT;
    let mut poll_step = 0usize;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if Instant::now() >= deadline => break,
            Ok(None) => {
                std::thread::sleep(version_poll_interval(poll_step));
                poll_step = poll_step.saturating_add(1);
            }
        }
    }
    // Whether it exited or we timed out: kill + reap so the reader hits EOF.
    kill_child(&mut child);
    let stdout = stdout_rx.recv_timeout(VERSION_TIMEOUT).unwrap_or_default();
    let stderr = stderr_rx.recv_timeout(VERSION_TIMEOUT).unwrap_or_default();
    let text = format!("{stdout}{stderr}");
    parse_version(&text)
}

/// Well-known install directories the official installers drop `opencode`
/// into, none of which a GUI/daemon process's inherited PATH reliably
/// contains (daemon PATH is frozen at daemon-start; autostart units get a
/// minimal one). Searched after every PATH source.
fn known_install_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty());
    if let Some(home) = home {
        let home = PathBuf::from(home);
        dirs.push(home.join(".opencode/bin"));
        dirs.push(home.join(".bun/bin"));
        dirs.push(home.join(".local/bin"));
        #[cfg(windows)]
        dirs.push(home.join("scoop/shims"));
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
    }
    dirs
}

/// Expand `%NAME%` references in a Windows registry PATH value against
/// the current process environment (unknown names stay literal).
#[cfg_attr(not(windows), allow(dead_code))] // used by windows_registry_path + tests
fn expand_windows_vars(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match lookup(name) {
                    Some(replacement) => out.push_str(&replacement),
                    None => out.push_str(&rest[start..=start + 1 + end]),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Pure: parse one `reg query … /v Path` output block into its value
/// (`    Path    REG_EXPAND_SZ    C:\…;D:\…`). Values may contain spaces,
/// so everything after the REG_* type token is the value.
#[cfg_attr(not(windows), allow(dead_code))] // used by windows_registry_path + tests
fn parse_registry_path_output(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        // First two whitespace-separated tokens are name + REG_* type;
        // the remainder (which may itself contain spaces) is the value.
        let Some(name_end) = trimmed.find(char::is_whitespace) else {
            continue;
        };
        let name = &trimmed[..name_end];
        if !name.eq_ignore_ascii_case("Path") {
            continue;
        }
        let rest = trimmed[name_end..].trim_start();
        let Some(type_end) = rest.find(char::is_whitespace) else {
            continue;
        };
        let ty = &rest[..type_end];
        if !ty.to_ascii_uppercase().starts_with("REG_") {
            continue;
        }
        let value = rest[type_end..].trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// The Windows machine+user registry PATH, re-read on every call: a
/// GUI/daemon process launched before a PATH edit (or from Explorer,
/// which only picks up user PATH changes on restart/relogon) otherwise
/// misses installs such as npm-global shims forever.
#[cfg(windows)]
fn windows_registry_path() -> Option<String> {
    let mut values = Vec::new();
    for hive in [
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        r"HKCU\Environment",
    ] {
        let Ok(output) = crate::process::command("reg")
            .args(["query", hive, "/v", "Path"])
            .output()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(raw) = parse_registry_path_output(&text) {
            values.push(expand_windows_vars(&raw, |name| {
                std::env::var(name).ok().filter(|v| !v.is_empty())
            }));
        }
    }
    if values.is_empty() {
        None
    } else {
        Some(values.join(";"))
    }
}

/// PATH strings searched for `opencode`, in priority order (pure): the
/// process PATH, the login shell's PATH, the Windows registry PATH, and
/// the well-known install dirs as one final PATH-style string.
fn candidate_path_strings(
    process_path: &str,
    shell_path: Option<&str>,
    registry_path: Option<&str>,
    known_dirs: &[PathBuf],
) -> Vec<String> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let mut out: Vec<String> = Vec::new();
    let mut push = |value: &str| {
        if !value.trim().is_empty() && !out.iter().any(|existing| existing == value) {
            out.push(value.to_string());
        }
    };
    push(process_path);
    if let Some(shell) = shell_path {
        push(shell);
    }
    if let Some(registry) = registry_path {
        push(registry);
    }
    if !known_dirs.is_empty() {
        let joined = known_dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(&separator.to_string());
        push(&joined);
    }
    out
}

/// User-facing "not found" copy naming what was actually searched, so a
/// miss against a daemon machine's PATH is distinguishable from "not
/// installed at all".
fn not_found_message() -> String {
    let examples = known_install_dirs()
        .iter()
        .take(2)
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let registry_note = if cfg!(windows) {
        "the Windows registry PATH, "
    } else {
        ""
    };
    format!(
        "opencode not found (searched this machine's PATH, its login-shell PATH, {registry_note}well-known install dirs such as {examples}) — install opencode or pick another backend in AI settings. Note: when a Host daemon serves AI, it probes the daemon machine's PATH, not this Client's."
    )
}

/// Probes the machine for opencode: PATH × PATHEXT scan + `--version`.
///
/// The search deliberately spans more than the process PATH: since the
/// Host daemon began serving AI, detection often runs inside a long-lived
/// daemon whose PATH is a frozen snapshot from daemon-start (minimal
/// under autostart/SSH), so "not found on PATH" must also consult the
/// login-shell PATH, the Windows registry PATH, and the installers'
/// well-known directories before declaring a miss.
pub(crate) fn detect_binary() -> OpencodeDetection {
    let pathext_var = std::env::var("PATHEXT").unwrap_or_default();
    #[cfg(windows)]
    let registry_path = windows_registry_path();
    #[cfg(not(windows))]
    let registry_path: Option<String> = None;
    let candidates = candidate_path_strings(
        &std::env::var("PATH").unwrap_or_default(),
        crate::shell_env::shell_path().as_deref(),
        registry_path.as_deref(),
        &known_install_dirs(),
    );
    let binary = candidates
        .iter()
        .find_map(|path_var| find_first_candidate(path_var, &pathext_var, "opencode"));
    let Some(binary) = binary else {
        return OpencodeDetection::not_installed();
    };
    let Some((version, major)) = probe_version(&binary) else {
        // Found on disk but broken (permissions, quarantine, …): report the
        // path so the UI can show something actionable.
        return OpencodeDetection {
            installed: true,
            path: Some(binary.to_string_lossy().into_owned()),
            version: None,
            major: None,
        };
    };
    OpencodeDetection {
        installed: true,
        path: Some(binary.to_string_lossy().into_owned()),
        version: Some(version),
        major: Some(major),
    }
}

// ---------------------------------------------------------------------------
// Managed serve lifecycle
// ---------------------------------------------------------------------------

/// One managed `opencode serve` child. The stdout reader thread fills `url`
/// once the server announces its listening address (and `password` when a
/// 2.x server without `OPENCODE_PASSWORD` prints the one it generated).
struct ServeEntry {
    child: Child,
    port: u16,
    url: Arc<Mutex<String>>,
    password: Arc<Mutex<Option<String>>>,
    /// Requested workspace refused as untrusted (see
    /// [`OpencodeServeState::untrusted_workspace`]); set only when this
    /// entry is the scratch-workspace fallback.
    untrusted_workspace: Option<String>,
}

/// Owns the managed server child; `Drop` kills it (app-exit backstop, same
/// contract as the pty registry). Cheaply cloneable (shared `Arc` inner) so
/// the async `opencode_serve_start` command can move a handle into its
/// blocking task.
#[derive(Clone, Default)]
pub struct OpenCodeServerRegistry {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    entry: Mutex<Option<ServeEntry>>,
    /// Serializes full startup attempts while status/stop remain responsive.
    starting: Mutex<()>,
}

impl Drop for RegistryInner {
    fn drop(&mut self) {
        if let Some(mut entry) = self.entry.lock().take() {
            kill_child(&mut entry.child);
        }
    }
}

/// The `… listening on http://…` announcement in opencode's serve output.
fn parse_listening_url(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)listening on\s+(https?://\S+)").expect("listening-url regex")
    });
    Some(re.captures(line)?.get(1)?.as_str().to_string())
}

/// The `server password <secret>` line a 2.x server prints when it was
/// spawned without `OPENCODE_PASSWORD` (t3's `generatePassword` equivalent
/// fallback: the managed server always requires one). Anchored to the
/// secret at end-of-line so unrelated log lines mentioning those words
/// cannot be captured as the managed password.
fn parse_server_password(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)server password\s*[:=]?\s+(\S+)\s*$").expect("server-password regex")
    });
    let password = re.captures(line)?.get(1)?.as_str().to_string();
    if password.is_empty() {
        None
    } else {
        Some(password)
    }
}

/// Fresh password for a spawned 2.x server (t3's `generatePassword`): 2.x
/// always requires one, so managed mode supplies its own and keeps it in
/// memory. UUID hex is plenty for a loopback server secret and needs no
/// new dependencies.
fn generate_server_password() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Extracts the port from OpenCode's announced URL.
fn base_url_for(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn record_startup_output(output: &Mutex<VecDeque<String>>, stream: &str, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let lower = line.to_ascii_lowercase();
    let detail = if [
        "password",
        "authorization",
        "api_key",
        "api-key",
        "token",
        "secret",
    ]
    .iter()
    .any(|term| lower.contains(term))
    {
        "[sensitive startup output redacted]".to_string()
    } else {
        line.chars().take(STARTUP_OUTPUT_LINE_CHARS).collect()
    };
    let mut output = output.lock();
    output.push_back(format!("{stream}: {detail}"));
    while output.len() > STARTUP_OUTPUT_LINES {
        output.pop_front();
    }
}

fn startup_error(message: String, output: &Mutex<VecDeque<String>>) -> String {
    let details = output
        .lock()
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");
    if details.is_empty() {
        message
    } else {
        format!("{message} — {details}")
    }
}

/// Strips the `\\?\` verbatim prefix Windows `canonicalize()` adds (dunce
/// style). OpenCode resolves its workspace with forward-slash-friendly
/// logic; a verbatim UNC cwd confuses its project detection.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{stripped}"));
    }
    if let Some(stripped) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped.to_string());
    }
    path
}

/// True when a startup failure is the OS/runtime refusing to traverse
/// the workspace because it contains an untrusted mount point — on
/// Windows this is ERROR_UNTRUSTED_MOUNT_POINT (448): Bun's
/// component-wise path traversal will not cross junctions/subst/WSL
/// mounts it does not trust, and the child exits immediately. There is
/// no opencode-side trust switch for this; the mitigations are
/// resolving the workspace to its final real path
/// ([`resolve_workspace_path`]) or, failing that, restarting the
/// server from a plain scratch directory (sessions carry their own
/// `directory` per request, so model lists and prompts keep working).
fn is_untrusted_mount_error(text: &str) -> bool {
    text.to_ascii_lowercase().contains("untrusted mount")
}

/// Final (fully resolved) path of an open directory handle via
/// `GetFinalPathNameByHandleW` (Windows only). Unlike
/// `fs::canonicalize`, the final-path API also resolves subst drives
/// and nested junctions to the real on-disk location — exactly the
/// path shape whose traversal does NOT cross an untrusted mount
/// point, which is what lets the server run *inside* the workspace
/// after the user trusts it.
#[cfg(windows)]
fn final_path_of(dir: &Path) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    type Handle = *mut std::ffi::c_void;
    extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: Handle,
            buffer: *mut u16,
            length: u32,
            flags: u32,
        ) -> u32;
    }
    let file = std::fs::File::open(dir).ok()?;
    let handle = file.as_raw_handle() as Handle;
    // Flags 0 = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS: the API returns
    // the `\\?\`-prefixed DOS path, which `strip_verbatim` normalizes.
    let mut buf = vec![0u16; 1024];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if n == 0 {
            return None;
        }
        if (n as usize) < buf.len() {
            buf.truncate(n as usize);
            return Some(PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        // Buffer too small: `n` is the required size INCLUDING the NUL.
        buf.resize(n as usize, 0);
    }
}

/// Resolves a requested workspace to the real directory the server
/// should run in: the final path with every junction/subst/symlink
/// resolved away (so runtime path traversal crosses only real
/// directories), when `path` names an existing directory.
fn resolve_workspace_path(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(final_path) = final_path_of(path) {
        let resolved = strip_verbatim(final_path);
        if resolved.is_dir() {
            return Some(resolved);
        }
    }
    let resolved = path.canonicalize().ok()?;
    if !resolved.is_dir() {
        return None;
    }
    Some(strip_verbatim(resolved))
}

/// Workspace candidates for the managed server, best first: the
/// requested project (fully resolved to its real path), then a
/// private empty scratch directory under the OS temp dir. The scratch
/// candidate is the fallback both for startups with no active
/// repository and for workspaces the runtime refuses to traverse (see
/// [`is_untrusted_mount_error`]); when the requested project already IS
/// the scratch dir the list holds just one entry. With `force_cwd`
/// (the user explicitly trusted this workspace) the scratch candidate
/// is omitted: the server runs inside the resolved workspace or the
/// start fails honestly instead of silently falling back.
fn working_dir_candidates(cwd: Option<&Path>, force_cwd: bool) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(cwd) = cwd {
        if let Some(resolved) = resolve_workspace_path(cwd) {
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
    }
    if force_cwd {
        return out;
    }
    let fallback = std::env::temp_dir().join("mygitui-opencode");
    if std::fs::create_dir_all(&fallback).is_ok() {
        match fallback.canonicalize() {
            Ok(resolved) => {
                let resolved = strip_verbatim(resolved);
                if !out.contains(&resolved) {
                    out.push(resolved);
                }
            }
            Err(_) => {
                if !out.contains(&fallback) {
                    out.push(fallback);
                }
            }
        }
    }
    out
}

impl OpenCodeServerRegistry {
    /// Reaps the entry when the child already exited.
    fn reap_dead(live: &mut Option<ServeEntry>) {
        let dead = match live.as_mut() {
            Some(entry) => matches!(entry.child.try_wait(), Ok(Some(_)) | Err(_)),
            None => false,
        };
        if dead {
            if let Some(mut finished) = live.take() {
                let _ = finished.child.wait();
            }
        }
    }

    fn state_of(entry: &ServeEntry) -> OpencodeServeState {
        let announced = entry.url.lock().clone();
        let password = entry.password.lock().clone();
        OpencodeServeState {
            running: true,
            url: Some(if announced.is_empty() {
                base_url_for(entry.port)
            } else {
                announced
            }),
            port: Some(entry.port),
            error: None,
            password,
            untrusted_workspace: entry.untrusted_workspace.clone(),
        }
    }

    /// Current state (reaping a child that exited since the last call).
    pub fn status(&self) -> OpencodeServeState {
        let mut guard = self.inner.entry.lock();
        Self::reap_dead(&mut guard);
        match guard.as_ref() {
            Some(entry) => Self::state_of(entry),
            None => OpencodeServeState::default(),
        }
    }

    /// Starts the managed server (idempotent: returns the live one). Lets
    /// OpenCode choose a loopback port and waits until it accepts connects.
    /// `force_cwd` (user-trusted workspace): run only inside the
    /// resolved workspace — no scratch fallback.
    pub fn start(&self, cwd: Option<&Path>, force_cwd: bool) -> OpencodeServeState {
        // A settings refresh and a feature request can arrive together.
        // Coalesce those starts here too, instead of briefly running two
        // OpenCode servers and killing whichever loses the registry race.
        let _starting = self.inner.starting.lock();
        {
            let mut guard = self.inner.entry.lock();
            Self::reap_dead(&mut guard);
            if let Some(entry) = guard.as_ref() {
                return Self::state_of(entry);
            }
        }
        let detection = detect_binary();
        let Some(binary) = detection.path else {
            return OpencodeServeState {
                error: Some(not_found_message()),
                ..OpencodeServeState::default()
            };
        };

        let candidates = working_dir_candidates(cwd, force_cwd);
        if candidates.is_empty() {
            return OpencodeServeState {
                error: Some("could not prepare an OpenCode workspace directory".into()),
                ..OpencodeServeState::default()
            };
        }
        // Try the project workspace first; when the runtime refuses to
        // traverse it (untrusted mount point), retry once from the
        // scratch workspace before surfacing the failure — and REPORT
        // the refused workspace in the state, so the frontend can
        // offer its one-time trust prompt instead of silently
        // deviating. Sessions still address the project per request,
        // so the fallback only loses the server process's own cwd.
        let mut last_error: Option<String> = None;
        let mut refused_workspace: Option<String> = None;
        for (attempt, working_dir) in candidates.iter().enumerate() {
            // Only the project candidate (index 0, when a cwd was
            // requested) can be "refused"; a later success is the
            // scratch fallback and inherits the report (attempt 0
            // passes `None` because nothing was refused yet).
            let untrusted_for_this = refused_workspace.clone();
            match self.try_start(&binary, detection.major, working_dir, untrusted_for_this) {
                Ok(state) => return state,
                Err(error) => {
                    let untrusted = is_untrusted_mount_error(&error);
                    if untrusted && attempt == 0 && cwd.is_some() {
                        refused_workspace = Some(working_dir.display().to_string());
                    }
                    last_error = Some(error);
                    if untrusted && attempt + 1 < candidates.len() {
                        continue;
                    }
                    break;
                }
            }
        }
        let error = last_error.unwrap_or_else(|| "opencode server did not start".to_string());
        let error = if is_untrusted_mount_error(&error) {
            format!(
                "{error} — the OpenCode workspace appears to be on an untrusted mount point \
                 (a FUSE/network/sandbox volume opencode refuses to traverse); retrying from \
                 a scratch workspace did not help either. Move the repository to a local \
                 disk, or start opencode yourself and use Attach mode in AI settings"
            )
        } else {
            error
        };
        OpencodeServeState {
            error: Some(error),
            ..OpencodeServeState::default()
        }
    }

    /// One spawn + readiness attempt from `working_dir`. On success the
    /// child is registered and its state returned; on failure the
    /// child has been reaped and the (output-annotated) error text is
    /// returned for the caller's retry/report decision.
    fn try_start(
        &self,
        binary: &str,
        major: Option<u32>,
        working_dir: &Path,
        untrusted_workspace: Option<String>,
    ) -> Result<OpencodeServeState, String> {
        let working_dir = working_dir.to_path_buf();
        let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) else {
            return Err("no free local port available".into());
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        drop(listener);
        let port_arg = format!("--port={port}");

        let mut command = build_command(
            Path::new(binary),
            &["serve", "--hostname=127.0.0.1", &port_arg],
        );
        command.current_dir(working_dir);
        // 2.x servers always require a password (`OPENCODE_PASSWORD`; t3's
        // `serverEnvironment`). 1.x servers carry none and ignore this var,
        // so only set it off the 1.x path. `build_command` already cleared
        // the env — set it after, so sanitizing cannot wipe it.
        let server_password: Option<String> = if major == Some(1) {
            None
        } else {
            Some(generate_server_password())
        };
        if let Some(password) = server_password.as_deref() {
            command.env("OPENCODE_PASSWORD", password);
        }
        let mut child = match command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                return Err(format!("failed to start opencode: {err}"));
            }
        };

        // Reader threads: parse the listening URL from stdout, drain stderr
        // (a full pipe would block the child).
        let announced: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let managed_password: Arc<Mutex<Option<String>>> =
            Arc::new(Mutex::new(server_password.clone()));
        // 1.x servers carry no password: never capture one for them. Any
        // other generation (2.x, or unknown when `--version` was
        // unparseable) may print the secret it generated when the env var
        // was missing or ignored — the announced secret is authoritative
        // and overwrites the generated one.
        let capture_password = major != Some(1);
        let startup_output = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stdout) = child.stdout.take() {
            let sink = Arc::clone(&announced);
            let password_sink = Arc::clone(&managed_password);
            let output = Arc::clone(&startup_output);
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(url) = parse_listening_url(&line) {
                        *sink.lock() = url;
                    }
                    if capture_password {
                        if let Some(password) = parse_server_password(&line) {
                            *password_sink.lock() = Some(password);
                        }
                    }
                    record_startup_output(&output, "stdout", &line);
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let output = Arc::clone(&startup_output);
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    record_startup_output(&output, "stderr", &line);
                }
            });
        }

        // Keep the port in sync with OpenCode 1.x, which treats `--port=0`
        // as its default port rather than asking the OS for an ephemeral one.
        let deadline = Instant::now() + SERVE_READY_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    std::thread::sleep(POLL_INTERVAL);
                    return Err(startup_error(
                        format!("opencode serve exited immediately ({status})"),
                        &startup_output,
                    ));
                }
                Err(err) => {
                    kill_child(&mut child);
                    std::thread::sleep(POLL_INTERVAL);
                    return Err(startup_error(
                        format!("opencode serve wait failed: {err}"),
                        &startup_output,
                    ));
                }
                Ok(None) => {}
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                let mut guard = self.inner.entry.lock();
                // A racing start won the slot? Then tear our duplicate down.
                if guard.is_some() {
                    drop(guard);
                    kill_child(&mut child);
                } else {
                    *guard = Some(ServeEntry {
                        child,
                        port,
                        url: announced,
                        password: managed_password,
                        untrusted_workspace: untrusted_workspace.clone(),
                    });
                    drop(guard);
                    return Ok(self.status());
                }
                return Ok(self.status());
            }
            if Instant::now() >= deadline {
                kill_child(&mut child);
                std::thread::sleep(POLL_INTERVAL);
                return Err(startup_error(
                    format!(
                        "opencode server did not become ready within {}s",
                        SERVE_READY_TIMEOUT.as_secs()
                    ),
                    &startup_output,
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Stops the managed server (no-op when none is running).
    pub fn stop(&self) -> OpencodeServeState {
        if let Some(mut entry) = self.inner.entry.lock().take() {
            kill_child(&mut entry.child);
        }
        OpencodeServeState::default()
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Probes for a local opencode CLI (PATH scan + `--version`). Async: the
/// probe can take up to `VERSION_TIMEOUT`, and sync Tauri commands run on
/// the main thread.
#[tauri::command(rename_all = "snake_case")]
pub async fn opencode_detect() -> OpencodeDetection {
    tauri::async_runtime::spawn_blocking(detect_binary)
        .await
        .unwrap_or_else(|_| OpencodeDetection::not_installed())
}

/// State of the managed opencode server (starts nothing).
#[tauri::command(rename_all = "snake_case")]
pub fn opencode_serve_status(
    registry: tauri::State<'_, OpenCodeServerRegistry>,
) -> OpencodeServeState {
    registry.status()
}

/// Starts (or returns the running) managed opencode server. Async: startup
/// blocks on binary detection and a readiness poll, and sync Tauri commands
/// run on the main thread. The `Result` wrapper is a Tauri requirement for
/// async commands with borrowed `State` params — even a dropped startup task
/// maps into the failed-start state below, so the frontend keeps receiving
/// an `OpencodeServeState` either way.
#[tauri::command(rename_all = "snake_case")]
pub async fn opencode_serve_start(
    cwd: Option<String>,
    force_cwd: Option<bool>,
    registry: tauri::State<'_, OpenCodeServerRegistry>,
) -> Result<OpencodeServeState, String> {
    let registry = registry.inner().clone();
    let force_cwd = force_cwd.unwrap_or(false);
    let state = tauri::async_runtime::spawn_blocking(move || {
        registry.start(cwd.as_deref().map(Path::new), force_cwd)
    })
    .await
    .unwrap_or_else(|e| OpencodeServeState {
        error: Some(format!("opencode serve start task failed: {e}")),
        ..OpencodeServeState::default()
    });
    Ok(state)
}

/// Stops the managed opencode server. Async: `kill_child` blocks on `taskkill`
/// (Windows) and `child.wait()`, which must not run on the main thread. The
/// `Result` wrapper is a Tauri requirement for async commands with borrowed
/// `State` params (same pattern as [`opencode_serve_start`]).
#[tauri::command(rename_all = "snake_case")]
pub async fn opencode_serve_stop(
    registry: tauri::State<'_, OpenCodeServerRegistry>,
) -> Result<OpencodeServeState, String> {
    let registry = registry.inner().clone();
    let state = tauri::async_runtime::spawn_blocking(move || registry.stop())
        .await
        .unwrap_or_else(|e| OpencodeServeState {
            error: Some(format!("opencode serve stop task failed: {e}")),
            ..OpencodeServeState::default()
        });
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-opencode-{tag}-{}-{}",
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
    fn parse_version_handles_plain_prefixed_and_garbage() {
        assert_eq!(parse_version("1.18.35"), Some(("1.18.35".into(), 1)));
        assert_eq!(
            parse_version("opencode v2.0.18"),
            Some(("2.0.18".into(), 2))
        );
        assert_eq!(
            parse_version("version: 10.0.1 (build 7)"),
            Some(("10.0.1".into(), 10))
        );
        assert_eq!(parse_version("no version here"), None);
        assert_eq!(parse_version("1.2 is not triple"), None);
    }

    #[test]
    fn parse_listening_url_matches_serve_announcement() {
        assert_eq!(
            parse_listening_url("opencode server listening on http://127.0.0.1:45617"),
            Some("http://127.0.0.1:45617".into())
        );
        assert_eq!(
            parse_listening_url("Server Listening on  https://0.0.0.0:4096/"),
            Some("https://0.0.0.0:4096/".into())
        );
        assert_eq!(parse_listening_url("nothing to see"), None);
    }

    #[test]
    fn parse_server_password_matches_2x_announcement() {
        assert_eq!(
            parse_server_password("server password u6GdkPCI93919PNQmECR6Eh1niZbTDiyP7te0Mdioy0"),
            Some("u6GdkPCI93919PNQmECR6Eh1niZbTDiyP7te0Mdioy0".into())
        );
        assert_eq!(
            parse_server_password("Server Password  abc123  "),
            Some("abc123".into())
        );
        assert_eq!(
            parse_server_password("server password: abc123"),
            Some("abc123".into())
        );
        assert_eq!(
            parse_server_password("server listening on http://127.0.0.1:4096"),
            None
        );
        assert_eq!(parse_server_password("nothing to see"), None);
        // Unrelated lines mentioning those words must not become the secret.
        assert_eq!(
            parse_server_password("my server password is abc123 today"),
            None
        );
        assert_eq!(
            parse_server_password("server password secret extra words"),
            None
        );
    }

    #[test]
    fn untrusted_mount_error_matches_bun_refusal_only() {
        assert!(is_untrusted_mount_error(
            "The path cannot be traversed because it contains an untrusted mount point."
        ));
        assert!(is_untrusted_mount_error(
            "opencode serve exited immediately (exit code: 1) — stderr: UNTRUSTED MOUNT point detected"
        ));
        assert!(!is_untrusted_mount_error(
            "opencode serve exited immediately"
        ));
        assert!(!is_untrusted_mount_error("no free local port available"));
        assert!(!is_untrusted_mount_error(""));
    }

    #[test]
    fn working_dir_candidates_prefer_project_then_scratch_and_dedupe() {
        let project = unique_dir("candidates");
        let candidates = working_dir_candidates(Some(&project), false);
        assert_eq!(
            candidates.len(),
            2,
            "project first, scratch second: {candidates:?}"
        );
        // Candidates are the resolved real path with any Windows
        // verbatim prefix stripped (see `strip_verbatim`).
        assert_eq!(
            candidates[0],
            strip_verbatim(project.canonicalize().unwrap())
        );
        assert!(candidates[1].ends_with("mygitui-opencode"));

        // No project (no active repository): scratch only.
        let scratch_only = working_dir_candidates(None, false);
        assert_eq!(scratch_only.len(), 1);
        assert!(scratch_only[0].ends_with("mygitui-opencode"));

        // A project path that no longer resolves falls through to scratch
        // instead of failing the whole start.
        let missing = project.join("does-not-exist");
        let fallen = working_dir_candidates(Some(&missing), false);
        assert_eq!(fallen.len(), 1);
        assert!(fallen[0].ends_with("mygitui-opencode"));

        // The scratch dir as the requested project dedupes to one entry.
        let scratch = std::env::temp_dir().join("mygitui-opencode");
        let deduped = working_dir_candidates(Some(&scratch), false);
        assert_eq!(
            deduped.len(),
            1,
            "scratch-as-cwd must not duplicate: {deduped:?}"
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn working_dir_candidates_force_cwd_omits_scratch() {
        let project = unique_dir("force-cwd");
        // Trusted workspace: ONLY the (resolved) project, never scratch.
        let forced = working_dir_candidates(Some(&project), true);
        assert_eq!(forced.len(), 1, "force must not fall back: {forced:?}");
        assert_eq!(forced[0], strip_verbatim(project.canonicalize().unwrap()));

        // Force with an unresolvable project yields NO candidates (the
        // start fails honestly rather than silently moving to scratch).
        let missing = project.join("does-not-exist");
        assert!(working_dir_candidates(Some(&missing), true).is_empty());
        assert!(working_dir_candidates(None, true).is_empty());
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn serve_state_defaults_to_no_untrusted_workspace() {
        let state = OpencodeServeState::default();
        assert!(!state.running);
        assert_eq!(state.untrusted_workspace, None);
    }

    #[test]
    fn generate_server_password_is_unique_hex() {
        let first = generate_server_password();
        let second = generate_server_password();
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first, second, "managed passwords must not repeat");
    }

    #[cfg(windows)]
    #[test]
    fn strip_verbatim_removes_unc_prefixes() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\C:\Code\repo")),
            PathBuf::from(r"C:\Code\repo")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"C:\plain\path")),
            PathBuf::from(r"C:\plain\path")
        );
    }

    #[cfg(windows)]
    #[test]
    fn scan_candidates_orders_path_then_pathext() {
        let dir = unique_dir("scan");
        std::fs::write(dir.join("opencode.exe"), b"").unwrap();
        std::fs::write(dir.join("opencode.cmd"), b"").unwrap();
        let other = unique_dir("scan-other");
        std::fs::write(other.join("opencode.bat"), b"").unwrap();

        let path_var = format!("{};{}", dir.display(), other.display());
        let found = scan_candidates(&path_var, ".COM;.EXE;.BAT;.CMD", "opencode");
        assert_eq!(found.len(), 3, "all three shim flavors exist");
        assert_eq!(
            found[0],
            dir.join("opencode.exe"),
            "EXE precedes CMD within a PATH entry (PATHEXT priority order)"
        );
        assert_eq!(
            found[2],
            other.join("opencode.bat"),
            "second PATH entry last"
        );

        // A missing binary yields nothing (misses are never cached anywhere).
        assert!(scan_candidates(&other.display().to_string(), ".EXE", "opencode").is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn scan_candidates_finds_bare_name_on_path() {
        let dir = unique_dir("scan-unix");
        std::fs::write(dir.join("opencode"), b"").unwrap();
        let found = scan_candidates(&dir.display().to_string(), "", "opencode");
        assert_eq!(found, vec![dir.join("opencode")]);
    }

    #[test]
    fn find_first_candidate_short_circuits_on_first_match() {
        let first = unique_dir("first-hit-1");
        let second = unique_dir("first-hit-2");
        let empty = unique_dir("first-hit-empty");
        let (sep, pathext, file_name) = if cfg!(windows) {
            (';', ".EXE;.CMD", "opencode.exe")
        } else {
            (':', "", "opencode")
        };
        std::fs::write(first.join(file_name), b"").unwrap();
        std::fs::write(second.join(file_name), b"").unwrap();

        let path_var = format!(
            "{}{sep}{}{sep}{}",
            empty.display(),
            first.display(),
            second.display()
        );
        assert_eq!(
            find_first_candidate(&path_var, pathext, "opencode"),
            Some(first.join(file_name))
        );
        assert_eq!(
            find_first_candidate(&empty.display().to_string(), pathext, "opencode"),
            None
        );
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn version_poll_interval_uses_adaptive_backoff() {
        assert_eq!(version_poll_interval(0), Duration::from_millis(5));
        assert_eq!(version_poll_interval(1), Duration::from_millis(15));
        assert_eq!(version_poll_interval(2), Duration::from_millis(50));
        assert_eq!(version_poll_interval(10), Duration::from_millis(50));
    }

    #[test]
    fn candidate_path_strings_order_and_dedupe() {
        let known = vec![PathBuf::from("/home/u/.opencode/bin")];
        let sep = if cfg!(windows) { ';' } else { ':' };
        let out = candidate_path_strings("/proc", Some("/shell"), Some("/reg"), &known);
        assert_eq!(out[0], "/proc");
        assert_eq!(out[1], "/shell");
        assert_eq!(out[2], "/reg");
        assert!(
            out[3].contains(".opencode"),
            "known dirs searched last: {out:?}"
        );
        // Duplicates and empties collapse.
        let deduped = candidate_path_strings("/same", Some("/same"), None, &[]);
        assert_eq!(deduped, vec!["/same".to_string()]);
        let empty = candidate_path_strings("", None, None, &[]);
        assert!(empty.is_empty());
        let _ = sep;
    }

    #[test]
    fn expand_windows_vars_replaces_known_refs_only() {
        let lookup = |name: &str| match name {
            "USERPROFILE" => Some("C:\\Users\\u".to_string()),
            _ => None,
        };
        assert_eq!(
            expand_windows_vars(r"%USERPROFILE%\.bun\bin;%NOPE%\x", lookup),
            r"C:\Users\u\.bun\bin;%NOPE%\x"
        );
        assert_eq!(expand_windows_vars("no refs", lookup), "no refs");
        assert_eq!(expand_windows_vars("dangling %", lookup), "dangling %");
    }

    #[test]
    fn parse_registry_path_output_reads_value_with_spaces() {
        let output = "\r\nHKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    C:\\Program Files\\x;%USERPROFILE%\\.bun\\bin\r\n";
        assert_eq!(
            parse_registry_path_output(output).as_deref(),
            Some(r"C:\Program Files\x;%USERPROFILE%\.bun\bin")
        );
        assert!(parse_registry_path_output("nothing here").is_none());
    }

    /// Real-CLI integration: resolves the installed opencode and reads its
    /// version. Requires opencode on PATH — run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "shells out to real opencode"]
    fn detect_finds_installed_cli() {
        let detection = detect_binary();
        assert!(detection.installed, "opencode expected on PATH");
        assert!(detection.version.is_some());
    }

    /// Real-CLI integration: managed serve lifecycle. Requires opencode on
    /// PATH — run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "shells out to real opencode"]
    fn serve_start_status_stop_roundtrip() {
        let registry = OpenCodeServerRegistry::default();
        let started = registry.start(None, false);
        assert!(started.running, "start failed: {:?}", started.error);
        let url = started.url.expect("running server has a URL");
        assert!(url.starts_with("http://127.0.0.1:"));

        let status = registry.status();
        assert!(status.running);
        assert_eq!(status.port, started.port);

        // The server actually speaks HTTP (health endpoint answers).
        let mut stream = TcpStream::connect(("127.0.0.1", status.port.unwrap())).unwrap();
        stream
            .write_all(
                b"GET /global/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        assert!(String::from_utf8_lossy(&response).contains("200"));

        let stopped = registry.stop();
        assert!(!stopped.running);
        assert!(registry.status().url.is_none());

        // Tree-kill regression: installed launchers (`~/.bun/bin` shims,
        // npm `.cmd`) spawn the real server as a grandchild — stop() must
        // take the whole tree down, leaving nothing on the port.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            TcpStream::connect(("127.0.0.1", status.port.unwrap())).is_err(),
            "nothing may answer on {} after stop",
            status.port.unwrap()
        );
    }
}
