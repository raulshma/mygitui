//! External-app detection + launch for the repo header's "Open with…"
//! button.
//!
//! [`detect_apps`] probes PATH and well-known per-OS install locations for
//! common editors (VS Code family, Cursor, Windsurf, Zed, Sublime,
//! Notepad++, JetBrains IDEs via Toolbox/standalone installs); [`open_with`]
//! spawns a *detected* path — never a frontend-supplied one — with the
//! repository root. Detection is pure over an injectable [`Roots`] snapshot
//! so tests can fake install trees without touching the environment.
//!
//! Spawns use the sanitized environment ([`crate::cli::apply_sanitized_env`])
//! like every other child: the allowlist retains the entries GUI apps need
//! (SYSTEMROOT/USERPROFILE/APPDATA/LOCALAPPDATA/PATH/HOME/TMP…), so editors
//! locate their config while git credentials/hooks env stays out. On top of
//! that they overlay the resolved login-shell environment
//! ([`crate::shell_env`]) so shell-profile entries (nvm & co) a GUI launch
//! would miss reach the editor too.
//!
//! User-defined custom commands ([`open_with_custom`]) are the deliberate
//! exception to the machine-verified-path rule: the frontend sends the full
//! command line per launch (nothing is persisted backend-side), and it is
//! spawned through the same platform shell wrapping as the custom shell
//! actions ([`crate::actions::build_shell_command`]).

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use ts_rs::TS;

/// TTL for the process-global editor detection cache.
const DETECT_CACHE_TTL: Duration = Duration::from_secs(45);

static DETECT_CACHE: Mutex<Option<(Instant, Vec<AppEntry>)>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

/// Install-root snapshot detection reads (the only env it may touch).
struct Roots {
    local_app_data: Option<PathBuf>,
    program_files: Option<PathBuf>,
    program_files_x86: Option<PathBuf>,
    home: Option<PathBuf>,
    path_dirs: Vec<PathBuf>,
}

fn roots_from_env() -> Roots {
    let env = |key: &str| -> Option<OsString> { std::env::var_os(key) };
    Roots {
        local_app_data: env("LOCALAPPDATA").map(PathBuf::from),
        program_files: env("ProgramFiles").map(PathBuf::from),
        program_files_x86: env("ProgramFiles(x86)").map(PathBuf::from),
        home: env("HOME")
            .or_else(|| env("USERPROFILE"))
            .map(PathBuf::from),
        path_dirs: env("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default(),
    }
}

/// One detectable editor: display metadata + per-OS probe locations.
struct EditorDef {
    id: &'static str,
    name: &'static str,
    /// Windows: paths relative to `%LOCALAPPDATA%\Programs` and
    /// `%ProgramFiles%` (both checked).
    win_rel: &'static [&'static str],
    /// macOS: bundle names under `/Applications` and `~/Applications`.
    mac_app: &'static [&'static str],
    /// Executable names scanned on PATH (`.exe` suffixed on Windows; the
    /// `.cmd`/`.bat` shims common on Windows PATH never match).
    path_exe: &'static [&'static str],
}

const EDITORS: &[EditorDef] = &[
    EditorDef {
        id: "vscode",
        name: "VS Code",
        win_rel: &["Microsoft VS Code/Code.exe"],
        mac_app: &["Visual Studio Code.app"],
        path_exe: &["code"],
    },
    EditorDef {
        id: "vscode-insiders",
        name: "VS Code Insiders",
        win_rel: &["Microsoft VS Code Insiders/Code - Insiders.exe"],
        mac_app: &["Visual Studio Code - Insiders.app"],
        path_exe: &["code-insiders"],
    },
    EditorDef {
        id: "vscodium",
        name: "VSCodium",
        win_rel: &["VSCodium/VSCodium.exe"],
        mac_app: &["VSCodium.app"],
        path_exe: &["codium"],
    },
    EditorDef {
        id: "cursor",
        name: "Cursor",
        win_rel: &["cursor/Cursor.exe"],
        mac_app: &["Cursor.app"],
        path_exe: &["cursor"],
    },
    EditorDef {
        id: "windsurf",
        name: "Windsurf",
        win_rel: &["Windsurf/Windsurf.exe"],
        mac_app: &["Windsurf.app"],
        path_exe: &["windsurf"],
    },
    EditorDef {
        id: "zed",
        name: "Zed",
        win_rel: &["Zed/Zed.exe", "Zed/zed.exe"],
        mac_app: &["Zed.app"],
        path_exe: &["zed"],
    },
    EditorDef {
        id: "sublime",
        name: "Sublime Text",
        win_rel: &["Sublime Text/sublime_text.exe"],
        mac_app: &["Sublime Text.app"],
        path_exe: &["subl"],
    },
    EditorDef {
        id: "notepadpp",
        name: "Notepad++",
        win_rel: &["Notepad++/notepad++.exe"],
        mac_app: &[],
        path_exe: &[],
    },
];

/// One JetBrains IDE. Fixed-location probes miss Toolbox layouts, so these
/// are found by scanning the Toolbox `apps` tree + `JetBrains/*` install
/// dirs for the per-IDE launcher exe (windows) or the standard app bundles /
/// PATH launcher scripts (mac/linux).
struct JetBrainsDef {
    id: &'static str,
    name: &'static str,
    /// Windows: launcher exe inside the IDE's `bin\` dir. (Windows-only read.)
    #[cfg_attr(not(windows), allow(dead_code))]
    win_launcher: &'static str,
    /// macOS: bundle names under /Applications, ~/Applications. (mac-only.)
    #[cfg_attr(windows, allow(dead_code))]
    mac_apps: &'static [&'static str],
    /// Launcher script names scanned on PATH (mac/linux). (Not read on Windows.)
    #[cfg_attr(windows, allow(dead_code))]
    path_exes: &'static [&'static str],
}

