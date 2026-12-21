//! Workdir filesystem operations for the file browser (Files panel,
//! viewer/editor, quick-open).
//!
//! Reads are pure filesystem work: they never take the repo mutex and run
//! on the blocking pool exactly like [`crate::ipc::diff::repo_read_file`]
//! — the one exception is [`repo_list_dir`], which reads the gitlink
//! entries from the index (submodule marking) under the repo lock through
//! the serial queue. Mutations go through [`enqueue_fs_mutation`]: the
//! per-repo op queue serializes them with every other mutation and bumps
//! the generation, so the existing watcher → `repo-changed` →
//! `refreshStatus` pipeline refreshes the UI for free.
//!
//! Repos opened on an SSH device (`RepoHandle::remote()`) branch every
//! command below to the SFTP-backed
//! [`crate::remote::workspace::RemoteWorkspace`] before touching the local
//! filesystem: same DTOs, same op-kind strings, enqueued on the same
//! per-repo queue (silent reads, generation-bumping fs mutations) so the
//! remote calls — which block on the network — serialize with remote git
//! ops exactly like the local bodies do.
//!
//! Every path argument is workdir-relative and validated by
//! [`validate_rel_path`] (rejects absolute forms, `..` components, Windows
//! prefixes, and anything escaping the root — the same rules
//! `read_workdir_file` has always enforced). Mutating ops additionally
//! refuse paths inside `.git` (V1 safety: the metadata store is not
//! user-editable) and deleting a submodule checkout (a dir with its own
//! `.git`) — open the submodule as a repo instead. Symlinks are their own
//! File kind and are never auto-followed (ADR 0020): stat reports the
//! link, and reads/writes refuse a link whose target resolves outside the
//! workdir (`engine::paths::refuse_outside_symlink`).
//!
//! What a file *is* — its [`FileKind`] and MIME — comes from the one
//! content-first classifier in [`crate::filekind`]; nothing here keeps an
//! extension table.

use std::cmp::Ordering;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::State;
use ts_rs::TS;

use crate::engine::paths;
use crate::engine::types::{BlobInfo, RepoId};
use crate::filekind::{self, FileKind};
use crate::repo::{RepoHandle, RepoManager};

/// Entries per `repo_list_dir` response (contracts.md).
const MAX_LIST_ENTRIES: usize = 5000;
/// Entries per `repo_file_index` response (contracts.md).
const MAX_INDEX_ENTRIES: usize = 50_000;
/// Most bytes one `repo_read_range` returns: the chunk a whole-file read
/// is assembled from on the Host-daemon lane (4 MiB raw → ~5.6 MiB of
/// base64, inside the 16 MiB MGP frame — ADR 0020). The hex fallback
/// simply asks for 16 KiB pages of it.
pub(crate) const READ_RANGE_MAX_BYTES: usize = 4 * 1024 * 1024;

// -- IPC types (contracts.md "Commands (workspace files)") --------------------

/// One row of a directory listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum DirEntryKind {
    File,
    Dir,
    /// Symlink (not followed by the browser in V1).
    Symlink,
    /// Directory that is a git submodule checkout (gitlink in the index).
    Submodule,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DirEntryInfo {
    pub name: String,
    /// Repository-relative path, forward slashes.
    pub path: String,
    pub kind: DirEntryKind,
    /// File size in bytes; `null` for dirs.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DirListing {
    /// Repository-relative directory path ("" = workdir root).
    pub path: String,
    pub entries: Vec<DirEntryInfo>,
    /// True when the listing hit [`MAX_LIST_ENTRIES`] and entries are
    /// missing (error-free truncation).
    pub truncated: bool,
}

/// Size, File kind, MIME and flags for one file (`repo_stat_file`). The
/// kind comes from the content-first classifier ([`crate::filekind`]),
/// decided from the file's leading bytes — so it costs the same for any
/// file size, and a text verdict on a file longer than the sniff covers
/// only what was examined (the Client's text decoder is strict, so a
/// binary tail can still never be edited lossily).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FileMeta {
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    pub kind: FileKind,
    pub readonly: bool,
    /// Modification time, milliseconds since the UNIX epoch (0 when the
    /// mtime predates the epoch — saves compare this against their copy).
    pub mtime_ms: u128,
    /// Truthful MIME type of the content (`text/plain`, `image/png`, …);
    /// UTF-16 text carries its charset as a parameter. `None` only on a
    /// payload from a peer that predates it.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub mime: Option<String>,
    /// For `kind == "symlink"`: the stored link text, verbatim.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub link_target: Option<String>,
    /// For `kind == "symlink"`: the target as a workdir-relative path,
    /// set only when the whole link chain resolves inside the workdir —
    /// the browser offers "Open target" exactly then.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub target_path: Option<String>,
}

/// One row of the quick-open index (gitignore-respecting walk).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FileIndexEntry {
    /// Repository-relative path, forward slashes.
    pub path: String,
    pub is_dir: bool,
    /// Sizes are not collected during the walk (a stat per file would
    /// dominate the walk time); always `null` in V1.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FileIndex {
    pub entries: Vec<FileIndexEntry>,
    /// True when the walk hit [`MAX_INDEX_ENTRIES`] (huge repos stay
    /// responsive; the quick-open still searches what was collected).
    pub truncated: bool,
}

/// Kind of entry to create (`repo_create_entry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum NewEntryKind {
    File,
    Dir,
}

// -- Path validation -----------------------------------------------------------

