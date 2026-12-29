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
use super::transport::{
    powershell_encoded_command, test_connect, windows_native_path, windows_sftp_path,
    DeviceRegistry, DeviceSession, DeviceStatus,
};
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
        entry.path = if dir.ends_with('/') {
            format!("{dir}{}", entry.name)
        } else {
            format!("{}/{}", dir, entry.name)
        };
    }
    listing.path = dir;
    Ok(listing)
}

async fn resolve_browse_path(
    session: &super::transport::DeviceSession,
    path: &str,
) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return session.home_dir().await;
    }
    if trimmed == "/" {
        return Ok("/".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = session.home_dir().await?;
        return Ok(format!("{}/{}", home.trim_end_matches('/'), rest));
    }
    Ok(windows_sftp_path(trimmed).unwrap_or_else(|| trimmed.trim_end_matches('/').to_string()))
}

/// Find git repositories under `path` (default: home), depth-limited,
/// skipping dependency/build dirs. Returns up to 200 candidates.
#[tauri::command(rename_all = "snake_case")]
pub async fn device_scan_repos(
    device_id: String,
    root: Option<String>,
    shallow: Option<bool>,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<Vec<DeviceRepoCandidate>, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    scan_repos_at_depth(&session, root.as_deref(), shallow.unwrap_or(false)).await
}

pub async fn scan_repos(
    session: &super::transport::DeviceSession,
    root: Option<&str>,
) -> Result<Vec<DeviceRepoCandidate>, String> {
    scan_repos_at_depth(session, root, false).await
}

// Browse only needs the current directory and its immediate children.
// Include .git files as well as directories for linked worktrees.
async fn scan_repos_at_depth(
    session: &super::transport::DeviceSession,
    root: Option<&str>,
    shallow: bool,
) -> Result<Vec<DeviceRepoCandidate>, String> {
    let base = resolve_browse_path(session, root.unwrap_or_default()).await?;
    if windows_sftp_path(&base).is_some() {
        return tokio::time::timeout(
            super::transport::LONG_EXEC_TIMEOUT,
            scan_windows_repos(session, base, shallow),
        )
        .await
        .map_err(|_| "device repository scan timed out".to_string())?;
    }
    let cmd = if shallow {
        // Probe just the markers in one round trip. Reading every child
        // directory's contents can be expensive (e.g. node_modules).
        format!(
            r#"for d in {0}/* {0}/.[!.]* {0}/..?*; do if [ -e "$d/.git" ]; then printf '%s\n' "$d/.git"; fi; done"#,
            super::quoting::shell_quote(base.trim_end_matches('/'))
        )
    } else {
        format!(
            "find {} -xdev -maxdepth 4 \
         \\( -name node_modules -o -name target -o -name dist -o -name build -o -name .cache \\) -prune \
         -o -name .git -print -prune 2>/dev/null | head -200",
            super::quoting::shell_quote(&base)
        )
    };
    let out = session
        .exec(&cmd, super::transport::LONG_EXEC_TIMEOUT)
        .await?;
    let out = out.checked("scan")?;
    Ok(parse_scan_repo_candidates(&out.stdout_str()))
}