const JETBRAINS: &[JetBrainsDef] = &[
    JetBrainsDef {
        id: "idea",
        name: "IntelliJ IDEA",
        win_launcher: "idea64.exe",
        mac_apps: &[
            "IntelliJ IDEA Ultimate.app",
            "IntelliJ IDEA CE.app",
            "IntelliJ IDEA Community Edition.app",
        ],
        path_exes: &["jetbrains-idea", "idea"],
    },
    JetBrainsDef {
        id: "webstorm",
        name: "WebStorm",
        win_launcher: "webstorm64.exe",
        mac_apps: &["WebStorm.app"],
        path_exes: &["jetbrains-webstorm", "webstorm"],
    },
    JetBrainsDef {
        id: "pycharm",
        name: "PyCharm",
        win_launcher: "pycharm64.exe",
        mac_apps: &["PyCharm Professional.app", "PyCharm Community Edition.app"],
        path_exes: &["jetbrains-pycharm", "pycharm"],
    },
    JetBrainsDef {
        id: "goland",
        name: "GoLand",
        win_launcher: "goland64.exe",
        mac_apps: &["GoLand.app"],
        path_exes: &["jetbrains-goland", "goland"],
    },
    JetBrainsDef {
        id: "rider",
        name: "Rider",
        win_launcher: "rider64.exe",
        mac_apps: &["Rider.app"],
        path_exes: &["jetbrains-rider", "rider"],
    },
    JetBrainsDef {
        id: "clion",
        name: "CLion",
        win_launcher: "clion64.exe",
        mac_apps: &["CLion.app"],
        path_exes: &["jetbrains-clion", "clion"],
    },
    JetBrainsDef {
        id: "phpstorm",
        name: "PhpStorm",
        win_launcher: "phpstorm64.exe",
        mac_apps: &["PhpStorm.app"],
        path_exes: &["jetbrains-phpstorm", "phpstorm"],
    },
    JetBrainsDef {
        id: "rubymine",
        name: "RubyMine",
        win_launcher: "rubymine64.exe",
        mac_apps: &["RubyMine.app"],
        path_exes: &["jetbrains-rubymine", "rubymine"],
    },
    JetBrainsDef {
        id: "datagrip",
        name: "DataGrip",
        win_launcher: "datagrip64.exe",
        mac_apps: &["DataGrip.app"],
        path_exes: &["jetbrains-datagrip", "datagrip"],
    },
    JetBrainsDef {
        id: "android-studio",
        name: "Android Studio",
        win_launcher: "studio64.exe",
        mac_apps: &["Android Studio.app"],
        path_exes: &["jetbrains-studio", "studio"],
    },
];

/// The platform file-manager entry (always present, first in the list).
fn explorer_entry() -> AppEntry {
    let (name, path) = if cfg!(target_os = "macos") {
        ("Finder", "open")
    } else if cfg!(windows) {
        ("Explorer", "explorer")
    } else {
        ("Files", "xdg-open")
    };
    AppEntry {
        id: "explorer".into(),
        name: name.into(),
        path: path.into(),
    }
}

/// Scans PATH dirs for an executable file name (`.exe` suffixed on Windows;
/// the PATH×PATHEXT dance of opencode.rs is unnecessary because every name
/// probed here is a real `.exe` on Windows and extensionless elsewhere).
fn find_on_path(roots: &Roots, exe: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{exe}.exe")
    } else {
        exe.to_string()
    };
    roots
        .path_dirs
        .iter()
        .map(|dir| dir.join(&file))
        .find(|p| p.is_file())
}

/// First existing entry: bundles (dirs) win over executables (files), so
/// macOS app bundles and PATH shims can share one probe list.
fn pick_existing(probes: &[PathBuf]) -> Option<PathBuf> {
    probes
        .iter()
        .find(|p| p.is_dir())
        .or_else(|| probes.iter().find(|p| p.is_file()))
        .cloned()
}

/// macOS probe roots for one app-bundle name (`/Applications` + user-local).
fn push_mac_bundle(app: &str, roots: &Roots, probes: &mut Vec<PathBuf>) {
    probes.push(PathBuf::from("/Applications").join(app));
    if let Some(home) = roots.home.as_deref() {
        probes.push(home.join("Applications").join(app));
    }
}

/// Windows probe roots for one install-relative path (`Programs` under
/// LOCALAPPDATA + both ProgramFiles variants).
fn push_win_install(win_rel: &str, roots: &Roots, probes: &mut Vec<PathBuf>) {
    for root in [
        roots.local_app_data.as_deref().map(|r| r.join("Programs")),
        roots.program_files.as_deref().map(PathBuf::from),
        roots.program_files_x86.as_deref().map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    {
        probes.push(root.join(win_rel.replace('/', "\\")));
    }
}

fn find_editor(def: &EditorDef, roots: &Roots) -> Option<PathBuf> {
    let mut os_probes: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for rel in def.win_rel {
            push_win_install(rel, roots, &mut os_probes);
        }
    }
    if cfg!(target_os = "macos") {
        for app in def.mac_app {
            push_mac_bundle(app, roots, &mut os_probes);
        }
    }
    // Short-circuit before scanning PATH when a higher-priority OS install
    // path or macOS .app bundle already exists.
    if let Some(hit) = pick_existing(&os_probes) {
        return Some(hit);
    }
    // PATH probing everywhere (windows too: PATH shims like `code` are
    // .cmd/.bat and never match the `.exe` names probed here; real exes
    // on PATH — zed, subl via chocolatey — are spawnable directly).
    for exe in def.path_exe {
        if let Some(p) = find_on_path(roots, exe) {
            return Some(p);
        }
    }
    None
}

/// Non-IDE subdirectories inside a JetBrains installation tree that should
/// never be descended when scanning for nested Toolbox channel layouts.
#[cfg(any(windows, test))]
const JETBRAINS_SKIP_SUBDIRS: [&str; 8] = [
    "plugins", "lib", "jbr", "jre", "jre64", "help", "license", "redist",
];