/// Validate a workdir-relative path (no absolute form, no `..`, no Windows
/// prefixes, must stay inside `root`) and return the joined absolute path.
/// Shared by every workspace command and `read_workdir_file`; the rules live
/// in `engine::paths` so the engine's workdir writers enforce the same set.
pub(crate) fn validate_rel_path(root: &Path, path: &str) -> Result<PathBuf, String> {
    crate::engine::paths::validate_rel_path(root, path)
}

/// Mutating ops refuse to touch `.git` internals: any path with a `.git`
/// component is metadata, not user content.
fn contains_git_component(path: &str) -> bool {
    path.split('/').any(|component| component == ".git")
}

/// Repository-relative string form of an absolute path under `root`
/// (forward slashes; the browser's path vocabulary everywhere).
fn rel_string(full: &Path, root: &Path) -> String {
    match full.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => String::new(),
    }
}

// -- Sorting --------------------------------------------------------------------

/// Case-insensitive natural (digit-aware) string compare: `file2` sorts
/// before `file10`, mirroring what users expect from a file tree.
pub(crate) fn natural_cmp(mut a: &str, mut b: &str) -> Ordering {
    loop {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        if ab.is_empty() || bb.is_empty() {
            return ab.len().cmp(&bb.len());
        }
        let ba = ab[0];
        let bb0 = bb[0];
        if ba.is_ascii_digit() && bb0.is_ascii_digit() {
            // Whole numeric run on each side, compared as numbers
            // (leading zeros: fewer digits after trimming wins ties).
            let a_num = take_digits(&mut a);
            let b_num = take_digits(&mut b);
            let a_trim = a_num.trim_start_matches('0');
            let b_trim = b_num.trim_start_matches('0');
            let ord = a_trim
                .len()
                .cmp(&b_trim.len())
                .then_with(|| a_trim.cmp(b_trim));
            if ord != Ordering::Equal {
                return ord;
            }
        } else if ba.is_ascii() && bb0.is_ascii() {
            // ASCII fast path: `char::to_lowercase()` for every ASCII byte
            // produces the exact single char `to_ascii_lowercase()`, so skip
            // UTF-8 decoding and the `ToLowercase` iterator.
            let ord = ba
                .to_ascii_lowercase()
                .cmp(&bb0.to_ascii_lowercase())
                // Stable tiebreak for names differing only in case.
                .then_with(|| ba.cmp(&bb0));
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[1..];
            b = &b[1..];
        } else {
            let ca = a.chars().next().expect("non-empty");
            let cb = b.chars().next().expect("non-empty");
            let ord = ca
                .to_lowercase()
                .cmp(cb.to_lowercase())
                // Stable tiebreak for names differing only in case.
                .then_with(|| ca.cmp(&cb));
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[ca.len_utf8()..];
            b = &b[cb.len_utf8()..];
        }
    }
}

/// Consume a leading ASCII digit run from `*s`, returning a zero-copy subslice.
fn take_digits<'a>(s: &mut &'a str) -> &'a str {
    let bytes = s.as_bytes();
    let mut end = 0;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    let (digits, rest) = s.split_at(end);
    *s = rest;
    digits
}

/// Dirs (incl. submodule checkouts) first, then natural order by name.
pub(crate) fn compare_entries(a: &DirEntryInfo, b: &DirEntryInfo) -> Ordering {
    let a_dir = matches!(a.kind, DirEntryKind::Dir | DirEntryKind::Submodule);
    let b_dir = matches!(b.kind, DirEntryKind::Dir | DirEntryKind::Submodule);
    b_dir
        .cmp(&a_dir)
        .then_with(|| natural_cmp(&a.name, &b.name))
}

// -- Reads -----------------------------------------------------------------------