/// Windows OpenSSH may run cmd.exe or PowerShell. Walk the same SFTP
/// namespace as the browser without relying on a shell or Unix utilities.
async fn scan_windows_repos(
    session: &super::transport::DeviceSession,
    base: String,
    shallow: bool,
) -> Result<Vec<DeviceRepoCandidate>, String> {
    use russh_sftp::client::error::Error;

    let sftp = session.sftp().await?;
    let max_depth = if shallow { 1 } else { 3 };
    let mut pending = vec![(base, 0)];
    let mut repos = Vec::new();
    while let Some((dir, depth)) = pending.pop() {
        let entries = match sftp.read_dir(&dir).await {
            Ok(entries) => entries,
            // A per-directory status refusal (permission, missing, or
            // BAD_MESSAGE — Windows OpenSSH returns it for some real
            // directories under junctioned profile folders) skips just
            // that directory, mirroring `find ... 2>/dev/null`. Only
            // transport-level errors mean the session itself is dead.
            Err(Error::Status(_)) if depth > 0 => continue,
            Err(err) => {
                if !matches!(err, Error::Status(_)) {
                    session.sftp_invalidate();
                }
                return Err(format!("scan {dir}: {err}"));
            }
        };
        let parent = dir.trim_end_matches('/');
        for entry in entries {
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(".git") {
                repos.push(DeviceRepoCandidate {
                    name: parent.rsplit('/').next().unwrap_or(parent).to_string(),
                    path: dir.clone(),
                });
                if !shallow && repos.len() == 200 {
                    return Ok(repos);
                }
            } else if depth < max_depth
                && entry.file_type().is_dir()
                && (shallow
                    || !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "node_modules" | "target" | "dist" | "build" | ".cache"
                    ))
            {
                pending.push((format!("{parent}/{name}"), depth + 1));
            }
        }
    }
    Ok(repos)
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
    fn parse_device_perf_linux_shape() {
        // stat delta: total 1000→3000 (2000), idle 800→2300 (+1500 idle,
        // +300 iowait) → busy delta 200 → 10%.
        let out = "\
os=Linux\ncpus=8\nload1=1.25\nmem_total_kb=16384000\nmem_avail_kb=8192000\n\
stat_a=cpu 100 0 100 800 0 0 0 0 0 0\nstat_b=cpu 200 0 200 2300 300 0 0 0 0 0\n\
disk_total_kb=102400000\ndisk_avail_kb=51200000\ndisk_mount=/home\n";
        let value = super::parse_device_perf_output(out).unwrap();
        assert_eq!(value.os, "linux");
        assert_eq!(value.cpu_count, 8);
        assert_eq!(value.load_average_one, Some(1.25));
        assert_eq!(value.memory_total_bytes, 16384000u64 * 1024);
        assert_eq!(value.memory_used_bytes, (16384000u64 - 8192000) * 1024);
        let cpu = value.cpu_percent.unwrap();
        assert!((cpu - 10.0).abs() < 0.001, "cpu {cpu}");
        assert_eq!(value.storage.as_ref().unwrap().mount, "/home");
        assert_eq!(value.storage.unwrap().free_bytes, 51200000u64 * 1024);
        assert_eq!(
            value.pressure.cpu,
            crate::host::resources::PressureLevel::None
        );
    }

    #[test]
    fn parse_device_perf_pressure_and_macos_top() {
        let out = "\
os=Darwin\ncpus=10\nmem_total_bytes=17179869184\nmem_free_bytes=858993459\n\
top_cpu=CPU usage: 40.0% user, 30.0% sys, 30.0% idle\n\
disk_total_kb=1000\ndisk_avail_kb=10\ndisk_mount=/\n";
        let value = super::parse_device_perf_output(out).unwrap();
        use crate::host::resources::PressureLevel;
        assert_eq!(value.os, "macos");
        assert!((value.cpu_percent.unwrap() - 70.0).abs() < 0.001);
        // memory used = total − free ≈ 95% → severe; disk ≈ 99% used → severe.
        assert_eq!(value.pressure.memory, PressureLevel::Severe);
        assert_eq!(value.pressure.disk, PressureLevel::Severe);
        assert!(super::parse_device_perf_output("junk only").is_err());
    }

    #[test]
    fn device_perf_command_quotes_target_path() {
        let cmd = super::device_perf_command(Some("/home/u/my repo; rm -rf ~"));
        assert!(cmd.contains("'/home/u/my repo; rm -rf ~'"), "quoted: {cmd}");
        assert!(super::device_perf_command(None).contains("df -P '/'"));
    }

    #[test]
    fn windows_device_perf_command_is_encoded_and_uses_drive_root() {
        let cmd = super::windows_device_perf_command(Some("/G:/Code/My Repo"));
        let script = super::super::transport::decode_powershell_encoded_command(
            &cmd,
            "powershell -NoProfile -EncodedCommand ",
        );
        assert!(script.contains("$drive = 'G:\\'"), "{script}");
        assert!(script.contains("Win32_OperatingSystem"), "{script}");
        assert!(script.contains("Win32_Processor"), "{script}");
        assert!(script.contains("DriveInfo"), "{script}");
        assert!(script.contains("exit 1"), "{script}");

        let fallback = super::windows_device_perf_command(None);
        let fb_script = super::super::transport::decode_powershell_encoded_command(
            &fallback,
            "powershell -NoProfile -EncodedCommand ",
        );
        assert!(fb_script.contains("$env:SystemDrive"), "{fb_script}");
    }

    #[test]
    fn parse_device_perf_windows_shape() {
        let out = "\u{feff}os=Windows\r\n\
cpus=16\r\n\
cpu_pct=98.5\r\n\
mem_total_kb=33554432\r\n\
mem_avail_kb=16777216\r\n\
disk_total_kb=524288000\r\n\
disk_avail_kb=262144000\r\n\
disk_mount=G:\r\n";
        let value = super::parse_device_perf_output(out).unwrap();
        assert_eq!(value.os, "windows");
        assert_eq!(value.cpu_count, 16);
        assert_eq!(value.load_average_one, None);
        assert!((value.cpu_percent.unwrap() - 98.5).abs() < 0.001);
        assert_eq!(value.memory_total_bytes, 33554432u64 * 1024);
        assert_eq!(value.memory_used_bytes, 16777216u64 * 1024);
        assert_eq!(value.storage.as_ref().unwrap().mount, "G:");
        assert_eq!(value.storage.unwrap().free_bytes, 262144000u64 * 1024);
        // Windows has no CPU stall signal, so pressure stays None even at 98.5%.
        assert_eq!(
            value.pressure.cpu,
            crate::host::resources::PressureLevel::None
        );

        // Partial Windows failure (no CPU or memory) must not render as live zeroes.
        assert!(super::parse_device_perf_output("os=Windows\ncpus=16\n").is_err());
    }

    /// Manual verification of the probe script against the local shell:
    /// `cargo test device_perf_probe_runs_in_local_shell -- --ignored --nocapture`
    #[test]
    #[ignore = "runs the probe script in the local shell"]
    fn device_perf_probe_runs_in_local_shell() {
        let cmd = super::device_perf_command(None);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        eprintln!("probe output:\n{text}");
        let value = super::parse_device_perf_output(&text).unwrap();
        assert!(value.memory_total_bytes > 0);
        assert!(value.cpu_percent.is_some());
    }

    #[test]
    fn device_remotes_command_quotes_the_root() {
        let cmd = device_remotes_command("/home/u/my 'repo'");
        assert!(cmd.contains("config --list -z"), "{cmd}");
        assert!(cmd.contains("/home/u/my"), "{cmd}");
    }

    #[test]
    fn device_remotes_command_uses_windows_form_for_drive_paths() {
        let cmd = device_remotes_command("/G:/Code/Sim DeAcua");
        assert_eq!(
            cmd,
            "git --no-optional-locks -C \"G:/Code/Sim DeAcua\" config --list -z"
        );
    }
}

