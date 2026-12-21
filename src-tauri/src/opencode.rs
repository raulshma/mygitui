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
//! The server process runs from a neutral, trusted local directory — never
//! the workspace (t3 parity): workspaces are addressed per request
//! (`location.directory` on 2.x, `x-opencode-directory` on 1.x). The refusal
//! this avoids comes from Windows RedirectionGuard
//! (`ProcessRedirectionTrustPolicy`, inherited by children): it blocks
//! traversing junctions/symlinks created by non-admin accounts with
//! ERROR_UNTRUSTED_MOUNT_POINT (448), including via `canonicalize`/`realpath`.
//! The app detects an inherited policy at startup and relaunches through the
//! desktop shell ([`crate::redirection_guard`]), and every path this module
//! resolves falls back to the component-wise non-traversing walker in
//! [`crate::reparse`] when `canonicalize` is refused. The spawned binary and
//! home/config/temp env roots are handed over as final resolved paths
//! ([`resolve_spawnable`], [`resolve_dir_value`]), PATH entries are expanded
//! on Windows, and the literal PATH hit is retried last when the resolved
//! spawn still fails. The daemon's AI jobs pass the repository via
//! [`normalize_directory`], mirroring the frontend's `normalizeDirectory`.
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
use crate::reparse::{resolve_dir_value, resolve_final_path, strip_verbatim};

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
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// True when `path` names an existing regular file. On Windows, when the
/// direct stat fails (a junction/redirected-folder component under
/// RedirectionGuard), resolve reparse points without traversing them first.
#[cfg(windows)]
fn candidate_is_file(path: &Path) -> bool {
    path.is_file() || resolve_final_path(path).is_file()
}

