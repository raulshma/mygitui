//! Device IPC commands: profile CRUD, connect/test, host-key + credential
//! prompt answers, remote filesystem browsing, repo scanning, and
//! `remote_repo_open` (the remote twin of `repo_open`).
//!
//! Secrets never appear in command parameters that get logged: the FE sends
//! them once over IPC, they go straight into the OS keyring, and are never
//! stored in the profile file or included in error strings.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{Manager, State};
use ts_rs::TS;

use super::hostkeys::HostKeyStore;
use super::profiles::{
    self, delete_secrets, sanitize_profile, AuthKind, DeviceAuth, DeviceProfile, DeviceStore,
};
use super::prompts;
use super::transport::{test_connect, DeviceRegistry, DeviceStatus};
use crate::repo::RepoManager;

/// `<app-data>/remote/…` stores rooted at the app data dir.
pub fn device_store(app: &tauri::AppHandle) -> DeviceStore {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    DeviceStore::under_dir(&dir)
}

pub fn host_key_store(app: &tauri::AppHandle) -> Arc<HostKeyStore> {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    Arc::new(HostKeyStore::under_dir(&dir))
}

/// One device as the FE sees it: the profile plus live connection status.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct DeviceInfo {
    pub profile: DeviceProfile,
    pub status: DeviceStatus,
}

/// One repository candidate found by `device_scan_repos`.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct DeviceRepoCandidate {
    /// Absolute POSIX path on the device.
    pub path: String,
    /// Directory name.
    pub name: String,
}

/// One git remote of a repository on a device (`device_repo_remotes`).
/// The Client normalizes these into a repository identity for grouping
/// (ADR 0009 Phase 2) — the raw URLs travel, never a computed key, so
/// normalization stays single-sourced in the Client mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct DeviceRemote {
    /// Remote name (`origin`, `upstream`, …).
    pub name: String,
    /// Remote URL as configured on the device.
    pub url: String,
}

fn device_info(registry: &DeviceRegistry, profile: DeviceProfile) -> DeviceInfo {
    DeviceInfo {
        status: registry.status(&profile.id),
        profile,
    }
}

// ---------- profile CRUD ----------