/// The single exec behind [`device_repo_remotes`]: every config entry
/// (`remote.<name>.url` included) in `git config --list -z` form —
/// NUL-terminated `key\nvalue` pairs, so URLs containing spaces or `=`
/// survive untouched. Same quoting discipline as the forge probe.
fn device_remotes_command(root: &str) -> String {
    if windows_sftp_path(root).is_some() {
        // cmd.exe/PowerShell-safe form: native drive path in double
        // quotes, no POSIX redirect (callers already treat a non-zero
        // exit as "no remotes").
        return format!(
            "git --no-optional-locks -C {} config --list -z",
            super::quoting::quote_path_for_exec(root)
        );
    }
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

// ---------- device perf probe (legacy SSH Devices) ----------

/// One-shot live-resource sample of a legacy SSH Device, in the exact
/// `host.resources` reply shape the footer chip renders for paired Hosts
/// (ADR 0010) — so a Device tab shows real CPU/RAM/disk instead of a
/// permanent "perf unavailable". Legacy Devices have no daemon to sample
/// from, so this runs one bounded probe over the device's existing SSH
/// session (`/proc` on Linux, `sysctl`/`vm_stat`/`top` on macOS, `df` for
/// the checkout volume, or an encoded PowerShell CIM/`DriveInfo` probe on
/// Windows). Pressure is graded crudely from raw ratios on POSIX (no PSI
/// on this lane); on Windows, CPU pressure stays `None` to match the
/// daemon sampler (`host/resources.rs`).
#[tauri::command(rename_all = "snake_case")]
pub async fn device_perf_sample(
    device_id: String,
    path: Option<String>,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<crate::host::resources::HostResources, String> {
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    let is_windows = match path.as_deref().filter(|p| !p.is_empty()) {
        Some(p) if windows_sftp_path(p).is_some() => true,
        // POSIX absolute path: skip extra SFTP/exec probes on Linux/macOS devices.
        Some(p) if p.starts_with('/') => false,
        _ => session.is_windows().await,
    };
    let cmd = if is_windows {
        windows_device_perf_command(path.as_deref())
    } else {
        device_perf_command(path.as_deref())
    };
    let out = session
        .exec(&cmd, std::time::Duration::from_secs(30))
        .await?;
    if out.exit_code != 0 {
        let detail = out.stderr_str().trim().to_string();
        return Err(format!(
            "device perf probe failed (exit {}): {}",
            out.exit_code,
            if detail.is_empty() {
                "no output".to_string()
            } else {
                detail
            }
        ));
    }
    parse_device_perf_output(&out.stdout_str())
}

/// The probe script (fixed literals + one quoted path). Prints
/// `key=value` lines parsed by [`parse_device_perf_output`].
fn device_perf_command(path: Option<&str>) -> String {
    let target = super::quoting::shell_quote(path.filter(|p| !p.is_empty()).unwrap_or("/"));
    format!(
        "os=$(uname -s 2>/dev/null); echo \"os=$os\"; \
         echo \"cpus=$(getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 0)\"; \
         if [ -r /proc/loadavg ]; then echo \"load1=$(awk '{{print $1}}' /proc/loadavg 2>/dev/null)\"; \
         elif [ \"$os\" = \"Darwin\" ]; then echo \"load1=$(sysctl -n vm.loadavg 2>/dev/null | awk '{{print $2}}')\"; fi; \
         if [ -r /proc/meminfo ]; then awk '/^MemTotal:/{{t=$2}}/^MemAvailable:/{{a=$2}}END{{print \"mem_total_kb=\"t; print \"mem_avail_kb=\"a}}' /proc/meminfo; fi; \
         if [ \"$os\" = \"Darwin\" ]; then echo \"mem_total_bytes=$(sysctl -n hw.memsize 2>/dev/null)\"; \
         vm_stat | awk '/^Mach Virtual Memory Statistics/{{p=4096}}/page size of statistics/{{p=$8}}/Pages free/{{f=$3}}/Pages inactive/{{i=$3}}END{{gsub(/\\./,\"\",f);gsub(/\\./,\"\",i);print \"mem_free_bytes=\"(f+i)*p}}'; \
         echo \"top_cpu=$(top -l 2 -s 1 -n 0 2>/dev/null | grep 'CPU usage:' | tail -1)\"; fi; \
         if [ -r /proc/stat ]; then echo \"stat_a=$(head -1 /proc/stat)\"; sleep 1; echo \"stat_b=$(head -1 /proc/stat)\"; fi; \
         df -P {target} 2>/dev/null | tail -1 | awk '{{print \"disk_total_kb=\"$2; print \"disk_avail_kb=\"$4; print \"disk_mount=\"$6}}'"
    )
}

/// Shell-neutral PowerShell probe for Windows SSH devices. Prints the
/// same `key=value` shape parsed by [`parse_device_perf_output`]. Uses
/// `Win32_Processor.LoadPercentage` (locale-independent, unlike
/// `Get-Counter`) and `DriveInfo` for the checkout's drive root.
fn windows_device_perf_command(path: Option<&str>) -> String {
    let drive_expr = match path.and_then(windows_native_path) {
        Some(native) => {
            let letter = native.as_bytes()[0].to_ascii_uppercase() as char;
            format!("'{letter}:\\'")
        }
        _ => "($env:SystemDrive + '\\')".to_string(),
    };
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         $cpu = (Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue | Measure-Object -Property LoadPercentage -Average).Average; \
         $os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue; \
         if ($null -eq $cpu -and $null -eq $os) {{ Write-Error 'Failed to query Windows CIM performance metrics'; exit 1 }}; \
         Write-Output 'os=Windows'; \
         Write-Output ('cpus=' + [Environment]::ProcessorCount); \
         if ($null -ne $cpu) {{ Write-Output ('cpu_pct=' + $cpu.ToString([System.Globalization.CultureInfo]::InvariantCulture)) }}; \
         if ($null -ne $os) {{ \
           Write-Output ('mem_total_kb=' + $os.TotalVisibleMemorySize); \
           Write-Output ('mem_avail_kb=' + $os.FreePhysicalMemory) \
         }}; \
         $drive = {drive_expr}; \
         try {{ \
           $di = New-Object System.IO.DriveInfo($drive); \
           if ($di.IsReady) {{ \
             Write-Output ('disk_total_kb=' + [math]::Floor($di.TotalSize / 1024)); \
             Write-Output ('disk_avail_kb=' + [math]::Floor($di.AvailableFreeSpace / 1024)); \
             Write-Output ('disk_mount=' + $di.Name.TrimEnd('\\')) \
           }} \
         }} catch {{}}"
    );
    powershell_encoded_command(&script, &["-NoProfile"])
}

/// Parse `/proc/stat` aggregate `cpu` fields into (busy, total) jiffies:
/// busy = total − idle − iowait.
fn proc_stat_busy_total(line: &str) -> Option<(u64, u64)> {
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Option<Vec<u64>> = fields.take(8).map(|f| f.parse::<u64>().ok()).collect();
    let values = values?;
    let total: u64 = values.iter().sum();
    let idle = values.get(3).copied().unwrap_or(0);
    let iowait = values.get(4).copied().unwrap_or(0);
    Some((total.saturating_sub(idle + iowait), total))
}

/// Pure: probe `key=value` output → the same typed `HostResources`
/// the daemon's `host.resources` op returns (single shape for both
/// lanes; pressure graded with the daemon's own pure graders, prev
/// level `None` — a one-shot probe has no hysteresis history. No PSI
/// exists on this lane, so POSIX grades CPU/memory from raw ratios;
/// Windows keeps CPU pressure `None` to match `host/resources.rs`).
fn parse_device_perf_output(output: &str) -> Result<crate::host::resources::HostResources, String> {
    use crate::host::resources::{
        grade_available_share, grade_disk, grade_higher_worse, DiskResource, HostPressure,
        HostResources, PressureLevel, StorageResource,
    };
    let mut kv: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for line in output.lines() {
        let line = line.trim_start_matches('\u{feff}').trim();
        if let Some((key, value)) = line.split_once('=') {
            kv.insert(key.trim(), value.trim());
        }
    }
    let Some(os_raw) = kv.get("os").copied().filter(|v| !v.is_empty()) else {
        return Err("device perf probe returned no output".to_owned());
    };
    let os = match os_raw {
        "Linux" => "linux".to_string(),
        "Darwin" => "macos".to_string(),
        other => other.to_ascii_lowercase(),
    };
    let num = |key: &str| kv.get(key).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let cpus = num("cpus") as u32;
    let load1 = kv
        .get("load1")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite());
    // Memory: Linux reports total/available in KiB; macOS total bytes +
    // free+inactive bytes. Normalize both to byte totals.
    let (mem_total, mem_used) = if kv.contains_key("mem_total_kb") {
        let total = num("mem_total_kb") * 1024;
        let avail = num("mem_avail_kb") * 1024;
        (total, total.saturating_sub(avail))
    } else {
        let total = num("mem_total_bytes");
        let free = num("mem_free_bytes");
        (total, total.saturating_sub(free))
    };
    // CPU %: /proc/stat delta over the probe's 1s sleep, else macOS `top`.
    let mut cpu_percent: Option<f64> = None;
    if let (Some(a), Some(b)) = (kv.get("stat_a"), kv.get("stat_b")) {
        if let (Some((busy_a, total_a)), Some((busy_b, total_b))) =
            (proc_stat_busy_total(a), proc_stat_busy_total(b))
        {
            let d_total = total_b.saturating_sub(total_a);
            let d_busy = busy_b.saturating_sub(busy_a);
            if d_total > 0 {
                cpu_percent = Some((d_busy as f64 / d_total as f64) * 100.0);
            }
        }
    }
    if cpu_percent.is_none() {
        if let Some(top) = kv.get("top_cpu") {
            // "CPU usage: 12.3% user, 8.1% sys, 79.5% idle"
            for token in top.split(',') {
                let token = token.trim();
                if let Some(rest) = token.strip_suffix("idle") {
                    if let Ok(idle) = rest.trim().trim_end_matches('%').parse::<f64>() {
                        cpu_percent = Some((100.0 - idle).clamp(0.0, 100.0));
                    }
                }
            }
        }
    }
    if cpu_percent.is_none() {
        if let Some(pct) = kv
            .get("cpu_pct")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
        {
            cpu_percent = Some(pct.clamp(0.0, 100.0));
        }
    }
    if os == "windows" && mem_total == 0 && cpu_percent.is_none() {
        return Err("Windows perf probe returned no CPU or memory metrics".to_owned());
    }
    let disk_total = num("disk_total_kb") * 1024;
    let disk_free = num("disk_avail_kb") * 1024;
    let disk_mount = kv.get("disk_mount").copied().unwrap_or("").to_string();
    let storage = if disk_total > 0 {
        Some(StorageResource {
            mount: disk_mount.clone(),
            free_bytes: disk_free,
            total_bytes: disk_total,
        })
    } else {
        None
    };
    let disks = if disk_total > 0 {
        vec![DiskResource {
            mount: disk_mount,
            label: None,
            free_bytes: disk_free,
            total_bytes: disk_total,
        }]
    } else {
        Vec::new()
    };
    let mem_avail = mem_total.saturating_sub(mem_used);
    let mem_share = if mem_total > 0 {
        mem_avail as f64 / mem_total as f64
    } else {
        1.0
    };
    let cpu_ratio = cpu_percent.map(|p| p / 100.0).unwrap_or(0.0);
    let sampled_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok(HostResources {
        sampled_at_ms,
        cpu_percent,
        cpu_count: cpus,
        memory_used_bytes: mem_used,
        memory_total_bytes: mem_total,
        load_average_one: load1,
        storage,
        disks,
        pressure: HostPressure {
            // Windows exposes no CPU stall signal (matches host/resources.rs
            // and the footer popover's platform note).
            cpu: if os == "windows" {
                PressureLevel::None
            } else {
                grade_higher_worse(cpu_ratio, 0.90, 0.97, PressureLevel::None)
            },
            memory: grade_available_share(mem_share, PressureLevel::None),
            io: PressureLevel::None,
            disk: grade_disk(disk_free, disk_total, PressureLevel::None),
            cpu_severe_since_ms: None,
            memory_severe_since_ms: None,
            io_severe_since_ms: None,
            disk_severe_since_ms: None,
        },
        os,
    })
}