/// True when `entry` is a directory or a symlink/junction resolving to one.
/// Regular files short-circuit with zero extra syscalls while symlinks and
/// Windows NTFS directory junctions (Toolbox / Scoop) are followed.
#[cfg(any(windows, test))]
fn is_dir_entry(entry: &std::fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => true,
        Ok(ft) if ft.is_file() => false,
        Ok(_) => entry.path().is_dir(),
        Err(_) => false,
    }
}

/// Toolbox nests apps as `apps/<ide>/bin/<launcher>.exe`, older layouts as
/// `apps/<ide>/ch-0/<version>/bin/<launcher>.exe`; standalone installs live
/// under `%ProgramFiles%\JetBrains\<IDE>\bin\<launcher>.exe`.
#[cfg(any(windows, test))]
fn find_jetbrains_windows(roots: &Roots) -> HashMap<&'static str, PathBuf> {
    let mut found = HashMap::new();
    let probe_bin = |bin: &Path, found: &mut HashMap<&'static str, PathBuf>| {
        if !bin.is_dir() {
            return;
        }
        for def in JETBRAINS {
            if found.contains_key(def.id) {
                continue;
            }
            let exe = bin.join(def.win_launcher);
            if exe.is_file() {
                found.insert(def.id, exe);
            }
        }
    };
    let mut scan_dir = |dir: &Path| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for child in entries.flatten() {
            if !is_dir_entry(&child) {
                continue;
            }
            let child_path = child.path();
            // Standalone & modern Toolbox layout: `<ide>/bin/<launcher>.exe`.
            // When `bin/` is present directly under `child`, skip descending
            // into `plugins/`, `lib/`, `jbr/`, etc.
            let direct_bin = child_path.join("bin");
            if direct_bin.is_dir() {
                probe_bin(&direct_bin, &mut found);
                continue;
            }
            // Legacy Toolbox layout: `<ide>/ch-0/<version>/bin/<launcher>.exe`.
            let Ok(subs) = std::fs::read_dir(&child_path) else {
                continue;
            };
            for sub in subs.flatten() {
                if !is_dir_entry(&sub) {
                    continue;
                }
                let sub_name = sub.file_name();
                if sub_name
                    .to_str()
                    .is_some_and(|n| JETBRAINS_SKIP_SUBDIRS.contains(&n))
                {
                    continue;
                }
                let sub_path = sub.path();
                let sub_bin = sub_path.join("bin");
                if sub_bin.is_dir() {
                    probe_bin(&sub_bin, &mut found);
                    continue;
                }
                let Ok(subsubs) = std::fs::read_dir(&sub_path) else {
                    continue;
                };
                for subsub in subsubs.flatten() {
                    if !is_dir_entry(&subsub) {
                        continue;
                    }
                    let subsub_name = subsub.file_name();
                    if subsub_name
                        .to_str()
                        .is_some_and(|n| JETBRAINS_SKIP_SUBDIRS.contains(&n))
                    {
                        continue;
                    }
                    probe_bin(&subsub.path().join("bin"), &mut found);
                }
            }
        }
    };
    if let Some(toolbox) = roots
        .local_app_data
        .as_deref()
        .map(|l| l.join("JetBrains/Toolbox/apps"))
    {
        scan_dir(&toolbox);
    }
    for pf in [
        roots.program_files.as_deref(),
        roots.program_files_x86.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        scan_dir(&pf.join("JetBrains"));
    }
    found
}

fn find_jetbrains(roots: &Roots) -> Vec<(&'static str, &'static str, PathBuf)> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        let launcher_paths = find_jetbrains_windows(roots);
        for def in JETBRAINS {
            if let Some(path) = launcher_paths.get(def.id) {
                out.push((def.id, def.name, path.clone()));
            }
        }
    }
    #[cfg(not(windows))]
    {
        for def in JETBRAINS {
            let mut os_probes: Vec<PathBuf> = Vec::new();
            if cfg!(target_os = "macos") {
                for app in def.mac_apps {
                    push_mac_bundle(app, roots, &mut os_probes);
                }
            }
            if let Some(path) = pick_existing(&os_probes) {
                out.push((def.id, def.name, path));
                continue;
            }
            for exe in def.path_exes {
                if let Some(path) = find_on_path(roots, exe) {
                    out.push((def.id, def.name, path));
                    break;
                }
            }
        }
    }
    out
}

/// Returns `(entries, from_cache)`: `from_cache == true` when served from the
/// warm TTL cache, `false` when a fresh scan just populated it.
fn detect_apps_cached() -> (Vec<AppEntry>, bool) {
    {
        let guard = DETECT_CACHE.lock();
        if let Some((at, entries)) = guard.as_ref() {
            if at.elapsed() < DETECT_CACHE_TTL {
                return (entries.clone(), true);
            }
        }
    }
    (detect_apps_fresh(), false)
}

/// Probes the machine for all supported editors with a short TTL cache so
/// repeated `detect_editors` / `open_with` calls do not re-walk install roots
/// and `PATH`. Explorer/Finder is always first.
pub fn detect_apps() -> Vec<AppEntry> {
    detect_apps_cached().0
}

fn detect_apps_fresh() -> Vec<AppEntry> {
    let entries = detect_apps_with_roots(&roots_from_env());
    *DETECT_CACHE.lock() = Some((Instant::now(), entries.clone()));
    entries
}

/// Resolve `app_id` through the cached list first (verifying the target still
/// exists on disk), re-scanning once ONLY if the first lookup actually came
/// from cache so a cold-cache miss never triggers a duplicate full scan.
fn resolve_app_entry_with<FCached, FFresh>(
    app_id: &str,
    get_cached: FCached,
    get_fresh: FFresh,
) -> Result<AppEntry, String>
where
    FCached: FnOnce() -> (Vec<AppEntry>, bool),
    FFresh: FnOnce() -> Vec<AppEntry>,
{
    let is_valid = |a: &AppEntry| a.id == "explorer" || Path::new(&a.path).exists();
    let (entries, from_cache) = get_cached();
    if let Some(entry) = entries.into_iter().find(|a| a.id == app_id && is_valid(a)) {
        return Ok(entry);
    }
    if from_cache {
        if let Some(entry) = get_fresh()
            .into_iter()
            .find(|a| a.id == app_id && is_valid(a))
        {
            return Ok(entry);
        }
    }
    Err(format!("app {app_id:?} is not available"))
}