/// True when `path` names an existing regular file.
#[cfg(not(windows))]
fn candidate_is_file(path: &Path) -> bool {
    path.is_file()
}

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
            if candidate_is_file(&candidate) && !on_match(candidate) {
                return;
            }
        }
        for ext in &extensions {
            let candidate = dir.join(format!("{name}.{ext}"));
            if candidate_is_file(&candidate) && !on_match(candidate) {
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
    // Home/config roots the runtime traverses component-wise at startup:
    // hand over their final real paths so a junctioned/redirected profile
    // (common after moving a profile across drives, or with folder
    // redirection) is crossed only as plain directories — otherwise
    // Windows refuses the walk with ERROR_UNTRUSTED_MOUNT_POINT even from
    // a neutral cwd. XDG_DATA_HOME/XDG_STATE_HOME/XDG_CACHE_HOME are not
    // on the shared allowlist (git does not need them); pass them through
    // here, opencode-only, when the parent env carries them — the values
    // are locations, not secrets, and dropping them would silently move
    // opencode's config/data away from where a terminal launch puts it.
    #[cfg(windows)]
    let mut resolved_profile: Option<PathBuf> = None;
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "ALLUSERSPROFILE",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        let Some(resolved) = std::env::var(key)
            .ok()
            .and_then(|value| resolve_dir_value(&value))
        else {
            continue;
        };
        #[cfg(windows)]
        if key == "USERPROFILE" {
            resolved_profile = Some(resolved.clone());
        }
        command.env(key, resolved);
    }
    // Keep HOMEDRIVE/HOMEPATH consistent with a resolved (redirected)
    // USERPROFILE: both pass the sanitized allowlist, and a child falling
    // back to them would otherwise still construct the junctioned path.
    #[cfg(windows)]
    if let Some(profile) = resolved_profile {
        use std::path::{Component, Prefix};
        let mut components = profile.components();
        let disk_prefix = match components.next() {
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)) => {
                Some(prefix)
            }
            _ => None,
        };
        if let Some(prefix) = disk_prefix {
            command.env("HOMEDRIVE", prefix.as_os_str());
            let rest: PathBuf = components.collect();
            if !rest.as_os_str().is_empty() {
                command.env("HOMEPATH", rest);
            }
        }
    }
    // PATH only: prepend the binary's own directory over the login
    // shell's PATH (nvm/bun PATHs a GUI/daemon process never
    // inherited) so launcher shims (npm `.cmd`, bun) find their
    // runtimes. The rest of the sanitized environment deliberately
    // stays sanitized — overlaying the full login-shell env would
    // re-admit every profile-exported secret the allowlist drops.
    // On Windows, junctioned PATH entries (fnm aliases, scoop shims,
    // redirected profile dirs) expand to their real targets so child
    // process lookups do not cross untrusted reparse points.
    if let Some(parent) = binary.parent() {
        let separator = if cfg!(windows) { ';' } else { ':' };
        let base = crate::shell_env::shell_path()
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        #[cfg(windows)]
        let base = resolve_path_list_windows(&base);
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

/// Splits a Windows PATH-style string and replaces each absolute entry
/// containing reparse components with its final real directory, preserving
/// order and deduping case-insensitively. Non-absolute entries pass through
/// (they resolve against the child cwd, not ours).
#[cfg(windows)]
fn resolve_path_list_windows(path_list: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for entry in path_list.split(';') {
        let entry = entry.trim().trim_matches('"');
        if entry.is_empty() {
            continue;
        }
        let path = Path::new(entry);
        let resolved = if path.is_absolute() {
            resolve_final_path(path)
        } else {
            path.to_path_buf()
        };
        let value = resolved.to_string_lossy().into_owned();
        if value.is_empty() || !seen.insert(value.to_ascii_lowercase()) {
            continue;
        }
        out.push(value);
    }
    out.join(";")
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
    // Spawn the final real executable (shims unwrapped, junctions
    // resolved): `--version` crosses the same runtime paths as `serve`,
    // so a junctioned shim/profile would fail the probe before startup.
    let binary = resolve_spawnable(binary);
    let mut command = build_command(&binary, &["--version"]);
    // Same neutral cwd as the managed server: an inherited app cwd below a
    // Windows junction/redirected folder would fail the probe before startup.
    if let Some(dir) = server_working_dirs().into_iter().next() {
        command.current_dir(dir);
    }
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

/// Pure: the `<name>.exe` a Windows `.cmd`/`.bat` shim invokes, either as a
/// path relative to the shim's directory (npm `%dp0%\…`, pnpm `%~dp0\…`)
/// or as an absolute quoted path. Only a target named like the binary
/// itself qualifies — shims may probe a sibling `node.exe` first, which
/// must never be mistaken for the server.
#[cfg_attr(not(windows), allow(dead_code))] // spawn resolution is Windows-shaped; parsers are tested everywhere
fn parse_cmd_shim_exe(text: &str, name: &str) -> Option<PathBuf> {
    static RELATIVE_RE: OnceLock<Regex> = OnceLock::new();
    static QUOTED_RE: OnceLock<Regex> = OnceLock::new();
    let relative = RELATIVE_RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:%~dp0|%dp0%)[\\/]?([^\s"']+)"#).expect("cmd-shim relative regex")
    });
    for captures in relative.captures_iter(text) {
        let Some(rel) = captures.get(1).map(|m| m.as_str()) else {
            continue;
        };
        let out = windows_relative_path_from_text(rel);
        if shim_target_matches(&out, name) {
            return Some(out);
        }
    }
    let quoted =
        QUOTED_RE.get_or_init(|| Regex::new(r#""([^"]+)""#).expect("cmd-shim quoted regex"));
    for captures in quoted.captures_iter(text) {
        let Some(raw) = captures.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if !is_windows_absolute_text(raw) {
            continue;
        }
        let candidate = windows_path_from_text(raw);
        if shim_target_matches(&candidate, name) {
            return Some(candidate);
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))] // spawn resolution is Windows-shaped; parsers are tested everywhere
fn windows_relative_path_from_text(text: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in text.split(['\\', '/']) {
        if !part.is_empty() {
            out.push(part);
        }
    }
    out
}

/// Parses a Windows-style path (backslashes or forward slashes) into a
/// platform `PathBuf`, preserving a drive letter or UNC prefix.
#[cfg_attr(not(windows), allow(dead_code))] // spawn resolution is Windows-shaped; parsers are tested everywhere
fn windows_path_from_text(text: &str) -> PathBuf {
    if let Some(rest) = text.strip_prefix(r"\\") {
        let mut parts = rest.split(['\\', '/']).filter(|part| !part.is_empty());
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let mut out = PathBuf::new();
        out.push(format!(r"\\{server}\{share}"));
        for part in parts {
            out.push(part);
        }
        return out;
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let mut out = PathBuf::new();
        out.push(format!("{}{}", &text[..2], &text[2..3]));
        for part in text[3..].split(['\\', '/']).filter(|part| !part.is_empty()) {
            out.push(part);
        }
        return out;
    }
    windows_relative_path_from_text(text)
}

#[cfg_attr(not(windows), allow(dead_code))] // spawn resolution is Windows-shaped; parsers are tested everywhere
fn is_windows_absolute_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || text.starts_with(r"\\")
}

#[cfg_attr(not(windows), allow(dead_code))] // spawn resolution is Windows-shaped; parsers are tested everywhere
fn shim_target_matches(path: &Path, name: &str) -> bool {
    path.file_stem()
        .is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(name))
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

/// Pure: the target exe from a scoop shim sidecar (`<name>.shim`:
/// `path = C:\…\opencode.exe`).
#[cfg_attr(not(windows), allow(dead_code))] // spawn resolution is Windows-shaped; parsers are tested everywhere
fn parse_scoop_shim(text: &str) -> Option<PathBuf> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("path") {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    None
}

/// The real exe a `.cmd`/`.bat` shim ultimately runs: its documented target
/// when present, else the standard npm-global layout
/// (`node_modules/opencode-ai/bin/opencode.exe` beside the shim). Resolves
/// reparse points without traversing them so this also works under
/// RedirectionGuard.
#[cfg(windows)]
fn cmd_shim_target(binary: &Path, dir: &Path) -> Option<PathBuf> {
    let name = binary
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("opencode");
    if std::fs::metadata(binary)
        .map(|m| m.len())
        .unwrap_or(u64::MAX)
        <= 64 * 1024
    {
        if let Ok(text) = std::fs::read_to_string(binary) {
            if let Some(target) = parse_cmd_shim_exe(&text, name) {
                let candidate = if target.is_absolute() {
                    target
                } else {
                    dir.join(target)
                };
                let resolved = resolve_final_path(&candidate);
                if resolved.is_file() {
                    return Some(resolved);
                }
            }
        }
    }
    let layout = dir
        .join("node_modules")
        .join("opencode-ai")
        .join("bin")
        .join("opencode.exe");
    let resolved = resolve_final_path(&layout);
    resolved.is_file().then_some(resolved)
}

/// The path actually spawned for a detected binary: the final real
/// executable with shim layers unwrapped — npm/pnpm `.cmd`/`.bat` shims
/// spawn their target exe directly, scoop shim exes their sidecar target.
/// Resolution is reparse-safe (see [`crate::reparse`]), so it also works
/// when RedirectionGuard refuses `canonicalize`. Falls back to the
/// final-resolved PATH hit (and callers retry the literal hit last).
fn resolve_spawnable(binary: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let resolved = resolve_final_path(binary);
        if let Some(ext) = resolved.extension() {
            let ext = ext.to_string_lossy();
            if ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat") {
                if let Some(target) = resolved
                    .parent()
                    .and_then(|dir| cmd_shim_target(&resolved, dir))
                {
                    return target;
                }
            } else if ext.eq_ignore_ascii_case("exe") {
                let sidecar = resolve_final_path(&resolved.with_extension("shim"));
                if let Ok(text) = std::fs::read_to_string(&sidecar) {
                    if let Some(target) = parse_scoop_shim(&text) {
                        let target = if target.is_absolute() {
                            target
                        } else {
                            resolved
                                .parent()
                                .map(|dir| dir.join(&target))
                                .unwrap_or(target)
                        };
                        let target = resolve_final_path(&target);
                        if target.is_file() {
                            return target;
                        }
                    }
                }
            }
        }
        resolved
    }
    #[cfg(not(windows))]
    {
        resolve_final_path(binary)
    }
}

