//! Streaming file & directory copy/paste transfers for the Files panel:
//!
//! - **ToRepo** (`repo_import_entries`): copies files and directories from the
//!   user's local machine into a local or remote (SFTP) repository.
//! - **FromRepo** (`repo_export_entries`): copies files and directories from a
//!   local or remote (SFTP) repository to a folder on the user's local machine.
//! - **WithinRepo** (`repo_copy_entries`): copies files and directories within
//!   a repository or across two open repositories (local↔local, local↔remote,
//!   remote↔remote).
//!
//! Large files and deep directory trees are scanned first to determine total
//! bytes and file counts, then streamed in fixed-size chunks (256 KiB local,
//! 128 KiB SFTP) while emitting throttled `file-transfer-progress` events with
//! exact transferred bytes, total bytes, file count, and completion percentage
//! (`0..=100`). Every transfer registers a cooperative cancel token in
//! [`FileTransferRegistry`] so the user can abort mid-flight via
//! [`file_transfer_cancel`].

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use ts_rs::TS;

use crate::engine::types::RepoId;
use crate::remote::transport::DeviceSession;
use crate::remote::workspace::validate_rel_posix;
use crate::repo::{RepoHandle, RepoManager};
use crate::workspace::validate_rel_path;

/// Event name for streaming transfer progress updates.
pub const FILE_TRANSFER_PROGRESS_EVENT: &str = "file-transfer-progress";

/// Chunk size for local filesystem copies (256 KiB).
const LOCAL_CHUNK_BYTES: usize = 256 * 1024;
/// Chunk size for SFTP streaming reads/writes (128 KiB).
const SFTP_CHUNK_BYTES: usize = 128 * 1024;
/// Minimum interval between non-terminal progress events.
const PROGRESS_THROTTLE_MS: u64 = 60;
/// Maximum directory recursion depth (symlink / pathological tree guard).
const MAX_WALK_DEPTH: usize = 64;
/// Maximum collision suffixes tried for [`ConflictPolicy::Rename`].
const MAX_RENAME_ATTEMPTS: usize = 10_000;