// ---------- device clone-on-target (ADR 0009 follow-up) ----------

/// One ignored-env relay file for [`device_clone_checkout`] (wire:
/// `{path, contentB64}`; path is workdir-relative POSIX).
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCloneRelayFile {
    pub path: String,
    #[serde(rename = "contentB64")]
    pub content_b64: String,
}

/// Relay caps, mirroring the daemon's `host.cloneCheckout` values
/// (daemon-enforced there; enforced here as well as Client-side).
const DEVICE_CLONE_RELAY_MAX_FILES: usize = 200;
const DEVICE_CLONE_RELAY_MAX_BYTES: usize = 1024 * 1024;

/// Validates/normalizes a clone destination: an absolute POSIX path
/// (Devices are POSIX SSH machines), trailing slashes trimmed, never
/// the filesystem root itself.
fn validate_device_clone_destination(destination: &str) -> Result<String, String> {
    let trimmed = destination.trim();
    if trimmed.contains('\0') || trimmed.contains('\n') {
        return Err("clone destination contains invalid characters".to_string());
    }
    // Windows destinations arrive in every spelling — pasted `G:\Code\X`,
    // the picker's `/G:/Code/X` — and normalize to the `/G:/…` SFTP form
    // the rest of the device lane uses.
    let dest =
        windows_sftp_path(trimmed).unwrap_or_else(|| trimmed.trim_end_matches('/').to_string());
    // `G:/Code/X/` normalizes with its trailing slash; the destination
    // consumers join with `/{…}` themselves. A drive root trimmed this
    // way (`/G:`) is still caught by the drive-root check below.
    let dest = dest.trim_end_matches('/').to_string();
    if dest.is_empty() {
        return Err("clone destination must not be empty".to_string());
    }
    if !dest.starts_with('/') {
        return Err(format!(
            "clone destination must be an absolute path on the device: `{destination}`"
        ));
    }
    let dest_bytes = dest.as_bytes();
    let is_drive_root = (dest_bytes.len() == 3 && dest_bytes[2] == b':')
        || (dest_bytes.len() == 4 && dest_bytes[2] == b':' && dest_bytes[3] == b'/');
    if is_drive_root {
        return Err("clone destination must not be a drive root on the device".to_string());
    }
    Ok(dest)
}