fn mtime_ms_from_meta(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// mtime as epoch milliseconds (`0` when the clock says "before epoch" or
/// the stat fails — callers treat 0 as "unknown/never written").
pub(crate) fn mtime_ms_of(path: &Path) -> u128 {
    std::fs::metadata(path)
        .ok()
        .map(|m| mtime_ms_from_meta(&m))
        .unwrap_or(0)
}

/// Stored text of the symlink at `full`, lossy-decoded for display.
fn read_link_target(full: &Path, path: &str) -> Result<String, String> {
    std::fs::read_link(full)
        .map(|target| target.to_string_lossy().into_owned())
        .map_err(|e| format!("reading link `{path}`: {e}"))
}

/// [`FileMeta`] for a symlink: its own kind, never followed. The target
/// is named as stored, and `target_path` is set only when it resolves
/// inside the workdir.
fn symlink_meta(
    root: &Path,
    full: &Path,
    path: &str,
    meta: &std::fs::Metadata,
) -> Result<FileMeta, String> {
    let link_target = read_link_target(full, path)?;
    let target_path = paths::symlink_target_rel(root, full)?;
    Ok(FileMeta {
        path: path.to_string(),
        size: meta.len(),
        kind: FileKind::Symlink,
        // Never edited through the link: "Open target" leads to the file.
        readonly: true,
        mtime_ms: mtime_ms_from_meta(meta),
        mime: Some(filekind::SYMLINK_MIME.to_string()),
        link_target: Some(link_target),
        target_path,
    })
}

/// Synchronous body of [`repo_stat_file`].
pub(crate) fn stat_file_impl(root: &Path, path: &str) -> Result<FileMeta, String> {
    let full = validate_rel_path(root, path)?;
    let meta = std::fs::symlink_metadata(&full).map_err(|e| format!("`{path}`: {e}"))?;
    if meta.file_type().is_symlink() {
        return symlink_meta(root, &full, path, &meta);
    }
    if !meta.is_file() {
        return Err(format!("`{path}` is not a regular file"));
    }
    let (classified, _) =
        filekind::classify_file(&full).map_err(|e| format!("reading `{path}`: {e}"))?;
    Ok(FileMeta {
        path: path.to_string(),
        size: meta.len(),
        kind: classified.kind,
        readonly: meta.permissions().readonly(),
        mtime_ms: mtime_ms_from_meta(&meta),
        mime: Some(classified.mime.to_string()),
        link_target: None,
        target_path: None,
    })
}

/// Synchronous body of the worktree side of `repo_blob_info` (ADR 0020):
/// kind, MIME and size from a bounded head read, so a multi-GB file costs
/// the same as a one-line script. A symlink reports itself, never its
/// target.
pub(crate) fn worktree_blob_info(root: &Path, path: &str) -> Result<BlobInfo, String> {
    let full = validate_rel_path(root, path)?;
    let meta = std::fs::symlink_metadata(&full).map_err(|e| format!("`{path}`: {e}"))?;
    if meta.file_type().is_symlink() {
        let link_target = read_link_target(&full, path)?;
        return Ok(BlobInfo {
            size: meta.len(),
            kind: FileKind::Symlink,
            mime: filekind::SYMLINK_MIME.to_string(),
            link_target: Some(link_target),
        });
    }
    if !meta.is_file() {
        return Err(format!("`{path}` is not a regular file"));
    }
    let (classified, _) =
        filekind::classify_file(&full).map_err(|e| format!("reading `{path}`: {e}"))?;
    Ok(BlobInfo {
        size: meta.len(),
        kind: classified.kind,
        mime: classified.mime.to_string(),
        link_target: None,
    })
}

/// Synchronous whole-file read behind `repo_read_file` on every
/// in-process lane: validated path, the symlink guard, the preview cap.
/// A missing file is `Ok(None)` — the documented "no preview written"
/// case, which the caller turns into empty bytes.
pub(crate) fn read_file_impl(root: &Path, path: &str, cap: u64) -> Result<Option<Vec<u8>>, String> {
    let full = validate_rel_path(root, path)?;
    // A link is followed only while its chain stays inside the workdir
    // (ADR 0020); one that escapes is refused, never read.
    paths::refuse_outside_symlink(root, &full, path)?;
    match std::fs::metadata(&full) {
        Err(_) => Ok(None),
        Ok(meta) if !meta.is_file() => Err(format!("`{path}` is not a regular file")),
        Ok(meta) if meta.len() > cap => Err(format!(
            "`{path}` is {} MB — larger than the {} MB read limit",
            meta.len() / (1024 * 1024),
            cap / (1024 * 1024)
        )),
        Ok(_) => std::fs::read(&full)
            .map(Some)
            .map_err(|e| format!("reading `{path}` failed: {e}")),
    }
}

/// Synchronous body of the worktree side of `repo_read_range`: at most
/// [`READ_RANGE_MAX_BYTES`] starting at `offset`, by seek — the bounded
/// probe that lets the hex fallback preview page through a file of any
/// size, and the unit a chunked whole-file read is assembled from.
/// Returns the slice and the file's total size; past the end reads empty.
pub(crate) fn read_range_impl(
    root: &Path,
    path: &str,
    offset: u64,
    length: usize,
) -> Result<(Vec<u8>, u64), String> {
    let full = validate_rel_path(root, path)?;
    paths::refuse_outside_symlink(root, &full, path)?;
    let meta =
        std::fs::metadata(&full).map_err(|_| format!("`{path}` not found in the working tree"))?;
    if !meta.is_file() {
        return Err(format!("`{path}` is not a regular file"));
    }
    let want =
        (length.min(READ_RANGE_MAX_BYTES) as u64).min(meta.len().saturating_sub(offset)) as usize;
    let mut file = std::fs::File::open(&full).map_err(|e| format!("opening `{path}`: {e}"))?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("seeking `{path}`: {e}"))?;
    }
    let mut buf = vec![0u8; want];
    file.read_exact(&mut buf)
        .map_err(|e| format!("reading `{path}`: {e}"))?;
    Ok((buf, meta.len()))
}

/// Synchronous body of [`repo_list_dir`]: one bounded, gitignore-aware
/// `read_dir` level. `submodules` carries the index's gitlink paths
/// (repository-relative) so their directories surface as `Submodule`.
pub(crate) fn list_dir_impl(
    root: &Path,
    path: &str,
    include_ignored: bool,
    submodules: &[String],
    cap: usize,
) -> Result<DirListing, String> {
    // "" lists the workdir root itself; anything else must be relative.
    let full = if path.is_empty() {
        root.to_path_buf()
    } else {
        validate_rel_path(root, path)?
    };
    let meta = std::fs::metadata(&full).map_err(|e| format!("`{path}`: {e}"))?;
    if !meta.is_dir() {
        return Err(format!("`{path}` is not a directory"));
    }

    let mut builder = ignore::WalkBuilder::new(&full);
    builder.max_depth(Some(1));
    // Dotfiles (.gitignore, .github, …) are first-class browser content.
    builder.hidden(false);
    if include_ignored {
        // Show what git would hide: every filter off.
        builder
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false);
        builder.ignore(false).parents(false).require_git(false);
    } else {
        // A repo is always a git repo here; requiring it keeps the
        // .gitignore chain (root → nested → exclude file) active.
        builder.require_git(false);
    }
    // `.git` itself never browses (metadata store, not content).
    builder.filter_entry(|entry| entry.file_name() != ".git");

    let mut entries: Vec<DirEntryInfo> = Vec::new();
    let mut truncated = false;
    for entry in builder.build().flatten() {
        // Depth 0 is the walked dir itself.
        if entry.depth() == 0 {
            continue;
        }
        if entries.len() >= cap {
            truncated = true;
            break;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = rel_string(entry.path(), root);
        let kind = if file_type.is_symlink() {
            DirEntryKind::Symlink
        } else if file_type.is_dir() {
            if submodules.iter().any(|sub| sub == &rel) {
                DirEntryKind::Submodule
            } else {
                DirEntryKind::Dir
            }
        } else {
            DirEntryKind::File
        };
        let size = match kind {
            DirEntryKind::File => entry.metadata().ok().map(|m| m.len()),
            _ => None,
        };
        entries.push(DirEntryInfo {
            name,
            path: rel,
            kind,
            size,
        });
    }
    entries.sort_by(compare_entries);
    Ok(DirListing {
        path: path.to_string(),
        entries,
        truncated,
    })
}

