//! Machine-files filesystem operations (ADR 0011) for the two
//! Client-process lanes: the Local Host (this process's filesystem,
//! arbitrary absolute paths) and legacy Devices (SFTP, absolute POSIX
//! paths). Paired Hosts are served by sessionless daemon ops
//! (`host.machine*`, see `host/daemon.rs`) over the protocol instead —
//! never through these commands.
//!
//! Path discipline differs from `workspace.rs` on purpose: paths are
//! absolute on the target Machine (opaque strings; the target OS's
//! separator rules apply) and lexically normalized (`.`/`..` resolved
//! without touching the filesystem). There is no workdir confinement
//! and no blanket `.git` ban here — Checkout-specific protections are
//! enforced by the Client, which knows the Checkout roots. Hard
//! refusals that always hold: deleting/renaming the filesystem root,
//! escaping above the root via `..`.

use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, State};
use tokio::io::AsyncReadExt as _;
use ts_rs::TS;

use crate::filekind::{self, FileKind};
use crate::remote::commands::{device_store, host_key_store};
use crate::remote::transport::{DeviceRegistry, DeviceSession};
use crate::remote::workspace::MAX_RANGE_BYTES;
use crate::workspace::NewEntryKind;

/// Single-file read cap for editor/preview lanes — the one preview cap
/// every lane shares (`filekind::PREVIEW_MAX_BYTES`).
pub const MACHINE_READ_MAX_BYTES: usize = filekind::PREVIEW_MAX_BYTES as usize;

// -- IPC types ---------------------------------------------------------------

/// Which Client-process lane a command targets (Hosts bypass these
/// commands entirely and use daemon ops). Wire shape is the FE
/// `MachineRef`: `{kind:"local"}` / `{kind:"device",deviceId}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(tag = "kind", rename_all = "snake_case")]
pub enum MachineTarget {
    Local,
    Device {
        #[serde(rename = "deviceId")]
        #[ts(rename = "deviceId")]
        device_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum MachineEntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MachineEntryInfo {
    pub name: String,
    /// Absolute path on the target Machine (opaque string).
    pub path: String,
    pub kind: MachineEntryKind,
    /// File size in bytes; `null` for dirs and symlinks.
    pub size: Option<u64>,
    pub modified_ms: Option<u64>,
    /// POSIX mode bits (`mode & 0o7777`) when the Machine reports them.
    pub mode: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    /// Symlink target text when `kind` is `symlink`.
    pub link_target: Option<String>,
    pub readonly: bool,
    /// Content kind from the shared classifier (ADR 0020). `None` in
    /// directory listings, which never read entry content; stat and the
    /// single-entry write results fill it in. A symlink is its own kind.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub file_kind: Option<FileKind>,
    /// MIME type of the content when `file_kind` is set.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub mime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MachineDirListing {
    /// Resolved absolute directory path that was listed.
    pub path: String,
    pub entries: Vec<MachineEntryInfo>,
    pub truncated: bool,
}

// -- Path normalization --------------------------------------------------------

pub(crate) fn normalize_absolute(path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(format!("path must be absolute: `{path}`"));
    }
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("path must be absolute: `{path}`"));
    }
    Ok(out)
}

pub(crate) fn display_path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn is_root(p: &Path) -> bool {
    p.parent().is_none()
}

fn normalize_abs_posix(path: &str) -> Result<String, String> {
    if path.is_empty() || path == "~" {
        return Ok(String::new());
    }
    if !path.starts_with('/') {
        return Err(format!("path must be absolute: `{path}`"));
    }
    if path.contains('\\') || path.contains('\0') {
        return Err(format!("invalid device path: `{path}`"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

fn posix_parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(i) => Some(trimmed[..i].to_string()),
        None => None,
    }
}

fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

fn posix_join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

pub(crate) fn local_home() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "/".to_string())
}

// -- Local lane ----------------------------------------------------------------

pub(crate) fn local_entry_info(path: &Path) -> Result<MachineEntryInfo, String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", display_path(path)))?;
    let ft = meta.file_type();
    let (kind, link_target) = if ft.is_symlink() {
        let target = fs::read_link(path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        (MachineEntryKind::Symlink, target)
    } else if ft.is_dir() {
        (MachineEntryKind::Dir, None)
    } else if ft.is_file() {
        (MachineEntryKind::File, None)
    } else {
        (MachineEntryKind::Other, None)
    };
    #[cfg(unix)]
    let (mode, owner, group) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(meta.mode() & 0o7777),
            Some(meta.uid().to_string()),
            Some(meta.gid().to_string()),
        )
    };
    #[cfg(not(unix))]
    let (mode, owner, group): (Option<u32>, Option<String>, Option<String>) = (None, None, None);
    Ok(MachineEntryInfo {
        name: path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path(path)),
        path: display_path(path),
        kind,
        size: if kind == MachineEntryKind::File {
            Some(meta.len())
        } else {
            None
        },
        modified_ms: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        mode,
        owner,
        group,
        link_target,
        readonly: meta.permissions().readonly(),
        file_kind: None,
        mime: None,
    })
}

/// [`local_entry_info`] plus the content kind — what a preview needs, for
/// the price of one bounded head read. A symlink reports itself; a file
/// whose head cannot be read keeps `None` rather than failing the stat.
pub(crate) fn local_stat_info(path: &Path) -> Result<MachineEntryInfo, String> {
    let mut info = local_entry_info(path)?;
    match info.kind {
        MachineEntryKind::Symlink => {
            info.file_kind = Some(FileKind::Symlink);
            info.mime = Some(filekind::SYMLINK_MIME.to_string());
        }
        MachineEntryKind::File => {
            if let Ok((classified, _)) = filekind::classify_file(path) {
                info.file_kind = Some(classified.kind);
                info.mime = Some(classified.mime.to_string());
            }
        }
        _ => {}
    }
    Ok(info)
}

/// Bounded slice of a local file for the hex fallback of a file that is
/// not previewed whole. `length` is clamped to [`MAX_RANGE_BYTES`]; an
/// offset past the end reads empty, never an error.
pub(crate) fn local_read_range(path: &Path, offset: u64, length: usize) -> Result<Vec<u8>, String> {
    use std::io::Seek;
    let shown = display_path(path);
    let mut file = fs::File::open(path).map_err(|e| format!("open {shown}: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("stat {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a file"));
    }
    let start = offset.min(meta.len());
    let want = (meta.len() - start).min(length.min(MAX_RANGE_BYTES) as u64);
    file.seek(std::io::SeekFrom::Start(start))
        .map_err(|e| format!("seek {shown}: {e}"))?;
    let mut buf = vec![0u8; want as usize];
    file.read_exact(&mut buf)
        .map_err(|e| format!("read {shown}: {e}"))?;
    Ok(buf)
}

pub(crate) fn local_list(dir: &Path) -> Result<MachineDirListing, String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", display_path(dir)))?;
    let mut entries: Vec<MachineEntryInfo> = Vec::new();
    let truncated = false;
    for item in rd {
        let item = item.map_err(|e| format!("read_dir {}: {e}", display_path(dir)))?;
        if crate::file_transfer::is_partial_name(&item.file_name().to_string_lossy()) {
            continue;
        }
        match local_entry_info(&item.path()) {
            Ok(info) => entries.push(info),
            Err(_) => continue, // entry vanished mid-listing; skip it
        }
    }
    entries.sort_by(|a, b| {
        let rank = |k: MachineEntryKind| match k {
            MachineEntryKind::Dir => 0,
            _ => 1,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(MachineDirListing {
        path: display_path(dir),
        entries,
        truncated,
    })
}

fn local_set_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
            .map_err(|e| format!("chmod {}: {e}", display_path(path)))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Err("POSIX mode editing is not available on this platform".to_string())
    }
}

/// Collects `root` + descendants (symlinked dirs not followed) for
/// recursive operations.
fn local_collect(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = vec![root.to_path_buf()];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for item in rd.flatten() {
            let p = item.path();
            if let Ok(m) = fs::symlink_metadata(&p) {
                if m.file_type().is_dir() {
                    stack.push(p.clone());
                }
            }
            out.push(p);
        }
    }
    Ok(out)
}

pub(crate) fn local_create(path: &Path, kind: NewEntryKind) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(format!("already exists: {}", display_path(path)));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent {}: {e}", display_path(parent)))?;
    }
    match kind {
        NewEntryKind::File => {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|e| format!("create {}: {e}", display_path(path)))?;
        }
        NewEntryKind::Dir => {
            fs::create_dir(path).map_err(|e| format!("mkdir {}: {e}", display_path(path)))?;
        }
    }
    Ok(())
}

pub(crate) fn rename_replace(tmp: &Path, dst: &Path) -> Result<(), String> {
    match fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Windows refuses rename over an existing file; remove and retry.
            if dst.is_file() {
                let _ = fs::remove_file(dst);
                fs::rename(tmp, dst).map_err(|e2| format!("rename into place: {e2} (after {e})"))
            } else {
                Err(format!("rename into place: {e}"))
            }
        }
    }
}

pub(crate) fn local_rename(src: &Path, dst: &Path, overwrite: bool) -> Result<(), String> {
    if is_root(src) {
        return Err("refusing to rename the filesystem root".to_string());
    }
    if fs::symlink_metadata(src).is_err() {
        return Err(format!("not found: {}", display_path(src)));
    }
    if let Ok(m) = fs::symlink_metadata(dst) {
        if !overwrite {
            return Err(format!("already exists: {}", display_path(dst)));
        }
        if m.file_type().is_dir() {
            return Err(format!("destination is a folder: {}", display_path(dst)));
        }
        fs::remove_file(dst).map_err(|e| format!("remove {}: {e}", display_path(dst)))?;
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent {}: {e}", display_path(parent)))?;
    }
    fs::rename(src, dst).map_err(|e| {
        if e.kind() == std::io::ErrorKind::CrossesDevices {
            format!(
                "cannot move across filesystems: {} -> {}",
                display_path(src),
                display_path(dst)
            )
        } else {
            format!("rename {}: {e}", display_path(src))
        }
    })
}