/// What a destination probe found on the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceCloneProbe {
    Missing,
    EmptyDir,
    FullDir,
    File,
}

fn parse_device_clone_probe(stdout: &str) -> Result<DeviceCloneProbe, String> {
    Ok(match stdout.trim() {
        "EMPTY" => DeviceCloneProbe::EmptyDir,
        "FULL" => DeviceCloneProbe::FullDir,
        "FILE" => DeviceCloneProbe::File,
        "MISSING" => DeviceCloneProbe::Missing,
        _ => return Err("could not verify the destination on the device".to_string()),
    })
}

/// What to do about a `device_clone_checkout` destination (mirrors
/// the daemon's `classify_clone_destination`): clone into a missing
/// or empty path, adopt a verifiably-identical repository, refuse
/// everything else rather than merging into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceClonePlan {
    Clone,
    Adopt,
}

fn plan_device_clone(
    probe: DeviceCloneProbe,
    identity_key: Option<String>,
    repository_key: Option<&str>,
    dest: &str,
) -> Result<DeviceClonePlan, String> {
    match probe {
        DeviceCloneProbe::Missing | DeviceCloneProbe::EmptyDir => Ok(DeviceClonePlan::Clone),
        DeviceCloneProbe::File => Err(format!(
            "clone destination `{dest}` exists and is not a directory"
        )),
        DeviceCloneProbe::FullDir => match (identity_key, repository_key) {
            (Some(key), Some(expected)) if key == expected => Ok(DeviceClonePlan::Adopt),
            (Some(key), Some(expected)) => Err(format!(
                "clone destination `{dest}` is a different repository ({key}), expected {expected}"
            )),
            _ => Err(format!(
                "clone destination `{dest}` already exists and is not empty"
            )),
        },
    }
}