/// Synchronous body of [`repo_file_index`]: gitignore-respecting parallel
/// walk capped at [`MAX_INDEX_ENTRIES`]. Sizes are not collected (a stat
/// per file would dominate); quick-open only needs paths.
pub(crate) fn file_index_impl(root: &Path) -> Result<FileIndex, String> {
    file_index_impl_with_cap(root, MAX_INDEX_ENTRIES)
}

/// Per-worker entry accumulator that merges once into the shared `Vec` when
/// its walk thread finishes (closure drop), avoiding a shared mutex lock per
/// discovered file.
struct WorkerIndexCollector {
    local: Vec<FileIndexEntry>,
    shared: Arc<Mutex<Vec<FileIndexEntry>>>,
}

impl Drop for WorkerIndexCollector {
    fn drop(&mut self) {
        if self.local.is_empty() {
            return;
        }
        let mut guard = self.shared.lock();
        if guard.is_empty() {
            *guard = std::mem::take(&mut self.local);
        } else {
            guard.append(&mut self.local);
        }
    }
}

/// Cap-injectable body (tests pass a small cap to exercise truncation).
pub(crate) fn file_index_impl_with_cap(root: &Path, cap: usize) -> Result<FileIndex, String> {
    if !root.is_dir() {
        return Err("workdir is not a directory".into());
    }
    let mut builder = ignore::WalkBuilder::new(root);
    builder.hidden(false).require_git(false);
    builder.filter_entry(|entry| entry.file_name() != ".git");

    let entries: Arc<Mutex<Vec<FileIndexEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let truncated = Arc::new(AtomicBool::new(false));
    let walker = builder.build_parallel();
    {
        let entries = entries.clone();
        let count = count.clone();
        let stop = stop.clone();
        let truncated = truncated.clone();
        // One visitor per walk thread: claim slots with an AtomicUsize and
        // push into a thread-local Vec, merging once on worker exit so
        // WalkParallel never contends on a mutex per file.
        walker.run(move || {
            let mut collector = WorkerIndexCollector {
                local: Vec::new(),
                shared: entries.clone(),
            };
            let count = count.clone();
            let stop = stop.clone();
            let truncated = truncated.clone();
            Box::new(move |entry| match entry {
                Err(_) => ignore::WalkState::Continue,
                Ok(entry) => {
                    if stop.load(AtomicOrdering::Relaxed) {
                        return ignore::WalkState::Quit;
                    }
                    // Depth 0 is the workdir itself.
                    if entry.depth() == 0 {
                        return ignore::WalkState::Continue;
                    }
                    let Some(file_type) = entry.file_type() else {
                        return ignore::WalkState::Continue;
                    };
                    let path = match entry.path().strip_prefix(root) {
                        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
                        Err(_) => return ignore::WalkState::Continue,
                    };
                    if path.is_empty() {
                        return ignore::WalkState::Continue;
                    }
                    // Claim a slot atomically: guarantees entries.len() <= cap
                    // and exact `truncated` detection across all workers.
                    if count.fetch_add(1, AtomicOrdering::Relaxed) >= cap {
                        truncated.store(true, AtomicOrdering::Relaxed);
                        stop.store(true, AtomicOrdering::Relaxed);
                        return ignore::WalkState::Quit;
                    }
                    collector.local.push(FileIndexEntry {
                        path,
                        is_dir: file_type.is_dir(),
                        size: None,
                    });
                    ignore::WalkState::Continue
                }
            })
        });
    }
    let mut entries = Arc::try_unwrap(entries)
        .map_err(|_| "index collector still shared".to_string())?
        .into_inner();
    entries.sort_by(|a, b| natural_cmp(&a.path, &b.path));
    Ok(FileIndex {
        entries,
        truncated: truncated.load(AtomicOrdering::Relaxed),
    })
}

// -- Mutations ---------------------------------------------------------------------