/// Forward-slash directory string for OpenCode's per-request workspace
/// (`location.directory` on 2.x, `x-opencode-directory` on 1.x): OpenCode's
/// project resolution rejects backslashes and `\\?\` prefixes (mirrors the
/// frontend's `normalizeDirectory`, which does not canonicalize). `None`
/// when the path is empty.
pub(crate) fn normalize_directory(path: &Path) -> Option<String> {
    let stripped = strip_verbatim(path.to_path_buf());
    let normalized = stripped.to_string_lossy().replace('\\', "/");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// True when a startup failure is the OS/runtime refusing to traverse a
/// path because it contains an untrusted mount point — Windows
/// ERROR_UNTRUSTED_MOUNT_POINT (448), enforced by RedirectionGuard on
/// junctions/symlinks created by non-admin accounts. The child exits
/// immediately; triggers include a self-spawned opencode inheriting the
/// policy and paths inside a redirected profile. There is no opencode-side
/// trust switch, so the server never uses the workspace as its cwd
/// ([`server_working_dirs`]), spawns the resolved executable with resolved
/// home/config/PATH env ([`resolve_spawnable`], [`resolve_dir_value`]), and
/// retries only between attempts when this specific refusal appears.
fn is_untrusted_mount_error(text: &str) -> bool {
    text.to_ascii_lowercase().contains("untrusted mount")
}

/// Neutral working-directory candidates for the managed server, best
/// first. The server serves every workspace per request, so its process
/// cwd only has to be a local, junction-free directory: `%SystemRoot%\
/// System32` (the classic trusted Windows child cwd), then `%SystemRoot%`
/// and the system drive root; the OS temp dir then `/` elsewhere. `%TEMP%`
/// is deliberately not a Windows candidate — it often sits below a
/// redirected user profile. Non-existent entries are skipped and resolved
/// paths are deduped.
fn server_working_dirs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        let resolved = resolve_final_path(&path);
        if resolved.is_dir() && !out.contains(&resolved) {
            out.push(resolved);
        }
    };
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(root);
            push(root.join("System32"));
            push(root);
        }
        push(PathBuf::from(r"C:\Windows\System32"));
        push(PathBuf::from(r"C:\"));
    }
    #[cfg(not(windows))]
    {
        push(std::env::temp_dir());
        push(PathBuf::from("/"));
    }
    out
}