/// Decodes relay files under the caps (fatal to the relay as a
/// whole, never to the clone — mirrors the daemon writer): too many
/// files, invalid base64, or too many total bytes refuses everything.
fn decode_device_relay_files(
    files: &[DeviceCloneRelayFile],
) -> Result<Vec<(String, Vec<u8>)>, String> {
    if files.len() > DEVICE_CLONE_RELAY_MAX_FILES {
        return Err(format!(
            "relay refused: {} files exceeds the {DEVICE_CLONE_RELAY_MAX_FILES}-file cap",
            files.len()
        ));
    }
    let mut decoded = Vec::with_capacity(files.len());
    let mut total = 0usize;
    for f in files {
        match crate::host::identity::unb64(&f.content_b64) {
            Ok(bytes) => {
                total += bytes.len();
                decoded.push((f.path.clone(), bytes));
            }
            Err(e) => {
                return Err(format!(
                    "relay refused: `{}` is not valid base64: {e}",
                    f.path
                ));
            }
        }
    }
    if total > DEVICE_CLONE_RELAY_MAX_BYTES {
        return Err(format!(
            "relay refused: {total} total bytes exceeds the {DEVICE_CLONE_RELAY_MAX_BYTES}-byte cap"
        ));
    }
    Ok(decoded)
}

/// Relays ignored-env files into a freshly cloned/adopted Device
/// checkout over SFTP, never overwriting existing files. Returns
/// (relayed, skipped, fatal_error) mirroring the daemon writer:
/// cap/base64 violations are fatal to the relay only; per-file
/// failures (existing file, invalid path, write error) skip just
/// that file.
async fn relay_to_device(
    session: &Arc<super::transport::DeviceSession>,
    dest: &str,
    files: Option<&[DeviceCloneRelayFile]>,
) -> (Vec<String>, Vec<String>, Option<String>) {
    let Some(files) = files.filter(|f| !f.is_empty()) else {
        return (Vec::new(), Vec::new(), None);
    };
    let decoded = match decode_device_relay_files(files) {
        Ok(d) => d,
        Err(e) => {
            return (
                Vec::new(),
                files.iter().map(|f| f.path.clone()).collect(),
                Some(e),
            );
        }
    };
    // Parent directories for nested relay paths (one exec).
    let mut parents: Vec<String> = Vec::new();
    for (rel, _) in &decoded {
        if let Some((parent, _)) = rel.rsplit_once('/') {
            if !parent.is_empty() && !parents.iter().any(|p| p == parent) {
                parents.push(parent.to_string());
            }
        }
    }
    if windows_sftp_path(dest).is_some() {
        // Best-effort like the exec below: a failed parent create just
        // skips the files under it at write time.
        for parent in &parents {
            let _ = ensure_dir_sftp(session, &format!("{dest}/{parent}")).await;
        }
    } else if !parents.is_empty() {
        let cmd = parents
            .iter()
            .map(|p| {
                format!(
                    "mkdir -p {}",
                    super::quoting::shell_quote(&format!("{dest}/{p}"))
                )
            })
            .collect::<Vec<_>>()
            .join(" && ");
        let _ = session
            .exec(&cmd, super::transport::LONG_EXEC_TIMEOUT)
            .await;
    }
    // Never overwrite: pre-stat every target over SFTP.
    let sftp = match session.sftp().await {
        Ok(s) => s,
        Err(_) => {
            return (
                Vec::new(),
                decoded.iter().map(|(rel, _)| rel.clone()).collect(),
                None,
            );
        }
    };
    let mut skipped: Vec<String> = Vec::new();
    let mut to_write: Vec<(String, Vec<u8>)> = Vec::new();
    for (rel, bytes) in decoded {
        let abs = format!("{dest}/{rel}");
        if sftp.metadata(&abs).await.is_ok() {
            skipped.push(rel);
        } else {
            to_write.push((rel, bytes));
        }
    }
    let mut relayed: Vec<String> = Vec::new();
    if !to_write.is_empty() {
        let pending_paths: Vec<String> = to_write.iter().map(|(rel, _)| rel.clone()).collect();
        let workspace =
            crate::remote::workspace::RemoteWorkspace::new(session.clone(), dest.to_string());
        let written = tauri::async_runtime::spawn_blocking(move || {
            to_write
                .iter()
                .map(|(rel, bytes)| {
                    let ok = workspace.write_file(rel, bytes, None).is_ok();
                    (rel.clone(), ok)
                })
                .collect::<Vec<_>>()
        })
        .await;
        match written {
            Ok(list) => {
                for (rel, ok) in list {
                    if ok {
                        relayed.push(rel);
                    } else {
                        skipped.push(rel);
                    }
                }
            }
            Err(_) => skipped.extend(pending_paths),
        }
    }
    (relayed, skipped, None)
}