/// Synchronous body of [`repo_write_file`]: mtime-guarded, atomic (temp
/// file + rename in the same dir), parent dirs created on demand.
/// `expected_mtime` semantics: `Some(stored)` must equal the file's current
/// mtime (or the file must be missing with `Some(0)` = "create"), otherwise
/// the file changed externally and the write is refused; `None` overwrites
/// unconditionally (unused by the editor, available for tooling).
pub(crate) fn write_file_impl(
    root: &Path,
    path: &str,
    content: &[u8],
    expected_mtime: Option<u128>,
) -> Result<FileMeta, String> {
    if contains_git_component(path) {
        return Err(format!("refusing to write inside `.git`: `{path}`"));
    }
    let full = validate_rel_path(root, path)?;
    // Never write through a link: the file browser opens the target
    // instead (ADR 0020), so a link path here is a stale editor tab.
    if std::fs::symlink_metadata(&full)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!(
            "`{path}` is a symlink; open its target instead of writing through the link"
        ));
    }
    if let Some(expected) = expected_mtime {
        let conflict = match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() => mtime_ms_from_meta(&meta) != expected,
            _ => expected != 0,
        };
        if conflict {
            return Err(format!(
                "`{path}` changed on disk (external modification); reload before saving"
            ));
        }
    }
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating parent dirs: {e}"))?;
    }
    // Atomic-ish write: never leave a truncated file on failure.
    let tmp = full.with_extension(format!(
        "{}mygitui-tmp",
        full.extension()
            .map(|e| format!("{}.", e.to_string_lossy()))
            .unwrap_or_default()
    ));
    std::fs::write(&tmp, content).map_err(|e| format!("writing `{path}`: {e}"))?;
    if let Err(err) = std::fs::rename(&tmp, &full) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("saving `{path}`: {err}"));
    }
    let classified = filekind::classify(content, true, &full);
    Ok(FileMeta {
        path: path.to_string(),
        size: content.len() as u64,
        kind: classified.kind,
        readonly: false,
        mtime_ms: mtime_ms_of(&full),
        mime: Some(classified.mime.to_string()),
        link_target: None,
        target_path: None,
    })
}

/// Synchronous body of [`repo_create_entry`].
pub(crate) fn create_entry_impl(root: &Path, path: &str, kind: NewEntryKind) -> Result<(), String> {
    if contains_git_component(path) {
        return Err(format!("refusing to create inside `.git`: `{path}`"));
    }
    let full = validate_rel_path(root, path)?;
    if full.exists() {
        return Err(format!("`{path}` already exists"));
    }
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating parent dirs: {e}"))?;
    }
    match kind {
        NewEntryKind::File => {
            std::fs::write(&full, b"").map_err(|e| format!("creating `{path}`: {e}"))
        }
        NewEntryKind::Dir => {
            std::fs::create_dir(&full).map_err(|e| format!("creating `{path}`: {e}"))
        }
    }
}

/// Synchronous body of [`repo_rename_entry`].
pub(crate) fn rename_entry_impl(root: &Path, path: &str, new_path: &str) -> Result<(), String> {
    if contains_git_component(path) || contains_git_component(new_path) {
        return Err("refusing to rename into or out of `.git`".into());
    }
    let from = validate_rel_path(root, path)?;
    let to = validate_rel_path(root, new_path)?;
    if !from.exists() {
        return Err(format!("`{path}` does not exist"));
    }
    if to.exists() {
        return Err(format!("`{new_path}` already exists"));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating parent dirs: {e}"))?;
    }
    std::fs::rename(&from, &to).map_err(|e| format!("renaming `{path}`: {e}"))
}

/// Validated target for [`delete_entry_impl`] / [`repo_delete_entry`].
struct ValidatedDelete {
    full: PathBuf,
    is_dir: bool,
}

/// Run every safety guard for entry deletion (`.git` refusal, path traversal,
/// existence, ignored-untracked guard, submodule checkout check) BEFORE any
/// checkpoint or filesystem mutation happens. When `repo` is already open,
/// reuses it instead of calling `Repository::discover`.
fn validate_delete_entry(
    root: &Path,
    path: &str,
    repo: Option<&git2::Repository>,
) -> Result<ValidatedDelete, String> {
    if contains_git_component(path) {
        return Err(format!("refusing to delete inside `.git`: `{path}`"));
    }
    let full = validate_rel_path(root, path)?;
    let meta = std::fs::metadata(&full).map_err(|e| format!("`{path}`: {e}"))?;
    // Checkpoints intentionally exclude ignored untracked files (they are
    // not part of the git snapshot), so deleting one is irreversible. Git
    // itself never cleans ignored paths without an explicit `-x`: refuse
    // and point at the reversible alternatives instead.
    if let Some(repo) = repo {
        guard_ignored_untracked_with_repo(repo, path, &full, meta.is_dir())?;
    } else if let Ok(discovered) = git2::Repository::discover(root) {
        guard_ignored_untracked_with_repo(&discovered, path, &full, meta.is_dir())?;
    }
    if meta.is_dir() && full.join(".git").exists() {
        return Err(format!(
            "`{path}` is a submodule checkout; open it as a repo instead of deleting"
        ));
    }
    Ok(ValidatedDelete {
        full,
        is_dir: meta.is_dir(),
    })
}

fn execute_validated_delete(target: &ValidatedDelete, path: &str) -> Result<(), String> {
    if target.is_dir {
        std::fs::remove_dir_all(&target.full).map_err(|e| format!("deleting `{path}`: {e}"))
    } else {
        std::fs::remove_file(&target.full).map_err(|e| format!("deleting `{path}`: {e}"))
    }
}

/// Synchronous body of [`repo_delete_entry`] (standalone variant without
/// checkpointing, used by unit tests). Refuses `.git` internals and submodule
/// checkouts (a dir with its own `.git` — open it as a repo instead).
#[cfg(test)]
pub(crate) fn delete_entry_impl(root: &Path, path: &str) -> Result<(), String> {
    let target = validate_delete_entry(root, path, None)?;
    execute_validated_delete(&target, path)
}