pub(crate) fn local_delete(path: &Path, recursive: bool) -> Result<(), String> {
    if is_root(path) {
        return Err("refusing to delete the filesystem root".to_string());
    }
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", display_path(path)))?;
    if meta.file_type().is_dir() {
        let nonempty = fs::read_dir(path)
            .map(|mut rd| rd.next().is_some())
            .unwrap_or(false);
        if nonempty && !recursive {
            return Err(format!(
                "folder is not empty (pass recursive): {}",
                display_path(path)
            ));
        }
        if recursive {
            fs::remove_dir_all(path)
        } else {
            fs::remove_dir(path)
        }
    } else {
        fs::remove_file(path)
    }
    .map_err(|e| format!("delete {}: {e}", display_path(path)))
}

pub(crate) fn local_mtime_ms(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn local_write_atomic(
    path: &Path,
    bytes: &[u8],
    expected_mtime_ms: Option<u64>,
    mode: Option<u32>,
) -> Result<MachineEntryInfo, String> {
    if is_root(path) {
        return Err("cannot write the filesystem root".to_string());
    }
    match expected_mtime_ms {
        Some(0) => {
            if fs::symlink_metadata(path).is_ok() {
                return Err(format!(
                    "file changed since it was opened: {}",
                    display_path(path)
                ));
            }
        }
        Some(expected) if local_mtime_ms(path) != Some(expected) => {
            return Err(format!(
                "file changed on disk since it was opened: {}",
                display_path(path)
            ));
        }
        _ => {}
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/"));
    fs::create_dir_all(&parent)
        .map_err(|e| format!("create parent {}: {e}", display_path(&parent)))?;
    static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(".{name}.mygitui-tmp-{}-{n}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("create temp {}: {e}", display_path(&tmp)))?;
        f.write_all(bytes)
            .map_err(|e| format!("write {}: {e}", display_path(&tmp)))?;
        f.flush()
            .map_err(|e| format!("flush {}: {e}", display_path(&tmp)))?;
        drop(f);
        #[cfg(unix)]
        {
            let apply = mode.or_else(|| {
                fs::symlink_metadata(path).ok().map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    m.mode() & 0o7777
                })
            });
            if let Some(m) = apply {
                let _ = local_set_mode(&tmp, m);
            }
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    rename_replace(&tmp, path)?;
    local_stat_info(path)
}

pub(crate) fn local_hash(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("open {}: {e}", display_path(path)))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", display_path(path)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn local_chmod(path: &Path, mode: u32, recursive: bool) -> Result<u32, String> {
    let targets = if recursive {
        local_collect(path)?
    } else {
        vec![path.to_path_buf()]
    };
    let mut count = 0;
    for t in targets.iter().rev() {
        if let Ok(m) = fs::symlink_metadata(t) {
            if m.file_type().is_symlink() {
                continue;
            }
        }
        local_set_mode(t, mode)?;
        count += 1;
    }
    Ok(count)
}

pub(crate) fn local_set_readonly(
    path: &Path,
    readonly: bool,
    recursive: bool,
) -> Result<u32, String> {
    let targets = if recursive {
        local_collect(path)?
    } else {
        vec![path.to_path_buf()]
    };
    let mut count = 0;
    for t in targets.iter().rev() {
        let meta = match fs::symlink_metadata(t) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        #[cfg(unix)]
        let perms = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let cur = meta.mode();
            let next = if readonly { cur & !0o222 } else { cur | 0o200 };
            fs::Permissions::from_mode(next)
        };
        #[cfg(not(unix))]
        let perms = {
            let mut p = meta.permissions();
            p.set_readonly(readonly);
            p
        };
        fs::set_permissions(t, perms).map_err(|e| format!("chmod {}: {e}", display_path(t)))?;
        count += 1;
    }
    Ok(count)
}

// The Host daemon reuses the `pub(crate)` local-filesystem
// implementations above verbatim for its sessionless `host.machine*`
// ops (the daemon process's filesystem IS the Host's filesystem).

// -- Device lane (SFTP, absolute POSIX paths) ---------------------------------

fn device_entry_info(
    abs_path: &str,
    attrs: &russh_sftp::protocol::FileAttributes,
) -> MachineEntryInfo {
    let ft = attrs.file_type();
    let kind = if ft.is_symlink() {
        MachineEntryKind::Symlink
    } else if ft.is_dir() {
        MachineEntryKind::Dir
    } else if ft.is_file() {
        MachineEntryKind::File
    } else {
        MachineEntryKind::Other
    };
    MachineEntryInfo {
        name: posix_basename(abs_path),
        path: abs_path.to_string(),
        kind,
        size: if kind == MachineEntryKind::File {
            Some(attrs.len())
        } else {
            None
        },
        modified_ms: attrs.mtime.map(|s| s as u64 * 1000),
        mode: attrs.permissions.map(|p| p & 0o7777),
        owner: attrs
            .user
            .clone()
            .or_else(|| attrs.uid.map(|u| u.to_string())),
        group: attrs
            .group
            .clone()
            .or_else(|| attrs.gid.map(|u| u.to_string())),
        link_target: None, // filled by caller for symlinks (extra SFTP call)
        readonly: attrs.permissions().is_readonly(),
        file_kind: None, // filled by caller for stat (one head read)
        mime: None,
    }
}

async fn device_session(
    app: &AppHandle,
    registry: &DeviceRegistry,
    device_id: &str,
) -> Result<Arc<DeviceSession>, String> {
    let profile = device_store(app)
        .get(device_id)
        .ok_or_else(|| format!("unknown device: {device_id}"))?;
    registry.session_for(&profile, &host_key_store(app)).await
}

async fn device_resolve_home(session: &Arc<DeviceSession>, path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "~" {
        let home = session.home_dir().await?;
        return normalize_abs_posix(&home);
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = session.home_dir().await?;
        return normalize_abs_posix(&format!("{}/{rest}", home.trim_end_matches('/')));
    }
    normalize_abs_posix(trimmed)
}