/// Clone-on-target onto a legacy Device (ADR 0009 follow-up): the
/// paired-Host `host.cloneCheckout` twin over SSH — `git clone` via
/// the exec channel into a user-confirmed absolute destination
/// (adopting a same-Repository checkout already there), then the
/// ignored-env relay over SFTP. No progress streaming or cancel in
/// this lane (the exec runs to the long timeout); relay failure is
/// non-fatal like the daemon lane.
#[tauri::command(rename_all = "snake_case")]
pub async fn device_clone_checkout(
    device_id: String,
    url: String,
    destination: String,
    repository_key: Option<String>,
    files: Option<Vec<DeviceCloneRelayFile>>,
    app: tauri::AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let profile = device_store(&app)
        .get(&device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    let session = registry
        .session_for(&profile, &host_key_store(&app))
        .await?;
    let dest = validate_device_clone_destination(&destination)?;
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("clone URL must not be empty".to_string());
    }
    // Windows devices get the shell-free SFTP probe: their default SSH
    // shell is typically cmd.exe, which cannot parse the POSIX probe
    // below (`[ -e … ]` dies with "-e was unexpected at this time").
    let is_windows_dest = windows_sftp_path(&dest).is_some();
    let quoted_dest = super::quoting::shell_quote(&dest);
    let probe = if is_windows_dest {
        probe_device_clone_sftp(&session, &dest).await?
    } else {
        let probe_cmd = format!(
            r#"if [ -e {q}/.git ]; then echo FULL; elif [ -d {q} ]; then entries=$(ls -A {q}) || exit 1; if [ -z "$entries" ]; then echo EMPTY; else echo FULL; fi; elif [ -e {q} ]; then echo FILE; else echo MISSING; fi"#,
            q = quoted_dest
        );
        let probe_out = session
            .exec(&probe_cmd, super::transport::LONG_EXEC_TIMEOUT)
            .await?
            .checked("check destination")?;
        parse_device_clone_probe(&probe_out.stdout_str())?
    };
    let identity_key = if probe == DeviceCloneProbe::FullDir {
        // git config otherwise walks up and can adopt an ordinary subfolder.
        // The Windows probe already established `.git` at the destination
        // itself, so it needs no `test -e` guard.
        let check_root = if is_windows_dest {
            device_remotes_command(&dest)
        } else {
            format!(
                "test -e {quoted_dest}/.git && {}",
                device_remotes_command(&dest)
            )
        };
        let out = session
            .exec(&check_root, super::transport::LONG_EXEC_TIMEOUT)
            .await?;
        let remotes: Vec<(String, String)> = if out.exit_code == 0 {
            parse_device_remotes(&out.stdout_str())
                .iter()
                .map(|r| (r.name.clone(), r.url.clone()))
                .collect()
        } else {
            Vec::new()
        };
        crate::host::repository_identity::identity_from_remotes(&remotes)
            .map(|identity| identity.grouping_key().to_string())
    } else {
        None
    };
    let plan = plan_device_clone(probe, identity_key, repository_key.as_deref(), &dest)?;
    let adopted = plan == DeviceClonePlan::Adopt;
    if !adopted {
        if probe == DeviceCloneProbe::Missing {
            let parent = dest
                .rsplit_once('/')
                .map(|(p, _)| if p.is_empty() { "/" } else { p })
                .unwrap_or("/");
            if is_windows_dest {
                ensure_dir_sftp(&session, parent).await?;
            } else {
                session
                    .exec(
                        &format!("mkdir -p {}", super::quoting::shell_quote(parent)),
                        super::transport::LONG_EXEC_TIMEOUT,
                    )
                    .await?
                    .checked("mkdir")?;
            }
        }
        let clone_cmd = if is_windows_dest {
            format!(
                "git -c credential.interactive=false clone -- {} {}",
                super::quoting::windows_quote(&url),
                super::quoting::quote_path_for_exec(&dest)
            )
        } else {
            format!(
                "GIT_TERMINAL_PROMPT=0 GCM_INTERACTIVE=never git -c credential.interactive=false clone -- {} {}",
                super::quoting::shell_quote(&url),
                quoted_dest
            )
        };
        let clone_out = session
            .exec(&clone_cmd, super::transport::LONG_EXEC_TIMEOUT)
            .await?;
        super::engine::checked_net(clone_out, "git clone")?;
    }
    let (relayed, skipped, relay_error) = relay_to_device(&session, &dest, files.as_deref()).await;
    Ok(json!({
        "path": dest,
        "adopted": adopted,
        "relayed": relayed,
        "relaySkipped": skipped,
        "relayError": relay_error,
    }))
}

/// Shell-free destination probe for Windows devices, over SFTP — the
/// namespace browsing already uses. Same classification as the POSIX
/// exec probe: `.git` present (dir, or file for a linked worktree) →
/// full; directory with entries → full; empty directory → empty; a
/// non-directory → file; `SSH_FX_NO_SUCH_FILE` → missing. Any other
/// status refusal fails closed ("could not verify…") rather than
/// guessing the destination is safe to clone into.
async fn probe_device_clone_sftp(
    session: &DeviceSession,
    dest: &str,
) -> Result<DeviceCloneProbe, String> {
    use russh_sftp::client::error::Error as SftpError;
    use russh_sftp::protocol::StatusCode;

    let sftp = session.sftp().await?;
    if sftp.metadata(&format!("{dest}/.git")).await.is_ok() {
        return Ok(DeviceCloneProbe::FullDir);
    }
    match sftp.metadata(dest).await {
        Ok(meta) if !meta.file_type().is_dir() => Ok(DeviceCloneProbe::File),
        Ok(_) => match sftp.read_dir(dest).await {
            Ok(entries) => Ok(if entries.count() == 0 {
                DeviceCloneProbe::EmptyDir
            } else {
                DeviceCloneProbe::FullDir
            }),
            Err(SftpError::Status(_)) => {
                Err("could not verify the destination on the device".to_string())
            }
            Err(err) => {
                session.sftp_invalidate();
                Err(format!(
                    "could not verify the destination on the device: {err}"
                ))
            }
        },
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
            Ok(DeviceCloneProbe::Missing)
        }
        Err(SftpError::Status(_)) => {
            Err("could not verify the destination on the device".to_string())
        }
        Err(err) => {
            session.sftp_invalidate();
            Err(format!(
                "could not verify the destination on the device: {err}"
            ))
        }
    }
}