// ---------------------------------------------------------------------------
// IPC DTOs (exported to TypeScript via ts-rs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
pub enum FileTransferDirection {
    ToRepo,
    FromRepo,
    WithinRepo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum FileTransferPhase {
    Scanning,
    Transferring,
    Done,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    Rename,
    Overwrite,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[ts(export)]
pub struct FileTransferProgress {
    pub transfer_id: String,
    pub repo_id: String,
    pub direction: FileTransferDirection,
    pub phase: FileTransferPhase,
    pub current_file: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub files_completed: u64,
    pub total_files: u64,
    /// Completion percentage (`0.0..=100.0`), or `null` during initial scan.
    pub pct: Option<f64>,
    pub done: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct FileTransferResult {
    pub transfer_id: String,
    pub created_paths: Vec<String>,
    pub files_transferred: u64,
    pub bytes_transferred: u64,
    pub cancelled: bool,
}

// ---------------------------------------------------------------------------
// Cancellation registry
// ---------------------------------------------------------------------------

/// Managed Tauri state tracking active transfers' cooperative cancel flags.
#[derive(Default)]
pub struct FileTransferRegistry {
    active: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

struct TransferGuard {
    active: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    transfer_id: String,
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        self.active.lock().remove(&self.transfer_id);
    }
}

impl FileTransferRegistry {
    fn register(&self, transfer_id: &str) -> (Arc<AtomicBool>, TransferGuard) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.active
            .lock()
            .insert(transfer_id.to_owned(), Arc::clone(&cancel));
        let guard = TransferGuard {
            active: Arc::clone(&self.active),
            transfer_id: transfer_id.to_owned(),
        };
        (cancel, guard)
    }

    pub fn cancel(&self, transfer_id: &str) -> bool {
        if let Some(flag) = self.active.lock().get(transfer_id) {
            flag.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Progress reporting
// ---------------------------------------------------------------------------

pub(crate) type ProgressSink = Arc<dyn Fn(&FileTransferProgress) + Send + Sync>;

fn app_sink(app: tauri::AppHandle) -> ProgressSink {
    Arc::new(move |event: &FileTransferProgress| {
        if let Err(err) = app.emit(FILE_TRANSFER_PROGRESS_EVENT, event) {
            tracing::warn!(
                transfer_id = %event.transfer_id,
                error = %err,
                "emit file-transfer-progress failed"
            );
        }
    })
}

struct ProgressTracker {
    transfer_id: String,
    repo_id: String,
    direction: FileTransferDirection,
    sink: ProgressSink,
    last_emit: Option<Instant>,
    bytes_transferred: u64,
    total_bytes: u64,
    files_completed: u64,
    total_files: u64,
    current_file: String,
}

impl ProgressTracker {
    fn new(
        transfer_id: String,
        repo_id: String,
        direction: FileTransferDirection,
        sink: ProgressSink,
    ) -> Self {
        Self {
            transfer_id,
            repo_id,
            direction,
            sink,
            last_emit: None,
            bytes_transferred: 0,
            total_bytes: 0,
            files_completed: 0,
            total_files: 0,
            current_file: String::new(),
        }
    }

    fn compute_pct(&self) -> f64 {
        if self.total_bytes > 0 {
            ((self.bytes_transferred as f64 / self.total_bytes as f64) * 100.0).clamp(0.0, 100.0)
        } else if self.total_files > 0 {
            ((self.files_completed as f64 / self.total_files as f64) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    }

    fn emit_scanning(&self, label: &str) {
        let ev = FileTransferProgress {
            transfer_id: self.transfer_id.clone(),
            repo_id: self.repo_id.clone(),
            direction: self.direction,
            phase: FileTransferPhase::Scanning,
            current_file: label.to_owned(),
            bytes_transferred: 0,
            total_bytes: 0,
            files_completed: 0,
            total_files: 0,
            pct: None,
            done: false,
            error: None,
        };
        (self.sink)(&ev);
    }

    fn begin_transfer(&mut self, total_files: u64, total_bytes: u64, first_file: String) {
        self.total_files = total_files;
        self.total_bytes = total_bytes;
        self.current_file = first_file;
        self.last_emit = Some(Instant::now());
        let ev = FileTransferProgress {
            transfer_id: self.transfer_id.clone(),
            repo_id: self.repo_id.clone(),
            direction: self.direction,
            phase: FileTransferPhase::Transferring,
            current_file: self.current_file.clone(),
            bytes_transferred: self.bytes_transferred,
            total_bytes: self.total_bytes,
            files_completed: self.files_completed,
            total_files: self.total_files,
            pct: Some(self.compute_pct()),
            done: false,
            error: None,
        };
        (self.sink)(&ev);
    }

    fn record_bytes(&mut self, current_file: &str, delta: u64) {
        self.bytes_transferred = self.bytes_transferred.saturating_add(delta);
        if self.current_file != current_file {
            self.current_file = current_file.to_owned();
        }
        self.emit_throttled();
    }

    fn record_file_done(&mut self, current_file: &str) {
        self.files_completed = self.files_completed.saturating_add(1);
        if self.current_file != current_file {
            self.current_file = current_file.to_owned();
        }
        self.emit_throttled();
    }

    fn emit_throttled(&mut self) {
        let now = Instant::now();
        let should_emit = match self.last_emit {
            None => {
                self.last_emit = Some(now);
                true
            }
            Some(prev) if now.duration_since(prev).as_millis() as u64 >= PROGRESS_THROTTLE_MS => {
                self.last_emit = Some(now);
                true
            }
            _ => false,
        };
        if !should_emit {
            return;
        }
        let ev = FileTransferProgress {
            transfer_id: self.transfer_id.clone(),
            repo_id: self.repo_id.clone(),
            direction: self.direction,
            phase: FileTransferPhase::Transferring,
            current_file: self.current_file.clone(),
            bytes_transferred: self.bytes_transferred,
            total_bytes: self.total_bytes,
            files_completed: self.files_completed,
            total_files: self.total_files,
            pct: Some(self.compute_pct()),
            done: false,
            error: None,
        };
        (self.sink)(&ev);
    }

    fn emit_done(&self) {
        let ev = FileTransferProgress {
            transfer_id: self.transfer_id.clone(),
            repo_id: self.repo_id.clone(),
            direction: self.direction,
            phase: FileTransferPhase::Done,
            current_file: self.current_file.clone(),
            bytes_transferred: self.bytes_transferred,
            total_bytes: self.total_bytes,
            files_completed: self.files_completed,
            total_files: self.total_files,
            pct: Some(100.0),
            done: true,
            error: None,
        };
        (self.sink)(&ev);
    }

    fn emit_cancelled(&self) {
        let ev = FileTransferProgress {
            transfer_id: self.transfer_id.clone(),
            repo_id: self.repo_id.clone(),
            direction: self.direction,
            phase: FileTransferPhase::Cancelled,
            current_file: self.current_file.clone(),
            bytes_transferred: self.bytes_transferred,
            total_bytes: self.total_bytes,
            files_completed: self.files_completed,
            total_files: self.total_files,
            pct: Some(self.compute_pct()),
            done: true,
            error: Some("Transfer cancelled".to_owned()),
        };
        (self.sink)(&ev);
    }

    fn emit_failed(&self, err: &str) {
        let ev = FileTransferProgress {
            transfer_id: self.transfer_id.clone(),
            repo_id: self.repo_id.clone(),
            direction: self.direction,
            phase: FileTransferPhase::Failed,
            current_file: self.current_file.clone(),
            bytes_transferred: self.bytes_transferred,
            total_bytes: self.total_bytes,
            files_completed: self.files_completed,
            total_files: self.total_files,
            pct: Some(self.compute_pct()),
            done: true,
            error: Some(err.to_owned()),
        };
        (self.sink)(&ev);
    }
}

// ---------------------------------------------------------------------------
// Path, naming & safety helpers
// ---------------------------------------------------------------------------

fn contains_git_component(path: &str) -> bool {
    path.split(['/', '\\']).any(|c| c == ".git")
}

fn posix_join(base: &str, child: &str) -> String {
    if base.is_empty() {
        child.to_owned()
    } else if child.is_empty() {
        base.to_owned()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            child.trim_start_matches('/')
        )
    }
}

fn posix_file_name(path: &str) -> Option<&str> {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
}

/// Split a filename into `(stem, ext_with_dot)` for `ConflictPolicy::Rename`.
/// Dotfiles like `.env` or `.gitignore` have no extension (dot at index 0),
/// and directories never split on dots (`v1.0` -> `v1.0 copy`).
pub(crate) fn split_name_for_copy(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        return (name, "");
    }
    match name.rfind('.') {
        Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

/// Produce a non-colliding entry name given an existence predicate:
/// `name` -> `name copy` -> `name copy 2` -> `name copy 3` …
pub(crate) fn resolve_conflict_name<F>(
    name: &str,
    is_dir: bool,
    policy: ConflictPolicy,
    mut exists: F,
) -> Result<String, String>
where
    F: FnMut(&str) -> Result<bool, String>,
{
    if !exists(name)? {
        return Ok(name.to_owned());
    }
    match policy {
        ConflictPolicy::Overwrite => Ok(name.to_owned()),
        ConflictPolicy::Fail => Err(format!("`{name}` already exists at destination")),
        ConflictPolicy::Rename => {
            let (stem, ext) = split_name_for_copy(name, is_dir);
            let first = format!("{stem} copy{ext}");
            if !exists(&first)? {
                return Ok(first);
            }
            for n in 2..=MAX_RENAME_ATTEMPTS {
                let candidate = format!("{stem} copy {n}{ext}");
                if !exists(&candidate)? {
                    return Ok(candidate);
                }
            }
            Err(format!(
                "could not find a unique name for `{name}` after {MAX_RENAME_ATTEMPTS} attempts"
            ))
        }
    }
}

/// Async variant of [`resolve_conflict_name`] for SFTP destinations.
async fn resolve_conflict_name_async<F, Fut>(
    name: &str,
    is_dir: bool,
    policy: ConflictPolicy,
    mut exists: F,
) -> Result<String, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
{
    if !exists(name.to_owned()).await? {
        return Ok(name.to_owned());
    }
    match policy {
        ConflictPolicy::Overwrite => Ok(name.to_owned()),
        ConflictPolicy::Fail => Err(format!("`{name}` already exists at destination")),
        ConflictPolicy::Rename => {
            let (stem, ext) = split_name_for_copy(name, is_dir);
            let first = format!("{stem} copy{ext}");
            if !exists(first.clone()).await? {
                return Ok(first);
            }
            for n in 2..=MAX_RENAME_ATTEMPTS {
                let candidate = format!("{stem} copy {n}{ext}");
                if !exists(candidate.clone()).await? {
                    return Ok(candidate);
                }
            }
            Err(format!(
                "could not find a unique name for `{name}` after {MAX_RENAME_ATTEMPTS} attempts"
            ))
        }
    }
}

/// Guard against copying a local directory into itself (or onto itself).
fn check_local_self_copy(src: &Path, dst: &Path) -> Result<(), String> {
    let Ok(canon_src) = src.canonicalize() else {
        return Ok(());
    };
    let canon_dst = if dst.exists() {
        dst.canonicalize().ok()
    } else {
        dst.parent()
            .and_then(|p| p.canonicalize().ok())
            .zip(dst.file_name())
            .map(|(parent, name)| parent.join(name))
    };
    if let Some(canon_dst) = canon_dst {
        if canon_dst == canon_src || canon_dst.starts_with(&canon_src) {
            return Err(format!(
                "cannot copy directory `{}` into itself",
                src.display()
            ));
        }
    }
    Ok(())
}

/// Guard against copying a remote POSIX directory into itself on the same host.
fn check_posix_self_copy(src_abs: &str, dst_abs: &str) -> Result<(), String> {
    let src_clean = src_abs.trim_end_matches('/');
    let dst_clean = dst_abs.trim_end_matches('/');
    if dst_clean == src_clean || dst_clean.starts_with(&format!("{src_clean}/")) {
        return Err(format!("cannot copy directory `{src_clean}` into itself"));
    }
    Ok(())
}

fn validate_local_dest_dir(root: &Path, dest_dir: &str) -> Result<PathBuf, String> {
    if contains_git_component(dest_dir) {
        return Err(format!("refusing to copy inside `.git`: `{dest_dir}`"));
    }
    if dest_dir.is_empty() {
        Ok(root.to_path_buf())
    } else {
        validate_rel_path(root, dest_dir)
    }
}

fn validate_remote_dest_dir(root: &str, dest_dir: &str) -> Result<(String, String), String> {
    let rel = validate_rel_posix(dest_dir)?;
    if contains_git_component(&rel) {
        return Err(format!("refusing to copy inside `.git`: `{rel}`"));
    }
    Ok((rel.clone(), posix_join(root, &rel)))
}

fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// Local -> Local chunked transfer (covers Local Import, Local Export, Local->Local Copy)
// ---------------------------------------------------------------------------

struct LocalCopyFile {
    src: PathBuf,
    dst: PathBuf,
    display_name: String,
    size: u64,
    permissions: Option<std::fs::Permissions>,
}

struct LocalCopyPlan {
    dirs: Vec<PathBuf>,
    files: Vec<LocalCopyFile>,
    total_bytes: u64,
    created_paths: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn collect_local_dir_entries(
    src_dir: &Path,
    dst_dir: &Path,
    display_prefix: &str,
    skip_git: bool,
    depth: usize,
    cancel: &AtomicBool,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<LocalCopyFile>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if is_cancelled(cancel) {
        return Err("cancelled".to_owned());
    }
    if depth > MAX_WALK_DEPTH {
        return Err(format!(
            "directory nesting exceeds {MAX_WALK_DEPTH} levels at `{display_prefix}`"
        ));
    }
    dirs.push(dst_dir.to_path_buf());
    let read_dir =
        std::fs::read_dir(src_dir).map_err(|e| format!("reading `{}`: {e}", src_dir.display()))?;
    let mut entries: Vec<_> = read_dir
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("reading `{}`: {e}", src_dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        if is_cancelled(cancel) {
            return Err("cancelled".to_owned());
        }
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if skip_git && name == ".git" {
            continue;
        }
        let child_src = entry.path();
        let child_dst = dst_dir.join(&name_os);
        let child_display = posix_join(display_prefix, &name);
        let sym_meta = std::fs::symlink_metadata(&child_src)
            .map_err(|e| format!("stat `{}`: {e}", child_src.display()))?;
        if sym_meta.file_type().is_symlink() {
            // Follow symlinks to files, but skip symlinked directories to avoid cycles.
            if let Ok(target_meta) = std::fs::metadata(&child_src) {
                if target_meta.is_file() {
                    let size = target_meta.len();
                    *total_bytes = total_bytes.saturating_add(size);
                    files.push(LocalCopyFile {
                        src: child_src,
                        dst: child_dst,
                        display_name: child_display,
                        size,
                        permissions: Some(target_meta.permissions()),
                    });
                }
            }
            continue;
        }
        if sym_meta.is_dir() {
            collect_local_dir_entries(
                &child_src,
                &child_dst,
                &child_display,
                skip_git,
                depth + 1,
                cancel,
                dirs,
                files,
                total_bytes,
            )?;
        } else if sym_meta.is_file() {
            let size = sym_meta.len();
            *total_bytes = total_bytes.saturating_add(size);
            files.push(LocalCopyFile {
                src: child_src,
                dst: child_dst,
                display_name: child_display,
                size,
                permissions: Some(sym_meta.permissions()),
            });
        }
    }
    Ok(())
}

/// Plan and execute a chunked local filesystem copy with progress and cancellation.
///
/// `dest_repo_root` is `Some(root)` when copying into a repository (returns
/// repo-relative paths and guards `.git`), or `None` when exporting to an
/// arbitrary local machine folder (returns absolute paths).
#[allow(clippy::too_many_arguments)]
pub(crate) fn copy_local_to_local_sync(
    sources: &[PathBuf],
    dest_dir: &Path,
    dest_repo_root: Option<&Path>,
    policy: ConflictPolicy,
    transfer_id: String,
    repo_id: String,
    direction: FileTransferDirection,
    cancel: Arc<AtomicBool>,
    sink: ProgressSink,
) -> Result<FileTransferResult, String> {
    let mut tracker = ProgressTracker::new(transfer_id.clone(), repo_id, direction, sink);
    if sources.is_empty() {
        return Err("no files or folders selected".to_owned());
    }
    if !dest_dir.exists() {
        std::fs::create_dir_all(dest_dir)
            .map_err(|e| format!("creating destination `{}`: {e}", dest_dir.display()))?;
    } else if !dest_dir.is_dir() {
        return Err(format!(
            "destination is not a directory: `{}`",
            dest_dir.display()
        ));
    }

    let first_label = sources
        .first()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "files".to_owned());
    tracker.emit_scanning(&first_label);

    let skip_git = dest_repo_root.is_some();
    let plan = match build_local_plan(sources, dest_dir, dest_repo_root, policy, skip_git, &cancel)
    {
        Ok(plan) => plan,
        Err(err) if err == "cancelled" => {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths: Vec::new(),
                files_transferred: 0,
                bytes_transferred: 0,
                cancelled: true,
            });
        }
        Err(err) => {
            tracker.emit_failed(&err);
            return Err(err);
        }
    };

    let first_file = plan
        .files
        .first()
        .map(|f| f.display_name.clone())
        .unwrap_or(first_label);
    tracker.begin_transfer(plan.files.len() as u64, plan.total_bytes, first_file);

    let mut ensured_parents: HashSet<PathBuf> = HashSet::with_capacity(plan.dirs.len());
    for dir in &plan.dirs {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths: plan.created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        if let Err(err) = std::fs::create_dir_all(dir) {
            let msg = format!("creating directory `{}`: {err}", dir.display());
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        ensured_parents.insert(dir.clone());
    }

    let mut buf = vec![0u8; LOCAL_CHUNK_BYTES];
    for file in &plan.files {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths: plan.created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        if let Some(parent) = file.dst.parent() {
            if ensured_parents.insert(parent.to_path_buf()) {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    let msg = format!("creating directory `{}`: {err}", parent.display());
                    tracker.emit_failed(&msg);
                    return Err(msg);
                }
            }
        }
        let mut reader = match std::fs::File::open(&file.src) {
            Ok(f) => f,
            Err(err) => {
                let msg = format!("opening `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let mut writer = match std::fs::File::create(&file.dst) {
            Ok(f) => f,
            Err(err) => {
                let msg = format!("creating `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        // Preserve executable bit / file permissions captured during planning.
        let src_perms = file.permissions.clone();

        loop {
            if is_cancelled(&cancel) {
                drop(writer);
                let _ = std::fs::remove_file(&file.dst);
                tracker.emit_cancelled();
                return Ok(FileTransferResult {
                    transfer_id,
                    created_paths: plan.created_paths,
                    files_transferred: tracker.files_completed,
                    bytes_transferred: tracker.bytes_transferred,
                    cancelled: true,
                });
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    drop(writer);
                    let _ = std::fs::remove_file(&file.dst);
                    let msg = format!("reading `{}`: {err}", file.display_name);
                    tracker.emit_failed(&msg);
                    return Err(msg);
                }
            };
            if let Err(err) = writer.write_all(&buf[..n]) {
                drop(writer);
                let _ = std::fs::remove_file(&file.dst);
                let msg = format!("writing `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
            tracker.record_bytes(&file.display_name, n as u64);
        }
        if let Err(err) = writer.flush() {
            let msg = format!("flushing `{}`: {err}", file.display_name);
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        drop(writer);
        if let Some(perms) = src_perms {
            let _ = std::fs::set_permissions(&file.dst, perms);
        }
        let _ = file.size;
        tracker.record_file_done(&file.display_name);
    }

    tracker.emit_done();
    Ok(FileTransferResult {
        transfer_id,
        created_paths: plan.created_paths,
        files_transferred: tracker.files_completed,
        bytes_transferred: tracker.bytes_transferred,
        cancelled: false,
    })
}

fn build_local_plan(
    sources: &[PathBuf],
    dest_dir: &Path,
    dest_repo_root: Option<&Path>,
    policy: ConflictPolicy,
    skip_git: bool,
    cancel: &AtomicBool,
) -> Result<LocalCopyPlan, String> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut created_paths = Vec::new();
    let mut reserved_names = std::collections::HashSet::new();

    for src in sources {
        if is_cancelled(cancel) {
            return Err("cancelled".to_owned());
        }
        let meta = std::fs::metadata(src)
            .map_err(|e| format!("source `{}` not accessible: {e}", src.display()))?;
        let raw_name = src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("invalid source path: `{}`", src.display()))?;
        if skip_git && raw_name == ".git" {
            return Err("refusing to copy `.git` metadata directory into repository".to_owned());
        }
        let is_dir = meta.is_dir();
        let target_name = resolve_conflict_name(&raw_name, is_dir, policy, |candidate| {
            Ok(reserved_names.contains(candidate) || dest_dir.join(candidate).exists())
        })?;
        reserved_names.insert(target_name.clone());
        let target_path = dest_dir.join(&target_name);
        if is_dir {
            check_local_self_copy(src, &target_path)?;
            collect_local_dir_entries(
                src,
                &target_path,
                &target_name,
                skip_git,
                0,
                cancel,
                &mut dirs,
                &mut files,
                &mut total_bytes,
            )?;
        } else if meta.is_file() {
            let size = meta.len();
            total_bytes = total_bytes.saturating_add(size);
            files.push(LocalCopyFile {
                src: src.clone(),
                dst: target_path.clone(),
                display_name: target_name.clone(),
                size,
                permissions: Some(meta.permissions()),
            });
        } else {
            return Err(format!("unsupported entry type at `{}`", src.display()));
        }

        let created = match dest_repo_root {
            Some(root) => target_path
                .strip_prefix(root)
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| target_name.clone()),
            None => target_path.to_string_lossy().into_owned(),
        };
        created_paths.push(created);
    }

    Ok(LocalCopyPlan {
        dirs,
        files,
        total_bytes,
        created_paths,
    })
}

// ---------------------------------------------------------------------------
// SFTP helpers for remote repositories
// ---------------------------------------------------------------------------

async fn sftp_exists(sftp: &russh_sftp::client::SftpSession, abs: &str) -> bool {
    sftp.metadata(abs).await.is_ok()
}

/// Read the entry names of a remote directory in 1 SFTP RTT.
/// Returns `None` on error so callers can fall back to per-path `sftp_exists`.
/// Broken symlinks returned by `read_dir` are included in the set so they are
/// treated as collisions rather than clobbered.
async fn sftp_read_dir_names(
    sftp: &russh_sftp::client::SftpSession,
    abs: &str,
) -> Option<HashSet<String>> {
    let read_dir = sftp.read_dir(abs).await.ok()?;
    Some(read_dir.into_iter().map(|e| e.file_name()).collect())
}

async fn ensure_sftp_dir(
    sftp: &russh_sftp::client::SftpSession,
    root: &str,
    rel: &str,
    ensured: &mut HashSet<String>,
) -> Result<(), String> {
    if rel.is_empty() {
        return Ok(());
    }
    let mut cur = root.trim_end_matches('/').to_owned();
    for comp in rel.split('/').filter(|c| !c.is_empty()) {
        cur.push('/');
        cur.push_str(comp);
        if ensured.contains(&cur) {
            continue;
        }
        if !sftp_exists(sftp, &cur).await {
            if let Err(err) = sftp.create_dir(&cur).await {
                if !sftp_exists(sftp, &cur).await {
                    return Err(format!("creating remote dir `{rel}`: {err}"));
                }
            }
        }
        ensured.insert(cur.clone());
    }
    Ok(())
}

struct RemoteUploadFile {
    local_src: PathBuf,
    remote_abs: String,
    display_name: String,
}

#[allow(clippy::too_many_arguments)]
fn collect_local_for_upload(
    src_dir: &Path,
    remote_dir_rel: &str,
    remote_root: &str,
    display_prefix: &str,
    depth: usize,
    cancel: &AtomicBool,
    dirs: &mut Vec<String>,
    files: &mut Vec<RemoteUploadFile>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if is_cancelled(cancel) {
        return Err("cancelled".to_owned());
    }
    if depth > MAX_WALK_DEPTH {
        return Err(format!(
            "directory nesting exceeds {MAX_WALK_DEPTH} levels at `{display_prefix}`"
        ));
    }
    dirs.push(remote_dir_rel.to_owned());
    let read_dir =
        std::fs::read_dir(src_dir).map_err(|e| format!("reading `{}`: {e}", src_dir.display()))?;
    let mut entries: Vec<_> = read_dir
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("reading `{}`: {e}", src_dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        if is_cancelled(cancel) {
            return Err("cancelled".to_owned());
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let child_src = entry.path();
        let child_rel = posix_join(remote_dir_rel, &name);
        let child_display = posix_join(display_prefix, &name);
        let sym_meta = std::fs::symlink_metadata(&child_src)
            .map_err(|e| format!("stat `{}`: {e}", child_src.display()))?;
        if sym_meta.file_type().is_symlink() {
            if let Ok(target_meta) = std::fs::metadata(&child_src) {
                if target_meta.is_file() {
                    *total_bytes = total_bytes.saturating_add(target_meta.len());
                    files.push(RemoteUploadFile {
                        local_src: child_src,
                        remote_abs: posix_join(remote_root, &child_rel),
                        display_name: child_display,
                    });
                }
            }
            continue;
        }
        if sym_meta.is_dir() {
            collect_local_for_upload(
                &child_src,
                &child_rel,
                remote_root,
                &child_display,
                depth + 1,
                cancel,
                dirs,
                files,
                total_bytes,
            )?;
        } else if sym_meta.is_file() {
            *total_bytes = total_bytes.saturating_add(sym_meta.len());
            files.push(RemoteUploadFile {
                local_src: child_src,
                remote_abs: posix_join(remote_root, &child_rel),
                display_name: child_display,
            });
        }
    }
    Ok(())
}

/// Upload local files/directories to a remote repository over SFTP with
/// streaming chunk progress.
#[allow(clippy::too_many_arguments)]
async fn upload_local_to_remote(
    sources: Vec<PathBuf>,
    session: Arc<DeviceSession>,
    remote_root: String,
    dest_dir_rel: String,
    policy: ConflictPolicy,
    transfer_id: String,
    repo_id: String,
    direction: FileTransferDirection,
    cancel: Arc<AtomicBool>,
    sink: ProgressSink,
) -> Result<FileTransferResult, String> {
    let mut tracker = ProgressTracker::new(transfer_id.clone(), repo_id, direction, sink);
    if sources.is_empty() {
        return Err("no files or folders selected".to_owned());
    }
    let first_label = sources
        .first()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "files".to_owned());
    tracker.emit_scanning(&first_label);

    let sftp = match session.sftp().await {
        Ok(s) => s,
        Err(err) => {
            session.sftp_invalidate();
            tracker.emit_failed(&err);
            return Err(err);
        }
    };

    let mut ensured_dirs: HashSet<String> = HashSet::new();
    if let Err(err) = ensure_sftp_dir(&sftp, &remote_root, &dest_dir_rel, &mut ensured_dirs).await {
        session.sftp_invalidate();
        tracker.emit_failed(&err);
        return Err(err);
    }

    let dest_abs = posix_join(&remote_root, &dest_dir_rel);
    let existing_names = sftp_read_dir_names(&sftp, &dest_abs).await;
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut created_paths = Vec::new();
    let mut reserved_names = std::collections::HashSet::new();

    for src in &sources {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths: Vec::new(),
                files_transferred: 0,
                bytes_transferred: 0,
                cancelled: true,
            });
        }
        let meta = match std::fs::metadata(src) {
            Ok(m) => m,
            Err(e) => {
                let msg = format!("source `{}` not accessible: {e}", src.display());
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let raw_name = match src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
        {
            Some(n) => n,
            None => {
                let msg = format!("invalid source path: `{}`", src.display());
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        if raw_name == ".git" {
            let msg = "refusing to copy `.git` metadata directory into repository".to_owned();
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        let is_dir = meta.is_dir();
        let target_name =
            match resolve_conflict_name_async(&raw_name, is_dir, policy, |candidate| {
                let sftp = Arc::clone(&sftp);
                let abs = posix_join(&dest_abs, &candidate);
                let in_reserved = reserved_names.contains(&candidate);
                let known = existing_names.as_ref().map(|set| set.contains(&candidate));
                async move {
                    if in_reserved {
                        return Ok(true);
                    }
                    match known {
                        Some(exists) => Ok(exists),
                        None => Ok(sftp_exists(&sftp, &abs).await),
                    }
                }
            })
            .await
            {
                Ok(name) => name,
                Err(err) => {
                    tracker.emit_failed(&err);
                    return Err(err);
                }
            };
        reserved_names.insert(target_name.clone());
        let target_rel = posix_join(&dest_dir_rel, &target_name);
        created_paths.push(target_rel.clone());

        if is_dir {
            match collect_local_for_upload(
                src,
                &target_rel,
                &remote_root,
                &target_name,
                0,
                &cancel,
                &mut dirs,
                &mut files,
                &mut total_bytes,
            ) {
                Ok(()) => {}
                Err(err) if err == "cancelled" => {
                    tracker.emit_cancelled();
                    return Ok(FileTransferResult {
                        transfer_id,
                        created_paths: Vec::new(),
                        files_transferred: 0,
                        bytes_transferred: 0,
                        cancelled: true,
                    });
                }
                Err(err) => {
                    tracker.emit_failed(&err);
                    return Err(err);
                }
            }
        } else if meta.is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
            files.push(RemoteUploadFile {
                local_src: src.clone(),
                remote_abs: posix_join(&remote_root, &target_rel),
                display_name: target_name,
            });
        }
    }

    let first_file = files
        .first()
        .map(|f| f.display_name.clone())
        .unwrap_or(first_label);
    tracker.begin_transfer(files.len() as u64, total_bytes, first_file);

    for dir_rel in &dirs {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        if let Err(err) = ensure_sftp_dir(&sftp, &remote_root, dir_rel, &mut ensured_dirs).await {
            session.sftp_invalidate();
            tracker.emit_failed(&err);
            return Err(err);
        }
    }

    let mut buf = vec![0u8; SFTP_CHUNK_BYTES];
    for file in &files {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        let mut reader = match tokio::fs::File::open(&file.local_src).await {
            Ok(f) => f,
            Err(err) => {
                let msg = format!("opening `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let mut writer = match sftp.create(&file.remote_abs).await {
            Ok(f) => f,
            Err(err) => {
                session.sftp_invalidate();
                let msg = format!("creating remote `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };

        loop {
            if is_cancelled(&cancel) {
                drop(writer);
                let _ = sftp.remove_file(&file.remote_abs).await;
                tracker.emit_cancelled();
                return Ok(FileTransferResult {
                    transfer_id,
                    created_paths,
                    files_transferred: tracker.files_completed,
                    bytes_transferred: tracker.bytes_transferred,
                    cancelled: true,
                });
            }
            let n = match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    drop(writer);
                    let _ = sftp.remove_file(&file.remote_abs).await;
                    let msg = format!("reading `{}`: {err}", file.display_name);
                    tracker.emit_failed(&msg);
                    return Err(msg);
                }
            };
            if let Err(err) = writer.write_all(&buf[..n]).await {
                drop(writer);
                let _ = sftp.remove_file(&file.remote_abs).await;
                session.sftp_invalidate();
                let msg = format!("uploading `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
            tracker.record_bytes(&file.display_name, n as u64);
        }
        if let Err(err) = writer.flush().await {
            session.sftp_invalidate();
            let msg = format!("flushing remote `{}`: {err}", file.display_name);
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        let _ = writer.shutdown().await;
        tracker.record_file_done(&file.display_name);
    }

    tracker.emit_done();
    Ok(FileTransferResult {
        transfer_id,
        created_paths,
        files_transferred: tracker.files_completed,
        bytes_transferred: tracker.bytes_transferred,
        cancelled: false,
    })
}

struct RemoteDownloadFile {
    remote_abs: String,
    local_dst: PathBuf,
    display_name: String,
}

#[allow(clippy::too_many_arguments)]
fn collect_remote_for_download<'a>(
    sftp: &'a russh_sftp::client::SftpSession,
    remote_abs: &'a str,
    local_dir: &'a Path,
    display_prefix: &'a str,
    skip_git: bool,
    depth: usize,
    cancel: &'a AtomicBool,
    dirs: &'a mut Vec<PathBuf>,
    files: &'a mut Vec<RemoteDownloadFile>,
    total_bytes: &'a mut u64,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        if is_cancelled(cancel) {
            return Err("cancelled".to_owned());
        }
        if depth > MAX_WALK_DEPTH {
            return Err(format!(
                "directory nesting exceeds {MAX_WALK_DEPTH} levels at `{display_prefix}`"
            ));
        }
        dirs.push(local_dir.to_path_buf());
        let read_dir = sftp
            .read_dir(remote_abs)
            .await
            .map_err(|e| format!("reading remote dir `{display_prefix}`: {e}"))?;
        let mut entries: Vec<(String, bool, bool, u64)> = Vec::new();
        for entry in read_dir {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            if skip_git && name == ".git" {
                continue;
            }
            let ft = entry.file_type();
            entries.push((name, ft.is_dir(), ft.is_symlink(), entry.metadata().len()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, is_dir, is_symlink, size) in entries {
            if is_cancelled(cancel) {
                return Err("cancelled".to_owned());
            }
            let child_remote = posix_join(remote_abs, &name);
            let child_local = local_dir.join(&name);
            let child_display = posix_join(display_prefix, &name);
            if is_symlink {
                // Only download symlinks that resolve to regular files.
                if let Ok(meta) = sftp.metadata(&child_remote).await {
                    if !meta.file_type().is_dir() {
                        *total_bytes = total_bytes.saturating_add(meta.len());
                        files.push(RemoteDownloadFile {
                            remote_abs: child_remote,
                            local_dst: child_local,
                            display_name: child_display,
                        });
                    }
                }
                continue;
            }
            if is_dir {
                collect_remote_for_download(
                    sftp,
                    &child_remote,
                    &child_local,
                    &child_display,
                    skip_git,
                    depth + 1,
                    cancel,
                    dirs,
                    files,
                    total_bytes,
                )
                .await?;
            } else {
                *total_bytes = total_bytes.saturating_add(size);
                files.push(RemoteDownloadFile {
                    remote_abs: child_remote,
                    local_dst: child_local,
                    display_name: child_display,
                });
            }
        }
        Ok(())
    })
}

/// Download files/directories from a remote repository over SFTP to a local
/// destination (either user's machine or a local repository worktree).
#[allow(clippy::too_many_arguments)]
async fn download_remote_to_local(
    session: Arc<DeviceSession>,
    remote_root: String,
    source_rel_paths: Vec<String>,
    dest_dir: PathBuf,
    dest_repo_root: Option<PathBuf>,
    policy: ConflictPolicy,
    transfer_id: String,
    repo_id: String,
    direction: FileTransferDirection,
    cancel: Arc<AtomicBool>,
    sink: ProgressSink,
) -> Result<FileTransferResult, String> {
    let mut tracker = ProgressTracker::new(transfer_id.clone(), repo_id, direction, sink);
    if source_rel_paths.is_empty() {
        return Err("no files or folders selected".to_owned());
    }
    if !dest_dir.exists() {
        if let Err(e) = std::fs::create_dir_all(&dest_dir) {
            let msg = format!("creating destination `{}`: {e}", dest_dir.display());
            tracker.emit_failed(&msg);
            return Err(msg);
        }
    } else if !dest_dir.is_dir() {
        let msg = format!("destination is not a directory: `{}`", dest_dir.display());
        tracker.emit_failed(&msg);
        return Err(msg);
    }

    let first_label = source_rel_paths
        .first()
        .and_then(|p| posix_file_name(p))
        .unwrap_or("files")
        .to_owned();
    tracker.emit_scanning(&first_label);

    let sftp = match session.sftp().await {
        Ok(s) => s,
        Err(err) => {
            session.sftp_invalidate();
            tracker.emit_failed(&err);
            return Err(err);
        }
    };

    let skip_git = dest_repo_root.is_some();
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut created_paths = Vec::new();
    let mut reserved_names = std::collections::HashSet::new();

    for raw_rel in &source_rel_paths {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths: Vec::new(),
                files_transferred: 0,
                bytes_transferred: 0,
                cancelled: true,
            });
        }
        let rel = match validate_rel_posix(raw_rel) {
            Ok(r) if !r.is_empty() => r,
            Ok(_) => {
                let msg = "cannot copy the repository root itself".to_owned();
                tracker.emit_failed(&msg);
                return Err(msg);
            }
            Err(err) => {
                tracker.emit_failed(&err);
                return Err(err);
            }
        };
        let remote_abs = posix_join(&remote_root, &rel);
        let meta = match sftp.metadata(&remote_abs).await {
            Ok(m) => m,
            Err(err) => {
                session.sftp_invalidate();
                let msg = format!("stat remote `{rel}`: {err}");
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let raw_name = match posix_file_name(&rel) {
            Some(n) => n.to_owned(),
            None => {
                let msg = format!("invalid remote path: `{rel}`");
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        if skip_git && raw_name == ".git" {
            let msg = "refusing to copy `.git` metadata directory into repository".to_owned();
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        let is_dir = meta.file_type().is_dir();
        let target_name = match resolve_conflict_name(&raw_name, is_dir, policy, |candidate| {
            Ok(reserved_names.contains(candidate) || dest_dir.join(candidate).exists())
        }) {
            Ok(n) => n,
            Err(err) => {
                tracker.emit_failed(&err);
                return Err(err);
            }
        };
        reserved_names.insert(target_name.clone());
        let local_target = dest_dir.join(&target_name);
        let created = match &dest_repo_root {
            Some(root) => local_target
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| target_name.clone()),
            None => local_target.to_string_lossy().into_owned(),
        };
        created_paths.push(created);

        if is_dir {
            match collect_remote_for_download(
                &sftp,
                &remote_abs,
                &local_target,
                &target_name,
                skip_git,
                0,
                &cancel,
                &mut dirs,
                &mut files,
                &mut total_bytes,
            )
            .await
            {
                Ok(()) => {}
                Err(err) if err == "cancelled" => {
                    tracker.emit_cancelled();
                    return Ok(FileTransferResult {
                        transfer_id,
                        created_paths: Vec::new(),
                        files_transferred: 0,
                        bytes_transferred: 0,
                        cancelled: true,
                    });
                }
                Err(err) => {
                    session.sftp_invalidate();
                    tracker.emit_failed(&err);
                    return Err(err);
                }
            }
        } else {
            total_bytes = total_bytes.saturating_add(meta.len());
            files.push(RemoteDownloadFile {
                remote_abs,
                local_dst: local_target,
                display_name: target_name,
            });
        }
    }

    let first_file = files
        .first()
        .map(|f| f.display_name.clone())
        .unwrap_or(first_label);
    tracker.begin_transfer(files.len() as u64, total_bytes, first_file);

    for dir in &dirs {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        if let Err(err) = tokio::fs::create_dir_all(dir).await {
            let msg = format!("creating directory `{}`: {err}", dir.display());
            tracker.emit_failed(&msg);
            return Err(msg);
        }
    }

    let mut buf = vec![0u8; SFTP_CHUNK_BYTES];
    for file in &files {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        if let Some(parent) = file.local_dst.parent() {
            if let Err(err) = tokio::fs::create_dir_all(parent).await {
                let msg = format!("creating directory `{}`: {err}", parent.display());
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        }
        let mut reader = match sftp.open(&file.remote_abs).await {
            Ok(f) => f,
            Err(err) => {
                session.sftp_invalidate();
                let msg = format!("opening remote `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let mut writer = match tokio::fs::File::create(&file.local_dst).await {
            Ok(f) => f,
            Err(err) => {
                let msg = format!("creating `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };

        loop {
            if is_cancelled(&cancel) {
                drop(writer);
                let _ = tokio::fs::remove_file(&file.local_dst).await;
                tracker.emit_cancelled();
                return Ok(FileTransferResult {
                    transfer_id,
                    created_paths,
                    files_transferred: tracker.files_completed,
                    bytes_transferred: tracker.bytes_transferred,
                    cancelled: true,
                });
            }
            let n = match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    drop(writer);
                    let _ = tokio::fs::remove_file(&file.local_dst).await;
                    session.sftp_invalidate();
                    let msg = format!("downloading `{}`: {err}", file.display_name);
                    tracker.emit_failed(&msg);
                    return Err(msg);
                }
            };
            if let Err(err) = writer.write_all(&buf[..n]).await {
                drop(writer);
                let _ = tokio::fs::remove_file(&file.local_dst).await;
                let msg = format!("writing `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
            tracker.record_bytes(&file.display_name, n as u64);
        }
        if let Err(err) = writer.flush().await {
            let msg = format!("flushing `{}`: {err}", file.display_name);
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        tracker.record_file_done(&file.display_name);
    }

    tracker.emit_done();
    Ok(FileTransferResult {
        transfer_id,
        created_paths,
        files_transferred: tracker.files_completed,
        bytes_transferred: tracker.bytes_transferred,
        cancelled: false,
    })
}

// ---------------------------------------------------------------------------
// Remote -> Remote streaming SFTP copy
// ---------------------------------------------------------------------------

struct RemoteToRemoteFile {
    src_abs: String,
    dst_abs: String,
    display_name: String,
}

#[allow(clippy::too_many_arguments)]
fn collect_remote_to_remote<'a>(
    src_sftp: &'a russh_sftp::client::SftpSession,
    src_abs: &'a str,
    dst_rel: &'a str,
    dst_root: &'a str,
    display_prefix: &'a str,
    depth: usize,
    cancel: &'a AtomicBool,
    dirs: &'a mut Vec<String>,
    files: &'a mut Vec<RemoteToRemoteFile>,
    total_bytes: &'a mut u64,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        if is_cancelled(cancel) {
            return Err("cancelled".to_owned());
        }
        if depth > MAX_WALK_DEPTH {
            return Err(format!(
                "directory nesting exceeds {MAX_WALK_DEPTH} levels at `{display_prefix}`"
            ));
        }
        dirs.push(dst_rel.to_owned());
        let read_dir = src_sftp
            .read_dir(src_abs)
            .await
            .map_err(|e| format!("reading remote dir `{display_prefix}`: {e}"))?;
        let mut entries: Vec<(String, bool, bool, u64)> = Vec::new();
        for entry in read_dir {
            let name = entry.file_name();
            if name == "." || name == ".." || name == ".git" {
                continue;
            }
            let ft = entry.file_type();
            entries.push((name, ft.is_dir(), ft.is_symlink(), entry.metadata().len()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, is_dir, is_symlink, size) in entries {
            if is_cancelled(cancel) {
                return Err("cancelled".to_owned());
            }
            let child_src = posix_join(src_abs, &name);
            let child_dst_rel = posix_join(dst_rel, &name);
            let child_display = posix_join(display_prefix, &name);
            if is_symlink {
                if let Ok(meta) = src_sftp.metadata(&child_src).await {
                    if !meta.file_type().is_dir() {
                        *total_bytes = total_bytes.saturating_add(meta.len());
                        files.push(RemoteToRemoteFile {
                            src_abs: child_src,
                            dst_abs: posix_join(dst_root, &child_dst_rel),
                            display_name: child_display,
                        });
                    }
                }
                continue;
            }
            if is_dir {
                collect_remote_to_remote(
                    src_sftp,
                    &child_src,
                    &child_dst_rel,
                    dst_root,
                    &child_display,
                    depth + 1,
                    cancel,
                    dirs,
                    files,
                    total_bytes,
                )
                .await?;
            } else {
                *total_bytes = total_bytes.saturating_add(size);
                files.push(RemoteToRemoteFile {
                    src_abs: child_src,
                    dst_abs: posix_join(dst_root, &child_dst_rel),
                    display_name: child_display,
                });
            }
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
async fn copy_remote_to_remote(
    src_session: Arc<DeviceSession>,
    src_device_id: String,
    src_root: String,
    source_rel_paths: Vec<String>,
    dst_session: Arc<DeviceSession>,
    dst_device_id: String,
    dst_root: String,
    dest_dir_rel: String,
    policy: ConflictPolicy,
    transfer_id: String,
    repo_id: String,
    cancel: Arc<AtomicBool>,
    sink: ProgressSink,
) -> Result<FileTransferResult, String> {
    let mut tracker = ProgressTracker::new(
        transfer_id.clone(),
        repo_id,
        FileTransferDirection::WithinRepo,
        sink,
    );
    if source_rel_paths.is_empty() {
        return Err("no files or folders selected".to_owned());
    }
    let first_label = source_rel_paths
        .first()
        .and_then(|p| posix_file_name(p))
        .unwrap_or("files")
        .to_owned();
    tracker.emit_scanning(&first_label);

    let src_sftp = match src_session.sftp().await {
        Ok(s) => s,
        Err(err) => {
            src_session.sftp_invalidate();
            tracker.emit_failed(&err);
            return Err(err);
        }
    };
    let dst_sftp = if src_device_id == dst_device_id {
        Arc::clone(&src_sftp)
    } else {
        match dst_session.sftp().await {
            Ok(s) => s,
            Err(err) => {
                dst_session.sftp_invalidate();
                tracker.emit_failed(&err);
                return Err(err);
            }
        }
    };

    let mut ensured_dirs: HashSet<String> = HashSet::new();
    if let Err(err) = ensure_sftp_dir(&dst_sftp, &dst_root, &dest_dir_rel, &mut ensured_dirs).await
    {
        dst_session.sftp_invalidate();
        tracker.emit_failed(&err);
        return Err(err);
    }

    let dest_abs = posix_join(&dst_root, &dest_dir_rel);
    let existing_names = sftp_read_dir_names(&dst_sftp, &dest_abs).await;
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut created_paths = Vec::new();
    let mut reserved_names = std::collections::HashSet::new();

    for raw_rel in &source_rel_paths {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths: Vec::new(),
                files_transferred: 0,
                bytes_transferred: 0,
                cancelled: true,
            });
        }
        let rel = match validate_rel_posix(raw_rel) {
            Ok(r) if !r.is_empty() => r,
            Ok(_) => {
                let msg = "cannot copy the repository root itself".to_owned();
                tracker.emit_failed(&msg);
                return Err(msg);
            }
            Err(err) => {
                tracker.emit_failed(&err);
                return Err(err);
            }
        };
        let src_abs = posix_join(&src_root, &rel);
        let meta = match src_sftp.metadata(&src_abs).await {
            Ok(m) => m,
            Err(err) => {
                src_session.sftp_invalidate();
                let msg = format!("stat remote `{rel}`: {err}");
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let raw_name = match posix_file_name(&rel) {
            Some(n) => n.to_owned(),
            None => {
                let msg = format!("invalid remote path: `{rel}`");
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        if raw_name == ".git" {
            let msg = "refusing to copy `.git` metadata directory into repository".to_owned();
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        let is_dir = meta.file_type().is_dir();
        let target_name =
            match resolve_conflict_name_async(&raw_name, is_dir, policy, |candidate| {
                let sftp = Arc::clone(&dst_sftp);
                let abs = posix_join(&dest_abs, &candidate);
                let in_reserved = reserved_names.contains(&candidate);
                let known = existing_names.as_ref().map(|set| set.contains(&candidate));
                async move {
                    if in_reserved {
                        return Ok(true);
                    }
                    match known {
                        Some(exists) => Ok(exists),
                        None => Ok(sftp_exists(&sftp, &abs).await),
                    }
                }
            })
            .await
            {
                Ok(n) => n,
                Err(err) => {
                    tracker.emit_failed(&err);
                    return Err(err);
                }
            };
        reserved_names.insert(target_name.clone());
        let target_rel = posix_join(&dest_dir_rel, &target_name);
        let target_abs = posix_join(&dst_root, &target_rel);

        if src_device_id == dst_device_id && is_dir {
            if let Err(err) = check_posix_self_copy(&src_abs, &target_abs) {
                tracker.emit_failed(&err);
                return Err(err);
            }
        }
        created_paths.push(target_rel.clone());

        if is_dir {
            match collect_remote_to_remote(
                &src_sftp,
                &src_abs,
                &target_rel,
                &dst_root,
                &target_name,
                0,
                &cancel,
                &mut dirs,
                &mut files,
                &mut total_bytes,
            )
            .await
            {
                Ok(()) => {}
                Err(err) if err == "cancelled" => {
                    tracker.emit_cancelled();
                    return Ok(FileTransferResult {
                        transfer_id,
                        created_paths: Vec::new(),
                        files_transferred: 0,
                        bytes_transferred: 0,
                        cancelled: true,
                    });
                }
                Err(err) => {
                    src_session.sftp_invalidate();
                    tracker.emit_failed(&err);
                    return Err(err);
                }
            }
        } else {
            total_bytes = total_bytes.saturating_add(meta.len());
            files.push(RemoteToRemoteFile {
                src_abs,
                dst_abs: target_abs,
                display_name: target_name,
            });
        }
    }

    let first_file = files
        .first()
        .map(|f| f.display_name.clone())
        .unwrap_or(first_label);
    tracker.begin_transfer(files.len() as u64, total_bytes, first_file);

    for dir_rel in &dirs {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        if let Err(err) = ensure_sftp_dir(&dst_sftp, &dst_root, dir_rel, &mut ensured_dirs).await {
            dst_session.sftp_invalidate();
            tracker.emit_failed(&err);
            return Err(err);
        }
    }

    let mut buf = vec![0u8; SFTP_CHUNK_BYTES];
    for file in &files {
        if is_cancelled(&cancel) {
            tracker.emit_cancelled();
            return Ok(FileTransferResult {
                transfer_id,
                created_paths,
                files_transferred: tracker.files_completed,
                bytes_transferred: tracker.bytes_transferred,
                cancelled: true,
            });
        }
        let mut reader = match src_sftp.open(&file.src_abs).await {
            Ok(f) => f,
            Err(err) => {
                src_session.sftp_invalidate();
                let msg = format!("opening remote `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };
        let mut writer = match dst_sftp.create(&file.dst_abs).await {
            Ok(f) => f,
            Err(err) => {
                dst_session.sftp_invalidate();
                let msg = format!("creating remote `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
        };

        loop {
            if is_cancelled(&cancel) {
                drop(writer);
                let _ = dst_sftp.remove_file(&file.dst_abs).await;
                tracker.emit_cancelled();
                return Ok(FileTransferResult {
                    transfer_id,
                    created_paths,
                    files_transferred: tracker.files_completed,
                    bytes_transferred: tracker.bytes_transferred,
                    cancelled: true,
                });
            }
            let n = match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    drop(writer);
                    let _ = dst_sftp.remove_file(&file.dst_abs).await;
                    src_session.sftp_invalidate();
                    let msg = format!("reading remote `{}`: {err}", file.display_name);
                    tracker.emit_failed(&msg);
                    return Err(msg);
                }
            };
            if let Err(err) = writer.write_all(&buf[..n]).await {
                drop(writer);
                let _ = dst_sftp.remove_file(&file.dst_abs).await;
                dst_session.sftp_invalidate();
                let msg = format!("writing remote `{}`: {err}", file.display_name);
                tracker.emit_failed(&msg);
                return Err(msg);
            }
            tracker.record_bytes(&file.display_name, n as u64);
        }
        if let Err(err) = writer.flush().await {
            dst_session.sftp_invalidate();
            let msg = format!("flushing remote `{}`: {err}", file.display_name);
            tracker.emit_failed(&msg);
            return Err(msg);
        }
        let _ = writer.shutdown().await;
        tracker.record_file_done(&file.display_name);
    }

    tracker.emit_done();
    Ok(FileTransferResult {
        transfer_id,
        created_paths,
        files_transferred: tracker.files_completed,
        bytes_transferred: tracker.bytes_transferred,
        cancelled: false,
    })
}

fn get_handle(state: &RepoManager, repo_id: &RepoId) -> Result<Arc<RepoHandle>, String> {
    state
        .get(repo_id)
        .ok_or_else(|| format!("repo not open: {}", repo_id.0))
}

fn bump_generation(handle: &RepoHandle) {
    handle.generation_shared().fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Check which candidate entry names already exist in the target directory.
/// When `repo_id` is `Some`, checks inside that repository (local or remote);
/// when `None`, checks the local filesystem path `dest_dir`. With
/// `absolute_dest_dir`, `dest_dir` is statted directly even when
/// `repo_id` is present (it then only routed the call here).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_check_transfer_conflicts(
    repo_id: Option<RepoId>,
    dest_dir: String,
    names: Vec<String>,
    absolute_dest_dir: Option<bool>,
    state: State<'_, RepoManager>,
) -> Result<Vec<String>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    if absolute_dest_dir != Some(true) {
        if let Some(id) = repo_id {
            let handle = get_handle(&state, &id)?;
            if let Some(remote) = handle.remote() {
                let (_rel, dest_abs) = validate_remote_dest_dir(&remote.root, &dest_dir)?;
                let sftp = remote.session.sftp().await.inspect_err(|_| {
                    remote.session.sftp_invalidate();
                })?;
                if let Some(existing) = sftp_read_dir_names(&sftp, &dest_abs).await {
                    let conflicts = names
                        .into_iter()
                        .filter(|name| existing.contains(name))
                        .collect();
                    return Ok(conflicts);
                }
                let mut conflicts = Vec::new();
                for name in names {
                    let candidate = posix_join(&dest_abs, &name);
                    if sftp_exists(&sftp, &candidate).await {
                        conflicts.push(name);
                    }
                }
                return Ok(conflicts);
            }
            let root = handle.root.clone();
            let dest = validate_local_dest_dir(&root, &dest_dir)?;
            return tauri::async_runtime::spawn_blocking(move || {
                Ok(names
                    .into_iter()
                    .filter(|name| dest.join(name).exists())
                    .collect())
            })
            .await
            .map_err(|e| format!("conflict check failed: {e}"))?;
        }
    }
    let dest = PathBuf::from(dest_dir);
    tauri::async_runtime::spawn_blocking(move || {
        Ok(names
            .into_iter()
            .filter(|name| dest.join(name).exists())
            .collect())
    })
    .await
    .map_err(|e| format!("conflict check failed: {e}"))?
}

/// Copy files and directories from the user's machine into a repository
/// (works for both local and remote SSH/SFTP repositories).
#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn repo_import_entries(
    repo_id: RepoId,
    sources: Vec<String>,
    dest_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    state: State<'_, RepoManager>,
    transfers: State<'_, FileTransferRegistry>,
    app: tauri::AppHandle,
) -> Result<FileTransferResult, String> {
    let handle = get_handle(&state, &repo_id)?;
    let (cancel, _guard) = transfers.register(&transfer_id);
    let source_paths: Vec<PathBuf> = sources.into_iter().map(PathBuf::from).collect();
    let sink = app_sink(app);

    let result = if let Some(remote) = handle.remote() {
        let (dest_rel, _) = validate_remote_dest_dir(&remote.root, &dest_dir)?;
        upload_local_to_remote(
            source_paths,
            Arc::clone(&remote.session),
            remote.root.clone(),
            dest_rel,
            conflict_policy,
            transfer_id,
            repo_id.0.clone(),
            FileTransferDirection::ToRepo,
            cancel,
            sink,
        )
        .await
    } else {
        let root = handle.root.clone();
        let dest = validate_local_dest_dir(&root, &dest_dir)?;
        let repo_id_str = repo_id.0.clone();
        tauri::async_runtime::spawn_blocking(move || {
            copy_local_to_local_sync(
                &source_paths,
                &dest,
                Some(&root),
                conflict_policy,
                transfer_id,
                repo_id_str,
                FileTransferDirection::ToRepo,
                cancel,
                sink,
            )
        })
        .await
        .map_err(|e| format!("import task failed: {e}"))?
    };

    if result.is_ok() {
        bump_generation(&handle);
    }
    result
}

/// Copy files and directories from a repository (local or remote) to a
/// directory on the user's local machine.
#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn repo_export_entries(
    repo_id: RepoId,
    paths: Vec<String>,
    dest_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    state: State<'_, RepoManager>,
    transfers: State<'_, FileTransferRegistry>,
    app: tauri::AppHandle,
) -> Result<FileTransferResult, String> {
    let handle = get_handle(&state, &repo_id)?;
    let (cancel, _guard) = transfers.register(&transfer_id);
    let dest = PathBuf::from(&dest_dir);
    if dest_dir.trim().is_empty() {
        return Err("destination directory must not be empty".to_owned());
    }
    let sink = app_sink(app);

    if let Some(remote) = handle.remote() {
        download_remote_to_local(
            Arc::clone(&remote.session),
            remote.root.clone(),
            paths,
            dest,
            None,
            conflict_policy,
            transfer_id,
            repo_id.0.clone(),
            FileTransferDirection::FromRepo,
            cancel,
            sink,
        )
        .await
    } else {
        let root = handle.root.clone();
        let mut sources = Vec::with_capacity(paths.len());
        for rel in &paths {
            if rel.is_empty() {
                return Err("cannot copy the repository root itself".to_owned());
            }
            sources.push(validate_rel_path(&root, rel)?);
        }
        let repo_id_str = repo_id.0.clone();
        tauri::async_runtime::spawn_blocking(move || {
            copy_local_to_local_sync(
                &sources,
                &dest,
                None,
                conflict_policy,
                transfer_id,
                repo_id_str,
                FileTransferDirection::FromRepo,
                cancel,
                sink,
            )
        })
        .await
        .map_err(|e| format!("export task failed: {e}"))?
    }
}

/// Copy files and directories within a repository or across two open
/// repositories (local↔local, local↔remote, remote↔remote).
#[tauri::command(rename_all = "snake_case")]
#[allow(clippy::too_many_arguments)]
pub async fn repo_copy_entries(
    source_repo_id: RepoId,
    source_paths: Vec<String>,
    dest_repo_id: RepoId,
    dest_dir: String,
    transfer_id: String,
    conflict_policy: ConflictPolicy,
    state: State<'_, RepoManager>,
    transfers: State<'_, FileTransferRegistry>,
    app: tauri::AppHandle,
) -> Result<FileTransferResult, String> {
    let src_handle = get_handle(&state, &source_repo_id)?;
    let dst_handle = get_handle(&state, &dest_repo_id)?;
    let (cancel, _guard) = transfers.register(&transfer_id);
    let sink = app_sink(app);

    let result = match (src_handle.remote(), dst_handle.remote()) {
        (None, None) => {
            let src_root = src_handle.root.clone();
            let dst_root = dst_handle.root.clone();
            let dst_path = validate_local_dest_dir(&dst_root, &dest_dir)?;
            let mut sources = Vec::with_capacity(source_paths.len());
            for rel in &source_paths {
                if rel.is_empty() {
                    return Err("cannot copy the repository root itself".to_owned());
                }
                sources.push(validate_rel_path(&src_root, rel)?);
            }
            let repo_id_str = dest_repo_id.0.clone();
            tauri::async_runtime::spawn_blocking(move || {
                copy_local_to_local_sync(
                    &sources,
                    &dst_path,
                    Some(&dst_root),
                    conflict_policy,
                    transfer_id,
                    repo_id_str,
                    FileTransferDirection::WithinRepo,
                    cancel,
                    sink,
                )
            })
            .await
            .map_err(|e| format!("copy task failed: {e}"))?
        }
        (None, Some(dst_remote)) => {
            let src_root = src_handle.root.clone();
            let mut sources = Vec::with_capacity(source_paths.len());
            for rel in &source_paths {
                if rel.is_empty() {
                    return Err("cannot copy the repository root itself".to_owned());
                }
                sources.push(validate_rel_path(&src_root, rel)?);
            }
            let (dest_rel, _) = validate_remote_dest_dir(&dst_remote.root, &dest_dir)?;
            upload_local_to_remote(
                sources,
                Arc::clone(&dst_remote.session),
                dst_remote.root.clone(),
                dest_rel,
                conflict_policy,
                transfer_id,
                dest_repo_id.0.clone(),
                FileTransferDirection::WithinRepo,
                cancel,
                sink,
            )
            .await
        }
        (Some(src_remote), None) => {
            let dst_root = dst_handle.root.clone();
            let dst_path = validate_local_dest_dir(&dst_root, &dest_dir)?;
            download_remote_to_local(
                Arc::clone(&src_remote.session),
                src_remote.root.clone(),
                source_paths,
                dst_path,
                Some(dst_root),
                conflict_policy,
                transfer_id,
                dest_repo_id.0.clone(),
                FileTransferDirection::WithinRepo,
                cancel,
                sink,
            )
            .await
        }
        (Some(src_remote), Some(dst_remote)) => {
            let (dest_rel, _) = validate_remote_dest_dir(&dst_remote.root, &dest_dir)?;
            copy_remote_to_remote(
                Arc::clone(&src_remote.session),
                src_remote.device_id.clone(),
                src_remote.root.clone(),
                source_paths,
                Arc::clone(&dst_remote.session),
                dst_remote.device_id.clone(),
                dst_remote.root.clone(),
                dest_rel,
                conflict_policy,
                transfer_id,
                dest_repo_id.0.clone(),
                cancel,
                sink,
            )
            .await
        }
    };

    if result.is_ok() {
        bump_generation(&dst_handle);
    }
    result
}

/// Request cooperative cancellation of an in-flight file transfer.
#[tauri::command(rename_all = "snake_case")]
pub fn file_transfer_cancel(
    transfer_id: String,
    transfers: State<'_, FileTransferRegistry>,
) -> bool {
    transfers.cancel(&transfer_id)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-ft-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn split_and_resolve_conflict_names() {
        assert_eq!(split_name_for_copy("photo.png", false), ("photo", ".png"));
        assert_eq!(split_name_for_copy(".gitignore", false), (".gitignore", ""));
        assert_eq!(split_name_for_copy("v1.0", true), ("v1.0", ""));

        let existing = std::collections::HashSet::from([
            "report.pdf".to_owned(),
            "report copy.pdf".to_owned(),
        ]);
        let next = resolve_conflict_name("report.pdf", false, ConflictPolicy::Rename, |name| {
            Ok(existing.contains(name))
        })
        .unwrap();
        assert_eq!(next, "report copy 2.pdf");

        let overwrite =
            resolve_conflict_name("report.pdf", false, ConflictPolicy::Overwrite, |name| {
                Ok(existing.contains(name))
            })
            .unwrap();
        assert_eq!(overwrite, "report.pdf");

        assert!(
            resolve_conflict_name("report.pdf", false, ConflictPolicy::Fail, |name| {
                Ok(existing.contains(name))
            })
            .is_err()
        );
    }

    #[test]
    fn local_copy_streams_large_file_with_progress_and_percentage() {
        let root = scratch("large");
        let src_dir = root.join("src");
        let dst_dir = root.join("repo");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        // 1.2 MiB file (> 4 chunks of 256 KiB).
        let payload = vec![0xABu8; 1_200_000];
        let src_file = src_dir.join("big.bin");
        std::fs::write(&src_file, &payload).unwrap();

        let events = Arc::new(Mutex::new(Vec::<FileTransferProgress>::new()));
        let events_sink = Arc::clone(&events);
        let sink: ProgressSink = Arc::new(move |ev| {
            events_sink.lock().push(ev.clone());
        });

        let result = copy_local_to_local_sync(
            &[src_file],
            &dst_dir,
            Some(&dst_dir),
            ConflictPolicy::Fail,
            "tx-1".to_owned(),
            "repo-1".to_owned(),
            FileTransferDirection::ToRepo,
            Arc::new(AtomicBool::new(false)),
            sink,
        )
        .unwrap();

        assert!(!result.cancelled);
        assert_eq!(result.files_transferred, 1);
        assert_eq!(result.bytes_transferred, payload.len() as u64);
        assert_eq!(result.created_paths, vec!["big.bin".to_owned()]);
        assert_eq!(std::fs::read(dst_dir.join("big.bin")).unwrap(), payload);

        let recorded = events.lock();
        assert!(
            recorded.len() >= 3,
            "expected scan + transferring + done events"
        );
        assert_eq!(recorded.first().unwrap().phase, FileTransferPhase::Scanning);
        assert_eq!(recorded.first().unwrap().pct, None);
        let last = recorded.last().unwrap();
        assert_eq!(last.phase, FileTransferPhase::Done);
        assert_eq!(last.pct, Some(100.0));
        assert!(last.done);
        assert_eq!(last.bytes_transferred, payload.len() as u64);
        assert_eq!(last.total_bytes, payload.len() as u64);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_copy_handles_recursive_directory_and_rename_conflict() {
        let root = scratch("dir");
        let repo = root.join("repo");
        let folder = repo.join("assets");
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        std::fs::write(folder.join("a.txt"), b"alpha").unwrap();
        std::fs::write(folder.join("nested/b.txt"), b"beta").unwrap();

        let sink: ProgressSink = Arc::new(|_| {});
        let res = copy_local_to_local_sync(
            std::slice::from_ref(&folder),
            &repo,
            Some(&repo),
            ConflictPolicy::Rename,
            "tx-dup".to_owned(),
            "repo-1".to_owned(),
            FileTransferDirection::WithinRepo,
            Arc::new(AtomicBool::new(false)),
            sink,
        )
        .unwrap();

        assert_eq!(res.created_paths, vec!["assets copy".to_owned()]);
        assert_eq!(res.files_transferred, 2);
        assert_eq!(
            std::fs::read_to_string(repo.join("assets copy/nested/b.txt")).unwrap(),
            "beta"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_copying_directory_into_itself_and_git_folder() {
        let root = scratch("guard");
        let folder = root.join("sub");
        let nested = folder.join("inner");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();

        let sink: ProgressSink = Arc::new(|_| {});
        let err = copy_local_to_local_sync(
            std::slice::from_ref(&folder),
            &nested,
            Some(&root),
            ConflictPolicy::Rename,
            "tx-self".to_owned(),
            "repo-1".to_owned(),
            FileTransferDirection::WithinRepo,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&sink),
        )
        .unwrap_err();
        assert!(err.contains("into itself"), "unexpected err: {err}");

        let git_err = copy_local_to_local_sync(
            &[root.join(".git")],
            &folder,
            Some(&root),
            ConflictPolicy::Rename,
            "tx-git".to_owned(),
            "repo-1".to_owned(),
            FileTransferDirection::ToRepo,
            Arc::new(AtomicBool::new(false)),
            sink,
        )
        .unwrap_err();
        assert!(git_err.contains(".git"), "unexpected err: {git_err}");

        assert!(check_posix_self_copy("/repo/a", "/repo/a/b").is_err());
        assert!(check_posix_self_copy("/repo/a", "/repo/a copy").is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancellation_stops_transfer_and_removes_partial_file() {
        let root = scratch("cancel");
        let src = root.join("src.bin");
        let dst_dir = root.join("out");
        std::fs::create_dir_all(&dst_dir).unwrap();
        std::fs::write(&src, vec![1u8; 600_000]).unwrap();

        let cancel = Arc::new(AtomicBool::new(true));
        let events = Arc::new(Mutex::new(Vec::<FileTransferProgress>::new()));
        let events_sink = Arc::clone(&events);
        let sink: ProgressSink = Arc::new(move |ev| {
            events_sink.lock().push(ev.clone());
        });

        let res = copy_local_to_local_sync(
            &[src],
            &dst_dir,
            None,
            ConflictPolicy::Overwrite,
            "tx-cancel".to_owned(),
            "repo-1".to_owned(),
            FileTransferDirection::FromRepo,
            cancel,
            sink,
        )
        .unwrap();

        assert!(res.cancelled);
        assert!(!dst_dir.join("src.bin").exists());
        assert_eq!(
            events.lock().last().unwrap().phase,
            FileTransferPhase::Cancelled
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