/// Validate, snapshot a checkpoint using the already-locked `repo`, and then
/// delete the entry on disk so a refused delete never leaves an orphan
/// checkpoint behind.
fn delete_entry_with_checkpoint(
    root: &Path,
    path: &str,
    repo: &Mutex<git2::Repository>,
    engine: &dyn crate::engine::git_engine::GitEngineM3,
) -> Result<crate::engine::types::CheckpointInfo, String> {
    let (target, checkpoint) = {
        let guard = repo.lock();
        let target = validate_delete_entry(root, path, Some(&guard))?;
        let checkpoint = engine
            .checkpoint_create(&guard, &format!("delete {path}"))
            .map_err(|e| e.to_string())?;
        (target, checkpoint)
    };
    execute_validated_delete(&target, path)?;
    Ok(checkpoint)
}

/// Reject deletion of an entry that exists only because it is gitignored:
/// no checkpoint can restore it. A tracked file (or a directory containing
/// tracked entries) stays deletable — the checkpoint covers those bytes.
fn guard_ignored_untracked_with_repo(
    repo: &git2::Repository,
    path: &str,
    full: &Path,
    is_dir: bool,
) -> Result<(), String> {
    let Some(workdir) = repo.workdir() else {
        return Ok(());
    };
    // Canonicalize before the containment test: callers hand us the path in
    // whatever form their OS uses (macOS temp dirs live behind the /var
    // symlink, Windows CI temp dirs use short names), while libgit2 reports
    // the resolved workdir. A raw prefix compare then misses and the guard
    // would silently allow deleting ignored data.
    let canon_full = full
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(full.file_name())
        .map(|(parent, name)| parent.join(name));
    let (Some(canon_full), Ok(canon_workdir)) = (canon_full, workdir.canonicalize()) else {
        return Ok(());
    };
    let Ok(rel) = canon_full.strip_prefix(&canon_workdir) else {
        return Ok(());
    };
    // libgit2 speaks `/`-separated repo-relative paths on every platform.
    let rel = rel.to_string_lossy().replace('\\', "/");
    // Directory ignore patterns are written with a trailing slash; libgit2
    // stats the path, but try the explicit directory form too.
    let ignored = repo.status_should_ignore(Path::new(&rel)).unwrap_or(false)
        || (is_dir && {
            let dir_form = format!("{}/", rel.trim_end_matches('/'));
            repo.status_should_ignore(Path::new(&dir_form))
                .unwrap_or(false)
        });
    if !ignored {
        return Ok(());
    }
    let Ok(index) = repo.index() else {
        return Ok(());
    };
    let tracked = if is_dir {
        let prefix = format!("{}/", rel.trim_end_matches('/'));
        index
            .iter()
            .any(|entry| String::from_utf8_lossy(&entry.path).starts_with(&prefix))
    } else {
        index.get_path(Path::new(&rel), 0).is_some()
    };
    if tracked {
        return Ok(());
    }
    Err(format!(
        "refusing to delete `{path}`: it is a gitignored untracked entry that Undo cannot restore; move or rename it instead"
    ))
}

// -- Queue plumbing --------------------------------------------------------------

/// Enqueue a filesystem mutation on the repo's serial queue: `f` runs
/// without the repo mutex (pure fs work), the generation is bumped after it
/// finishes so the watcher-driven UI refresh picks the change up.
fn enqueue_fs_mutation<T, F>(
    handle: &RepoHandle,
    kind: &'static str,
    f: F,
) -> tokio::sync::oneshot::Receiver<Result<T, String>>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let generation = handle.generation_shared();
    let (_op_id, rx) = handle.ops().enqueue(kind, move |_ctx| {
        let result = f();
        generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        result
    });
    rx
}

fn get_handle(state: &RepoManager, repo_id: &RepoId) -> Result<Arc<RepoHandle>, String> {
    state
        .get(repo_id)
        .ok_or_else(|| format!("repo not open: {}", repo_id.0))
}

// -- Tauri commands ---------------------------------------------------------------

/// One directory level of the working tree (contracts.md). Queued read:
/// the index walk for submodule marking shares the repo lock with other ops.
/// Remote repos enqueue the SFTP listing silently on the same queue.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_list_dir(
    repo_id: RepoId,
    path: String,
    include_ignored: bool,
    state: State<'_, RepoManager>,
) -> Result<DirListing, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote read: same silent read-lane slot; the submodule marking
        // comes from the device's index inside `list_dir` itself.
        let ws = remote.workspace();
        let (_op_id, rx) = handle
            .ops()
            .enqueue_read_lane("list_dir", move |_ctx| ws.list_dir(&path, include_ignored));
        return finish(rx).await;
    }
    let root = handle.root.clone();
    let _ = handle.repo()?;
    let handle_for_op = handle.clone();
    let (_op_id, rx) = handle.ops().enqueue_read_lane("list_dir", move |_ctx| {
        let submodules = handle_for_op.gitlinks();
        list_dir_impl(&root, &path, include_ignored, &submodules, MAX_LIST_ENTRIES)
    });
    rx.await
        .map_err(|_| "op queue closed before completion".to_string())?
}