#[tauri::command(rename_all = "snake_case")]
pub fn device_list(
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<Vec<DeviceInfo>, String> {
    Ok(device_store(&app)
        .list()
        .into_iter()
        .map(|p| device_info(&registry, p))
        .collect())
}

/// Parameters for creating/updating a device. Secrets are optional and
/// write-once into the keyring (`None` = leave whatever is stored).
#[derive(Debug, Clone, Deserialize, TS)]
#[ts(export)]
pub struct DeviceInput {
    pub id: Option<String>,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub kind: AuthKind,
    pub key_path: Option<String>,
    pub has_passphrase: bool,
    /// Store/replace the password in the keyring (Password auth).
    pub password: Option<String>,
    /// Store/replace the key passphrase in the keyring.
    pub passphrase: Option<String>,
    pub poll_secs: Option<u32>,
    /// Connect this device automatically on app launch (None = off).
    pub auto_connect: Option<bool>,
    /// Custom color (`#rrggbb`) for this device's remote icon in the tab
    /// header row (None = follow the theme; invalid values are dropped by
    /// `sanitize_profile`).
    pub color: Option<String>,
}

fn profile_from_input(input: &DeviceInput, id: String) -> DeviceProfile {
    sanitize_profile(DeviceProfile {
        id,
        name: input.name.clone(),
        host: input.host.clone(),
        port: if input.port == 0 { 22 } else { input.port },
        username: input.username.clone(),
        auth: DeviceAuth {
            kind: input.kind,
            key_path: input.key_path.clone(),
            has_passphrase: input.has_passphrase,
        },
        poll_secs: input.poll_secs.unwrap_or(profiles::DEFAULT_POLL_SECS),
        auto_connect: input.auto_connect.unwrap_or(false),
        color: input.color.clone(),
    })
}

fn store_secrets(id: &str, input: &DeviceInput) -> Result<(), String> {
    if let Some(password) = &input.password {
        if input.kind == AuthKind::Password && !password.is_empty() {
            profiles::set_secret(id, "password", password)?;
        }
    }
    if let Some(passphrase) = &input.passphrase {
        if input.kind == AuthKind::KeyFile && input.has_passphrase && !passphrase.is_empty() {
            profiles::set_secret(id, "passphrase", passphrase)?;
        }
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn device_add(
    input: DeviceInput,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<DeviceInfo, String> {
    let id = profiles::new_device_id();
    let profile = profile_from_input(&input, id.clone());
    let store = device_store(&app);
    let profile_for_save = profile.clone();
    tauri::async_runtime::spawn_blocking(move || {
        store_secrets(&id, &input)?;
        store.upsert(profile_for_save)
    })
    .await
    .map_err(|e| format!("device add task failed: {e}"))??;
    Ok(device_info(&registry, profile))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn device_update(
    input: DeviceInput,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<DeviceInfo, String> {
    let id = input
        .id
        .clone()
        .ok_or_else(|| "device id is required for updates".to_string())?;
    let store = device_store(&app);
    let profile = profile_from_input(&input, id.clone());
    let profile_for_save = profile.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if store.get(&id).is_none() {
            return Err(format!("unknown device: {id}"));
        }
        store_secrets(&id, &input)?;
        store.upsert(profile_for_save)
    })
    .await
    .map_err(|e| format!("device update task failed: {e}"))??;
    Ok(device_info(&registry, profile))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn device_remove(
    device_id: String,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<(), String> {
    // Drop the live session first (it keys on the device id); its prompts
    // go with it instead of sitting out their deadline.
    if let Some(session) = registry.remove(&device_id) {
        super::prompts::cancel_for_device(&device_id);
        session.disconnect().await;
    }
    let store = device_store(&app);
    tauri::async_runtime::spawn_blocking(move || {
        store.remove(&device_id)?;
        delete_secrets(&device_id)
    })
    .await
    .map_err(|e| format!("device remove task failed: {e}"))??;
    Ok(())
}

// ---------- connection lifecycle ----------

#[tauri::command(rename_all = "snake_case")]
pub async fn device_connect(
    device_id: String,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<DeviceStatus, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    Ok(session.status())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn device_disconnect(
    device_id: String,
    registry: State<'_, DeviceRegistry>,
) -> Result<(), String> {
    // A connect handshake waiting on a prompt for this device must wake
    // now, not at its 120 s deadline (registry #4).
    super::prompts::cancel_for_device(&device_id);
    if let Some(session) = registry.peek(&device_id) {
        session.disconnect().await;
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn device_status(device_id: String, registry: State<'_, DeviceRegistry>) -> DeviceStatus {
    registry.status(&device_id)
}

/// Probe-only connect (Test connection button). Nothing is persisted.
#[tauri::command(rename_all = "snake_case")]
pub async fn device_test(input: DeviceInput, app: tauri::AppHandle) -> Result<String, String> {
    let is_ephemeral = input.id.is_none();
    let id = input.id.clone().unwrap_or_else(profiles::new_device_id);
    let profile = profile_from_input(&input, id);
    // Secrets for an unsaved device: use what the FE just typed (same
    // store rules as add/update; probe failures ignore write errors).
    let secret_id = profile.id.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || store_secrets(&secret_id, &input)).await;
    let result = test_connect(&profile, &host_key_store(&app)).await;
    if is_ephemeral {
        // Probe-only device: the throwaway id's secrets must not linger in
        // the keyring — the real add stores them under its own id.
        let cleanup_id = profile.id.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || profiles::delete_secrets(&cleanup_id))
            .await;
    }
    result
}

// ---------- polling ----------

/// Pause/resume remote repo change polling. The FE flips this with the
/// window's `visibilitychange` (spec: polling is "paused when tab hidden").
#[tauri::command(rename_all = "snake_case")]
pub fn remote_poll_set_paused(paused: bool) -> Result<(), String> {
    super::polling::set_paused(paused);
    Ok(())
}

// ---------- prompt answers ----------

/// FE answer for a `hostkey-request` event.
#[tauri::command(rename_all = "snake_case")]
pub fn device_hostkey_respond(request_id: String, accept: bool) -> Result<(), String> {
    if prompts::respond_host_key(&request_id, accept) {
        Ok(())
    } else {
        Err(format!("no pending host key request: {request_id}"))
    }
}

/// FE answer for a `device-auth-request` event.
#[tauri::command(rename_all = "snake_case")]
pub fn device_auth_respond(
    request_id: String,
    password: Option<String>,
    store: bool,
) -> Result<(), String> {
    let answer = password.map(|password| prompts::SecretAnswer { password, store });
    if prompts::respond_secret(&request_id, answer) {
        Ok(())
    } else {
        Err(format!("no pending credential request: {request_id}"))
    }
}

/// Drop the pinned host key for a device (device settings).
#[tauri::command(rename_all = "snake_case")]
pub fn device_forget_host_key(device_id: String, app: tauri::AppHandle) -> Result<bool, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    host_key_store(&app).forget(&profile.host_port())
}

/// The pinned host key for a device (device detail view), if any.
#[tauri::command(rename_all = "snake_case")]
pub fn device_host_key(
    device_id: String,
    app: tauri::AppHandle,
) -> Result<Option<super::hostkeys::KnownHostKey>, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    Ok(host_key_store(&app).known(&profile.host_port()))
}

// ---------- remote filesystem ----------

/// List a directory anywhere on the device (absolute POSIX path, "" or "~"
/// for the home directory).
#[tauri::command(rename_all = "snake_case")]
pub async fn device_browse_dir(
    device_id: String,
    path: String,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<crate::workspace::DirListing, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    let dir = resolve_browse_path(&session, &path).await?;
    // The workspace surface is synchronous and bridges into the async world
    // with `block_on`, so it must run on a blocking thread: calling it here
    // (inside a tokio task) panics with "Cannot start a runtime from within
    // a runtime" and takes the app down (panic = "abort" in release).
    let mut listing = {
        let workspace = crate::remote::workspace::RemoteWorkspace::new(session, dir.clone());
        tauri::async_runtime::spawn_blocking(move || {
            workspace.list_dir_with_gitlinks("", false, false)
        })
        .await
        .map_err(|e| format!("device browse failed: {e}"))??
    };
    // Paths in a device browse are ABSOLUTE (unlike repo browsing).
    for entry in listing.entries.iter_mut() {
        entry.path = if dir == "/" {
            format!("/{}", entry.name)
        } else {
            format!("{}/{}", dir, entry.name)
        };
    }
    listing.path = dir;
    Ok(listing)
}

/// Resolve the device's home directory (cached per [`DeviceSession`]).
async fn remote_home(session: &super::transport::DeviceSession) -> Result<String, String> {
    session.home_dir().await
}

async fn resolve_browse_path(
    session: &super::transport::DeviceSession,
    path: &str,
) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "~" || trimmed == "/" {
        // Resolve the device home directory once per call (cheap).
        let home = remote_home(session).await?;
        return Ok(if home.is_empty() {
            "/".to_string()
        } else {
            home
        });
    }
    // `~`-expansion passthrough.
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = remote_home(session).await?;
        return Ok(format!("{}/{}", home.trim_end_matches('/'), rest));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// Find git repositories under `path` (default: home), depth-limited,
/// skipping dependency/build dirs. Returns up to 200 candidates.
#[tauri::command(rename_all = "snake_case")]
pub async fn device_scan_repos(
    device_id: String,
    root: Option<String>,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<Vec<DeviceRepoCandidate>, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    let base = match root.as_deref() {
        Some(r) if !r.trim().is_empty() => r.trim().to_string(),
        _ => {
            let home = remote_home(&session).await?;
            if home.is_empty() {
                "/".to_string()
            } else {
                home
            }
        }
    };
    let cmd = format!(
        "find {} -xdev -maxdepth 4 \
         \\( -name node_modules -o -name target -o -name dist -o -name build -o -name .cache \\) -prune \
         -o -type d -name .git -print -prune 2>/dev/null | head -200",
        super::quoting::shell_quote(&base)
    );
    let out = session
        .exec(&cmd, super::transport::LONG_EXEC_TIMEOUT)
        .await?;
    let out = out.checked("scan")?;
    Ok(parse_scan_repo_candidates(&out.stdout_str()))
}

/// Strip trailing `/.git` from `find ... -name .git -print -prune` output
/// in Rust instead of forking `dirname` per match on the device.
fn parse_scan_repo_candidates(raw: &str) -> Vec<DeviceRepoCandidate> {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                return None;
            }
            let repo_path = if trimmed == "/.git" {
                "/"
            } else if let Some(parent) = trimmed.strip_suffix("/.git") {
                if parent.is_empty() {
                    "/"
                } else {
                    parent
                }
            } else {
                trimmed
            };
            let name = repo_path
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or(repo_path)
                .to_string();
            Some(DeviceRepoCandidate {
                path: repo_path.to_string(),
                name,
            })
        })
        .collect()
}

// ---------- device_repo_remotes tests ----------

#[cfg(test)]
mod remotes_tests {
    use super::*;

    #[test]
    fn parse_device_remotes_reads_z_entries() {
        let raw = "core.bare\nfalse\0remote.origin.url\ngit@github.com:acme/jellyplay.git\0remote.upstream.url\nhttps://github.com/acme/jellyplay.git\0remote.origin.fetch\n+refs/heads/*:refs/remotes/origin/*\0";
        let got = parse_device_remotes(raw);
        assert_eq!(
            got,
            vec![
                DeviceRemote {
                    name: "origin".into(),
                    url: "git@github.com:acme/jellyplay.git".into(),
                },
                DeviceRemote {
                    name: "upstream".into(),
                    url: "https://github.com/acme/jellyplay.git".into(),
                },
            ]
        );
    }

    #[test]
    fn parse_device_remotes_keeps_dotted_names_and_last_value() {
        let raw = "remote.my.fork.url\nhttps://example.com/a=b.git\0remote.my.fork.url\nhttps://example.com/second.git\0";
        let got = parse_device_remotes(raw);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "my.fork");
        assert_eq!(got[0].url, "https://example.com/second.git");
    }

    #[test]
    fn parse_device_remotes_tolerates_plain_lines_and_junk() {
        let got =
            parse_device_remotes("remote.origin.url=https://h/o/r.git\nnoise\nremote.empty.url=\n");
        assert_eq!(
            got,
            vec![DeviceRemote {
                name: "origin".into(),
                url: "https://h/o/r.git".into(),
            }]
        );
        assert!(parse_device_remotes("").is_empty());
    }

    #[test]
    fn device_remotes_command_quotes_the_root() {
        let cmd = device_remotes_command("/home/u/my 'repo'");
        assert!(cmd.contains("config --list -z"), "{cmd}");
        assert!(cmd.contains("/home/u/my"), "{cmd}");
    }
}

/// The single exec behind [`device_repo_remotes`]: every config entry
/// (`remote.<name>.url` included) in `git config --list -z` form —
/// NUL-terminated `key\nvalue` pairs, so URLs containing spaces or `=`
/// survive untouched. Same quoting discipline as the forge probe.
fn device_remotes_command(root: &str) -> String {
    format!(
        "git --no-optional-locks -C {} config --list -z 2>/dev/null",
        super::quoting::shell_quote(root)
    )
}

/// Parses `device_remotes_command` output into the `remote.*.url`
/// entries. Accepts the `-z` shape (`key\nvalue\0…`) and, defensively,
/// plain `key=value` lines. Remote names may contain dots — only the
/// `remote.` prefix and `.url` suffix are stripped. Duplicate names
/// keep the last value (git config semantics for single-valued keys).
fn parse_device_remotes(raw: &str) -> Vec<DeviceRemote> {
    let mut out: Vec<DeviceRemote> = Vec::new();
    let mut push = |key: &str, value: &str| {
        let Some(name) = key
            .strip_prefix("remote.")
            .and_then(|rest| rest.strip_suffix(".url"))
        else {
            return;
        };
        let (name, url) = (name.trim(), value.trim());
        if name.is_empty() || url.is_empty() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|r| r.name == name) {
            existing.url = url.to_string();
        } else {
            out.push(DeviceRemote {
                name: name.to_string(),
                url: url.to_string(),
            });
        }
    };
    if raw.contains('\0') {
        for chunk in raw.split('\0') {
            if let Some((key, value)) = chunk.split_once('\n').or_else(|| chunk.split_once('=')) {
                push(key, value);
            }
        }
    } else {
        for line in raw.lines() {
            if let Some((key, value)) = line.split_once('=') {
                push(key, value);
            }
        }
    }
    out
}