fn detect_apps_with_roots(roots: &Roots) -> Vec<AppEntry> {
    let mut out = vec![explorer_entry()];
    for def in EDITORS {
        if let Some(path) = find_editor(def, roots) {
            out.push(AppEntry {
                id: def.id.into(),
                name: def.name.into(),
                path: path.to_string_lossy().into_owned(),
            });
        }
    }
    for (id, name, path) in find_jetbrains(roots) {
        out.push(AppEntry {
            id: id.into(),
            name: name.into(),
            path: path.to_string_lossy().into_owned(),
        });
    }
    out
}

/// GUI launchers want native separators: libgit2 hands out forward-slash
/// workdirs (`C:/repo`), and `explorer.exe` cannot parse those — it silently
/// falls back to the default folder (Documents) instead of opening the repo.
/// Pure string conversion: canonicalize() would add a `\\?\` verbatim prefix
/// that some launchers choke on.
fn to_native_path(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.as_os_str().to_string_lossy().replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

// -- remote devices ------------------------------------------------------------

/// Editor ids whose CLI opens a folder living on an SSH device through their
/// Remote-SSH integration (`--remote ssh-remote+<host> <path>`); the VS Code
/// forks (VSCodium, Cursor, Windsurf) share the flag.
const REMOTE_SSH_EDITORS: [&str; 5] = [
    "vscode",
    "vscode-insiders",
    "vscodium",
    "cursor",
    "windsurf",
];

/// The Remote-SSH host label of one device profile: `[user@]host`, plus
/// `:port` only when the port is not 22 (this label forms
/// `ssh-remote+<label>`; the Remote-SSH extension parses `[user@]host[:port]`
/// and dials `ssh [user@]host -p port`).
fn ssh_host_label(username: &str, host: &str, port: u16) -> String {
    // A bare-IP authority (`ssh-remote+192.168.1.201`) makes VS Code guess
    // the SSH user and is a documented failure mode (the remote resolver
    // dies with "path argument must be of type string. Received
    // undefined" when it cannot form the workspace URI). Fall back to the
    // current OS user when the profile carries none.
    let fallback_user = std::env::var("USER")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("USERNAME")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_default();
    ssh_host_label_with_fallback(username, host, port, &fallback_user)
}

fn ssh_host_label_with_fallback(
    username: &str,
    host: &str,
    port: u16,
    fallback_user: &str,
) -> String {
    let host = host.trim().trim_start_matches("ssh://");
    let user = if username.trim().is_empty() && !host.contains('@') {
        fallback_user.trim()
    } else {
        username.trim()
    };
    let base = match user {
        "" => host.to_string(),
        u => {
            if let Some(rest) = host.strip_prefix(&format!("{u}@")) {
                format!("{u}@{rest}")
            } else if host.contains('@') {
                host.to_string()
            } else {
                format!("{u}@{host}")
            }
        }
    };
    if port == 0 || port == 22 {
        base
    } else {
        format!("{base}:{port}")
    }
}

/// Extracts the remote filesystem path from a path or `ssh://<deviceId>/...` URI.
/// For remote repos, the frontend root is an SSH URI (`ssh://<deviceId>/remote/path`).
/// Editors require the clean remote filesystem path (e.g. `/remote/path`).
fn clean_remote_path(root: &str) -> &str {
    if let Some(rest) = root.strip_prefix("ssh://") {
        if let Some(slash_idx) = rest.find('/') {
            return &rest[slash_idx..];
        }
    }
    root
}

/// Parses an `ssh://<deviceId>/<path>` root URI into `(deviceId, remote_path)`.
fn parse_ssh_root(root: &str) -> Option<(&str, &str)> {
    let rest = root.strip_prefix("ssh://")?;
    let slash = rest.find('/')?;
    if slash == 0 {
        return None;
    }
    let device_id = &rest[..slash];
    let path = &rest[slash..];
    if device_id.is_empty() || path.is_empty() {
        None
    } else {
        Some((device_id, path))
    }
}

/// Percent-encode one remote path for a `vscode-remote://` URI: RFC 3986
/// unreserved bytes (`A-Z a-z 0-9 . _ - ~` and the `/` separators) pass
/// through; everything else (spaces, `#`, `?`, non-ASCII) is `%XX` of its
/// UTF-8 bytes, so a repo folder named e.g. `my repo #2` still resolves.
fn percent_encode_remote_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// argv that opens a device-side folder in one Remote-SSH editor (pure).
/// The path is the DEVICE-side workdir; the editor dials the device itself.
///
/// Form: `--folder-uri vscode-remote://ssh-remote+<authority><path>` — a
/// single URI carrying BOTH the authority and the folder. The older
/// two-arg form (`--remote ssh-remote+<host> <path>`) is broken in current
/// VS Code builds: `--remote` consumes only the authority and the trailing
/// path is treated as a LOCAL folder, so the remote window is created
/// with an authority but no folder path and the Remote-SSH resolver dies
/// with `The "path" argument must be of type string. Received undefined`.
fn remote_launch_args(root: &str, host_label: &str) -> Vec<String> {
    let folder_uri = format!(
        "vscode-remote://ssh-remote+{}{}",
        host_label,
        percent_encode_remote_path(clean_remote_path(root))
    );
    vec!["--folder-uri".to_string(), folder_uri]
}

/// Whether this editor id can open folders on an SSH device (pure).
fn supports_remote_ssh(id: &str) -> bool {
    REMOTE_SSH_EDITORS.contains(&id)
}

/// Spawns a detected editor with a folder on a device over SSH. Only the
/// VS Code family supports remote folders; every other detected app gets a
/// named error (the FE toasts it) instead of a silently broken local launch
/// against a path that does not exist on this machine.
fn open_remote_with(
    app: &AppEntry,
    device_name: &str,
    root: &str,
    host_label: &str,
) -> Result<(), String> {
    if !supports_remote_ssh(&app.id) {
        return Err(format!(
            "{} cannot open repositories on the device \"{}\" — opening a remote folder needs an editor with SSH remote support (VS Code, VSCodium, Cursor, or Windsurf)",
            app.name, device_name
        ));
    }
    // Guard: the folder URI needs a real absolute device-side path. An
    // empty/relative path would again build an authority-only URI (the
    // "path argument must be of type string. Received undefined" failure).
    let cleaned = clean_remote_path(root);
    if cleaned.is_empty() || !cleaned.starts_with('/') {
        return Err(format!(
            "cannot open {} on \"{}\": the repository's folder path on that machine is missing (got \"{root}\")",
            app.name, device_name
        ));
    }
    // macOS detection yields .app bundle paths, which cannot be exec'd
    // directly — route through `open -a <bundle> --args` like the local
    // lane does.
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = crate::process::command("open");
        c.arg("-a").arg(&app.path).arg("--args");
        c
    } else {
        crate::process::command(&app.path)
    };
    for arg in remote_launch_args(root, host_label) {
        cmd.arg(arg);
    }
    // Same environment as the local launch (sanitized + login-shell overlay).
    crate::cli::apply_sanitized_env(&mut cmd);
    crate::shell_env::apply_resolved(&mut cmd);
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch {}: {e}", app.name))
}