/// `mkdir -p` over SFTP, one `create_dir` per missing segment. Existing
/// segments (and the drive root, which needs no creation) are kept.
async fn ensure_dir_sftp(session: &DeviceSession, dir: &str) -> Result<(), String> {
    let sftp = session.sftp().await?;
    let mut cur = String::new();
    for seg in dir.split('/').filter(|s| !s.is_empty()) {
        cur.push('/');
        cur.push_str(seg);
        if sftp.metadata(&cur).await.is_ok() {
            continue;
        }
        let bytes = cur.as_bytes();
        if bytes.len() == 3 && bytes[2] == b':' {
            continue;
        }
        match sftp.create_dir(&cur).await {
            Ok(()) => {}
            Err(err) => {
                if sftp.metadata(&cur).await.is_ok() {
                    continue;
                }
                return Err(format!("create directory {cur} on the device: {err}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod clone_tests {
    use super::*;

    fn relay_file(path: &str, content_b64: &str) -> DeviceCloneRelayFile {
        DeviceCloneRelayFile {
            path: path.to_string(),
            content_b64: content_b64.to_string(),
        }
    }

    #[test]
    fn destination_validation_requires_absolute_posix() {
        assert_eq!(
            validate_device_clone_destination("/home/u/repo/").unwrap(),
            "/home/u/repo"
        );
        assert_eq!(
            validate_device_clone_destination("  /srv/x  ").unwrap(),
            "/srv/x"
        );
        assert!(validate_device_clone_destination("").is_err());
        assert!(validate_device_clone_destination("/").is_err());
        assert!(validate_device_clone_destination("relative/path").is_err());
        assert!(validate_device_clone_destination("~/repo").is_err());
    }

    #[test]
    fn destination_validation_normalizes_windows_spellings() {
        assert_eq!(
            validate_device_clone_destination(r"G:\Code\SimDeAcua").unwrap(),
            "/G:/Code/SimDeAcua"
        );
        assert_eq!(
            validate_device_clone_destination("G:/Code/SimDeAcua/").unwrap(),
            "/G:/Code/SimDeAcua"
        );
        assert_eq!(
            validate_device_clone_destination("/G:/Code/SimDeAcua").unwrap(),
            "/G:/Code/SimDeAcua"
        );
        assert!(validate_device_clone_destination("G:/").is_err());
        assert!(validate_device_clone_destination("/G:/").is_err());
        assert!(validate_device_clone_destination("/G:").is_err());
        assert!(validate_device_clone_destination(r"G:relative").is_err());
    }

    #[test]
    fn probe_parsing_and_plan_matrix() {
        assert_eq!(
            parse_device_clone_probe("EMPTY\n").unwrap(),
            DeviceCloneProbe::EmptyDir
        );
        assert_eq!(
            parse_device_clone_probe("FULL").unwrap(),
            DeviceCloneProbe::FullDir
        );
        assert_eq!(
            parse_device_clone_probe("FILE").unwrap(),
            DeviceCloneProbe::File
        );
        assert_eq!(
            parse_device_clone_probe("MISSING").unwrap(),
            DeviceCloneProbe::Missing
        );
        assert!(parse_device_clone_probe("junk").is_err());

        let dest = "/srv/repo";
        assert_eq!(
            plan_device_clone(DeviceCloneProbe::Missing, None, None, dest).unwrap(),
            DeviceClonePlan::Clone
        );
        assert_eq!(
            plan_device_clone(DeviceCloneProbe::EmptyDir, None, None, dest).unwrap(),
            DeviceClonePlan::Clone
        );
        assert!(plan_device_clone(DeviceCloneProbe::File, None, None, dest).is_err());
        assert_eq!(
            plan_device_clone(
                DeviceCloneProbe::FullDir,
                Some("github.com/o/r".into()),
                Some("github.com/o/r"),
                dest,
            )
            .unwrap(),
            DeviceClonePlan::Adopt
        );
        let mismatch = plan_device_clone(
            DeviceCloneProbe::FullDir,
            Some("github.com/o/other".into()),
            Some("github.com/o/r"),
            dest,
        )
        .unwrap_err();
        assert!(mismatch.contains("different repository"), "{mismatch}");
        let no_key = plan_device_clone(
            DeviceCloneProbe::FullDir,
            Some("github.com/o/r".into()),
            None,
            dest,
        )
        .unwrap_err();
        assert!(no_key.contains("not empty"), "{no_key}");
        assert!(plan_device_clone(
            DeviceCloneProbe::FullDir,
            None,
            Some("github.com/o/r"),
            dest
        )
        .is_err());
    }

    #[test]
    fn relay_decode_enforces_caps_and_base64() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let ok = decode_device_relay_files(&[relay_file(".env", &STANDARD.encode(b"a=1"))])
            .expect("decode");
        assert_eq!(ok, vec![(".env".to_string(), b"a=1".to_vec())]);

        let many: Vec<_> = (0..201)
            .map(|i| relay_file(&format!(".env{i}"), "YQ=="))
            .collect();
        assert!(decode_device_relay_files(&many).is_err());

        assert!(decode_device_relay_files(&[relay_file(".env", "!!not-b64!!")]).is_err());

        let big = STANDARD.encode(vec![0u8; DEVICE_CLONE_RELAY_MAX_BYTES + 1]);
        assert!(decode_device_relay_files(&[relay_file(".env", &big)]).is_err());
    }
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