/// Reads one device repository's git remotes over its SSH session
/// (ADR 0009 Phase 2: the Client derives the repository identity
/// locally so Device Checkouts group with Host/local copies). A
/// non-repository path yields an empty list, not an error — identity
/// is best-effort grouping input, never a user-facing failure.
#[tauri::command(rename_all = "snake_case")]
pub async fn device_repo_remotes(
    device_id: String,
    path: String,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<Vec<DeviceRemote>, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    let out = session
        .exec(
            &device_remotes_command(&path),
            super::transport::LONG_EXEC_TIMEOUT,
        )
        .await?;
    if out.exit_code != 0 {
        return Ok(Vec::new());
    }
    Ok(parse_device_remotes(&out.stdout_str()))
}

// ---------- repo open ----------

/// Open a repository that lives on a device (the remote twin of
/// `repo_open`).
#[tauri::command(rename_all = "snake_case")]
pub async fn remote_repo_open(
    device_id: String,
    path: String,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<crate::engine::types::RepoInfo, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    // `open_remote` runs the synchronous engine (block_on bridges inside
    // `discover`), so it must hop to a blocking thread: calling it here
    // (inside a tokio task) panics, which kills the app in release builds
    // and silently drops the IPC reply otherwise (the FE "Add" no-op).
    tauri::async_runtime::spawn_blocking(move || {
        let repos = app.state::<RepoManager>();
        repos.open_remote(
            &app,
            &profile.id,
            &profile.name,
            profile.poll_secs,
            session,
            &path,
        )
    })
    .await
    .map_err(|e| format!("remote repo open failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_scan_repo_candidates_strips_dot_git() {
        let raw = "\
/home/user/proj/.git
/home/user/nested/app/.git/
/.git
/home/user/bare-fallback

";
        let got = parse_scan_repo_candidates(raw);
        let pairs: Vec<(&str, &str)> = got
            .iter()
            .map(|c| (c.path.as_str(), c.name.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("/home/user/proj", "proj"),
                ("/home/user/nested/app", "app"),
                ("/", "/"),
                ("/home/user/bare-fallback", "bare-fallback"),
            ]
        );
    }
}
