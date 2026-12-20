//! Multi-machine Host side (docs/spec/multi-machine/): daemon identity,
//! pairing, sessions, transports. See 01-architecture.md.

pub mod admin;
pub mod ai_proxy;
pub mod assist;
pub mod autostart;
pub mod client;
pub mod clipboard;
pub mod daemon;
pub mod discovery;
pub mod identity;
pub mod migration;
pub mod pairing;
pub mod relay;
pub mod remote_access;
pub mod repository_identity;
pub mod resources;
pub mod sessions;

use std::path::PathBuf;

/// Serializes tests that point the process-global host env vars
/// (`MYGITUI_HOST_DATA` / `MYGITUI_CLIENT_DATA` / `XDG_RUNTIME_DIR`)
/// at per-test temp dirs and boot a real daemon against them
/// (`proxy_e2e_tests`, `invoke_e2e_tests`, the TCP-pairing and relay
/// e2e tests). Env vars are per-process, so two such tests running
/// in parallel flip each other's socket/identity dirs mid-flight —
/// a proxied call then lands on the *other* test's daemon and fails
/// with e.g. "repo not open" for a repo opened moments earlier.
/// Acquire before the first `set_var` and hold to the end of the
/// test; the spawned daemon only binds its socket path from the env
/// values live at spawn time, so the lock makes those stable.
#[cfg(test)]
pub(crate) static HOST_ENV_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// App-private data dir injected by the Tauri shell at setup
/// (Android only). Android has no HOME/XDG, so the env-based
/// resolution below would fall back to `./.local/share/...` under
/// a read-only cwd and every Host/Client write would fail with
/// EROFS (os error 30) — device-verified on a POCO during pairing.
static APP_DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Records the shell-provided app data dir (see `APP_DATA_DIR`).
pub fn set_app_data_dir(dir: PathBuf) {
    let _ = APP_DATA_DIR.set(dir);
}

#[cfg(target_os = "android")]
fn android_app_data_dir() -> Option<PathBuf> {
    APP_DATA_DIR.get().cloned()
}

/// Per-Host-user data dir (spec 05.2).
pub fn host_data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("MYGITUI_HOST_DATA") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    #[cfg(target_os = "android")]
    if let Some(dir) = android_app_data_dir() {
        return dir.join("mygitui-host");
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Library/Application Support/mygitui-host");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("mygitui-host");
        }
    }
    // Linux (and fallback): $XDG_DATA_HOME or ~/.local/share
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("mygitui-host");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/share/mygitui-host")
}

/// Short stable tag (FNV-1a over the canonical data dir) suffixing the
/// run-dir socket/lock names. Two daemons with different data dirs on
/// one machine (portable/QA profile vs the autostart unit) previously
/// shared `$XDG_RUNTIME_DIR/mygitui/host.sock`: the second bind unlinked
/// the first's socket and stole the endpoint, so clients talked to the
/// wrong Host identity (fingerprint-mismatch failures). Tagging keeps
/// each data dir's endpoint isolated (QA-ALIGN-1). Deterministic across
/// processes for the same resolved data dir (client, daemon, and the
/// SSH-spawned broker all derive it identically).
pub(crate) fn host_run_tag() -> String {
    let dir = host_data_dir();
    let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canon.to_string_lossy().bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", ((hash ^ (hash >> 32)) & 0xffff_ffff) as u32)
}

/// Machine-local run dir (socket / lockfile), spec 05.2.
pub fn host_run_dir() -> PathBuf {
    #[cfg(unix)]
    {
        if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
            if !rt.is_empty() {
                let d = PathBuf::from(rt).join("mygitui");
                return d;
            }
        }
    }
    host_data_dir().join("run")
}

/// Assisted-install binary destination (spec 05.2).
pub fn install_binary_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Library/Application Support/mygitui/bin/mygitui");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("mygitui/mygitui.exe");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/bin/mygitui")
}

/// Client-side data dir (paired hosts, client identity). The desktop app
/// passes its Tauri app-data dir via `MYGITUI_CLIENT_DATA` when set.
pub fn client_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MYGITUI_CLIENT_DATA") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(target_os = "android")]
    if let Some(dir) = android_app_data_dir() {
        return dir.join("mygitui");
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Library/Application Support/mygitui");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("mygitui");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("mygitui");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/share/mygitui")
}

/// Atomic JSON store write (tmp + rename), `0600` on unix where requested.
pub fn write_json_atomic(
    path: &std::path::Path,
    value: &serde_json::Value,
    private: bool,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(not(unix))]
    let _ = private;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename to {}: {e}", path.display()))?;
    Ok(())
}

pub fn read_json(path: &std::path::Path) -> Result<serde_json::Value, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_atomic_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mygitui-host-store-{}", std::process::id()));
        let p = dir.join("sub/store.json");
        write_json_atomic(&p, &serde_json::json!({"a": 1}), true).unwrap();
        assert_eq!(read_json(&p).unwrap()["a"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