/// Size/content-classification/readonly/mtime for one file — lets the FE
/// decide how to open a file before transferring any bytes.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_stat_file(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<FileMeta, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote read: silent queue slot like `list_dir` (the SFTP stat
        // blocks, so it must stay off the async runtime).
        let ws = remote.workspace();
        let (_op_id, rx) = handle
            .ops()
            .enqueue_read_lane("stat_file", move |_ctx| ws.stat_file(&path));
        return finish(rx).await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || stat_file_impl(&root, &path))
        .await
        .map_err(|e| format!("stat_file task failed: {e}"))?
}

/// Write file content to the worktree (the file editor's save). Queued
/// mutation: serialized with every other op, generation-bumped so the
/// watcher refreshes status/diffs. Remote repos run the same mtime-guarded
/// write on the device over SFTP, queued as a mutation identically.
///
/// `content_b64` is base64 (STANDARD, with padding): the FE encodes the
/// bytes once and the bridge carries a compact string instead of a JSON
/// number array (~7-8 bytes per byte of file).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_write_file(
    repo_id: RepoId,
    path: String,
    content_b64: String,
    expected_mtime: Option<u128>,
    state: State<'_, RepoManager>,
) -> Result<FileMeta, String> {
    let content = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        content_b64.as_bytes(),
    )
    .map_err(|e| format!("invalid file content encoding: {e}"))?;
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        let remote = Arc::clone(remote);
        return finish(enqueue_fs_mutation(&handle, "write_file", move || {
            remote
                .workspace()
                .write_file(&path, &content, expected_mtime)
        }))
        .await;
    }
    let root = handle.root.clone();
    finish(enqueue_fs_mutation(&handle, "write_file", move || {
        write_file_impl(&root, &path, &content, expected_mtime)
    }))
    .await
}

/// Create an empty file or a directory (with parents).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_create_entry(
    repo_id: RepoId,
    path: String,
    kind: NewEntryKind,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        let remote = Arc::clone(remote);
        return finish(enqueue_fs_mutation(&handle, "create_entry", move || {
            remote.workspace().create_entry(&path, kind)
        }))
        .await;
    }
    let root = handle.root.clone();
    finish(enqueue_fs_mutation(&handle, "create_entry", move || {
        create_entry_impl(&root, &path, kind)
    }))
    .await
}

/// Rename/move a file or directory within the worktree.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_rename_entry(
    repo_id: RepoId,
    path: String,
    new_path: String,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        let remote = Arc::clone(remote);
        return finish(enqueue_fs_mutation(&handle, "rename_entry", move || {
            remote.workspace().rename_entry(&path, &new_path)
        }))
        .await;
    }
    let root = handle.root.clone();
    finish(enqueue_fs_mutation(&handle, "rename_entry", move || {
        rename_entry_impl(&root, &path, &new_path)
    }))
    .await
}

/// Delete a file or directory tree. A checkpoint is snapshotted BEFORE the
/// deletion (same ordering rule as discard/repo_clean) so the delete is
/// undoable from the Undo panel. Remote repos snapshot via the device's git
/// engine inside the same queued mutation, before the SFTP delete.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_delete_entry(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<crate::engine::types::CheckpointInfo, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Same ordering as local: checkpoint the pre-delete state first,
        // then delete — a failed delete leaves the checkpoint behind but
        // touches nothing else (exactly the local property mismatch).
        let remote = Arc::clone(remote);
        return finish(enqueue_fs_mutation(&handle, "delete_entry", move || {
            let checkpoint = remote.git().checkpoint_create(&format!("delete {path}"))?;
            remote.workspace().delete_entry(&path)?;
            Ok(checkpoint)
        }))
        .await;
    }
    let root = handle.root.clone();
    let engine = handle.m3();
    let repo = handle.repo()?;
    finish(enqueue_fs_mutation(&handle, "delete_entry", move || {
        // Guard first: a failed delete must leave the repo untouched (no
        // orphan checkpoint), and the checkpoint must capture the pre-delete
        // state.
        delete_entry_with_checkpoint(&root, &path, &repo, engine.as_ref())
    }))
    .await
}

/// Flat, gitignore-respecting file index for quick-open (Ctrl+P). Remote
/// repos enqueue the device-side `git ls-files` walk silently like the
/// other reads.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_file_index(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<FileIndex, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        let ws = remote.workspace();
        let (_op_id, rx) = handle
            .ops()
            .enqueue_read_lane("file_index", move |_ctx| ws.file_index());
        return finish(rx).await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || file_index_impl(&root))
        .await
        .map_err(|e| format!("file_index task failed: {e}"))?
}

/// Await an enqueued op's result (worker done or queue closed).
async fn finish<T>(rx: tokio::sync::oneshot::Receiver<Result<T, String>>) -> Result<T, String> {
    rx.await
        .map_err(|_| "op queue closed before completion".to_string())?
}