async fn device_list(
    session: &Arc<DeviceSession>,
    path: &str,
) -> Result<MachineDirListing, String> {
    let dir = device_resolve_home(session, path).await?;
    let sftp = session.sftp().await?;
    let rd = sftp
        .read_dir(&dir)
        .await
        .map_err(|e| format!("read_dir {dir}: {e}"))?;
    let mut entries: Vec<MachineEntryInfo> = Vec::new();
    let truncated = false;
    for entry in rd {
        if entry.file_name() == "." || entry.file_name() == ".." {
            continue;
        }
        if crate::file_transfer::is_partial_name(&entry.file_name()) {
            continue;
        }
        let child = posix_join(&dir, &entry.file_name());
        let mut info = device_entry_info(&child, &entry.metadata());
        if info.kind == MachineEntryKind::Symlink {
            info.link_target = sftp.read_link(&child).await.ok();
        }
        entries.push(info);
    }
    entries.sort_by(|a, b| {
        let rank = |k: MachineEntryKind| match k {
            MachineEntryKind::Dir => 0,
            _ => 1,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(MachineDirListing {
        path: dir,
        entries,
        truncated,
    })
}

/// Device twin of [`local_stat_info`]: the entry plus its content kind
/// from one bounded head read. A symlink reports itself; a file whose
/// head cannot be read keeps `None` rather than failing the stat.
async fn device_stat(session: &Arc<DeviceSession>, path: &str) -> Result<MachineEntryInfo, String> {
    let abs = device_resolve_home(session, path).await?;
    let sftp = session.sftp().await?;
    let attrs = sftp
        .symlink_metadata(&abs)
        .await
        .map_err(|e| format!("stat {abs}: {e}"))?;
    let mut info = device_entry_info(&abs, &attrs);
    if info.kind == MachineEntryKind::Symlink {
        info.link_target = sftp.read_link(&abs).await.ok();
        info.file_kind = Some(FileKind::Symlink);
        info.mime = Some(filekind::SYMLINK_MIME.to_string());
    } else if info.kind == MachineEntryKind::File {
        let size = info.size.unwrap_or(u64::MAX);
        // Over the cap nothing crosses the wire but the verdict.
        let head = if size > filekind::PREVIEW_MAX_BYTES {
            Ok(Vec::new())
        } else {
            device_read_range(&sftp, &abs, 0, filekind::SNIFF_LEN).await
        };
        if let Ok(head) = head {
            let classified = filekind::classify_sized(&head, size, Path::new(&abs));
            info.file_kind = Some(classified.kind);
            info.mime = Some(classified.mime.to_string());
        }
    }
    Ok(info)
}

/// Bounded slice of a device file — the one device-side range read
/// behind `machine_read_range` and the stat's head read.
async fn device_read_range(
    sftp: &russh_sftp::client::SftpSession,
    abs: &str,
    offset: u64,
    length: usize,
) -> Result<Vec<u8>, String> {
    let mut file = sftp
        .open(abs)
        .await
        .map_err(|e| format!("open {abs}: {e}"))?;
    crate::remote::workspace::sftp_read_range(&mut file, offset, length)
        .await
        .map_err(|e| format!("read {abs}: {e}"))
}

async fn device_ensure_parent(
    sftp: &russh_sftp::client::SftpSession,
    abs: &str,
) -> Result<(), String> {
    let Some(parent) = posix_parent(abs) else {
        return Ok(());
    };
    let mut cur = String::new();
    for comp in parent.split('/').filter(|c| !c.is_empty()) {
        cur.push('/');
        cur.push_str(comp);
        if !sftp.try_exists(&cur).await.unwrap_or(false) {
            let _ = sftp.create_dir(&cur).await;
        }
    }
    Ok(())
}

async fn device_create(
    session: &Arc<DeviceSession>,
    path: &str,
    kind: NewEntryKind,
) -> Result<(), String> {
    let abs = normalize_abs_posix(path)?;
    let sftp = session.sftp().await?;
    if sftp.try_exists(&abs).await.unwrap_or(false) {
        return Err(format!("already exists: {abs}"));
    }
    device_ensure_parent(&sftp, &abs).await?;
    match kind {
        NewEntryKind::File => {
            use tokio::io::AsyncWriteExt as _;
            let mut f = sftp
                .create(&abs)
                .await
                .map_err(|e| format!("create {abs}: {e}"))?;
            f.flush().await.map_err(|e| format!("flush {abs}: {e}"))?;
        }
        NewEntryKind::Dir => {
            sftp.create_dir(&abs)
                .await
                .map_err(|e| format!("mkdir {abs}: {e}"))?;
        }
    }
    Ok(())
}

async fn device_rename(
    session: &Arc<DeviceSession>,
    path: &str,
    new_path: &str,
    overwrite: bool,
) -> Result<(), String> {
    let src = normalize_abs_posix(path)?;
    let dst = normalize_abs_posix(new_path)?;
    if src == "/" {
        return Err("refusing to rename the filesystem root".to_string());
    }
    let sftp = session.sftp().await?;
    let src_meta = sftp
        .symlink_metadata(&src)
        .await
        .map_err(|e| format!("stat {src}: {e}"))?;
    if sftp.try_exists(&dst).await.unwrap_or(false) {
        if !overwrite {
            return Err(format!("already exists: {dst}"));
        }
        let dst_meta = sftp
            .symlink_metadata(&dst)
            .await
            .map_err(|e| format!("stat {dst}: {e}"))?;
        if dst_meta.file_type().is_dir() {
            return Err(format!("destination is a folder: {dst}"));
        }
        sftp.remove_file(&dst)
            .await
            .map_err(|e| format!("remove {dst}: {e}"))?;
    }
    let _ = src_meta;
    device_ensure_parent(&sftp, &dst).await?;
    sftp.rename(&src, &dst)
        .await
        .map_err(|e| format!("rename {src} -> {dst}: {e}"))
}

async fn device_delete_recursive(
    sftp: &russh_sftp::client::SftpSession,
    abs: &str,
) -> Result<(), String> {
    let meta = sftp
        .symlink_metadata(abs)
        .await
        .map_err(|e| format!("stat {abs}: {e}"))?;
    if !meta.file_type().is_dir() {
        return sftp
            .remove_file(abs)
            .await
            .map_err(|e| format!("remove {abs}: {e}"));
    }
    let rd = sftp
        .read_dir(abs)
        .await
        .map_err(|e| format!("read_dir {abs}: {e}"))?;
    for entry in rd {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        Box::pin(device_delete_recursive(sftp, &posix_join(abs, &name))).await?;
    }
    sftp.remove_dir(abs)
        .await
        .map_err(|e| format!("rmdir {abs}: {e}"))
}

async fn device_delete(
    session: &Arc<DeviceSession>,
    path: &str,
    recursive: bool,
) -> Result<(), String> {
    let abs = normalize_abs_posix(path)?;
    if abs == "/" {
        return Err("refusing to delete the filesystem root".to_string());
    }
    let sftp = session.sftp().await?;
    let meta = sftp
        .symlink_metadata(&abs)
        .await
        .map_err(|e| format!("stat {abs}: {e}"))?;
    if meta.file_type().is_dir() {
        if !recursive {
            let rd = sftp
                .read_dir(&abs)
                .await
                .map_err(|e| format!("read_dir {abs}: {e}"))?;
            if rd.count() > 0 {
                return Err(format!("folder is not empty (pass recursive): {abs}"));
            }
            return sftp
                .remove_dir(&abs)
                .await
                .map_err(|e| format!("rmdir {abs}: {e}"));
        }
        return device_delete_recursive(&sftp, &abs).await;
    }
    sftp.remove_file(&abs)
        .await
        .map_err(|e| format!("remove {abs}: {e}"))
}

async fn device_read(session: &Arc<DeviceSession>, path: &str) -> Result<Vec<u8>, String> {
    let abs = normalize_abs_posix(path)?;
    let sftp = session.sftp().await?;
    let meta = sftp
        .metadata(&abs)
        .await
        .map_err(|e| format!("stat {abs}: {e}"))?;
    if meta.file_type().is_dir() {
        return Err(format!("{abs} is a folder"));
    }
    if meta.len() > MACHINE_READ_MAX_BYTES as u64 {
        return Err(format!(
            "{abs} exceeds {} MiB read cap",
            MACHINE_READ_MAX_BYTES / 1024 / 1024
        ));
    }
    let mut file = sftp
        .open(&abs)
        .await
        .map_err(|e| format!("open {abs}: {e}"))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut chunk)
            .await
            .map_err(|e| format!("read {abs}: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len() + n > MACHINE_READ_MAX_BYTES {
            return Err(format!(
                "{abs} exceeds {} MiB read cap",
                MACHINE_READ_MAX_BYTES / 1024 / 1024
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

async fn device_write_atomic(
    session: &Arc<DeviceSession>,
    path: &str,
    bytes: &[u8],
    expected_mtime_ms: Option<u64>,
    mode: Option<u32>,
) -> Result<MachineEntryInfo, String> {
    use tokio::io::AsyncWriteExt as _;
    let abs = normalize_abs_posix(path)?;
    if abs == "/" {
        return Err("cannot write the filesystem root".to_string());
    }
    let sftp = session.sftp().await?;
    match expected_mtime_ms {
        Some(0) => {
            if sftp.try_exists(&abs).await.unwrap_or(false) {
                return Err(format!("file changed since it was opened: {abs}"));
            }
        }
        Some(expected) => {
            let cur = sftp
                .symlink_metadata(&abs)
                .await
                .map_err(|e| format!("stat {abs}: {e}"))?;
            let cur_ms = cur.mtime.map(|s| s as u64 * 1000);
            if cur_ms != Some(expected) {
                return Err(format!(
                    "file changed on the device since it was opened: {abs}"
                ));
            }
        }
        None => {}
    }
    device_ensure_parent(&sftp, &abs).await?;
    let parent = posix_parent(&abs).unwrap_or_else(|| "/".to_string());
    let name = posix_basename(&abs);
    static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = posix_join(
        &parent,
        &format!(".{name}.mygitui-tmp-{}-{n}", std::process::id()),
    );
    let write = async {
        let mut f = sftp
            .create(&tmp)
            .await
            .map_err(|e| format!("create temp {tmp}: {e}"))?;
        f.write_all(bytes)
            .await
            .map_err(|e| format!("write temp {tmp}: {e}"))?;
        f.flush()
            .await
            .map_err(|e| format!("flush temp {tmp}: {e}"))?;
        drop(f);
        let want = match mode {
            Some(m) => m & 0o7777,
            None => match sftp.symlink_metadata(&abs).await {
                Ok(m) => m.permissions.unwrap_or(0o644) & 0o7777,
                Err(_) => 0o644,
            },
        };
        if let Ok(cur) = sftp.symlink_metadata(&tmp).await {
            let type_bits = cur.permissions.unwrap_or(0) & 0o170000;
            let attrs = russh_sftp::protocol::FileAttributes {
                permissions: Some(type_bits | want),
                ..Default::default()
            };
            let _ = sftp.set_metadata(&tmp, attrs).await;
        }
        sftp.rename(&tmp, &abs)
            .await
            .map_err(|e| format!("rename temp into {abs}: {e}"))
    };
    if let Err(e) = write.await {
        let _ = sftp.remove_file(&tmp).await;
        return Err(e);
    }
    device_stat(session, &abs).await
}

async fn device_hash(session: &Arc<DeviceSession>, path: &str) -> Result<String, String> {
    let abs = normalize_abs_posix(path)?;
    let sftp = session.sftp().await?;
    let mut file = sftp
        .open(&abs)
        .await
        .map_err(|e| format!("open {abs}: {e}"))?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut chunk)
            .await
            .map_err(|e| format!("read {abs}: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

async fn device_chmod_one(
    sftp: &russh_sftp::client::SftpSession,
    abs: &str,
    mode: u32,
) -> Result<(), String> {
    let cur = sftp
        .metadata(abs)
        .await
        .map_err(|e| format!("stat {abs}: {e}"))?;
    let type_bits = cur.permissions.unwrap_or(0) & 0o170000;
    let attrs = russh_sftp::protocol::FileAttributes {
        permissions: Some(type_bits | (mode & 0o7777)),
        ..Default::default()
    };
    sftp.set_metadata(abs, attrs)
        .await
        .map_err(|e| format!("chmod {abs}: {e}"))
}

async fn device_chmod(
    session: &Arc<DeviceSession>,
    path: &str,
    mode: u32,
    recursive: bool,
) -> Result<u32, String> {
    let abs = normalize_abs_posix(path)?;
    let sftp = session.sftp().await?;
    let mut count = 0u32;
    async fn walk(
        sftp: &russh_sftp::client::SftpSession,
        abs: &str,
        mode: u32,
        count: &mut u32,
    ) -> Result<(), String> {
        let meta = sftp
            .symlink_metadata(abs)
            .await
            .map_err(|e| format!("stat {abs}: {e}"))?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.file_type().is_dir() {
            let rd = sftp
                .read_dir(abs)
                .await
                .map_err(|e| format!("read_dir {abs}: {e}"))?;
            for entry in rd {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                Box::pin(walk(sftp, &posix_join(abs, &name), mode, count)).await?;
            }
        }
        device_chmod_one(sftp, abs, mode).await?;
        *count += 1;
        Ok(())
    }
    if recursive {
        walk(&sftp, &abs, mode, &mut count).await?;
    } else {
        device_chmod_one(&sftp, &abs, mode).await?;
        count = 1;
    }
    Ok(count)
}

async fn device_set_readonly(
    session: &Arc<DeviceSession>,
    path: &str,
    readonly: bool,
    recursive: bool,
) -> Result<u32, String> {
    let abs = normalize_abs_posix(path)?;
    let sftp = session.sftp().await?;
    let cur = sftp
        .symlink_metadata(&abs)
        .await
        .map_err(|e| format!("stat {abs}: {e}"))?;
    let cur_mode = cur.permissions.unwrap_or(0) & 0o7777;
    let next = if readonly {
        cur_mode & !0o222
    } else {
        cur_mode | 0o200
    };
    device_chmod(session, &abs, next, recursive).await
}

// -- Shared lane resolution -----------------------------------------------------

fn resolve_local(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return normalize_absolute(&local_home());
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home = local_home();
        let sep = if home.contains('\\') { "\\" } else { "/" };
        return normalize_absolute(&format!("{home}{sep}{rest}"));
    }
    normalize_absolute(trimmed)
}

// -- Commands -------------------------------------------------------------------

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_home_dir(
    target: MachineTarget,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<String, String> {
    match target {
        MachineTarget::Local => Ok(local_home()),
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            session.home_dir().await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_list_dir(
    target: MachineTarget,
    path: String,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<MachineDirListing, String> {
    match target {
        MachineTarget::Local => {
            let dir = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_list(&dir))
                .await
                .map_err(|e| format!("list failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_list(&session, &path).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_stat(
    target: MachineTarget,
    path: String,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<MachineEntryInfo, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_stat_info(&p))
                .await
                .map_err(|e| format!("stat failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_stat(&session, &path).await
        }
    }
}

/// Bounded slice of a Machine file — the hex fallback's page unit for
/// content that is not previewed whole (binary, or over the read cap on
/// a file of any size). The offset is not limited; `length` is clamped.
#[tauri::command(rename_all = "snake_case")]
pub async fn machine_read_range(
    target: MachineTarget,
    path: String,
    offset: u64,
    length: usize,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<tauri::ipc::Response, String> {
    let length = length.min(MAX_RANGE_BYTES);
    let bytes = match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_read_range(&p, offset, length))
                .await
                .map_err(|e| format!("read failed: {e}"))??
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            let abs = device_resolve_home(&session, &path).await?;
            let sftp = session.sftp().await?;
            let meta = sftp
                .symlink_metadata(&abs)
                .await
                .map_err(|e| format!("stat {abs}: {e}"))?;
            if meta.file_type().is_dir() {
                return Err(format!("{abs} is a folder"));
            }
            device_read_range(&sftp, &abs, offset, length).await?
        }
    };
    Ok(tauri::ipc::Response::new(bytes))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_read_file(
    target: MachineTarget,
    path: String,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<tauri::ipc::Response, String> {
    let bytes = match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || -> Result<Vec<u8>, String> {
                let meta =
                    fs::metadata(&p).map_err(|e| format!("stat {}: {e}", display_path(&p)))?;
                if !meta.is_file() {
                    return Err(format!("{} is not a file", display_path(&p)));
                }
                if meta.len() > MACHINE_READ_MAX_BYTES as u64 {
                    return Err(format!(
                        "{} exceeds {} MiB read cap",
                        display_path(&p),
                        MACHINE_READ_MAX_BYTES / 1024 / 1024
                    ));
                }
                fs::read(&p).map_err(|e| format!("read {}: {e}", display_path(&p)))
            })
            .await
            .map_err(|e| format!("read failed: {e}"))??
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_read(&session, &path).await?
        }
    };
    Ok(tauri::ipc::Response::new(bytes))
}

fn decode_b64(content_b64: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    if content_b64.len() > MACHINE_READ_MAX_BYTES * 2 {
        return Err(format!(
            "content exceeds {} MiB write cap",
            MACHINE_READ_MAX_BYTES / 1024 / 1024
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(content_b64)
        .map_err(|e| format!("invalid base64 content: {e}"))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_write_file(
    target: MachineTarget,
    path: String,
    content_b64: String,
    expected_mtime_ms: Option<u64>,
    mode: Option<u32>,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<MachineEntryInfo, String> {
    let bytes = decode_b64(&content_b64)?;
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || {
                local_write_atomic(&p, &bytes, expected_mtime_ms, mode)
            })
            .await
            .map_err(|e| format!("write failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_write_atomic(&session, &path, &bytes, expected_mtime_ms, mode).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_create_entry(
    target: MachineTarget,
    path: String,
    kind: NewEntryKind,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<(), String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_create(&p, kind))
                .await
                .map_err(|e| format!("create failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_create(&session, &path, kind).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_rename_entry(
    target: MachineTarget,
    path: String,
    new_path: String,
    overwrite: bool,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<(), String> {
    match target {
        MachineTarget::Local => {
            let src = resolve_local(&path)?;
            let dst = resolve_local(&new_path)?;
            tauri::async_runtime::spawn_blocking(move || local_rename(&src, &dst, overwrite))
                .await
                .map_err(|e| format!("rename failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_rename(&session, &path, &new_path, overwrite).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_delete_entry(
    target: MachineTarget,
    path: String,
    recursive: bool,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<(), String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_delete(&p, recursive))
                .await
                .map_err(|e| format!("delete failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_delete(&session, &path, recursive).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_hash_file(
    target: MachineTarget,
    path: String,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<String, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_hash(&p))
                .await
                .map_err(|e| format!("hash failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_hash(&session, &path).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_chmod(
    target: MachineTarget,
    path: String,
    mode: u32,
    recursive: bool,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<u32, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || local_chmod(&p, mode, recursive))
                .await
                .map_err(|e| format!("chmod failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_chmod(&session, &path, mode, recursive).await
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_set_readonly(
    target: MachineTarget,
    path: String,
    readonly: bool,
    recursive: bool,
    app: AppHandle,
    registry: State<'_, DeviceRegistry>,
) -> Result<u32, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || {
                local_set_readonly(&p, readonly, recursive)
            })
            .await
            .map_err(|e| format!("chmod failed: {e}"))?
        }
        MachineTarget::Device { device_id } => {
            let session = device_session(&app, &registry, &device_id).await?;
            device_set_readonly(&session, &path, readonly, recursive).await
        }
    }
}

// -- Windows ACL editing (icacls) ------------------------------------------------
//
// POSIX Machines edit modes (above); Windows Machines edit ACL entries
// through `icacls` (list/grant/deny/remove), executed by the process
// that owns the filesystem (this Client process for Local, the daemon
// for paired Hosts). Devices are POSIX by construction in this codebase
// and refuse ACL commands with a labelled error.

/// One Windows ACL entry as reported by `icacls`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MachineAclEntry {
    pub principal: String,
    /// Rights letters as printed by icacls (e.g. `F`, `M`, `RX`).
    pub rights: String,
    pub deny: bool,
    pub inherited: bool,
}

#[cfg(windows)]
fn acl_run_icacls(args: &[String]) -> Result<String, String> {
    let out = std::process::Command::new("icacls")
        .args(args)
        .output()
        .map_err(|e| format!("running icacls: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        Err(format!(
            "icacls failed: {}",
            stderr.trim().if_empty(&stdout)
        ))
    }
}

#[cfg(windows)]
trait IfEmpty {
    fn if_empty<'a>(&'a self, other: &'a str) -> &'a str;
}
#[cfg(windows)]
impl IfEmpty for str {
    fn if_empty<'a>(&'a self, other: &'a str) -> &'a str {
        if self.is_empty() {
            other
        } else {
            self
        }
    }
}

/// Parses `icacls <path>` output into entries (pure; unit-tested on
/// every platform). The first line is the path header and is skipped.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_icacls_output(out: &str) -> Vec<MachineAclEntry> {
    let mut entries = Vec::new();
    for (idx, line) in out.lines().enumerate() {
        if idx == 0 || !line.contains(":(") {
            continue;
        }
        let Some(sep) = line.find(":(") else { continue };
        let principal = line[..sep].trim().to_string();
        if principal.is_empty() {
            continue;
        }
        // Parse the parenthesized groups: (I)(OI)(CI)(DENY)(F) etc.
        let mut groups: Vec<String> = Vec::new();
        let mut rest = &line[sep..];
        while let Some(start) = rest.find('(') {
            let Some(end) = rest[start..].find(')') else {
                break;
            };
            groups.push(rest[start + 1..start + end].to_string());
            rest = &rest[start + end + 1..];
        }
        let flag_groups = ["DENY", "I", "OI", "CI", "IO", "NP"];
        let rights = groups
            .iter()
            .rev()
            .find(|g| !flag_groups.contains(&g.as_str()))
            .cloned()
            .unwrap_or_default();
        entries.push(MachineAclEntry {
            principal,
            rights,
            deny: groups.iter().any(|g| g == "DENY"),
            inherited: groups.iter().any(|g| g == "I"),
        });
    }
    entries
}

pub(crate) fn acl_list_local(path: &Path) -> Result<Vec<MachineAclEntry>, String> {
    #[cfg(windows)]
    {
        let out = acl_run_icacls(&[path.to_string_lossy().into_owned()])?;
        Ok(parse_icacls_output(&out))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Windows ACL editing is only available on Windows Machines".to_string())
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn acl_validate_principal(principal: &str) -> Result<String, String> {
    let p = principal.trim();
    if p.is_empty() || p.contains(":(") || p.contains('"') || p.contains('\n') {
        return Err(format!("invalid principal: `{principal}`"));
    }
    Ok(p.to_string())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn acl_validate_rights(rights: &str) -> Result<String, String> {
    let r = rights.trim().to_uppercase();
    if r.is_empty() || !r.chars().all(|c| "FMRWX".contains(c)) {
        return Err(format!("invalid rights: `{rights}`"));
    }
    Ok(r)
}

pub(crate) fn acl_apply_local(
    path: &Path,
    principal: &str,
    rights: &str,
    deny: bool,
    recursive: bool,
) -> Result<u32, String> {
    #[cfg(windows)]
    {
        let principal = acl_validate_principal(principal)?;
        let rights = acl_validate_rights(rights)?;
        let targets = if recursive {
            local_collect(path)?
        } else {
            vec![path.to_path_buf()]
        };
        let mut count = 0;
        for t in targets.iter().rev() {
            if let Ok(m) = fs::symlink_metadata(t) {
                if m.file_type().is_symlink() {
                    continue;
                }
            }
            acl_run_icacls(&[
                t.to_string_lossy().into_owned(),
                if deny {
                    "/deny".to_string()
                } else {
                    "/grant".to_string()
                },
                format!("{principal}:({rights})"),
            ])?;
            count += 1;
        }
        Ok(count)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, principal, rights, deny, recursive);
        Err("Windows ACL editing is only available on Windows Machines".to_string())
    }
}

pub(crate) fn acl_remove_local(
    path: &Path,
    principal: &str,
    deny: bool,
    recursive: bool,
) -> Result<u32, String> {
    #[cfg(windows)]
    {
        let principal = acl_validate_principal(principal)?;
        let targets = if recursive {
            local_collect(path)?
        } else {
            vec![path.to_path_buf()]
        };
        let mut count = 0;
        for t in targets.iter().rev() {
            if let Ok(m) = fs::symlink_metadata(t) {
                if m.file_type().is_symlink() {
                    continue;
                }
            }
            acl_run_icacls(&[
                t.to_string_lossy().into_owned(),
                if deny {
                    "/remove:d".to_string()
                } else {
                    "/remove:g".to_string()
                },
                principal.clone(),
            ])?;
            count += 1;
        }
        Ok(count)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, principal, deny, recursive);
        Err("Windows ACL editing is only available on Windows Machines".to_string())
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_acl_list(
    target: MachineTarget,
    path: String,
) -> Result<Vec<MachineAclEntry>, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || acl_list_local(&p))
                .await
                .map_err(|e| format!("acl list failed: {e}"))?
        }
        MachineTarget::Device { .. } => {
            Err("Windows ACLs are not available on POSIX Devices — use mode editing".to_string())
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_acl_apply(
    target: MachineTarget,
    path: String,
    principal: String,
    rights: String,
    deny: bool,
    recursive: bool,
) -> Result<u32, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || {
                acl_apply_local(&p, &principal, &rights, deny, recursive)
            })
            .await
            .map_err(|e| format!("acl apply failed: {e}"))?
        }
        MachineTarget::Device { .. } => {
            Err("Windows ACLs are not available on POSIX Devices — use mode editing".to_string())
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_acl_remove(
    target: MachineTarget,
    path: String,
    principal: String,
    deny: bool,
    recursive: bool,
) -> Result<u32, String> {
    match target {
        MachineTarget::Local => {
            let p = resolve_local(&path)?;
            tauri::async_runtime::spawn_blocking(move || {
                acl_remove_local(&p, &principal, deny, recursive)
            })
            .await
            .map_err(|e| format!("acl remove failed: {e}"))?
        }
        MachineTarget::Device { .. } => {
            Err("Windows ACLs are not available on POSIX Devices — use mode editing".to_string())
        }
    }
}

// -- Path-based copy commands (transfer engines, absolute paths) --------------
//
// The Machine files screen copies between arbitrary absolute paths, so
// these commands adapt the repo-oriented engines in `file_transfer`:
// local lanes take absolute paths directly; Device lanes run with
// remote_root="/" and repo-relative arguments = the absolute path
// without its leading slash. Paired-Host lanes go through the
// existing `host_relay_export` / `host_relay_import` commands
// (absolute already) from the Client process.

use crate::file_transfer::{
    app_sink, copy_local_to_local_sync, copy_remote_to_remote, download_remote_to_local,
    upload_local_to_remote, ConflictPolicy, FileTransferDirection, FileTransferRegistry,
    FileTransferResult,
};

fn device_rel(abs: &str) -> Result<String, String> {
    let normalized = normalize_abs_posix(abs)?;
    Ok(normalized.trim_start_matches('/').to_string())
}

#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn machine_copy_local(
    sources: Vec<String>,
    dest_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    repo_id: String,
    direction: FileTransferDirection,
    app: AppHandle,
    transfers: State<'_, FileTransferRegistry>,
) -> Result<FileTransferResult, String> {
    let (flags, _guard) = transfers.register(&transfer_id);
    let src_paths: Vec<PathBuf> = sources
        .iter()
        .map(|s| resolve_local(s))
        .collect::<Result<_, _>>()?;
    let dest = resolve_local(&dest_dir)?;
    let sink = app_sink(app);
    tauri::async_runtime::spawn_blocking(move || {
        copy_local_to_local_sync(
            &src_paths,
            &dest,
            None,
            conflict_policy,
            transfer_id,
            repo_id,
            direction,
            flags,
            sink,
        )
    })
    .await
    .map_err(|e| format!("copy failed: {e}"))?
}

#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn machine_upload_to_device(
    device_id: String,
    sources: Vec<String>,
    dest_abs_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    repo_id: String,
    direction: FileTransferDirection,
    app: AppHandle,
    devices: State<'_, DeviceRegistry>,
    transfers: State<'_, FileTransferRegistry>,
) -> Result<FileTransferResult, String> {
    let (flags, _guard) = transfers.register(&transfer_id);
    let session = device_session(&app, &devices, &device_id).await?;
    let src_paths: Vec<PathBuf> = sources
        .iter()
        .map(|s| resolve_local(s))
        .collect::<Result<_, _>>()?;
    let dest_rel = device_rel(&dest_abs_dir)?;
    upload_local_to_remote(
        src_paths,
        session,
        "/".to_string(),
        dest_rel,
        conflict_policy,
        transfer_id,
        repo_id,
        direction,
        flags,
        app_sink(app),
    )
    .await
}

#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn machine_download_from_device(
    device_id: String,
    source_abs_paths: Vec<String>,
    dest_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    repo_id: String,
    direction: FileTransferDirection,
    app: AppHandle,
    devices: State<'_, DeviceRegistry>,
    transfers: State<'_, FileTransferRegistry>,
) -> Result<FileTransferResult, String> {
    let (flags, _guard) = transfers.register(&transfer_id);
    let session = device_session(&app, &devices, &device_id).await?;
    let rel_paths: Vec<String> = source_abs_paths
        .iter()
        .map(|s| device_rel(s))
        .collect::<Result<_, _>>()?;
    let dest = resolve_local(&dest_dir)?;
    download_remote_to_local(
        session,
        "/".to_string(),
        rel_paths,
        dest,
        None,
        conflict_policy,
        transfer_id,
        repo_id,
        direction,
        flags,
        app_sink(app),
    )
    .await
}

#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn machine_copy_device_to_device(
    src_device_id: String,
    source_abs_paths: Vec<String>,
    dst_device_id: String,
    dest_abs_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    repo_id: String,
    app: AppHandle,
    devices: State<'_, DeviceRegistry>,
    transfers: State<'_, FileTransferRegistry>,
) -> Result<FileTransferResult, String> {
    let (flags, _guard) = transfers.register(&transfer_id);
    let src_session = device_session(&app, &devices, &src_device_id).await?;
    let dst_session = device_session(&app, &devices, &dst_device_id).await?;
    let rel_paths: Vec<String> = source_abs_paths
        .iter()
        .map(|s| device_rel(s))
        .collect::<Result<_, _>>()?;
    let dest_rel = device_rel(&dest_abs_dir)?;
    copy_remote_to_remote(
        src_session,
        src_device_id,
        "/".to_string(),
        rel_paths,
        dst_session,
        dst_device_id,
        "/".to_string(),
        dest_rel,
        conflict_policy,
        transfer_id,
        repo_id,
        flags,
        app_sink(app),
    )
    .await
}

// -- Archive create/extract (Client-local lane, ADR 0011) ----------------------
//
// ZIP / tar / tar.gz over the Client process's filesystem. Remote
// Machines archive through the copy lanes: the screen stages the
// selection (or the archive file) to Client temp, runs these
// commands, and copies the result back. Extraction is safety-checked
// per entry (traversal, absolute paths, and link escapes are
// collected as entry errors, never written outside the destination).

use crate::file_transfer::{ProgressTracker, TransferFlags};

struct ArchiveItem {
    src: PathBuf,
    arcname: String,
    is_dir: bool,
    size: u64,
    mode: u32,
}

fn archive_mode_of(meta: &fs::Metadata, _is_dir: bool) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        if _is_dir {
            0o755
        } else {
            0o644
        }
    }
}

fn archive_collect_one(
    src: &Path,
    arcname: &str,
    depth: usize,
    visited_dirs: &mut std::collections::HashSet<PathBuf>,
    out: &mut Vec<ArchiveItem>,
) -> Result<(), String> {
    if depth > 64 {
        return Err(format!(
            "directory nesting exceeds 64 levels at `{arcname}`"
        ));
    }
    // `metadata` follows symlinks: symlink-to-file archives as a file
    // with the target's bytes; symlink-to-dir archives as a tree.
    let meta = fs::metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    let is_dir = meta.is_dir();
    out.push(ArchiveItem {
        src: src.to_path_buf(),
        arcname: arcname.to_string(),
        is_dir,
        size: if is_dir { 0 } else { meta.len() },
        mode: archive_mode_of(&meta, is_dir),
    });
    if !is_dir {
        return Ok(());
    }
    let canon = src.canonicalize().unwrap_or_else(|_| src.to_path_buf());
    if !visited_dirs.insert(canon) {
        return Err(format!("symlink loop detected at `{arcname}`"));
    }
    let mut entries: Vec<_> = fs::read_dir(src)
        .map_err(|e| format!("reading {}: {e}", src.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("reading {}: {e}", src.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let child_name = entry.file_name().to_string_lossy().into_owned();
        if crate::file_transfer::is_partial_name(&child_name) {
            continue;
        }
        archive_collect_one(
            &entry.path(),
            &format!("{arcname}/{child_name}"),
            depth + 1,
            visited_dirs,
            out,
        )?;
    }
    Ok(())
}

fn archive_collect(sources: &[PathBuf]) -> Result<Vec<ArchiveItem>, String> {
    let mut out = Vec::new();
    let mut visited = std::collections::HashSet::new();
    for src in sources {
        let name = src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("invalid archive source: `{}`", src.display()))?;
        archive_collect_one(src, &name, 0, &mut visited, &mut out)?;
    }
    Ok(out)
}

enum CopyOutcome {
    Done,
    Cancelled,
}

fn archive_copy_chunked<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    flags: &TransferFlags,
    tracker: &mut ProgressTracker,
    display: &str,
) -> Result<CopyOutcome, String> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        flags.wait_while_paused_sync();
        if flags.is_cancelled() {
            return Ok(CopyOutcome::Cancelled);
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("reading `{display}`: {e}"))?;
        if n == 0 {
            return Ok(CopyOutcome::Done);
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("writing `{display}`: {e}"))?;
        tracker.record_bytes(display, n as u64);
        flags.throttle_sync(n as u64);
    }
}

fn archive_cancelled_result(transfer_id: String, tracker: &ProgressTracker) -> FileTransferResult {
    FileTransferResult {
        transfer_id,
        created_paths: Vec::new(),
        files_transferred: tracker.files_completed,
        bytes_transferred: tracker.bytes_transferred,
        cancelled: true,
    }
}

fn archive_create(
    sources: &[PathBuf],
    dest: &Path,
    format: &str,
    flags: &TransferFlags,
    repo_id: String,
    transfer_id: String,
    sink: crate::file_transfer::ProgressSink,
) -> Result<FileTransferResult, String> {
    let mut tracker = ProgressTracker::new(
        transfer_id.clone(),
        repo_id,
        FileTransferDirection::WithinRepo,
        sink,
        dest.parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    let fail = |tracker: &ProgressTracker, msg: &str| -> String {
        tracker.emit_failed(msg);
        msg.to_string()
    };
    let items = match archive_collect(sources) {
        Ok(v) => v,
        Err(e) => return Err(fail(&tracker, &e)),
    };
    if items.is_empty() {
        return Err(fail(&tracker, "no files or folders selected"));
    }
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                let msg = format!("creating `{}`: {e}", parent.display());
                return Err(fail(&tracker, &msg));
            }
        }
    }
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    let file_count = items.iter().filter(|i| !i.is_dir).count() as u64;
    tracker.set_created_paths(vec![display_path(dest)]);
    tracker.begin_transfer(
        file_count,
        total_bytes,
        items
            .iter()
            .find(|i| !i.is_dir)
            .map(|i| i.arcname.clone())
            .unwrap_or_else(|| "archive".to_string()),
    );

    let file = match fs::File::create(dest) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("creating archive `{}`: {e}", dest.display());
            return Err(fail(&tracker, &msg));
        }
    };

    let create_result: Result<(), String> = (|| match format {
        "zip" => {
            let mut zip = zip::ZipWriter::new(file);
            for item in &items {
                flags.wait_while_paused_sync();
                if flags.is_cancelled() {
                    return Err("cancelled".to_string());
                }
                if item.is_dir {
                    let opts = zip::write::SimpleFileOptions::default().unix_permissions(item.mode);
                    zip.start_file(format!("{}/", item.arcname), opts)
                        .map_err(|e| format!("zip {}: {e}", item.arcname))?;
                } else {
                    let opts = zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .unix_permissions(item.mode);
                    zip.start_file(&item.arcname, opts)
                        .map_err(|e| format!("zip {}: {e}", item.arcname))?;
                    let mut reader = fs::File::open(&item.src)
                        .map_err(|e| format!("opening {}: {e}", item.src.display()))?;
                    match archive_copy_chunked(
                        &mut reader,
                        &mut zip,
                        flags,
                        &mut tracker,
                        &item.arcname,
                    )? {
                        CopyOutcome::Done => {}
                        CopyOutcome::Cancelled => return Err("cancelled".to_string()),
                    }
                    tracker.record_file_done(&item.arcname);
                }
            }
            zip.finish().map_err(|e| format!("finishing zip: {e}"))?;
            Ok(())
        }
        "tar" | "tar.gz" => {
            let mut builder: tar::Builder<Box<dyn Write + Send>> = if format == "tar.gz" {
                tar::Builder::new(Box::new(flate2::write::GzEncoder::new(
                    file,
                    flate2::Compression::default(),
                )))
            } else {
                tar::Builder::new(Box::new(file))
            };
            for item in &items {
                flags.wait_while_paused_sync();
                if flags.is_cancelled() {
                    return Err("cancelled".to_string());
                }
                if item.is_dir {
                    builder
                        .append_dir(&item.arcname, &item.src)
                        .map_err(|e| format!("tar {}: {e}", item.arcname))?;
                } else {
                    let mut reader = fs::File::open(&item.src)
                        .map_err(|e| format!("opening {}: {e}", item.src.display()))?;
                    let mut header = tar::Header::new_gnu();
                    header.set_size(item.size);
                    header.set_mode(item.mode);
                    header.set_entry_type(tar::EntryType::Regular);
                    builder
                        .append_data(&mut header, &item.arcname, &mut reader)
                        .map_err(|e| format!("tar {}: {e}", item.arcname))?;
                    tracker.record_bytes(&item.arcname, item.size);
                    flags.throttle_sync(item.size);
                    tracker.record_file_done(&item.arcname);
                }
            }
            builder
                .finish()
                .map_err(|e| format!("finishing tar: {e}"))?;
            Ok(())
        }
        other => Err(format!("unsupported archive format `{other}`")),
    })();

    match create_result {
        Ok(()) => {
            tracker.emit_done();
            Ok(FileTransferResult {
                transfer_id,
                created_paths: vec![display_path(dest)],
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: false,
            })
        }
        Err(e) if e == "cancelled" => {
            let _ = fs::remove_file(dest);
            tracker.emit_cancelled();
            Ok(archive_cancelled_result(transfer_id, &tracker))
        }
        Err(e) => {
            let _ = fs::remove_file(dest);
            Err(fail(&tracker, &e))
        }
    }
}

/// Lexically validate an archive member path and resolve it under
/// `dest`; `None` when it would escape (absolute, `..` above dest).
fn archive_safe_join(dest: &Path, member: &str) -> Option<PathBuf> {
    if member.is_empty() || member.contains('\0') {
        return None;
    }
    let mut out = dest.to_path_buf();
    for comp in Path::new(member).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn archive_extract(
    archive: &Path,
    dest_dir: &Path,
    flags: &TransferFlags,
    repo_id: String,
    transfer_id: String,
    sink: crate::file_transfer::ProgressSink,
) -> Result<FileTransferResult, String> {
    let lower = archive.to_string_lossy().to_lowercase();
    let is_zip = lower.ends_with(".zip");
    let is_targz = lower.ends_with(".tar.gz") || lower.ends_with(".tgz");
    let is_tar = lower.ends_with(".tar");
    if !is_zip && !is_targz && !is_tar {
        return Err(format!(
            "unsupported archive format (ZIP, tar, tar.gz only): `{}`",
            archive.display()
        ));
    }
    let mut tracker = ProgressTracker::new(
        transfer_id.clone(),
        repo_id,
        FileTransferDirection::WithinRepo,
        sink,
        display_path(dest_dir),
    );
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("creating destination `{}`: {e}", dest_dir.display()))?;
    let mut errors: Vec<String> = Vec::new();
    let mut created_tops: Vec<String> = Vec::new();
    let note_top = |member: &str, created_tops: &mut Vec<String>| {
        if let Some(first) = member.split('/').next() {
            if !first.is_empty() && !created_tops.iter().any(|t| t == first) {
                created_tops.push(first.to_string());
            }
        }
    };

    if is_zip {
        let file = fs::File::open(archive)
            .map_err(|e| format!("opening archive `{}`: {e}", archive.display()))?;
        let mut za = zip::ZipArchive::new(file)
            .map_err(|e| format!("reading zip `{}`: {e}", archive.display()))?;
        let total_files = za.len() as u64;
        let mut total_bytes: u64 = 0;
        for i in 0..za.len() {
            if let Ok(e) = za.by_index(i) {
                total_bytes += e.size();
            }
        }
        tracker.set_created_paths(created_tops.clone());
        tracker.begin_transfer(total_files, total_bytes, "extracting".to_string());
        for i in 0..za.len() {
            flags.wait_while_paused_sync();
            if flags.is_cancelled() {
                tracker.emit_cancelled();
                return Ok(archive_cancelled_result(transfer_id, &tracker));
            }
            let mut entry = match za.by_index(i) {
                Ok(e) => e,
                Err(e) => {
                    errors.push(format!("zip entry {i}: {e}"));
                    continue;
                }
            };
            let name = entry.name().to_string();
            note_top(&name, &mut created_tops);
            let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
                errors.push(format!("unsafe path in archive: `{name}`"));
                continue;
            };
            let out_path = dest_dir.join(&rel);
            if entry.is_dir() {
                if let Err(e) = fs::create_dir_all(&out_path) {
                    errors.push(format!("mkdir `{name}`: {e}"));
                }
                continue;
            }
            if let Some(parent) = out_path.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    errors.push(format!("mkdir parent of `{name}`: {e}"));
                    continue;
                }
            }
            let mode = entry.unix_mode();
            let mut writer = match fs::File::create(&out_path) {
                Ok(w) => w,
                Err(e) => {
                    errors.push(format!("creating `{name}`: {e}"));
                    continue;
                }
            };
            match archive_copy_chunked(&mut entry, &mut writer, flags, &mut tracker, &name) {
                Ok(CopyOutcome::Done) => {
                    drop(writer);
                    if let Some(m) = mode {
                        let _ = local_set_mode(&out_path, m);
                    }
                    tracker.record_file_done(&name);
                }
                Ok(CopyOutcome::Cancelled) => {
                    drop(writer);
                    let _ = fs::remove_file(&out_path);
                    tracker.emit_cancelled();
                    return Ok(archive_cancelled_result(transfer_id, &tracker));
                }
                Err(e) => {
                    drop(writer);
                    let _ = fs::remove_file(&out_path);
                    errors.push(e);
                }
            }
        }
    } else {
        let file = fs::File::open(archive)
            .map_err(|e| format!("opening archive `{}`: {e}", archive.display()))?;
        let reader: Box<dyn Read + Send> = if is_targz {
            Box::new(flate2::read::GzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let mut tar = tar::Archive::new(reader);
        // First pass totals are not available without consuming the
        // stream; progress is file-count based via a second open for
        // tar would double work — instead totals stay 0 and pct is
        // driven by files_completed/total_files once known from the
        // entry count pre-scan below.
        let mut members: Vec<(String, u64)> = Vec::new();
        {
            let file2 = fs::File::open(archive)
                .map_err(|e| format!("opening archive `{}`: {e}", archive.display()))?;
            let reader2: Box<dyn Read + Send> = if is_targz {
                Box::new(flate2::read::GzDecoder::new(file2))
            } else {
                Box::new(file2)
            };
            let mut prescan = tar::Archive::new(reader2);
            if let Ok(entries) = prescan.entries() {
                for e in entries.flatten() {
                    if let Ok(p) = e.path() {
                        members.push((
                            p.to_string_lossy().into_owned(),
                            e.header().size().unwrap_or(0),
                        ));
                    }
                }
            }
        }
        let total_bytes: u64 = members.iter().map(|(_, s)| *s).sum();
        tracker.begin_transfer(
            members.len() as u64,
            total_bytes,
            members
                .first()
                .map(|m| m.0.clone())
                .unwrap_or_else(|| "extracting".to_string()),
        );
        let dest_canon = dest_dir.to_path_buf();
        for entry in tar.entries().map_err(|e| format!("reading tar: {e}"))? {
            flags.wait_while_paused_sync();
            if flags.is_cancelled() {
                tracker.emit_cancelled();
                return Ok(archive_cancelled_result(transfer_id, &tracker));
            }
            let mut entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    errors.push(format!("tar entry: {e}"));
                    continue;
                }
            };
            let path_str = match entry.path() {
                Ok(p) => p.to_string_lossy().into_owned(),
                Err(e) => {
                    errors.push(format!("tar path: {e}"));
                    continue;
                }
            };
            note_top(&path_str, &mut created_tops);
            let Some(out_path) = archive_safe_join(&dest_canon, &path_str) else {
                errors.push(format!("unsafe path in archive: `{path_str}`"));
                continue;
            };
            let entry_type = entry.header().entry_type();
            match entry_type {
                tar::EntryType::Directory => {
                    if let Err(e) = fs::create_dir_all(&out_path) {
                        errors.push(format!("mkdir `{path_str}`: {e}"));
                    }
                }
                tar::EntryType::Regular | tar::EntryType::Continuous => {
                    if let Some(parent) = out_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let mut writer = match fs::File::create(&out_path) {
                        Ok(w) => w,
                        Err(e) => {
                            errors.push(format!("creating `{path_str}`: {e}"));
                            continue;
                        }
                    };
                    match archive_copy_chunked(
                        &mut entry,
                        &mut writer,
                        flags,
                        &mut tracker,
                        &path_str,
                    ) {
                        Ok(CopyOutcome::Done) => {
                            drop(writer);
                            if let Ok(m) = entry.header().mode() {
                                let _ = local_set_mode(&out_path, m);
                            }
                            tracker.record_file_done(&path_str);
                        }
                        Ok(CopyOutcome::Cancelled) => {
                            drop(writer);
                            let _ = fs::remove_file(&out_path);
                            tracker.emit_cancelled();
                            return Ok(archive_cancelled_result(transfer_id, &tracker));
                        }
                        Err(e) => {
                            drop(writer);
                            let _ = fs::remove_file(&out_path);
                            errors.push(e);
                        }
                    }
                }
                tar::EntryType::Symlink | tar::EntryType::Link => {
                    let target = entry
                        .header()
                        .link_name_bytes()
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default();
                    // Resolve the link target lexically under dest and
                    // refuse escapes.
                    let parent = out_path.parent().unwrap_or(&dest_canon).to_path_buf();
                    let resolved = if Path::new(&target).is_absolute() {
                        PathBuf::from(&target)
                    } else {
                        parent.join(&target)
                    };
                    let mut norm = PathBuf::new();
                    let mut escapes = false;
                    for comp in resolved.components() {
                        match comp {
                            Component::Normal(c) => norm.push(c),
                            Component::CurDir => {}
                            Component::RootDir => norm.push("/"),
                            Component::Prefix(p) => norm.push(p.as_os_str()),
                            Component::ParentDir => {
                                if !norm.pop() {
                                    escapes = true;
                                }
                            }
                        }
                    }
                    // The destination root itself is inside; anything
                    // lexically outside it is an escape. (Prefix
                    // compare on the normalized absolute-ish path.)
                    let dest_norm = {
                        let mut d = PathBuf::new();
                        for comp in dest_canon.components() {
                            match comp {
                                Component::Normal(c) => d.push(c),
                                Component::CurDir => {}
                                Component::RootDir => d.push("/"),
                                Component::Prefix(p) => d.push(p.as_os_str()),
                                Component::ParentDir => {
                                    d.pop();
                                }
                            }
                        }
                        d
                    };
                    if escapes || !norm.starts_with(&dest_norm) {
                        errors.push(format!(
                            "unsafe link target in archive: `{path_str}` -> `{target}`"
                        ));
                        continue;
                    }
                    if let Some(parent) = out_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    #[cfg(unix)]
                    {
                        let _ = fs::remove_file(&out_path);
                        if entry_type == tar::EntryType::Symlink {
                            if let Err(e) = std::os::unix::fs::symlink(&target, &out_path) {
                                errors.push(format!("symlink `{path_str}`: {e}"));
                            } else {
                                tracker.record_file_done(&path_str);
                            }
                        } else if let Err(e) = fs::hard_link(&norm, &out_path) {
                            errors.push(format!("hardlink `{path_str}`: {e}"));
                        } else {
                            tracker.record_file_done(&path_str);
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        errors.push(format!("link `{path_str}` unsupported on this platform"));
                    }
                }
                other => {
                    errors.push(format!(
                        "unsupported tar entry type {other:?} for `{path_str}`"
                    ));
                }
            }
        }
    }

    tracker.set_created_paths(
        created_tops
            .iter()
            .map(|t| display_path(&dest_dir.join(t)))
            .collect(),
    );
    if errors.is_empty() {
        tracker.emit_done();
        Ok(FileTransferResult {
            transfer_id,
            created_paths: created_tops
                .iter()
                .map(|t| display_path(&dest_dir.join(t)))
                .collect(),
            files_transferred: tracker.files_completed,
            bytes_transferred: tracker.bytes_transferred,
            cancelled: false,
        })
    } else {
        let shown: Vec<String> = errors.iter().take(3).cloned().collect();
        let msg = format!(
            "extraction finished with {} error(s): {}",
            errors.len(),
            shown.join("; ")
        );
        tracker.emit_failed(&msg);
        Err(msg)
    }
}

/// One member of an archive listing (`machine_archive_list`).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MachineArchiveEntry {
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

fn archive_list(path: &Path) -> Result<Vec<MachineArchiveEntry>, String> {
    let lower = path.to_string_lossy().to_lowercase();
    let mut out = Vec::new();
    if lower.ends_with(".zip") {
        let file = fs::File::open(path)
            .map_err(|e| format!("opening archive `{}`: {e}", path.display()))?;
        let mut za = zip::ZipArchive::new(file)
            .map_err(|e| format!("reading zip `{}`: {e}", path.display()))?;
        for i in 0..za.len() {
            let entry = za.by_index(i).map_err(|e| format!("zip entry {i}: {e}"))?;
            out.push(MachineArchiveEntry {
                name: entry.name().to_string(),
                size: entry.size(),
                is_dir: entry.is_dir(),
            });
        }
        return Ok(out);
    }
    let is_targz = lower.ends_with(".tar.gz") || lower.ends_with(".tgz");
    if !is_targz && !lower.ends_with(".tar") {
        return Err(format!(
            "unsupported archive format (ZIP, tar, tar.gz only): `{}`",
            path.display()
        ));
    }
    let file =
        fs::File::open(path).map_err(|e| format!("opening archive `{}`: {e}", path.display()))?;
    let reader: Box<dyn Read + Send> = if is_targz {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut tar = tar::Archive::new(reader);
    for entry in tar.entries().map_err(|e| format!("reading tar: {e}"))? {
        let entry = entry.map_err(|e| format!("tar entry: {e}"))?;
        out.push(MachineArchiveEntry {
            name: entry
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size: entry.header().size().unwrap_or(0),
            is_dir: entry.header().entry_type() == tar::EntryType::Directory,
        });
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_archive_list(
    archive_path: String,
) -> Result<Vec<MachineArchiveEntry>, String> {
    let path = resolve_local(&archive_path)?;
    tauri::async_runtime::spawn_blocking(move || archive_list(&path))
        .await
        .map_err(|e| format!("archive list failed: {e}"))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_archive_create(
    sources: Vec<String>,
    dest_archive: String,
    format: String,
    transfer_id: String,
    repo_id: String,
    app: AppHandle,
    transfers: State<'_, FileTransferRegistry>,
) -> Result<FileTransferResult, String> {
    let (flags, _guard) = transfers.register(&transfer_id);
    let src_paths: Vec<PathBuf> = sources
        .iter()
        .map(|s| resolve_local(s))
        .collect::<Result<_, _>>()?;
    let dest = resolve_local(&dest_archive)?;
    let sink = app_sink(app);
    tauri::async_runtime::spawn_blocking(move || {
        archive_create(
            &src_paths,
            &dest,
            &format,
            &flags,
            repo_id,
            transfer_id,
            sink,
        )
    })
    .await
    .map_err(|e| format!("archive failed: {e}"))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn machine_archive_extract(
    archive_path: String,
    dest_dir: String,
    transfer_id: String,
    repo_id: String,
    app: AppHandle,
    transfers: State<'_, FileTransferRegistry>,
) -> Result<FileTransferResult, String> {
    let (flags, _guard) = transfers.register(&transfer_id);
    let archive = resolve_local(&archive_path)?;
    let dest = resolve_local(&dest_dir)?;
    let sink = app_sink(app);
    tauri::async_runtime::spawn_blocking(move || {
        archive_extract(&archive, &dest, &flags, repo_id, transfer_id, sink)
    })
    .await
    .map_err(|e| format!("extract failed: {e}"))?
}

// -- Tests ----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_and_hash_commands_keep_chunk_buffers_off_the_stack() {
        // Tauri moves the entire command future through its async wrappers
        // even for local files. An inline SFTP buffer inflates both lanes.
        fn future_size<F>(
            _: impl FnOnce(MachineTarget, String, AppHandle, State<'static, DeviceRegistry>) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }

        for (name, bytes) in [
            ("read", future_size(machine_read_file)),
            ("hash", future_size(machine_hash_file)),
        ] {
            assert!(
                bytes < 32 * 1024,
                "{name} command future uses {bytes} bytes"
            );
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-machine-files-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalize_rejects_relative_and_resolves_dots() {
        assert!(normalize_absolute("relative/path").is_err());
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let joined = if cfg!(windows) {
            "C:\\a\\b\\..\\c"
        } else {
            "/a/b/../c"
        };
        let got = normalize_absolute(joined).unwrap();
        let want = if cfg!(windows) { "C:\\a\\c" } else { "/a/c" };
        assert_eq!(display_path(&got), want);
        let _ = root;
        assert!(normalize_abs_posix("/a/b/../c").unwrap() == "/a/c");
        assert!(normalize_abs_posix("relative").is_err());
        assert!(normalize_abs_posix("/a\\b").is_err());
    }

    #[test]
    fn local_list_stat_create_rename_delete_roundtrip() {
        let dir = scratch("roundtrip");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.txt"), b"hello").unwrap();
        fs::write(dir.join("b.txt"), b"world!").unwrap();

        let listing = local_list(&dir).unwrap();
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].kind, MachineEntryKind::Dir);

        let st = local_entry_info(&sub.join("a.txt")).unwrap();
        assert_eq!(st.size, Some(5));
        assert_eq!(st.name, "a.txt");

        let created = dir.join("new.txt");
        local_create(&created, NewEntryKind::File).unwrap();
        assert!(created.exists());
        assert!(local_create(&created, NewEntryKind::File).is_err());

        let moved = dir.join("moved.txt");
        local_rename(&created, &moved, false).unwrap();
        assert!(moved.exists() && !created.exists());
        assert!(local_rename(&moved, &sub.join("a.txt"), false).is_err());

        local_delete(&moved, false).unwrap();
        assert!(!moved.exists());
        assert!(local_delete(&sub, false).is_err());
        local_delete(&sub, true).unwrap();
        assert!(!sub.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_write_atomic_mtime_guard_and_hash() {
        let dir = scratch("atomic");
        let file = dir.join("f.txt");
        let info = local_write_atomic(&file, b"abc", Some(0), None).unwrap();
        assert_eq!(info.size, Some(3));
        // Stale expected mtime (0 = create-only) now refuses.
        assert!(local_write_atomic(&file, b"x", Some(0), None).is_err());
        let cur = info.modified_ms.unwrap();
        let info2 = local_write_atomic(&file, b"abcdef", Some(cur), None).unwrap();
        assert_eq!(info2.size, Some(6));
        assert_eq!(
            local_hash(&file).unwrap(),
            "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_names_the_content_kind_but_listings_do_not() {
        let dir = scratch("stat-kind");
        fs::write(
            dir.join("photo.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )
        .unwrap();
        fs::write(dir.join("notes.md"), b"# notes").unwrap();
        fs::write(dir.join("data.bin"), [0u8, 159, 146, 150]).unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();

        // A listing reports entry facts only: no per-entry head read.
        for entry in local_list(&dir).unwrap().entries {
            assert_eq!((entry.file_kind, entry.mime), (None, None));
        }

        let image = local_stat_info(&dir.join("photo.png")).unwrap();
        assert_eq!(
            (image.file_kind, image.mime.as_deref()),
            (Some(FileKind::Image), Some("image/png"))
        );
        let md = local_stat_info(&dir.join("notes.md")).unwrap();
        assert_eq!(
            (md.file_kind, md.mime.as_deref()),
            (Some(FileKind::Markdown), Some("text/markdown"))
        );
        let bin = local_stat_info(&dir.join("data.bin")).unwrap();
        assert_eq!(bin.file_kind, Some(FileKind::Binary));
        // A folder has no content kind.
        let folder = local_stat_info(&dir.join("sub")).unwrap();
        assert_eq!((folder.file_kind, folder.mime), (None, None));

        // The write result is a stat, so a saved file keeps its verdict.
        let saved = local_write_atomic(&dir.join("saved.md"), b"# new", Some(0), None).unwrap();
        assert_eq!(saved.file_kind, Some(FileKind::Markdown));

        // A link is its own kind; its target is never classified for it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("notes.md", dir.join("link.md")).unwrap();
            let link = local_stat_info(&dir.join("link.md")).unwrap();
            assert_eq!(link.file_kind, Some(FileKind::Symlink));
            assert_eq!(link.mime.as_deref(), Some(filekind::SYMLINK_MIME));
            assert_eq!(link.link_target.as_deref(), Some("notes.md"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_range_returns_bounded_slices_and_short_tails() {
        let dir = scratch("range");
        let file = dir.join("blob.bin");
        let body: Vec<u8> = (0u8..=99).collect();
        fs::write(&file, &body).unwrap();
        assert_eq!(local_read_range(&file, 10, 5).unwrap(), body[10..15]);
        // Past the end is empty; straddling it is a short tail.
        assert!(local_read_range(&file, 100, 16).unwrap().is_empty());
        assert_eq!(local_read_range(&file, 97, 16).unwrap(), body[97..]);
        // Any offset is fine, and the page size is clamped to the file.
        assert!(local_read_range(&file, u64::MAX, 16).unwrap().is_empty());
        assert_eq!(local_read_range(&file, 0, usize::MAX).unwrap(), body);
        assert!(local_read_range(&dir, 0, 16).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    fn null_sink() -> crate::file_transfer::ProgressSink {
        Arc::new(|_| {})
    }

    #[test]
    fn zip_create_extract_roundtrip_and_traversal_rejected() {
        let dir = scratch("zip");
        let src = dir.join("tree");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"alpha").unwrap();
        fs::write(src.join("sub/b.bin"), [3u8; 40_000]).unwrap();
        let archive = dir.join("tree.zip");
        let flags = TransferFlags::new();
        let res = archive_create(
            &[src],
            &archive,
            "zip",
            &flags,
            "repo-1".to_string(),
            "tx-zip".to_string(),
            null_sink(),
        )
        .unwrap();
        assert!(!res.cancelled);
        assert!(archive.exists());

        let out = dir.join("out");
        let res = archive_extract(
            &archive,
            &out,
            &flags,
            "repo-1".to_string(),
            "tx-zip-out".to_string(),
            null_sink(),
        )
        .unwrap();
        assert_eq!(std::fs::read(out.join("tree/a.txt")).unwrap(), b"alpha");
        assert_eq!(
            std::fs::read(out.join("tree/sub/b.bin")).unwrap().len(),
            40_000
        );
        assert_eq!(res.created_paths.len(), 1);

        // A hand-built zip with a traversal member: extraction reports
        // an error and writes nothing outside the destination.
        let evil = dir.join("evil.zip");
        {
            let file = fs::File::create(&evil).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../escape.txt", opts).unwrap();
            use std::io::Write as _;
            zw.write_all(b"evil").unwrap();
            zw.start_file("ok.txt", opts).unwrap();
            zw.write_all(b"fine").unwrap();
            zw.finish().unwrap();
        }
        let out2 = dir.join("out2");
        let err = archive_extract(
            &evil,
            &out2,
            &flags,
            "repo-1".to_string(),
            "tx-evil".to_string(),
            null_sink(),
        )
        .unwrap_err();
        assert!(err.contains("unsafe path"), "{err}");
        assert!(!dir.join("escape.txt").exists());
        assert_eq!(std::fs::read(out2.join("ok.txt")).unwrap(), b"fine");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn targz_create_extract_roundtrip() {
        let dir = scratch("targz");
        let src = dir.join("pkg");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("main.txt"), b"payload").unwrap();
        let archive = dir.join("pkg.tar.gz");
        let flags = TransferFlags::new();
        archive_create(
            &[src],
            &archive,
            "tar.gz",
            &flags,
            "repo-1".to_string(),
            "tx-tgz".to_string(),
            null_sink(),
        )
        .unwrap();
        let out = dir.join("out");
        archive_extract(
            &archive,
            &out,
            &flags,
            "repo-1".to_string(),
            "tx-tgz-out".to_string(),
            null_sink(),
        )
        .unwrap();
        assert_eq!(std::fs::read(out.join("pkg/main.txt")).unwrap(), b"payload");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_icacls_output_extracts_principals_rights_flags() {
        let out = "C:\\data\\file.txt\r\n\
            NT AUTHORITY\\SYSTEM:(I)(F)\r\n\
            BUILTIN\\Administrators:(I)(F)\r\n\
            DESKTOP-1\\raul:(OI)(CI)(M)\r\n\
            Everyone:(DENY)(W)\r\n\
            BUILTIN\\Users:(RX)\r\n\
            \r\n\
            Successfully processed 1 files; Failed processing 0 files\r\n";
        let entries = parse_icacls_output(out);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].principal, "NT AUTHORITY\\SYSTEM");
        assert_eq!(entries[0].rights, "F");
        assert!(entries[0].inherited);
        assert!(!entries[0].deny);
        assert_eq!(entries[2].principal, "DESKTOP-1\\raul");
        assert_eq!(entries[2].rights, "M");
        assert!(!entries[2].inherited);
        assert_eq!(entries[3].principal, "Everyone");
        assert_eq!(entries[3].rights, "W");
        assert!(entries[3].deny);
        assert_eq!(entries[4].rights, "RX");
        assert!(!entries[4].deny && !entries[4].inherited);

        // Validation rejects path-like principals and bad rights.
        assert!(acl_validate_principal("user").is_ok());
        assert!(acl_validate_principal("").is_err());
        assert!(acl_validate_principal("a:(F)").is_err());
        assert!(acl_validate_rights("rx").unwrap() == "RX");
        assert!(acl_validate_rights("Q").is_err());
    }
}