/// Spawns `app` with the repository root. The app entry must come from
/// [`detect_apps`] (the Tauri command re-detects to enforce that), so the
/// spawned path is machine-verified, not frontend input.
pub fn open_path_with(app: &AppEntry, root: &Path) -> Result<(), String> {
    let mut cmd = if cfg!(target_os = "macos") {
        // `open [-a <app>] <dir>`: Finder needs no -a.
        let mut c = crate::process::command("open");
        if app.id != "explorer" {
            c.arg("-a").arg(&app.path);
        }
        c
    } else if app.id == "explorer" {
        crate::process::command(if cfg!(windows) {
            "explorer"
        } else {
            "xdg-open"
        })
    } else if app.id == "notepadpp" {
        // Folder-as-workspace flag; a bare dir arg opens the file dialog.
        let mut c = crate::process::command(&app.path);
        c.arg("-openFoldersAsWorkspace");
        c
    } else {
        crate::process::command(&app.path)
    };
    cmd.arg(to_native_path(root));
    // Same sanitized environment as every other child; the allowlist keeps
    // the entries GUI apps need (see the module docblock). The login-shell
    // overlay runs after the sanitize (which env_clear()s) so editors also
    // see shell-profile entries (nvm & co) a GUI launch would miss.
    crate::cli::apply_sanitized_env(&mut cmd);
    crate::shell_env::apply_resolved(&mut cmd);
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch {}: {e}", app.name))
}

// -- Tauri commands -----------------------------------------------------------

/// Editors available on this machine (Explorer/Finder always first).
#[tauri::command(rename_all = "snake_case")]
pub async fn detect_editors() -> Result<Vec<AppEntry>, String> {
    tauri::async_runtime::spawn_blocking(detect_apps)
        .await
        .map_err(|e| format!("editor detection failed: {e}"))
}

/// Opens the repository root in the app with the given id. The id must
/// resolve through a fresh detection (so only machine-verified paths spawn).
/// `device_id` selects a remote-device repo: the path is device-side and the
/// launch goes through the editor's Remote-SSH integration (VS Code family
/// only; the device profile supplies the `[user@]host[:port]` label).
#[tauri::command(rename_all = "snake_case")]
pub async fn open_with(
    repo_root: String,
    app_id: String,
    device_id: Option<String>,
    remote_authority: Option<String>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        // Resolve through the backend detection cache first (verifying the
        // target still exists on disk), falling back to a fresh probe on miss
        // only when the first lookup came from cache so only machine-verified
        // paths ever spawn without double-scanning on a cold cache.
        let app_entry = resolve_app_entry_with(&app_id, detect_apps_cached, detect_apps_fresh)?;
        // Paired-Host lane: the frontend derived an SSH authority
        // (`[user@]host[:port]`) from the Host's endpoint and passes the
        // Host-side checkout path — no device profile to consult.
        if let Some(authority) = remote_authority
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            let label = ssh_host_label("", authority, 0);
            return open_remote_with(&app_entry, authority, &repo_root, &label);
        }
        let (resolved_device_id, resolved_path) = match &device_id {
            Some(did) => (Some(did.as_str()), clean_remote_path(&repo_root)),
            None => match parse_ssh_root(&repo_root) {
                Some((did, path)) => (Some(did), path),
                None => (None, repo_root.as_str()),
            },
        };
        match resolved_device_id {
            None => open_path_with(&app_entry, Path::new(resolved_path)),
            Some(dev_id) => {
                let profile = crate::remote::commands::device_store(&app)
                    .get(dev_id)
                    .ok_or_else(|| format!("unknown device: {dev_id}"))?;
                let host_label = ssh_host_label(&profile.username, &profile.host, profile.port);
                open_remote_with(&app_entry, &profile.name, resolved_path, &host_label)
            }
        }
    })
    .await
    .map_err(|e| format!("open_with failed: {e}"))?
}

// -- user-defined custom commands ----------------------------------------------