#[cfg(test)]
mod r14_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-workspace-r14-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn natural_cmp_ascii_fast_path_matches_unicode_lowercase_and_digits() {
        // Exhaustively verify ASCII fast path matches `char::to_lowercase()`
        // with case tiebreak for all 128 x 128 ASCII single-char pairs.
        for a in 0u8..128 {
            let ca = char::from(a);
            let sa = ca.to_string();
            for b in 0u8..128 {
                let cb = char::from(b);
                let sb = cb.to_string();
                let expected = if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let at = sa.trim_start_matches('0');
                    let bt = sb.trim_start_matches('0');
                    at.len().cmp(&bt.len()).then_with(|| at.cmp(bt))
                } else {
                    ca.to_lowercase()
                        .cmp(cb.to_lowercase())
                        .then_with(|| ca.cmp(&cb))
                };
                assert_eq!(
                    natural_cmp(&sa, &sb),
                    expected,
                    "mismatch for {a:?} vs {b:?}"
                );
            }
        }

        // Digit runs + leading zeros + non-ASCII fallback.
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("file002", "file2"), Ordering::Equal);
        assert_eq!(natural_cmp("file0", "file00"), Ordering::Equal);
        assert_eq!(natural_cmp("Äpfel", "äpfel"), Ordering::Less);
        assert_eq!(natural_cmp("über2", "über10"), Ordering::Less);
    }

    #[test]
    fn file_index_atomic_cap_preserves_exact_count_and_truncated_flag() {
        let dir = temp_dir("atomic-cap");
        for i in 0..40 {
            let sub = dir.join(format!("d{}", i % 4));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("f{i}.txt")), "x").unwrap();
        }

        // Total entries = 4 dirs + 40 files = 44.
        let full = file_index_impl_with_cap(&dir, 100).unwrap();
        assert_eq!(full.entries.len(), 44);
        assert!(!full.truncated);

        // Exact cap: not truncated.
        let exact = file_index_impl_with_cap(&dir, 44).unwrap();
        assert_eq!(exact.entries.len(), 44);
        assert!(!exact.truncated);

        // Smaller cap: strictly <= cap (specifically == cap) and truncated.
        let capped = file_index_impl_with_cap(&dir, 15).unwrap();
        assert_eq!(capped.entries.len(), 15);
        assert!(capped.truncated);

        // Cap of 0 on non-empty dir: 0 entries, truncated.
        let zero = file_index_impl_with_cap(&dir, 0).unwrap();
        assert!(zero.entries.is_empty());
        assert!(zero.truncated);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_and_write_agree_on_the_shared_classifier() {
        use crate::filekind::FileKind;

        let dir = temp_dir("classify-write");
        let written = write_file_impl(&dir, "notes.md", b"# hi", Some(0)).unwrap();
        assert_eq!(written.kind, FileKind::Markdown);
        assert_eq!(written.mime.as_deref(), Some("text/markdown"));
        assert_eq!(written.size, 4);
        let statted = stat_file_impl(&dir, "notes.md").unwrap();
        assert_eq!(statted.kind, FileKind::Markdown);
        assert_eq!(statted.mime, written.mime);
        assert_eq!(statted.mtime_ms, written.mtime_ms);

        // A magic number outranks a misleading extension, on disk as on write.
        let jpeg = [0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x00, 0x00, 0x00];
        let written = write_file_impl(&dir, "photo.txt", &jpeg, Some(0)).unwrap();
        assert_eq!(written.kind, FileKind::Image);
        assert_eq!(
            stat_file_impl(&dir, "photo.txt").unwrap().kind,
            FileKind::Image
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_its_own_kind_and_never_written_through() {
        use crate::filekind::FileKind;

        let dir = temp_dir("symlink-kind");
        std::fs::write(dir.join("real.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("real.txt", dir.join("link.txt")).unwrap();

        let meta = stat_file_impl(&dir, "link.txt").unwrap();
        assert_eq!(meta.kind, FileKind::Symlink);
        assert!(meta.readonly);
        assert_eq!(meta.link_target.as_deref(), Some("real.txt"));
        assert_eq!(meta.target_path.as_deref(), Some("real.txt"));

        // Writing through the link is refused; the target stays as it was.
        assert!(write_file_impl(&dir, "link.txt", b"x", Some(0)).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("real.txt")).unwrap(),
            "hello"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_entry_with_checkpoint_validates_before_creating_checkpoint() {
        use crate::engine::git_engine::GitEngineM3;

        let dir = temp_dir("delete-ckpt");
        let repo = git2::Repository::init(&dir).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Tester").unwrap();
        cfg.set_str("user.email", "tester@example.com").unwrap();
        drop(cfg);

        // Initial commit with .gitignore + tracked file.
        std::fs::write(dir.join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(dir.join("tracked.txt"), "hello\n").unwrap();
        {
            let mut idx = repo.index().unwrap();
            idx.add_path(Path::new(".gitignore")).unwrap();
            idx.add_path(Path::new("tracked.txt")).unwrap();
            idx.write().unwrap();
            let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
            let sig = repo.signature().unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        std::fs::write(dir.join("ignored.log"), "secret\n").unwrap();
        std::fs::create_dir_all(dir.join("submod/.git")).unwrap();

        let repo_mutex = Mutex::new(repo);
        let engine = crate::engine::libgit2::Libgit2Engine::new();

        // Every refused delete must NOT create a checkpoint.
        for bad in [
            ".git/HEAD",
            "../outside",
            "missing.txt",
            "ignored.log",
            "submod",
        ] {
            let err = delete_entry_with_checkpoint(&dir, bad, &repo_mutex, &engine);
            assert!(err.is_err(), "{bad} should be refused");
            let checkpoints = engine.checkpoints(&repo_mutex.lock()).unwrap();
            assert!(
                checkpoints.is_empty(),
                "refused delete of `{bad}` must not create a checkpoint"
            );
        }

        // Valid delete creates a checkpoint and removes the file.
        let ckpt = delete_entry_with_checkpoint(&dir, "tracked.txt", &repo_mutex, &engine)
            .expect("tracked file delete succeeds");
        assert!(!dir.join("tracked.txt").exists());
        let checkpoints = engine.checkpoints(&repo_mutex.lock()).unwrap();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].id, ckpt.id);

        drop(repo_mutex);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