impl OpenCodeServerRegistry {
    /// Reports a server already running at `url` in place of the
    /// OpenCode child this would spawn: tests stand in their own
    /// upstream. `child` is what `stop` and drop reap. Unix only:
    /// every caller stands in a `sleep` child (see `sleeper()` in
    /// the daemon stream tests), so on Windows the helper is dead
    /// code under `-D warnings`.
    #[cfg(all(test, unix))]
    pub(crate) fn attach_for_tests(
        &self,
        child: std::process::Child,
        url: String,
        password: Option<String>,
    ) {
        let port = url
            .rsplit(':')
            .next()
            .and_then(|tail| tail.trim_end_matches('/').parse().ok())
            .unwrap_or(0);
        *self.inner.entry.lock() = Some(ServeEntry {
            child,
            port,
            url: Arc::new(Mutex::new(url)),
            password: Arc::new(Mutex::new(password)),
        });
    }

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
    /// The child runs from a neutral directory ([`server_working_dirs`]),
    /// never the workspace, spawning the final resolved executable
    /// ([`resolve_spawnable`]); further attempts are made only when the
    /// runtime refuses path traversal as an untrusted mount point.
    pub fn start(&self) -> OpencodeServeState {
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

        let candidates = server_working_dirs();
        if candidates.is_empty() {
            return OpencodeServeState {
                error: Some(
                    "could not find a local working directory trusted by Windows for opencode"
                        .into(),
                ),
                ..OpencodeServeState::default()
            };
        }
        // Spawn the final real executable first (shims unwrapped,
        // junctions resolved — see [`resolve_spawnable`]) from each
        // neutral cwd in turn; when the runtime still refuses traversal
        // as an untrusted mount point, its own exe/config paths are the
        // remaining suspects, so one last attempt spawns the literal
        // PATH hit (shim and all) from the best cwd.
        let resolved = resolve_spawnable(Path::new(&binary));
        let mut attempts: Vec<(PathBuf, &Path)> = candidates
            .iter()
            .map(|dir| (resolved.clone(), dir.as_path()))
            .collect();
        if resolved != Path::new(&binary) {
            attempts.push((PathBuf::from(&binary), candidates[0].as_path()));
        }
        let mut last_error: Option<String> = None;
        for (attempt, (bin, working_dir)) in attempts.iter().enumerate() {
            match self.try_start(bin, detection.major, working_dir) {
                Ok(state) => return state,
                Err(error) => {
                    let untrusted = is_untrusted_mount_error(&error);
                    last_error = Some(error);
                    if untrusted && attempt + 1 < attempts.len() {
                        continue;
                    }
                    break;
                }
            }
        }
        let error = last_error.unwrap_or_else(|| "opencode server did not start".to_string());
        let error = if is_untrusted_mount_error(&error) {
            format!(
                "{error} — Windows RedirectionGuard blocked traversal of an untrusted \
                 mount point (a junction/symlink created by a non-admin account) for \
                 the opencode binary ({binary}) or its config/data directories. Fully \
                 quit mygitui and reopen it from the Start menu or desktop shortcut \
                 (an in-app update or remote shell can make mygitui inherit the policy; \
                 the startup guard normally relaunches it automatically). If this \
                 persists, move opencode and its config/data directories to a plain \
                 local path, verify `opencode --version` works from a plain folder in \
                 a terminal, or start opencode yourself and use Attach mode in AI settings"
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
    /// returned for the caller's retry decision.
    fn try_start(
        &self,
        binary: &Path,
        major: Option<u32>,
        working_dir: &Path,
    ) -> Result<OpencodeServeState, String> {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) else {
            return Err("no free local port available".into());
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        drop(listener);
        let port_arg = format!("--port={port}");

        let mut command = build_command(binary, &["serve", "--hostname=127.0.0.1", &port_arg]);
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
    registry: tauri::State<'_, OpenCodeServerRegistry>,
) -> Result<OpencodeServeState, String> {
    let registry = registry.inner().clone();
    let state = tauri::async_runtime::spawn_blocking(move || registry.start())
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
    fn parse_cmd_shim_exe_matches_npm_dp0_shim_and_skips_node_probe() {
        // Actual npm cmd-shim 9.x template: `SET dp0=%~dp0` + `%dp0%\…` invocation.
        let npm = "@ECHO off\r\n\
            GOTO start\r\n\
            :find_dp0\r\n\
            SET dp0=%~dp0\r\n\
            EXIT /b\r\n\
            :start\r\n\
            SETLOCAL\r\n\
            CALL :find_dp0\r\n\
            \r\n\
            IF EXIST \"%dp0%\\node.exe\" (\r\n\
            SET \"_prog=%dp0%\\node.exe\"\r\n\
            ) ELSE (\r\n\
            SET \"_prog=node\"\r\n\
            SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
            )\r\n\
            \r\n\
            endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\" \"%dp0%\\node_modules\\opencode-ai\\bin\\opencode.exe\" %*\r\n";
        assert_eq!(
            parse_cmd_shim_exe(npm, "opencode"),
            Some(
                PathBuf::from("node_modules")
                    .join("opencode-ai")
                    .join("bin")
                    .join("opencode.exe")
            )
        );

        // pnpm's @zkochan/cmd-shim uses `%~dp0\…` with relative segments.
        let pnpm = "@SETLOCAL\r\n\
            IF EXIST \"%~dp0\\node.exe\" (\r\n\
            \"%~dp0\\node.exe\" \"%~dp0\\..\\..\\node_modules\\.pnpm\\opencode-ai\\bin\\opencode.exe\" %*\r\n\
            ) ELSE (\r\n\
            node \"%~dp0\\..\\..\\node_modules\\.pnpm\\opencode-ai\\bin\\opencode.exe\" %*\r\n\
            )\r\n";
        assert_eq!(
            parse_cmd_shim_exe(pnpm, "opencode"),
            Some(windows_path_from_text(
                r"..\..\node_modules\.pnpm\opencode-ai\bin\opencode.exe"
            ))
        );

        // An absolute quoted target (e.g. a cross-drive global bin).
        let absolute =
            "IF EXIST \"C:\\tools\\opencode.exe\" ( \"C:\\tools\\opencode.exe\" %* )\r\n";
        assert_eq!(
            parse_cmd_shim_exe(absolute, "opencode"),
            Some(windows_path_from_text(r"C:\tools\opencode.exe"))
        );

        // A shim that only probes node.exe has no server target.
        assert_eq!(
            parse_cmd_shim_exe("IF EXIST \"%~dp0\\node.exe\" (\r\n", "opencode"),
            None
        );
        assert_eq!(parse_cmd_shim_exe("nothing here", "opencode"), None);
    }

    #[test]
    fn parse_scoop_shim_reads_path_line_only() {
        let shim = "path = C:\\Users\\u\\scoop\\apps\\opencode\\current\\opencode.exe\r\n\
            args = serve\r\n";
        assert_eq!(
            parse_scoop_shim(shim),
            Some(PathBuf::from(
                r"C:\Users\u\scoop\apps\opencode\current\opencode.exe"
            ))
        );
        assert_eq!(
            parse_scoop_shim("path=\"D:\\tools\\opencode.exe\""),
            Some(PathBuf::from(r"D:\tools\opencode.exe"))
        );
        assert_eq!(
            parse_scoop_shim("\u{feff}path = D:\\tools\\opencode.exe\r\n"),
            Some(PathBuf::from(r"D:\tools\opencode.exe"))
        );
        assert_eq!(parse_scoop_shim("args = serve\r\n"), None);
        assert_eq!(parse_scoop_shim("path = \r\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_spawnable_resolves_symlink_to_final_exe() {
        let dir = unique_dir("spawnable");
        let real = dir.join("real-opencode");
        std::fs::write(&real, b"").unwrap();
        let link = dir.join("opencode");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            resolve_spawnable(&link),
            strip_verbatim(real.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_spawnable_unwraps_npm_cmd_shim() {
        let dir = unique_dir("cmd-shim");
        let exe = dir
            .join("node_modules")
            .join("opencode-ai")
            .join("bin")
            .join("opencode.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        let shim = dir.join("opencode.cmd");
        std::fs::write(
            &shim,
            "SET dp0=%~dp0\r\nendLocal & \"%dp0%\\node_modules\\opencode-ai\\bin\\opencode.exe\" %*\r\n",
        )
        .unwrap();
        assert_eq!(
            resolve_spawnable(&shim),
            strip_verbatim(exe.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_spawnable_unwraps_pnpm_relative_cmd_shim() {
        let dir = unique_dir("pnpm-shim");
        let bin_dir = dir.join("bin");
        let exe = dir
            .join("node_modules")
            .join("opencode-ai")
            .join("bin")
            .join("opencode.exe");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        let shim = bin_dir.join("opencode.cmd");
        std::fs::write(
            &shim,
            "node \"%~dp0\\..\\node_modules\\opencode-ai\\bin\\opencode.exe\" %*\r\n",
        )
        .unwrap();
        assert_eq!(
            resolve_spawnable(&shim),
            strip_verbatim(exe.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_spawnable_unwraps_scoop_shim() {
        let dir = unique_dir("scoop-shim");
        let shims = dir.join("shims");
        let real = dir
            .join("apps")
            .join("opencode")
            .join("1.19.6")
            .join("opencode.exe");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, b"").unwrap();
        let shim = shims.join("opencode.exe");
        std::fs::write(&shim, b"").unwrap();
        std::fs::write(
            shims.join("opencode.shim"),
            format!("path = \"{}\"\r\n", real.display()),
        )
        .unwrap();
        assert_eq!(
            resolve_spawnable(&shim),
            strip_verbatim(real.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_working_dirs_are_existing_local_directories() {
        let dirs = server_working_dirs();
        assert!(!dirs.is_empty(), "a neutral server cwd is always available");
        assert!(dirs.iter().all(|dir| dir.is_dir()), "missing cwd: {dirs:?}");
        // Every candidate is resolved and verbatim-free (no `\\?\` prefix).
        assert!(dirs
            .iter()
            .all(|dir| !dir.to_string_lossy().starts_with(r"\\?\")));
        // The workspace and temp dir are never consulted on Windows: both
        // can sit below a junction/redirected profile.
        #[cfg(not(windows))]
        assert_eq!(
            dirs[0],
            strip_verbatim(std::env::temp_dir().canonicalize().unwrap())
        );
    }

    #[test]
    fn normalize_directory_uses_forward_slashes_and_strips_verbatim() {
        assert_eq!(
            normalize_directory(Path::new(r"\\?\C:\Code\repo")),
            Some("C:/Code/repo".into())
        );
        assert_eq!(
            normalize_directory(Path::new(r"C:\Code\repo")),
            Some("C:/Code/repo".into())
        );
        assert_eq!(
            normalize_directory(Path::new("/home/u/repo")),
            Some("/home/u/repo".into())
        );
        assert_eq!(normalize_directory(Path::new("")), None);
    }

    #[test]
    fn serve_state_defaults_to_stopped() {
        let state = OpencodeServeState::default();
        assert!(!state.running);
        assert!(state.error.is_none());
        assert!(state.url.is_none());
        assert!(state.password.is_none());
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
        let started = registry.start();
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