/// Shell-quotes `value` for the platform shell that wraps custom commands
/// (`actions::build_shell_command`): POSIX single quotes with the `'\''`
/// escape for `sh -c`, double quotes for `cmd /C`. The cmd branch is
/// conservative: `%` still expands variables inside double quotes and cmd
/// has no safe escape for it there, so a root containing `%` may expand
/// (documented limitation; `%` in a repo path is exotic).
fn quote_for_platform_shell(value: &str) -> String {
    #[cfg(windows)]
    {
        format!("\"{value}\"")
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Renders the command line spawned for a user-defined custom app:
/// every `{path}` occurrence becomes the (shell-quoted) repo root; a
/// template without `{path}` gets the quoted root appended as the final
/// argument. The platform shell parses the line (`sh -c` on Unix, `cmd /C`
/// on Windows — see [`crate::actions::build_shell_command`]), so the app
/// quotes the root for that shell in BOTH cases — quoting is not the
/// template author's job: a repo path with spaces, quotes or shell
/// metacharacters must never terminate the quoted region or inject a
/// second word into the command line.
pub fn render_command(command: &str, root: &str) -> String {
    let quoted = quote_for_platform_shell(root);
    if command.contains("{path}") {
        command.replace("{path}", &quoted)
    } else {
        format!("{command} {quoted}")
    }
}

/// Validates a user-defined custom command template (pure). The frontend
/// enforces the same rule inline; this is the backend's last line of
/// defense before a shell line is built from frontend input.
pub fn validate_command(command: &str) -> Result<(), String> {
    if command.trim().is_empty() {
        Err("command must not be empty".to_string())
    } else {
        Ok(())
    }
}

/// Spawns a user-defined custom "open with" command with the repository
/// root. Unlike [`open_path_with`] the command line is explicitly
/// user-provided (sent per launch; nothing is persisted backend-side), so
/// the machine-verified-path contract of detected apps does not apply.
/// Fire-and-forget: the shell is spawned detached and never waited on, with
/// null stdio (no output is captured or streamed) and the same sanitized
/// environment as every other child.
pub fn open_custom_with(command: &str, root: &Path) -> Result<(), String> {
    validate_command(command)?;
    if !root.is_dir() {
        return Err(format!(
            "repository root {} does not exist or is not a directory",
            root.display()
        ));
    }
    let root_str = to_native_path(root).to_string_lossy().into_owned();
    let rendered = render_command(command, &root_str);
    // Same platform shell wrapping as the custom shell actions (actions.rs):
    // `cmd /C` on Windows — PATH shims like `code` are .cmd files — and
    // `sh -c` elsewhere.
    let mut cmd = crate::actions::build_shell_command(&rendered);
    crate::cli::apply_sanitized_env(&mut cmd);
    // Login-shell overlay after the sanitize (which env_clear()s) — same
    // env as the custom shell actions (see shell_env.rs).
    crate::shell_env::apply_resolved(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch `{command}`: {e}"))
}

/// Opens the repository root with a user-defined command. The frontend
/// sends the full spec per launch (`app_id`/`name` are log context only);
/// nothing is persisted backend-side.
#[tauri::command(rename_all = "snake_case")]
pub async fn open_with_custom(
    repo_root: String,
    app_id: String,
    name: String,
    command: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        open_custom_with(&command, Path::new(&repo_root)).map_err(|e| {
            tracing::warn!(app = %name, app_id = %app_id, error = %e, "open_with_custom failed");
            e
        })
    })
    .await
    .map_err(|e| format!("open_with_custom failed: {e}"))?
}

// -- tests ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Empty roots: only the platform file manager is detected.
    #[test]
    fn explorer_always_present_and_first() {
        let apps = detect_apps_with_roots(&Roots {
            local_app_data: None,
            program_files: None,
            program_files_x86: None,
            home: None,
            path_dirs: vec![],
        });
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "explorer");
    }

    /// `repo.workdir()` is forward-slashed on Windows and `explorer.exe`
    /// falls back to Documents for those, so the spawn argument must be
    /// converted to the platform form.
    #[test]
    fn spawn_path_uses_native_separators() {
        let converted = to_native_path(Path::new("C:/Code/Projects/repo"));
        if cfg!(windows) {
            assert_eq!(converted.as_os_str(), r"C:\Code\Projects\repo");
        } else {
            assert_eq!(converted.as_os_str(), "C:/Code/Projects/repo");
        }
    }

    /// Builds a fake install tree: `<root>/<rel>` as an empty file.
    /// (Only the Windows-gated tests below install fake editors.)
    #[cfg(windows)]
    fn fake_install(root: &Path, rel: &str) -> PathBuf {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        std::fs::write(&path, b"").expect("touch");
        path
    }

    #[cfg(windows)]
    #[test]
    fn detects_vscode_in_user_install_dir() {
        let dir = std::env::temp_dir().join(format!("mygitui-editors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let programs = dir.join("Programs");
        let expected = fake_install(&programs, "Microsoft VS Code/Code.exe");
        let apps = detect_apps_with_roots(&Roots {
            local_app_data: Some(dir.clone()),
            program_files: None,
            program_files_x86: None,
            home: None,
            path_dirs: vec![],
        });
        let _ = std::fs::remove_dir_all(&dir);
        let vscode = apps
            .iter()
            .find(|a| a.id == "vscode")
            .expect("vscode found");
        // Detection normalizes rel separators; compare the same way.
        assert_eq!(
            vscode.path,
            expected.to_string_lossy().replace('/', "\\").as_str()
        );
    }

    #[cfg(windows)]
    #[test]
    fn detects_jetbrains_toolbox_layouts() {
        let dir = std::env::temp_dir().join(format!("mygitui-editors-jb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // New Toolbox layout: apps/idea/bin/idea64.exe.
        fake_install(&dir, "JetBrains/Toolbox/apps/idea/bin/idea64.exe");
        // Old layout: apps/pycharm/ch-0/241.1/bin/pycharm64.exe.
        fake_install(
            &dir,
            "JetBrains/Toolbox/apps/pycharm/ch-0/241.1/bin/pycharm64.exe",
        );
        let apps = detect_apps_with_roots(&Roots {
            local_app_data: Some(dir.clone()),
            program_files: None,
            program_files_x86: None,
            home: None,
            path_dirs: vec![],
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert!(apps.iter().any(|a| a.id == "idea"));
        assert!(apps.iter().any(|a| a.id == "pycharm"));
        assert!(!apps.iter().any(|a| a.id == "webstorm"));
    }

    #[test]
    fn detects_editor_on_path() {
        let dir = std::env::temp_dir().join(format!("mygitui-editors-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let exe = if cfg!(windows) { "zed.exe" } else { "zed" };
        std::fs::write(dir.join(exe), b"").expect("touch");
        let apps = detect_apps_with_roots(&Roots {
            local_app_data: None,
            program_files: None,
            program_files_x86: None,
            home: None,
            path_dirs: vec![dir.clone()],
        });
        let _ = std::fs::remove_dir_all(&dir);
        let zed = apps.iter().find(|a| a.id == "zed").expect("zed found");
        assert!(zed.path.ends_with(exe));
    }

    /// Custom command templates: `{path}` is substituted (every occurrence)
    /// with the shell-quoted root; a template without the placeholder gets
    /// the quoted root appended.
    #[test]
    fn render_command_substitutes_path_placeholder() {
        #[cfg(windows)]
        {
            assert_eq!(
                render_command("code {path}", "/repos/demo"),
                "code \"/repos/demo\""
            );
            assert_eq!(
                render_command("{path} --git-dir {path}/.git", "/r"),
                "\"/r\" --git-dir \"/r\"/.git"
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                render_command("code {path}", "/repos/demo"),
                "code '/repos/demo'"
            );
            assert_eq!(
                render_command("{path} --git-dir {path}/.git", "/r"),
                "'/r' --git-dir '/r'/.git"
            );
        }
    }

    #[test]
    fn render_command_appends_quoted_root_without_placeholder() {
        #[cfg(windows)]
        assert_eq!(
            render_command("kitty", "/repos/my repo"),
            "kitty \"/repos/my repo\""
        );
        #[cfg(not(windows))]
        assert_eq!(
            render_command("kitty", "/repos/my repo"),
            "kitty '/repos/my repo'"
        );
    }

    /// A hostile root (quotes, `$()`, `;`, newline) stays inside one quoted
    /// region: on POSIX the single-quoted form escapes every `'` as `'\''`
    /// so nothing can end the quote early or start a new shell word.
    #[cfg(not(windows))]
    #[test]
    fn render_command_quotes_hostile_roots() {
        let rendered = render_command("code {path}", "/a b$(reboot); `x` \"q\" 'a' \n$V");
        assert_eq!(
            rendered, "code '/a b$(reboot); `x` \"q\" '\\''a'\\'' \n$V'",
            "every single quote must become the '\\'' escape"
        );
        // Same for the appended (no placeholder) form.
        assert_eq!(
            render_command("code", "/a; rm -rf ~"),
            "code '/a; rm -rf ~'"
        );
    }

    /// Empty/whitespace templates are rejected before anything is spawned.
    #[test]
    fn validate_command_rejects_empty() {
        assert!(validate_command("").is_err());
        assert!(validate_command("   ").is_err());
        assert!(validate_command("code {path}").is_ok());
    }

    /// Remote-SSH host label: `[user@]host`, `:port` only when not 22.
    #[test]
    fn ssh_host_label_forms() {
        assert_eq!(
            super::ssh_host_label("u", "dev.example.com", 22),
            "u@dev.example.com"
        );
        assert_eq!(
            super::ssh_host_label("u", "dev.example.com", 2222),
            "u@dev.example.com:2222"
        );
        assert_eq!(
            super::ssh_host_label_with_fallback("", "dev.example.com", 22, ""),
            "dev.example.com"
        );
        assert_eq!(
            super::ssh_host_label_with_fallback("", "192.168.1.201", 22, ""),
            "192.168.1.201"
        );
        // No profile user → the OS-user fallback forms the authority.
        assert_eq!(
            super::ssh_host_label_with_fallback("", "192.168.1.201", 22, "raul"),
            "raul@192.168.1.201"
        );
        assert_eq!(
            super::ssh_host_label("root", "192.168.1.201", 22),
            "root@192.168.1.201"
        );
        assert_eq!(
            super::ssh_host_label("root", "ssh://192.168.1.201", 2222),
            "root@192.168.1.201:2222"
        );
        assert_eq!(
            super::ssh_host_label("root", "root@192.168.1.201", 22),
            "root@192.168.1.201"
        );
        assert_eq!(
            super::ssh_host_label_with_fallback("  ", "h", 0, ""),
            "h",
            "port 0 = unset"
        );
    }

    #[test]
    fn clean_remote_path_strips_ssh_scheme_and_device() {
        assert_eq!(
            super::clean_remote_path("ssh://dev-1/remote/path/to/repo"),
            "/remote/path/to/repo"
        );
        assert_eq!(
            super::clean_remote_path("/remote/path/to/repo"),
            "/remote/path/to/repo"
        );
        assert_eq!(
            super::clean_remote_path("ssh://192.168.1.201/var/www/site"),
            "/var/www/site"
        );
    }

    #[test]
    fn parse_ssh_root_extracts_device_and_path() {
        assert_eq!(
            super::parse_ssh_root("ssh://dev-1/remote/path/to/repo"),
            Some(("dev-1", "/remote/path/to/repo"))
        );
        assert_eq!(
            super::parse_ssh_root("ssh://my-device/var/www"),
            Some(("my-device", "/var/www"))
        );
        assert_eq!(super::parse_ssh_root("/local/path"), None);
        assert_eq!(super::parse_ssh_root("ssh://"), None);
        assert_eq!(super::parse_ssh_root("ssh://dev-only"), None);
    }

    /// Remote launch argv: the VS Code family gets a single
    /// `--folder-uri vscode-remote://ssh-remote+<label><path>` (authority
    /// AND folder in one URI — the two-arg `--remote` form loses the
    /// folder in current VS Code); other apps are refused with a named
    /// error (never a broken local launch).
    #[test]
    fn remote_open_targets_only_vscode_family() {
        let args = super::remote_launch_args("/home/u/repo", "u@dev:2222");
        assert_eq!(
            args,
            vec![
                "--folder-uri",
                "vscode-remote://ssh-remote+u@dev:2222/home/u/repo"
            ]
        );

        // SSH URI passed directly is cleaned to remote filesystem path
        let args_from_uri = super::remote_launch_args("ssh://dev-1/home/u/repo", "u@dev:2222");
        assert_eq!(
            args_from_uri,
            vec![
                "--folder-uri",
                "vscode-remote://ssh-remote+u@dev:2222/home/u/repo"
            ]
        );

        // Paths with spaces / URI-significant chars are percent-encoded.
        let args_encoded = super::remote_launch_args("/home/u/my repo #2", "u@dev");
        assert_eq!(
            args_encoded[1],
            "vscode-remote://ssh-remote+u@dev/home/u/my%20repo%20%232"
        );

        assert!(super::supports_remote_ssh("vscode"));
        assert!(super::supports_remote_ssh("vscode-insiders"));
        assert!(super::supports_remote_ssh("vscodium"));
        assert!(super::supports_remote_ssh("cursor"));
        assert!(super::supports_remote_ssh("windsurf"));
        assert!(!super::supports_remote_ssh("zed"));
        assert!(!super::supports_remote_ssh("explorer"));
        assert!(!super::supports_remote_ssh("idea"));

        let entry = |id: &str, name: &str| AppEntry {
            id: id.into(),
            name: name.into(),
            path: "unused".into(),
        };
        // Refusal happens before any spawn (so it is safely testable).
        let err = super::open_remote_with(&entry("zed", "Zed"), "dev", "/r", "u@dev").unwrap_err();
        assert!(err.contains("Zed"), "the error names the editor: {err}");
        assert!(err.contains("SSH remote support"), "unexpected: {err}");
        // A missing/relative folder path is refused before spawn (it would
        // otherwise build the authority-only URI behind the VS Code
        // "path argument ... Received undefined" failure).
        let err =
            super::open_remote_with(&entry("vscode", "VS Code"), "dev", "", "u@dev").unwrap_err();
        assert!(err.contains("folder path"), "unexpected: {err}");
        let err = super::open_remote_with(&entry("vscode", "VS Code"), "dev", "relative", "u@dev")
            .unwrap_err();
        assert!(err.contains("folder path"), "unexpected: {err}");
    }

    /// The repo root must exist and be a directory; this fires before any
    /// spawn, so the test never launches a process.
    #[test]
    fn custom_open_rejects_missing_root() {
        let err = open_custom_with("true {path}", Path::new("/definitely/not/a/dir")).unwrap_err();
        assert!(err.contains("does not exist"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn find_jetbrains_windows_discovers_symlinked_install_dirs() {
        use std::os::unix::fs::symlink;

        let dir =
            std::env::temp_dir().join(format!("mygitui-editors-jb-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Real targets outside the Toolbox tree.
        let target_idea = dir.join("targets/idea-real");
        std::fs::create_dir_all(target_idea.join("bin")).unwrap();
        std::fs::write(target_idea.join("bin/idea64.exe"), b"").unwrap();

        let target_pycharm_ver = dir.join("targets/pycharm-241.1");
        std::fs::create_dir_all(target_pycharm_ver.join("bin")).unwrap();
        std::fs::write(target_pycharm_ver.join("bin/pycharm64.exe"), b"").unwrap();

        let apps_dir = dir.join("local/JetBrains/Toolbox/apps");
        std::fs::create_dir_all(&apps_dir).unwrap();
        // Regular file (skipped without error) + symlinked direct `<ide>` dir.
        std::fs::write(apps_dir.join("README.txt"), b"ignore").unwrap();
        symlink(&target_idea, apps_dir.join("idea")).unwrap();
        // Legacy `<ide>/ch-0/<version>` with symlinked version directory.
        let pycharm_ch = apps_dir.join("pycharm/ch-0");
        std::fs::create_dir_all(&pycharm_ch).unwrap();
        symlink(&target_pycharm_ver, pycharm_ch.join("241.1")).unwrap();

        let found = find_jetbrains_windows(&Roots {
            local_app_data: Some(dir.join("local")),
            program_files: None,
            program_files_x86: None,
            home: None,
            path_dirs: vec![],
        });
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            found.contains_key("idea"),
            "symlinked direct JetBrains dir must be discovered"
        );
        assert!(
            found.contains_key("pycharm"),
            "symlinked legacy channel version dir must be discovered"
        );
        assert!(!found.contains_key("webstorm"));
    }

    #[test]
    fn resolve_app_entry_skips_second_scan_on_cold_cache_miss() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Cold cache (`from_cache == false`) miss: must NOT re-scan.
        let fresh_calls = AtomicUsize::new(0);
        let err = resolve_app_entry_with(
            "missing-app",
            || (vec![explorer_entry()], false),
            || {
                fresh_calls.fetch_add(1, Ordering::Relaxed);
                vec![explorer_entry()]
            },
        )
        .unwrap_err();
        assert!(err.contains("missing-app"));
        assert_eq!(
            fresh_calls.load(Ordering::Relaxed),
            0,
            "cold-cache miss must not trigger a second full scan"
        );

        // Warm cache (`from_cache == true`) miss: falls back to fresh scan once.
        let fresh_calls = AtomicUsize::new(0);
        let entry = resolve_app_entry_with(
            "explorer",
            || (Vec::new(), true),
            || {
                fresh_calls.fetch_add(1, Ordering::Relaxed);
                vec![explorer_entry()]
            },
        )
        .expect("fresh fallback finds entry");
        assert_eq!(entry.id, "explorer");
        assert_eq!(fresh_calls.load(Ordering::Relaxed), 1);

        // Warm cache hit: never invokes fresh scan.
        let fresh_calls = AtomicUsize::new(0);
        let entry = resolve_app_entry_with(
            "explorer",
            || (vec![explorer_entry()], true),
            || {
                fresh_calls.fetch_add(1, Ordering::Relaxed);
                vec![explorer_entry()]
            },
        )
        .expect("cache hit");
        assert_eq!(entry.id, "explorer");
        assert_eq!(fresh_calls.load(Ordering::Relaxed), 0);
    }
}
