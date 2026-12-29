//! Remote workspace: workdir file operations over SFTP for one open remote
//! repo. Mirrors the local `workspace.rs` surface (`repo_list_dir`,
//! `repo_stat_file`, `repo_read_file`, `repo_write_file`, create/rename/
//! delete, quick-open index) and REUSES its DTO types so the FE sees no
//! difference.
//!
//! Path discipline: every FE-supplied path is repository-relative POSIX and
//! validated by [`validate_rel_posix`] (no absolute form, no `..`, no `.git`
//! for mutations — same rules as the local `validate_rel_path`). Symlinks
//! are their own File kind and never auto-followed (ADR 0020): a read that
//! would follow a link out of the workdir is refused, exactly like the
//! local lane. What a file *is* comes from the one classifier in
//! [`crate::filekind`].

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{OpenFlags, StatusCode};

use super::quoting::shell_quote;
use super::transport::{DeviceSession, DEFAULT_EXEC_TIMEOUT};
use crate::engine::types::BlobInfo;
use crate::filekind::{self, FileKind};
use crate::workspace::{
    DirEntryInfo, DirEntryKind, DirListing, FileIndex, FileIndexEntry, FileMeta, NewEntryKind,
};

/// `repo_list_dir` cap (matches contracts.md).
pub const MAX_LIST_ENTRIES: usize = 5000;
/// `repo_file_index` cap.
pub const MAX_INDEX_ENTRIES: usize = 50_000;
/// Single-file read cap — the one preview cap every lane shares.
pub const MAX_READ_BYTES: usize = filekind::PREVIEW_MAX_BYTES as usize;
/// Most bytes one range read returns (the hex fallback's page unit); the
/// worktree lane's `workspace::READ_RANGE_MAX_BYTES` twin.
pub const MAX_RANGE_BYTES: usize = crate::workspace::READ_RANGE_MAX_BYTES;

/// Validate a repo-relative POSIX path: not absolute, no `..` components,
/// no backslashes. Empty input is the workdir root (`""`). Returns the
/// clean path.
pub fn validate_rel_posix(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Ok(String::new());
    }
    if path.starts_with('/') {
        return Err(format!("path must be workdir-relative: `{path}`"));
    }
    if path.contains('\\') {
        return Err(format!(
            "backslashes are not valid remote path separators: `{path}`"
        ));
    }
    let mut clean = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => continue, // tolerate doubled/./ separators
            ".." => return Err(format!("path escapes the workdir: `{path}`")),
            other => clean.push(other),
        }
    }
    if clean.is_empty() {
        return Err("path is empty".to_string());
    }
    Ok(clean.join("/"))
}

pub(super) fn join_abs(root: &str, rel: &str) -> String {
    if rel.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{rel}")
    }
}

/// Internal error classification for [`RemoteWorkspace::sftp_op`].
/// Protocol-level SFTP status errors (e.g. `ENOENT`, `EACCES`) leave the
/// shared SFTP channel healthy; only transport/EOF/IO/timeout/session errors
/// warrant invalidating it.
enum SftpOpError {
    Protocol(String),
    Transport(String),
}

impl SftpOpError {
    fn from_sftp(context: &str, err: russh_sftp::client::error::Error) -> Self {
        let msg = format!("{context}: {err}");
        if is_sftp_protocol_error(&err) {
            Self::Protocol(msg)
        } else {
            Self::Transport(msg)
        }
    }

    fn from_io(context: &str, err: std::io::Error) -> Self {
        Self::Transport(format!("{context}: {err}"))
    }

    fn into_message(self) -> String {
        match self {
            Self::Protocol(m) | Self::Transport(m) => m,
        }
    }

    fn should_invalidate(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

fn is_sftp_protocol_error(err: &russh_sftp::client::error::Error) -> bool {
    matches!(err, russh_sftp::client::error::Error::Status(_))
}

fn meta_mtime_ms(meta: &russh_sftp::client::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// `real` relative to the workdir `root` (POSIX), or `None` when it is not
/// under `root` — on component boundaries, so `/r/x` is not inside `/r/xy`.
fn inside_rel(root: &str, real: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let rel = if real == root {
        String::new()
    } else {
        real.strip_prefix(root)?.strip_prefix('/')?.to_string()
    };
    // An unnormalized climb (`..`) is never a containment proof.
    if rel.split('/').any(|component| component == "..") {
        return None;
    }
    Some(rel)
}

/// Resolve `.` and `..` lexically in an absolute POSIX path (`..` past
/// the root stays at the root).
fn normalize_posix(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    format!("/{}", out.join("/"))
}

/// Where the symlink at `abs` points, relative to the workdir `root` —
/// the SFTP twin of `engine::paths::symlink_target_rel`: `Some` only when
/// the whole chain resolves inside; a broken link resolves lexically
/// against its real parent directory.
async fn symlink_target_rel(
    sftp: &SftpSession,
    root: &str,
    abs: &str,
) -> Result<Option<String>, SftpOpError> {
    let target = sftp
        .read_link(abs)
        .await
        .map_err(|e| SftpOpError::from_sftp(&format!("readlink {abs}"), e))?;
    if let (Ok(root), Ok(real)) = tokio::join!(sftp.canonicalize(root), sftp.canonicalize(abs)) {
        return Ok(inside_rel(&root, &real));
    }
    let parent = abs.rsplit_once('/').map(|(p, _)| p).unwrap_or("/");
    let (Ok(root), Ok(parent)) = tokio::join!(sftp.canonicalize(root), sftp.canonicalize(parent))
    else {
        return Ok(None);
    };
    let joined = if target.starts_with('/') {
        target
    } else {
        format!("{parent}/{target}")
    };
    Ok(inside_rel(&root, &normalize_posix(&joined)))
}

/// Cumulative absolute paths of `rel`'s components under `root`
/// (`rel = a/b` → `[root/a, root/a/b]`): the prefixes a workdir read
/// walks when judging symlink components one by one.
fn symlink_component_paths(root: &str, rel: &str) -> Vec<String> {
    let root = root.trim_end_matches('/');
    let mut out = Vec::new();
    let mut current = root.to_string();
    for component in rel.split('/').filter(|c| !c.is_empty() && *c != ".") {
        current = format!("{current}/{component}");
        out.push(current.clone());
    }
    out
}

/// Symlink containment for a workdir read: every link in the chain — a
/// linked parent directory included — must resolve inside the workdir,
/// and one that escapes is refused instead of followed. An existing
/// path is judged by the server's canonicalization of the whole chain;
/// a broken or missing tail falls back to judging each symlink
/// component on its own.
async fn guard_symlink_read(
    sftp: &SftpSession,
    root: &str,
    abs: &str,
    rel: &str,
) -> Result<(), SftpOpError> {
    let refuse = || {
        SftpOpError::Protocol(format!(
            "`{rel}` is a symlink to a target outside the workdir"
        ))
    };
    if let (Ok(real_root), Ok(real)) = tokio::join!(sftp.canonicalize(root), sftp.canonicalize(abs))
    {
        return if inside_rel(&real_root, &real).is_some() {
            Ok(())
        } else {
            Err(refuse())
        };
    }
    for current in symlink_component_paths(root, rel) {
        let is_link = match sftp.symlink_metadata(&current).await {
            Ok(meta) => meta.file_type().is_symlink(),
            // Missing component: nothing under it exists either, and the
            // caller's own open/read reports the miss.
            Err(e) if is_sftp_protocol_error(&e) => break,
            Err(e) => {
                return Err(SftpOpError::from_sftp(&format!("stat {rel}"), e));
            }
        };
        if is_link && symlink_target_rel(sftp, root, &current).await?.is_none() {
            return Err(refuse());
        }
    }
    Ok(())
}

/// Read at most `length` bytes of an SFTP file starting at `offset` — the
/// one device-side range read, shared by the repo and Machine lanes. SFTP
/// reads name their offset, so the seek moves nothing on the wire; an
/// offset past the end yields an empty buffer, not an error.
pub async fn sftp_read_range(
    file: &mut russh_sftp::client::fs::File,
    offset: u64,
    length: usize,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; length];
    let mut read = 0usize;
    while read < length {
        let n = file.read(&mut buf[read..]).await?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);
    Ok(buf)
}

/// Unquote a git C-quoted path (surrounded by `"..."`) when control characters
/// are present despite `-c core.quotepath=false`.
fn unquote_git_c_path(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) else {
        return s.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b't' => out.push(b'\t'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b'a' => out.push(0x07),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'v' => out.push(0x0b),
                b'0'..=b'7' if i + 2 < bytes.len() => {
                    let (b0, b1, b2) = (bytes[i], bytes[i + 1], bytes[i + 2]);
                    if (b'0'..=b'7').contains(&b1) && (b'0'..=b'7').contains(&b2) {
                        let val = u16::from(b0 - b'0') * 64
                            + u16::from(b1 - b'0') * 8
                            + u16::from(b2 - b'0');
                        if val <= 255 {
                            out.push(val as u8);
                            i += 2;
                        } else {
                            out.push(b0);
                        }
                    } else {
                        out.push(b0);
                    }
                }
                other => out.push(other),
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `git ls-files -s` lines filtered to mode `160000` into a set of
/// repo-relative submodule paths.
fn parse_gitlink_lines(raw: &str) -> HashSet<String> {
    raw.lines()
        .filter(|line| line.starts_with("160000 "))
        .filter_map(|line| line.split_once('\t').map(|(_, p)| unquote_git_c_path(p)))
        .collect()
}

/// One remote repo's SFTP-backed file surface.
pub struct RemoteWorkspace {
    pub session: Arc<DeviceSession>,
    /// Absolute POSIX workdir path on the device.
    pub root: String,
}

impl RemoteWorkspace {
    pub fn new(session: Arc<DeviceSession>, root: String) -> Self {
        Self { session, root }
    }

    fn block<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        tauri::async_runtime::block_on(fut)
    }

    /// Run one SFTP-backed operation. Transport/EOF/IO/timeout errors
    /// invalidate the device's cached SFTP session so the next op re-opens;
    /// SFTP protocol status errors (`ENOENT`, `EACCES`, etc.) leave the
    /// shared channel intact.
    fn sftp_op<T>(
        &self,
        fut: impl std::future::Future<Output = Result<T, SftpOpError>>,
    ) -> Result<T, String> {
        match self.block(fut) {
            Ok(v) => Ok(v),
            Err(err) => {
                if err.should_invalidate() {
                    self.session.sftp_invalidate();
                }
                Err(err.into_message())
            }
        }
    }

    // ---------- listing ----------

    pub fn list_dir(&self, path: &str, include_ignored: bool) -> Result<DirListing, String> {
        self.list_dir_with_gitlinks(path, include_ignored, true)
    }

    pub fn list_dir_with_gitlinks(
        &self,
        path: &str,
        include_ignored: bool,
        check_gitlinks: bool,
    ) -> Result<DirListing, String> {
        let rel = validate_rel_posix(path)?;
        let abs = join_abs(&self.root, &rel);
        let entries = self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            let read_dir = sftp
                .read_dir(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("read_dir {abs}"), e))?;
            let mut out: Vec<(String, bool, bool, Option<u64>)> = Vec::new(); // name, is_dir, is_symlink, size
            for entry in read_dir {
                let name = entry.file_name();
                let file_type = entry.file_type();
                let is_dir = file_type.is_dir();
                let is_symlink = file_type.is_symlink();
                let size = if is_dir {
                    None
                } else {
                    Some(entry.metadata().len())
                };
                out.push((name, is_dir, is_symlink, size));
            }
            Ok(out)
        })?;
        if entries.len() > MAX_LIST_ENTRIES {
            return Ok(DirListing {
                path: rel,
                entries: Vec::new(),
                truncated: true,
            });
        }
        // Submodule marking: index entries with mode 160000 under this dir.
        let gitlinks = if check_gitlinks {
            self.gitlink_paths(&rel, &entries)?
        } else {
            HashSet::new()
        };
        let mut rows: Vec<DirEntryInfo> = entries
            .into_iter()
            .map(|(name, is_dir, is_symlink, size)| {
                let child_path = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                let kind = if is_dir {
                    if gitlinks.contains(&child_path) {
                        DirEntryKind::Submodule
                    } else {
                        DirEntryKind::Dir
                    }
                } else if is_symlink {
                    DirEntryKind::Symlink
                } else {
                    DirEntryKind::File
                };
                DirEntryInfo {
                    name,
                    path: child_path,
                    kind,
                    size,
                }
            })
            .collect();
        rows.sort_by(|a, b| natural_cmp(&a.path, &b.path));
        let _ = include_ignored; // listing includes everything either way (gitignore filters only the index)
        Ok(DirListing {
            path: rel,
            entries: rows,
            truncated: false,
        })
    }

    /// Paths under `rel` that are gitlinks (submodule checkouts) according
    /// to the index. Filters `^160000 ` server-side so monorepos don't stream
    /// the entire tracked index over SSH.
    fn gitlink_paths(
        &self,
        rel: &str,
        entries: &[(String, bool, bool, Option<u64>)],
    ) -> Result<HashSet<String>, String> {
        let dir_prefix = if rel.is_empty() {
            String::new()
        } else {
            format!("{rel}/")
        };
        let dir_names: Vec<String> = entries
            .iter()
            .filter(|(_, is_dir, _, _)| *is_dir)
            .map(|(name, _, _, _)| name.clone())
            .collect();
        if dir_names.is_empty() {
            return Ok(HashSet::new());
        }
        let specs: String = dir_names
            .iter()
            .map(|d| format!(" {}", shell_quote(&format!("{dir_prefix}{d}"))))
            .collect();
        let args =
            format!("-c core.quotepath=false ls-files -s --{specs} | grep '^160000 ' || true");
        let raw = self.git_raw(&args)?.stdout_str();
        Ok(parse_gitlink_lines(&raw))
    }

    fn git_raw(&self, args: &str) -> Result<super::transport::ExecOutput, String> {
        let cmd = super::engine::git_command_posix(&self.root, args);
        self.block(self.session.exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT))
    }

    // ---------- stat / read / write ----------

    pub fn stat_file(&self, path: &str) -> Result<FileMeta, String> {
        let rel = validate_rel_posix(path)?;
        let abs = join_abs(&self.root, &rel);
        // lstat, not stat: a link is reported as itself, never followed.
        let meta = self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            sftp.symlink_metadata(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("stat {rel}"), e))
        })?;
        if meta.file_type().is_symlink() {
            let link_target = self.sftp_op(async {
                let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
                sftp.read_link(&abs)
                    .await
                    .map_err(|e| SftpOpError::from_sftp(&format!("readlink {rel}"), e))
            })?;
            let target_path = self.sftp_op(async {
                let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
                symlink_target_rel(&sftp, &self.root, &abs).await
            })?;
            return Ok(FileMeta {
                path: rel,
                size: meta.len(),
                kind: FileKind::Symlink,
                readonly: true,
                mtime_ms: meta_mtime_ms(&meta),
                mime: Some(filekind::SYMLINK_MIME.to_string()),
                link_target: Some(link_target),
                target_path,
            });
        }
        if meta.file_type().is_dir() {
            return Err(format!("`{rel}` is not a regular file"));
        }
        let size = meta.len();
        // Over the preview cap nothing is read: the extension is the verdict.
        let head = if size > filekind::PREVIEW_MAX_BYTES {
            Vec::new()
        } else {
            self.read_head(&rel, filekind::SNIFF_LEN)?
        };
        let classified = filekind::classify_sized(&head, size, Path::new(&rel));
        Ok(FileMeta {
            path: rel,
            size,
            kind: classified.kind,
            readonly: meta.permissions().is_readonly(),
            mtime_ms: meta_mtime_ms(&meta),
            mime: Some(classified.mime.to_string()),
            link_target: None,
            target_path: None,
        })
    }

    /// Device twin of the worktree side of `repo_blob_info`: kind, MIME
    /// and size from a bounded head read; a link reports itself.
    pub fn blob_info(&self, path: &str) -> Result<BlobInfo, String> {
        let meta = self.stat_file(path)?;
        Ok(BlobInfo {
            size: meta.size,
            kind: meta.kind,
            mime: meta.mime.unwrap_or_default(),
            link_target: meta.link_target,
        })
    }

    /// Device twin of the worktree side of `repo_read_range`: a bounded
    /// slice for the hex fallback, anywhere in the file. `length` is
    /// clamped to [`MAX_RANGE_BYTES`]; an offset past the end reads empty.
    pub fn read_range(&self, path: &str, offset: u64, length: usize) -> Result<Vec<u8>, String> {
        let rel = validate_rel_posix(path)?;
        let abs = join_abs(&self.root, &rel);
        self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            guard_symlink_read(&sftp, &self.root, &abs, &rel).await?;
            let mut file = sftp
                .open(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("open {rel}"), e))?;
            sftp_read_range(&mut file, offset, length.min(MAX_RANGE_BYTES))
                .await
                .map_err(|e| SftpOpError::from_io(&format!("read {rel}"), e))
        })
    }

    fn read_head(&self, rel: &str, cap: usize) -> Result<Vec<u8>, String> {
        let abs = join_abs(&self.root, rel);
        self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            let mut file = sftp
                .open(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("open {rel}"), e))?;
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; cap];
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| SftpOpError::from_io(&format!("read {rel}"), e))?;
            buf.truncate(n);
            Ok(buf)
        })
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        let rel = validate_rel_posix(path)?;
        let abs = join_abs(&self.root, &rel);
        self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            guard_symlink_read(&sftp, &self.root, &abs, &rel).await?;
            let mut file = sftp
                .open(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("open {rel}"), e))?;
            // Pre-size buffer from fstat metadata and reject oversized files
            // before transferring bytes. Note: russh-sftp 3.0.1 does not
            // expose raw_session() or positional read_at on File, so reads
            // proceed sequentially through AsyncRead.
            let initial_cap = match file.metadata().await {
                Ok(meta) => {
                    let len = meta.len();
                    if len > MAX_READ_BYTES as u64 {
                        return Err(SftpOpError::Protocol(format!(
                            "{rel} exceeds {} MiB",
                            MAX_READ_BYTES / 1024 / 1024
                        )));
                    }
                    len as usize
                }
                Err(_) => 0,
            };
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::with_capacity(initial_cap);
            let mut chunk = [0u8; 64 * 1024];
            loop {
                let n = file
                    .read(&mut chunk)
                    .await
                    .map_err(|e| SftpOpError::from_io(&format!("read {rel}"), e))?;
                if n == 0 {
                    break;
                }
                if buf.len() + n > MAX_READ_BYTES {
                    return Err(SftpOpError::Protocol(format!(
                        "{rel} exceeds {} MiB",
                        MAX_READ_BYTES / 1024 / 1024
                    )));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Ok(buf)
        })
    }

    pub fn write_file(
        &self,
        path: &str,
        content: &[u8],
        expected_mtime: Option<u128>,
    ) -> Result<FileMeta, String> {
        let rel = validate_rel_posix(path)?;
        if rel.is_empty() {
            return Err("cannot write the workdir root".to_string());
        }
        // Refuse .git mutations (same V1 safety as local).
        if rel.split('/').any(|c| c == ".git") {
            return Err(format!("refusing to write inside .git: `{rel}`"));
        }
        let abs = join_abs(&self.root, &rel);
        let post_meta = self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            // Never write through a link (ADR 0020): the browser opens the
            // target instead, so a link path here is a stale editor tab.
            if let Ok(meta) = sftp.symlink_metadata(&abs).await {
                if meta.file_type().is_symlink() {
                    return Err(SftpOpError::Protocol(format!(
                        "`{rel}` is a symlink; open its target instead of writing through the link"
                    )));
                }
            }
            // mtime guard (optimistic concurrency like the local editor save):
            // stat directly via metadata instead of stat_file (avoids reading 8 KiB).
            if let Some(expected) = expected_mtime {
                match sftp.metadata(&abs).await {
                    Ok(current) => {
                        let current_mtime = meta_mtime_ms(&current);
                        if current_mtime != expected {
                            return Err(SftpOpError::Protocol(format!(
                                "file changed on the device since it was opened (expected mtime {expected}, found {current_mtime})"
                            )));
                        }
                    }
                    // `Some(0)` is the create-new sentinel (parity with the
                    // local impl): a missing file is the expected state,
                    // not an error (QA-ALIGN-13).
                    Err(e) if expected == 0 && is_sftp_protocol_error(&e) => {}
                    Err(e) => {
                        return Err(SftpOpError::from_sftp(&format!("stat {rel}"), e));
                    }
                }
            }
            let mut file = sftp
                .create(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("write {rel}"), e))?;
            use tokio::io::AsyncWriteExt;
            file.write_all(content)
                .await
                .map_err(|e| SftpOpError::from_io(&format!("write {rel}"), e))?;
            file.flush()
                .await
                .map_err(|e| SftpOpError::from_io(&format!("write {rel}"), e))?;
            drop(file);
            sftp.metadata(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("stat {rel}"), e))
        })?;
        // Classify the bytes just written instead of re-reading over SFTP.
        let classified = filekind::classify(content, true, Path::new(&rel));
        Ok(FileMeta {
            path: rel,
            size: post_meta.len(),
            kind: classified.kind,
            readonly: post_meta.permissions().is_readonly(),
            mtime_ms: meta_mtime_ms(&post_meta),
            mime: Some(classified.mime.to_string()),
            link_target: None,
            target_path: None,
        })
    }

    // ---------- create / rename / delete ----------

    pub fn create_entry(&self, path: &str, kind: NewEntryKind) -> Result<(), String> {
        let rel = validate_rel_posix(path)?;
        if rel.split('/').any(|c| c == ".git") {
            return Err(format!("refusing to create inside .git: `{rel}`"));
        }
        let abs = join_abs(&self.root, &rel);
        match kind {
            NewEntryKind::File => {
                self.sftp_op(async {
                    let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
                    match sftp
                        .open_with_flags(
                            &abs,
                            OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE,
                        )
                        .await
                    {
                        Ok(_) => Ok(()),
                        Err(russh_sftp::client::error::Error::Status(status))
                            if status.status_code == StatusCode::Failure =>
                        {
                            // SFTP v3 maps EEXIST on O_CREAT|O_EXCL to StatusCode::Failure;
                            // verify existence to distinguish it from other failures.
                            if sftp.metadata(&abs).await.is_ok() {
                                Err(SftpOpError::Protocol(format!("already exists: `{rel}`")))
                            } else {
                                Err(SftpOpError::from_sftp(
                                    &format!("create {rel}"),
                                    russh_sftp::client::error::Error::Status(status),
                                ))
                            }
                        }
                        Err(e) => Err(SftpOpError::from_sftp(&format!("create {rel}"), e)),
                    }
                })?;
            }
            NewEntryKind::Dir => {
                self.sftp_op(async {
                    let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
                    sftp.create_dir(&abs)
                        .await
                        .map_err(|e| SftpOpError::from_sftp(&format!("mkdir {rel}"), e))?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    pub fn rename_entry(&self, path: &str, new_path: &str) -> Result<(), String> {
        let rel = validate_rel_posix(path)?;
        let new_rel = validate_rel_posix(new_path)?;
        if rel.split('/').any(|c| c == ".git") || new_rel.split('/').any(|c| c == ".git") {
            return Err("refusing to rename into/out of .git".to_string());
        }
        if self.exists(&new_rel)? {
            return Err(format!("target already exists: `{new_rel}`"));
        }
        let abs = join_abs(&self.root, &rel);
        let new_abs = join_abs(&self.root, &new_rel);
        self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            sftp.rename(&abs, &new_abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("rename {rel} → {new_rel}"), e))?;
            Ok(())
        })
    }

    pub fn delete_entry(&self, path: &str) -> Result<(), String> {
        let rel = validate_rel_posix(path)?;
        if rel.is_empty() || rel.split('/').any(|c| c == ".git") {
            return Err(format!("refusing to delete `{rel}`"));
        }
        let abs = join_abs(&self.root, &rel);
        self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            let meta = sftp
                .metadata(&abs)
                .await
                .map_err(|e| SftpOpError::from_sftp(&format!("stat {rel}"), e))?;
            if meta.file_type().is_dir() {
                // A directory with its own .git is a submodule checkout — refuse
                // (same rule as local; open the submodule as a repo instead).
                if sftp.metadata(&format!("{abs}/.git")).await.is_ok() {
                    return Err(SftpOpError::Protocol(format!(
                        "`{rel}` is a submodule checkout; open it as a repository instead"
                    )));
                }
                remove_dir_recursive(&sftp, &abs, &rel, 0).await?;
            } else {
                sftp.remove_file(&abs)
                    .await
                    .map_err(|e| SftpOpError::from_sftp(&format!("delete {rel}"), e))?;
            }
            Ok(())
        })
    }

    pub fn exists(&self, rel: &str) -> Result<bool, String> {
        let abs = join_abs(&self.root, rel);
        self.sftp_op(async {
            let sftp = self.session.sftp().await.map_err(SftpOpError::Transport)?;
            Ok(sftp.metadata(&abs).await.is_ok())
        })
    }

    // ---------- quick-open index ----------

    pub fn file_index(&self) -> Result<FileIndex, String> {
        // Tracked + untracked-not-ignored, one exec (the `ignore` crate walk
        // equivalent, done by git itself on the device).
        let raw = self
            .git_raw("ls-files -z -co --exclude-standard")?
            .stdout_str();
        let mut entries: Vec<FileIndexEntry> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut truncated = false;
        let push = |path: String,
                    is_dir: bool,
                    entries: &mut Vec<FileIndexEntry>,
                    seen: &mut std::collections::HashSet<String>,
                    truncated: &mut bool| {
            if seen.len() >= MAX_INDEX_ENTRIES {
                *truncated = true;
                return;
            }
            if seen.insert(path.clone()) {
                entries.push(FileIndexEntry {
                    path,
                    is_dir,
                    size: None,
                });
            }
        };
        for field in raw.split('\0').filter(|f| !f.is_empty()) {
            // Add every ancestor directory + the file itself.
            let mut depth = field.split('/').count();
            let mut cur = String::new();
            for comp in field.split('/') {
                depth -= 1;
                if depth == 0 {
                    push(
                        comp.to_string(),
                        false,
                        &mut entries,
                        &mut seen,
                        &mut truncated,
                    );
                } else {
                    if cur.is_empty() {
                        cur = comp.to_string();
                    } else {
                        cur = format!("{cur}/{comp}");
                    }
                    push(cur.clone(), true, &mut entries, &mut seen, &mut truncated);
                }
                if truncated {
                    break;
                }
            }
            if truncated {
                break;
            }
        }
        Ok(FileIndex { entries, truncated })
    }

    // ---------- repository text search ----------

    /// One-shot repository text search over the device (the legacy
    /// SSH-device lane): `git grep -n -z -I` finds candidate lines and the
    /// shared Rust matcher builds the same line previews / UTF-16 ranges
    /// as the local lane, so regex/whole-word/case semantics are decided
    /// by the matcher, never by `git grep`. Caps are applied while
    /// parsing. Cancellation cannot interrupt the remote `git grep`
    /// itself (the transport exec runs to completion), but a search
    /// cancelled before the exec never starts, and one cancelled during
    /// it still returns its parsed (partial) results flagged
    /// `cancelled: true` instead of discarding them.
    pub fn search(
        &self,
        query: &crate::search::SearchQuery,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<crate::search::SearchResponse, String> {
        use std::sync::atomic::{AtomicBool, Ordering};
        if query.pattern.is_empty() {
            return Ok(crate::search::empty_response());
        }
        let matcher = crate::search::LineMatcher::build(query)?;
        // Same glob validation (and rejection errors) as the local lane.
        crate::search::build_search_overrides(std::path::Path::new("."), query)?;
        let ere = if query.regex {
            let (text, force_i) = rust_regex_to_ere(&query.pattern)?;
            // e.g. a lone `\b`: the Rust matcher only finds zero-length
            // matches, which are dropped — the result is empty either way.
            if text.is_empty() {
                return Ok(crate::search::empty_response());
            }
            Some((text, force_i))
        } else {
            None
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(crate::search::SearchResponse {
                cancelled: true,
                ..crate::search::empty_response()
            });
        }
        let args = git_grep_args(query, ere.as_ref().map(|(t, f)| (t.as_str(), *f)))?;
        let out = self.git_raw(&args)?;
        match out.exit_code {
            0 => {
                // Parse with a fresh token: the output is already here,
                // so a cancel that landed during the exec yields the
                // parsed results flagged cancelled (like the local
                // lane's partial results), not an empty response.
                let mut resp = search_from_grep_z(
                    &out.stdout,
                    &matcher,
                    &crate::search::SearchLimits::default(),
                    &AtomicBool::new(false),
                );
                if cancel.load(Ordering::Relaxed) {
                    resp.cancelled = true;
                }
                Ok(resp)
            }
            1 => Ok(crate::search::SearchResponse {
                cancelled: cancel.load(Ordering::Relaxed),
                ..crate::search::empty_response()
            }),
            code => {
                let mut err = out.stderr_str().trim().to_string();
                if err.is_empty() {
                    err = format!("git grep failed (exit {code})");
                }
                Err(err)
            }
        }
    }
}

/// Normalize one search glob into a git pathspec glob (no `:(glob)` magic
/// prefix): leading `/` anchors to the root (already implicit in glob
/// pathspec matching); a trailing `/` means the directory subtree; a glob
/// with no `/` matches a basename anywhere (`**/<pat>`).
fn normalize_git_search_glob(pat: &str) -> String {
    let trimmed = pat.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let anchored = trimmed.starts_with('/');
    let mut p = trimmed.trim_start_matches('/');
    if p.ends_with('/') {
        p = &p[..p.len() - 1];
        if p.is_empty() {
            return String::new();
        }
        let with_subtree = format!("{p}/**");
        return if anchored || with_subtree.contains('/') {
            with_subtree
        } else {
            format!("**/{with_subtree}")
        };
    }
    if anchored || p.contains('/') {
        p.to_string()
    } else {
        format!("**/{p}")
    }
}

/// Parse a `\x`/`\u`/`\U` escape in `chars` starting at the escape letter
/// (index `at`), in `{...}` form or fixed-width (`\xFF`, `\uFFFF`,
/// `\UFFFFFFFF`). Returns the char and the index just past the escape.
fn parse_hex_escape(chars: &[char], at: usize) -> Option<(char, usize)> {
    let kind = chars[at];
    let width = match kind {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        _ => return None,
    };
    let mut j = at + 1;
    let braced = chars.get(j) == Some(&'{');
    if braced {
        j += 1;
    }
    let start = j;
    while j < chars.len() && chars[j].is_ascii_hexdigit() {
        j += 1;
    }
    let digits: String = chars[start..j].iter().collect();
    if braced {
        if chars.get(j) != Some(&'}') || digits.is_empty() {
            return None;
        }
        j += 1;
    } else if digits.len() != width {
        return None;
    }
    let value = u32::from_str_radix(&digits, 16).ok()?;
    let ch = char::from_u32(value)?;
    if ch.is_control() && ch != '\t' && ch != '\n' && ch != '\r' {
        return None;
    }
    Some((ch, j))
}

/// Translate a Rust `regex` pattern into a POSIX ERE pattern for
/// `git grep -E`, plus whether an inline `i` flag appeared (the caller
/// then forces `-i`). The ERE only pre-selects candidate lines — the
/// shared Rust matcher re-checks every line — so translations may
/// over-select but must not under-select common constructs: `\d`-family
/// classes become their ASCII equivalents, `\b` assertions are dropped,
/// non-greedy quantifiers become greedy (same language), named/
/// non-capturing groups become plain groups. Constructs with no safe
/// ERE approximation (lookaround, Unicode properties, `(?x)`, negated
/// classes or set operations inside `[...]`) reject with an error.
fn rust_regex_to_ere(pattern: &str) -> Result<(String, bool), String> {
    fn unsupported(what: &str) -> String {
        format!(
            "search pattern uses {what}, which POSIX ERE (device lane) cannot express \
             matching the local regex semantics"
        )
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut force_i = false;
    let mut in_class = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if in_class {
            match c {
                ']' => {
                    out.push(']');
                    in_class = false;
                    i += 1;
                }
                '[' => {
                    // POSIX class `[:alpha:]` (also `[:^alpha:]`) copies
                    // verbatim; any other unescaped `[` starts a nested
                    // Rust class (set operations) — unsupported.
                    if chars.get(i + 1) == Some(&':') {
                        let mut j = i + 2;
                        let mut closed = false;
                        while j + 1 < chars.len() {
                            if chars[j] == ':' && chars[j + 1] == ']' {
                                closed = true;
                                break;
                            }
                            j += 1;
                        }
                        if closed {
                            out.extend(&chars[i..j + 2]);
                            i = j + 2;
                        } else {
                            return Err(unsupported("unterminated POSIX character class"));
                        }
                    } else {
                        return Err(unsupported("nested character classes"));
                    }
                }
                '&' if chars.get(i + 1) == Some(&'&') => {
                    return Err(unsupported("character-class intersection"));
                }
                '-' if chars.get(i + 1) == Some(&'-') => {
                    return Err(unsupported("character-class difference"));
                }
                '~' if chars.get(i + 1) == Some(&'~') => {
                    return Err(unsupported("character-class symmetric difference"));
                }
                '\\' => {
                    let Some(&next) = chars.get(i + 1) else {
                        return Err(unsupported("trailing backslash"));
                    };
                    match next {
                        'd' => {
                            out.push_str("0-9");
                            i += 2;
                        }
                        'w' => {
                            out.push_str("A-Za-z0-9_");
                            i += 2;
                        }
                        's' => {
                            out.push_str("[:space:]");
                            i += 2;
                        }
                        'D' | 'W' | 'S' => {
                            return Err(unsupported("negated character classes inside [...]"));
                        }
                        'b' => {
                            out.push('\u{8}');
                            i += 2;
                        }
                        'n' => {
                            out.push('\n');
                            i += 2;
                        }
                        't' => {
                            out.push('\t');
                            i += 2;
                        }
                        'r' => {
                            out.push('\r');
                            i += 2;
                        }
                        'x' | 'u' | 'U' => {
                            let Some((ch, next_i)) = parse_hex_escape(&chars, i + 1) else {
                                return Err(unsupported("hex escapes in character classes"));
                            };
                            if matches!(ch, ']' | '\\' | '^' | '-' | '&') {
                                return Err(unsupported("hex escapes in character classes"));
                            }
                            out.push(ch);
                            i = next_i;
                        }
                        'p' | 'P' => return Err(unsupported("Unicode property classes")),
                        other => {
                            out.push('\\');
                            out.push(other);
                            i += 2;
                        }
                    }
                }
                _ => {
                    out.push(c);
                    i += 1;
                }
            }
            continue;
        }
        match c {
            '[' => {
                in_class = true;
                out.push('[');
                i += 1;
            }
            '(' if chars.get(i + 1) == Some(&'?') => {
                match chars.get(i + 2) {
                    Some(':') => {
                        out.push('(');
                        i += 3;
                    }
                    Some('=') | Some('!') => {
                        return Err(unsupported("lookaround assertions"));
                    }
                    Some('P') if chars.get(i + 3) == Some(&'=') => {
                        return Err(unsupported("backreferences"));
                    }
                    Some('#') => return Err(unsupported("regex comments")),
                    Some('P') | Some('<') => {
                        // Named group `(?P<name>...)` / `(?<name>...)`;
                        // `(?<=` / `(?<!` are lookbehind, rejected above
                        // via the '<' arm's next char check below.
                        let name_at = if chars[i + 2] == 'P' { i + 4 } else { i + 3 };
                        if chars[i + 2] == '<'
                            && matches!(chars.get(name_at), Some('=') | Some('!'))
                        {
                            return Err(unsupported("lookaround assertions"));
                        }
                        let mut j = name_at;
                        while j < chars.len() && chars[j] != '>' {
                            j += 1;
                        }
                        if j >= chars.len() {
                            return Err(unsupported("unterminated group name"));
                        }
                        out.push('(');
                        i = j + 1;
                    }
                    _ => {
                        // `(?flags)` (drop) or `(?flags:` (plain group).
                        let mut j = i + 2;
                        while j < chars.len() && (chars[j].is_ascii_alphabetic() || chars[j] == '-')
                        {
                            j += 1;
                        }
                        let flags: String = chars[i + 2..j].iter().collect();
                        let positive = flags.split('-').next().unwrap_or("");
                        if positive.contains('x') {
                            return Err(unsupported("`(?x)` ignore-whitespace mode"));
                        }
                        if positive.contains('i') {
                            force_i = true;
                        }
                        match chars.get(j) {
                            Some(')') => i = j + 1,
                            Some(':') => {
                                out.push('(');
                                i = j + 1;
                            }
                            _ => return Err(unsupported("inline flag groups")),
                        }
                    }
                }
            }
            '\\' => {
                let Some(&next) = chars.get(i + 1) else {
                    return Err(unsupported("trailing backslash"));
                };
                match next {
                    'd' => out.push_str("[0-9]"),
                    'D' => out.push_str("[^0-9]"),
                    'w' => out.push_str("[A-Za-z0-9_]"),
                    'W' => out.push_str("[^A-Za-z0-9_]"),
                    's' => out.push_str("[[:space:]]"),
                    'S' => out.push_str("[^[:space:]]"),
                    // Word-boundary assertions: dropping over-selects;
                    // the Rust matcher enforces them exactly.
                    'b' | 'B' => {}
                    'A' => out.push('^'),
                    'z' | 'Z' => out.push('$'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'x' | 'u' | 'U' => {
                        let Some((ch, next_i)) = parse_hex_escape(&chars, i + 1) else {
                            return Err(unsupported("malformed hex escapes"));
                        };
                        if ".[](){}*+?^$|\\".contains(ch) {
                            out.push('\\');
                        }
                        out.push(ch);
                        i = next_i;
                        continue;
                    }
                    'p' | 'P' => return Err(unsupported("Unicode property classes")),
                    '0'..='9' => return Err(unsupported("backreferences")),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                i += 2;
            }
            '*' | '+' | '?' => {
                out.push(c);
                i += 1;
                // Lazy marker: greediness does not change the language.
                if chars.get(i) == Some(&'?') {
                    i += 1;
                }
            }
            '{' => {
                // Counted repetition `{m}`, `{m,}`, `{m,n}` keeps its
                // lazy marker dropped; a lone `{` is a literal in both
                // engines and passes through.
                let mut j = i + 1;
                let mut digits = false;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    digits = true;
                    j += 1;
                }
                if j < chars.len() && chars[j] == ',' {
                    j += 1;
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                out.push('{');
                i += 1;
                if digits && chars.get(j) == Some(&'}') {
                    out.extend(&chars[i..=j]);
                    i = j + 1;
                    if chars.get(i) == Some(&'?') {
                        i += 1;
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    if in_class {
        return Err(unsupported("unterminated character class"));
    }
    Ok((out, force_i))
}

/// Expand glob alternation `{a,b}` (recursively; nesting-, escape- and
/// character-class-aware) into plain globs: git pathspecs have no brace
/// magic, while the local lane's globset does. Unbalanced braces pass
/// through verbatim (validation rejects them before this runs on the
/// search path). Expansion bombs reject past 64 variants.
fn expand_glob_alternates(pat: &str) -> Result<Vec<String>, String> {
    fn class_end(chars: &[char], start: usize) -> usize {
        // `start` at `[`; a `]` as the first class char is a literal.
        let mut j = start + 1;
        if chars.get(j) == Some(&'^') {
            j += 1;
        }
        if chars.get(j) == Some(&']') {
            j += 1;
        }
        while j < chars.len() {
            match chars[j] {
                '\\' => j += 2,
                ']' => return j + 1,
                _ => j += 1,
            }
        }
        chars.len()
    }
    fn expand_inner(chars: &[char], budget: &mut usize) -> Result<Vec<String>, String> {
        let mut i = 0usize;
        while i < chars.len() {
            match chars[i] {
                '\\' => i += 2,
                '[' => i = class_end(chars, i),
                '{' => {
                    // Find the matching close and its top-level commas.
                    let mut depth = 0usize;
                    let mut commas: Vec<usize> = Vec::new();
                    let mut j = i;
                    let mut close = None;
                    while j < chars.len() {
                        match chars[j] {
                            '\\' => j += 2,
                            '[' => j = class_end(chars, j),
                            '{' => {
                                depth += 1;
                                j += 1;
                            }
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    close = Some(j);
                                    break;
                                }
                                j += 1;
                            }
                            ',' if depth == 1 => {
                                commas.push(j);
                                j += 1;
                            }
                            _ => j += 1,
                        }
                    }
                    let Some(close) = close else {
                        return Ok(vec![chars.iter().collect()]);
                    };
                    let prefix: String = chars[..i].iter().collect();
                    let suffix: String = chars[close + 1..].iter().collect();
                    let mut spans: Vec<(usize, usize)> = Vec::new();
                    let mut from = i + 1;
                    for comma in &commas {
                        spans.push((from, *comma));
                        from = comma + 1;
                    }
                    spans.push((from, close));
                    let mut out = Vec::new();
                    for (s, e) in spans {
                        let mut combined: Vec<char> = Vec::new();
                        combined.extend(prefix.chars());
                        combined.extend(&chars[s..e]);
                        combined.extend(suffix.chars());
                        for variant in expand_inner(&combined, budget)? {
                            *budget = budget.saturating_sub(1);
                            if *budget == 0 {
                                return Err("include/exclude glob expands to too many alternates"
                                    .to_string());
                            }
                            out.push(variant);
                        }
                    }
                    return Ok(out);
                }
                _ => i += 1,
            }
        }
        Ok(vec![chars.iter().collect()])
    }
    let chars: Vec<char> = pat.chars().collect();
    expand_inner(&chars, &mut 64)
}

/// Build the remote `git grep` argv string (quoted for the remote shell).
/// `-I` skips binary files, `-z` makes paths/lines NUL-delimited
/// (filenames may contain newlines), `-F`/`-E` select literal/translated
/// regex (see [`rust_regex_to_ere`]), `--untracked` includes untracked
/// non-ignored files. Whole-word is deliberately NOT passed as `-w`:
/// the shared Rust matcher enforces the query's exact boundaries, and
/// `git grep -w` would under-select for patterns whose edges are
/// non-word characters.
fn git_grep_args(
    query: &crate::search::SearchQuery,
    ere: Option<(&str, bool)>,
) -> Result<String, String> {
    let mut args = String::from("grep -n -z -I --no-color --untracked");
    let force_i = ere.map(|(_, f)| f).unwrap_or(false);
    if !query.case_sensitive || force_i {
        args.push_str(" -i");
    }
    match ere {
        Some((text, _)) => {
            args.push_str(" -E -e ");
            args.push_str(&shell_quote(text));
        }
        None => {
            args.push_str(" -F -e ");
            args.push_str(&shell_quote(&query.pattern));
        }
    }

    let mut pathspecs: Vec<String> = Vec::new();
    for pat in &query.include {
        for expanded in expand_glob_alternates(pat.trim())? {
            let p = normalize_git_search_glob(&expanded);
            if !p.is_empty() {
                pathspecs.push(format!(":(glob){p}"));
            }
        }
    }
    for pat in &query.exclude {
        for expanded in expand_glob_alternates(pat.trim())? {
            let p = normalize_git_search_glob(&expanded);
            if !p.is_empty() {
                pathspecs.push(format!(":(exclude,glob){p}"));
            }
        }
    }
    if !pathspecs.is_empty() {
        args.push_str(" --");
        for p in &pathspecs {
            args.push(' ');
            args.push_str(&shell_quote(p));
        }
    }
    Ok(args)
}

/// Parse `git grep -n -z` output (`path\0line\0content\n` per matching
/// line) into a capped [`crate::search::SearchResponse`]. Pure so tests
/// can exercise it without an SSH session.
pub(crate) fn search_from_grep_z(
    raw: &[u8],
    matcher: &crate::search::LineMatcher,
    limits: &crate::search::SearchLimits,
    cancel: &std::sync::atomic::AtomicBool,
) -> crate::search::SearchResponse {
    use crate::search::{build_line_record, SearchFileResult, SearchLineMatch, SearchResponse};
    use std::collections::HashMap;

    let mut files: Vec<SearchFileResult> = Vec::new();
    let mut file_index: HashMap<String, usize> = HashMap::new();
    let mut file_counts: Vec<usize> = Vec::new();
    let mut included = Vec::new();
    let mut total_matches = 0usize;
    let mut truncated = false;
    let mut cancelled = false;
    let mut pos = 0usize;
    let mut stop = false;

    while pos < raw.len() && !stop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        // filename up to NUL (may itself contain newlines). A record
        // that ends mid-way means the output was cut off — flag
        // truncation instead of silently dropping the tail.
        let Some(rel_nul) = raw[pos..].iter().position(|&b| b == 0) else {
            truncated = true;
            break;
        };
        let path = String::from_utf8_lossy(&raw[pos..pos + rel_nul]).into_owned();
        pos += rel_nul + 1;
        // 1-based line number up to NUL
        let Some(line_nul) = raw[pos..].iter().position(|&b| b == 0) else {
            truncated = true;
            break;
        };
        let line_no = std::str::from_utf8(&raw[pos..pos + line_nul])
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        pos += line_nul + 1;
        let Some(line_no) = line_no else {
            truncated = true;
            break;
        };
        if line_no == 0 {
            truncated = true;
            break;
        }
        // line content up to the record-terminating newline
        let content_end = raw[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i)
            .unwrap_or(raw.len());
        let content = &raw[pos..content_end];
        pos = if content_end < raw.len() {
            content_end + 1
        } else {
            raw.len()
        };
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        let line = String::from_utf8_lossy(content);
        if path.is_empty() {
            continue;
        }

        let mut found = matcher.matches(&line).peekable();
        // git grep over-selects by design (ERE pre-filter); lines the
        // shared Rust matcher does not match are not results — no
        // synthesized occurrence, no phantom counts.
        if found.peek().is_none() {
            continue;
        }

        let idx = *file_index.entry(path.clone()).or_insert_with(|| {
            let i = files.len();
            files.push(SearchFileResult {
                path: path.clone(),
                matches: Vec::new(),
                match_count: 0,
            });
            file_counts.push(0);
            i
        });
        let per_file_rem = limits.max_matches_per_file.saturating_sub(file_counts[idx]);
        let total_rem = limits.max_total_matches.saturating_sub(total_matches);
        included.clear();
        included.extend(found.by_ref().take(per_file_rem.min(total_rem)));
        let take = included.len();
        if take == 0 {
            truncated = true;
            if total_rem == 0 {
                stop = true;
            }
            continue;
        }
        if found.next().is_some() {
            truncated = true;
            if take == total_rem && per_file_rem > total_rem {
                stop = true;
            }
        }
        let (record, _) = build_line_record(line_no, &line, &included, limits.preview_units);
        let rec: SearchLineMatch = record;
        files[idx].matches.push(rec);
        file_counts[idx] += take;
        total_matches += take;
        if total_matches >= limits.max_total_matches && pos < raw.len() {
            truncated = true;
            stop = true;
        }
    }

    for (file, count) in files.iter_mut().zip(file_counts.iter()) {
        file.match_count = (*count).min(u32::MAX as usize) as u32;
    }
    files.sort_by(|a, b| natural_cmp(&a.path, &b.path));
    SearchResponse {
        files,
        total_matches: total_matches.min(u32::MAX as usize) as u32,
        scanned_files: 0,
        truncated,
        cancelled,
    }
}

/// Recursive SFTP rmdir with a depth fuse and bounded concurrent file deletes.
fn remove_dir_recursive<'a>(
    sftp: &'a russh_sftp::client::SftpSession,
    abs: &'a str,
    rel: &'a str,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SftpOpError>> + Send + 'a>> {
    Box::pin(async move {
        if depth > 64 {
            return Err(SftpOpError::Protocol(format!(
                "delete {rel}: directory nesting too deep"
            )));
        }
        let read_dir = sftp
            .read_dir(abs)
            .await
            .map_err(|e| SftpOpError::from_sftp(&format!("read_dir {rel}"), e))?;
        let mut dirs: Vec<(String, String)> = Vec::new();
        let mut files: Vec<(String, String)> = Vec::new();
        for entry in read_dir {
            let name = entry.file_name();
            let child_abs = format!("{abs}/{name}");
            let child_rel = format!("{rel}/{name}");
            if entry.file_type().is_dir() {
                dirs.push((child_abs, child_rel));
            } else {
                files.push((child_abs, child_rel));
            }
        }
        stream::iter(files)
            .map(|(child_abs, child_rel)| async move {
                sftp.remove_file(&child_abs)
                    .await
                    .map_err(|e| SftpOpError::from_sftp(&format!("delete {child_rel}"), e))
            })
            .buffer_unordered(16)
            .try_collect::<Vec<()>>()
            .await?;
        for (child_abs, child_rel) in dirs {
            remove_dir_recursive(sftp, &child_abs, &child_rel, depth + 1).await?;
        }
        sftp.remove_dir(abs)
            .await
            .map_err(|e| SftpOpError::from_sftp(&format!("rmdir {rel}"), e))?;
        Ok(())
    })
}

/// Natural sort (digits by value) — mirrors the file tree ordering.
/// Zero-allocation slice-scanning comparator preserving exact `u64` / byte tie-breaking.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < ab.len() && ib < bb.len() {
        let a_digit = ab[ia].is_ascii_digit();
        let b_digit = bb[ib].is_ascii_digit();
        let a_start = ia;
        while ia < ab.len() && ab[ia].is_ascii_digit() == a_digit {
            ia += 1;
        }
        let b_start = ib;
        while ib < bb.len() && bb[ib].is_ascii_digit() == b_digit {
            ib += 1;
        }
        let a_chunk = &a[a_start..ia];
        let b_chunk = &b[b_start..ib];
        let ord = if a_digit && b_digit {
            match (a_chunk.parse::<u64>(), b_chunk.parse::<u64>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                _ => a_chunk.cmp(b_chunk),
            }
        } else {
            a_chunk.cmp(b_chunk)
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    (ab.len() - ia).cmp(&(bb.len() - ib))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_path_validation() {
        assert!(validate_rel_posix("src/main.rs").is_ok());
        assert_eq!(
            validate_rel_posix("src//sub/./x.rs").unwrap(),
            "src/sub/x.rs"
        );
        assert_eq!(validate_rel_posix("").unwrap(), ""); // "" = repo root (list_dir(""))
        assert!(validate_rel_posix("/abs/path").is_err());
        assert!(validate_rel_posix("a/../b").is_err());
        assert!(validate_rel_posix("..").is_err());
        assert!(validate_rel_posix("a\\b").is_err());
        assert!(validate_rel_posix(".git/config").is_ok()); // validation passes; mutation gate rejects
    }

    #[test]
    fn mutation_gate_rejects_git_paths() {
        let ws_paths = [".git/config", "sub/.git/x", ".git"];
        // The mutation gate is `rel.split('/').any(|c| c == ".git")`.
        for p in ws_paths {
            assert!(p.split('/').any(|c| c == ".git"), "{p} must be gated");
        }
    }

    #[test]
    fn natural_ordering() {
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("a2", "a10"), Less);
        assert_eq!(natural_cmp("a10", "a2"), Greater);
        assert_eq!(natural_cmp("a2", "a2"), Equal);
        assert_eq!(natural_cmp("src/a.rs", "src/b.rs"), Less);
    }

    #[test]
    fn image_extension_hint_matches_every_lane() {
        assert!(filekind::has_image_extension("x/logo.PNG"));
        assert!(!filekind::has_image_extension("README.md"));
    }

    #[test]
    fn sftp_error_classification_protocol_vs_transport() {
        use russh_sftp::client::error::Error as SftpError;
        use russh_sftp::protocol::{Status, StatusCode};

        let make_status = |code: StatusCode, msg: &str| {
            SftpError::Status(Status {
                id: 1,
                status_code: code,
                error_message: msg.to_string(),
                language_tag: String::new(),
            })
        };

        // Protocol status errors must NOT invalidate the shared SFTP session.
        for code in [
            StatusCode::NoSuchFile,
            StatusCode::PermissionDenied,
            StatusCode::Failure,
        ] {
            let err = SftpOpError::from_sftp("stat foo", make_status(code, "denied"));
            assert!(!err.should_invalidate(), "{code:?} should not invalidate");
            assert!(err.into_message().starts_with("stat foo: "));
        }

        // Transport / IO / timeout errors MUST invalidate the shared SFTP session.
        let transport_errs = [
            SftpOpError::from_sftp("read foo", SftpError::Timeout),
            SftpOpError::from_sftp("read foo", SftpError::IO("eof".to_string())),
            SftpOpError::from_sftp("read foo", SftpError::UnexpectedPacket),
            SftpOpError::from_io(
                "read foo",
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "channel closed"),
            ),
            SftpOpError::Transport("sftp open failed".to_string()),
        ];
        for err in transport_errs {
            assert!(err.should_invalidate(), "transport error must invalidate");
        }
    }

    #[test]
    fn parse_gitlink_lines_and_unquote() {
        let raw = "\
160000 deadbeefdeadbeefdeadbeefdeadbeefdeadbeef 0\tsub/mod-a
100644 cafebabecafebabecafebabecafebabecafebabe 0\tsub/file.rs
160000 1234567890abcdef1234567890abcdef12345678 0\t\"sub/has\\ttab\\\"quote\\\\bs\\303\\251\"
";
        let set = parse_gitlink_lines(raw);
        assert_eq!(set.len(), 2);
        assert!(set.contains("sub/mod-a"));
        assert!(set.contains("sub/has\ttab\"quote\\bsé"));
        assert!(!set.contains("sub/file.rs"));

        // Empty output (e.g. grep exit 1 masked by `|| true`) yields empty set.
        assert!(parse_gitlink_lines("").is_empty());
    }

    #[test]
    fn unquote_git_c_path_handles_multibyte_utf8_after_short_octal_without_panic() {
        assert_eq!(unquote_git_c_path("\"\\12é\""), "12é");
        assert_eq!(unquote_git_c_path("\"\\1€\""), "1€");
        assert_eq!(unquote_git_c_path("\"\\777\""), "777");
        assert_eq!(unquote_git_c_path("\"\\101bc\""), "Abc");
    }

    #[test]
    fn symlink_targets_resolve_only_inside_the_root() {
        let root = "/home/u/repo";
        assert_eq!(
            inside_rel(root, "/home/u/repo/src/a.rs"),
            Some("src/a.rs".into())
        );
        assert_eq!(inside_rel(root, "/home/u/repo"), Some(String::new()));
        // Component boundaries: a sibling with the same prefix is outside.
        assert_eq!(inside_rel(root, "/home/u/repo2/a.rs"), None);
        assert_eq!(inside_rel(root, "/home/u/a.rs"), None);
        assert_eq!(inside_rel(root, "/home/u/repo/../a.rs"), None);
        assert_eq!(inside_rel("/", "/x/y"), Some("x/y".into()));
    }

    #[test]
    fn symlink_component_paths_walk_every_prefix() {
        assert_eq!(
            symlink_component_paths("/home/u/repo", "linkdir/sub/file.txt"),
            [
                "/home/u/repo/linkdir",
                "/home/u/repo/linkdir/sub",
                "/home/u/repo/linkdir/sub/file.txt"
            ]
        );
        assert_eq!(
            symlink_component_paths("/home/u/repo/", "a.txt"),
            ["/home/u/repo/a.txt"]
        );
        assert!(symlink_component_paths("/home/u/repo", "").is_empty());
    }

    #[test]
    fn posix_normalization_resolves_dots_and_clamps_at_the_root() {
        assert_eq!(normalize_posix("/a/./b/../c"), "/a/c");
        assert_eq!(normalize_posix("/../a"), "/a");
        assert_eq!(normalize_posix("//a//b/"), "/a/b");
        assert_eq!(normalize_posix("/"), "/");
        // A broken link that climbs out of the root lands outside it…
        assert_eq!(inside_rel("/r", &normalize_posix("/r/sub/../../x")), None);
        // …and one that climbs within the root stays inside.
        assert_eq!(
            inside_rel("/r", &normalize_posix("/r/sub/../x")),
            Some("x".into())
        );
    }

    #[test]
    fn content_classification_comes_from_the_shared_classifier() {
        use crate::filekind::{classify, FileKind};
        assert_eq!(
            classify(b"\x89PNG\0\0", true, Path::new("img/a.png")).kind,
            FileKind::Image
        );
        assert_eq!(
            classify(b"abc\0def", true, Path::new("bin/a.dat")).kind,
            FileKind::Binary
        );
        assert_eq!(
            classify(b"fn main() {}\n", true, Path::new("src/a.rs")).kind,
            FileKind::Text
        );
    }

    #[test]
    fn git_grep_args_maps_flags_and_globs() {
        use crate::search::SearchQuery;
        let q = SearchQuery {
            pattern: "needle".into(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            include: vec![],
            exclude: vec![],
        };
        assert_eq!(
            git_grep_args(&q, None).unwrap(),
            "grep -n -z -I --no-color --untracked -i -F -e 'needle'"
        );

        let q = SearchQuery {
            pattern: "it's".into(),
            case_sensitive: true,
            whole_word: true,
            regex: true,
            include: vec!["*.ts".into(), "src/**".into(), "/root.txt".into()],
            exclude: vec!["docs/".into(), "*.snap".into()],
        };
        // No `-w`: the Rust matcher enforces whole-word boundaries.
        let args = git_grep_args(&q, Some(("it's", false))).unwrap();
        assert!(args.starts_with("grep -n -z -I --no-color --untracked -E -e 'it'\\''s' -- "));
        assert!(args.contains("':(glob)**/*.ts'"), "{args}");
        assert!(args.contains("':(glob)src/**'"), "{args}");
        assert!(args.contains("':(glob)root.txt'"), "{args}");
        assert!(args.contains("':(exclude,glob)docs/**'"), "{args}");
        assert!(args.contains("':(exclude,glob)**/*.snap'"), "{args}");
    }

    #[test]
    fn grep_z_parser_builds_records_natural_sorted_with_ranges() {
        use crate::search::{LineMatcher, SearchLimits, SearchQuery};
        use std::sync::atomic::AtomicBool;
        let q = SearchQuery {
            pattern: "needle".into(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            include: vec![],
            exclude: vec![],
        };
        let matcher = LineMatcher::build(&q).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(b"a.ts\0");
        raw.extend_from_slice(b"2\0");
        raw.extend_from_slice(b"x Needle needle\r\n");
        raw.extend_from_slice(b"weird\nname.md\0");
        raw.extend_from_slice(b"1\0");
        raw.extend_from_slice(b"needle\n");
        let resp = search_from_grep_z(
            &raw,
            &matcher,
            &SearchLimits::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(resp.total_matches, 3);
        assert_eq!(resp.scanned_files, 0);
        assert!(!resp.truncated);
        assert!(!resp.cancelled);
        assert_eq!(resp.files.len(), 2);
        assert_eq!(resp.files[0].path, "a.ts");
        assert_eq!(resp.files[0].match_count, 2);
        assert_eq!(resp.files[1].match_count, 1);
        let m = &resp.files[0].matches[0];
        assert_eq!(m.line, 2);
        assert_eq!(m.text, "x Needle needle");
        assert_eq!(m.column, 2);
        assert_eq!(m.length, 6);
        assert_eq!(m.ranges.len(), 2);
        assert_eq!(resp.files[1].path, "weird\nname.md");
        assert_eq!(resp.files[1].matches[0].line, 1);
    }

    #[test]
    fn grep_z_parser_caps_truncates_and_falls_back_when_matcher_diverges() {
        use crate::search::{LineMatcher, SearchLimits, SearchQuery};
        use std::sync::atomic::AtomicBool;
        let q = SearchQuery {
            pattern: "needle".into(),
            case_sensitive: true,
            whole_word: false,
            regex: false,
            include: vec![],
            exclude: vec![],
        };
        let matcher = LineMatcher::build(&q).unwrap();
        let limits = |total, per_file| SearchLimits {
            max_file_bytes: 1024,
            max_total_matches: total,
            max_matches_per_file: per_file,
            preview_units: 240,
        };
        let mut raw = Vec::new();
        raw.extend_from_slice(b"a.ts\0");
        raw.extend_from_slice(b"1\0");
        raw.extend_from_slice(b"needle needle\n");
        raw.extend_from_slice(b"b.ts\0");
        raw.extend_from_slice(b"1\0");
        raw.extend_from_slice(b"needle\n");
        raw.extend_from_slice(b"c.ts\0");
        raw.extend_from_slice(b"1\0");
        raw.extend_from_slice(b"needle\n");

        // Per-file cap trims the first line but keeps other files.
        let resp = search_from_grep_z(&raw, &matcher, &limits(10, 1), &AtomicBool::new(false));
        assert_eq!(resp.total_matches, 3);
        assert!(resp.truncated);
        assert_eq!(resp.files.len(), 3);
        assert_eq!(resp.files[0].matches[0].ranges.len(), 1);

        // Global cap stops after the budget and flags truncation.
        let resp = search_from_grep_z(&raw, &matcher, &limits(2, 100), &AtomicBool::new(false));
        assert_eq!(resp.total_matches, 2);
        assert!(resp.truncated);
        assert_eq!(resp.files.len(), 1);
        assert_eq!(resp.files[0].path, "a.ts");

        // Cancellation before parse yields no files, cancelled flag.
        let cancel = AtomicBool::new(true);
        let resp = search_from_grep_z(&raw, &matcher, &limits(10, 100), &cancel);
        assert!(resp.cancelled);
        assert!(resp.files.is_empty());

        // Matcher divergence: git grep selected a line the Rust matcher
        // does not match — the line is not a result (no synthesized
        // occurrence at column 0, no phantom count).
        let other = SearchQuery {
            pattern: "zzz".into(),
            ..q
        };
        let matcher2 = LineMatcher::build(&other).unwrap();
        let mut raw2 = Vec::new();
        raw2.extend_from_slice(b"d.ts\0");
        raw2.extend_from_slice(b"3\0");
        raw2.extend_from_slice(b"needle here\n");
        let resp = search_from_grep_z(&raw2, &matcher2, &limits(10, 100), &AtomicBool::new(false));
        assert_eq!(resp.total_matches, 0);
        assert!(resp.files.is_empty());
    }

    #[test]
    fn grep_z_parser_flags_malformed_tail_truncated() {
        use crate::search::{LineMatcher, SearchLimits, SearchQuery};
        use std::sync::atomic::AtomicBool;
        let q = SearchQuery {
            pattern: "needle".into(),
            case_sensitive: true,
            whole_word: false,
            regex: false,
            include: vec![],
            exclude: vec![],
        };
        let matcher = LineMatcher::build(&q).unwrap();
        // One good record, then a record cut off mid-line-number.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"a.ts\0");
        raw.extend_from_slice(b"1\0");
        raw.extend_from_slice(b"needle\n");
        raw.extend_from_slice(b"b.ts\0");
        raw.extend_from_slice(b"2");
        let resp = search_from_grep_z(
            &raw,
            &matcher,
            &SearchLimits::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(resp.total_matches, 1);
        assert!(resp.truncated);
    }

    #[test]
    fn rust_regex_to_ere_translates_common_constructs() {
        let t = |p: &str| rust_regex_to_ere(p).unwrap();
        assert_eq!(t(r"\d+"), ("[0-9]+".to_string(), false));
        assert_eq!(t(r"\w+"), ("[A-Za-z0-9_]+".to_string(), false));
        assert_eq!(t(r"\s"), ("[[:space:]]".to_string(), false));
        assert_eq!(t(r"[\d.]"), ("[0-9.]".to_string(), false));
        assert_eq!(t(r"\bfoo\b"), ("foo".to_string(), false));
        assert_eq!(t(r"(?:a|b)"), ("(a|b)".to_string(), false));
        assert_eq!(t(r"(?P<x>a)"), ("(a)".to_string(), false));
        assert_eq!(t(r"(?<x>a)"), ("(a)".to_string(), false));
        assert_eq!(t("a*?"), ("a*".to_string(), false));
        assert_eq!(t("a+?"), ("a+".to_string(), false));
        assert_eq!(t("a??"), ("a?".to_string(), false));
        assert_eq!(t("a{2,3}?"), ("a{2,3}".to_string(), false));
        assert_eq!(t(r"\x41"), ("A".to_string(), false));
        assert_eq!(t(r"(?i)foo"), ("foo".to_string(), true));
        assert_eq!(t(r"(?i:FOO)bar"), ("(FOO)bar".to_string(), true));
        assert_eq!(t(r"\Afoo"), ("^foo".to_string(), false));
        assert_eq!(t(r"foo\z"), ("foo$".to_string(), false));
        assert_eq!(t(r"[[:alpha:]]"), ("[[:alpha:]]".to_string(), false));

        // No safe ERE approximation.
        assert!(rust_regex_to_ere("foo(?=bar)").is_err());
        assert!(rust_regex_to_ere("(?<=x)y").is_err());
        assert!(rust_regex_to_ere(r"[\D]").is_err());
        assert!(rust_regex_to_ere(r"\p{L}").is_err());
        assert!(rust_regex_to_ere("(?x)a b").is_err());
    }

    #[test]
    fn glob_alternates_expand_for_pathspecs() {
        assert_eq!(
            expand_glob_alternates("*.{ts,tsx}").unwrap(),
            vec!["*.ts".to_string(), "*.tsx".to_string()]
        );
        assert_eq!(
            expand_glob_alternates("src/{a,b}/**").unwrap(),
            vec!["src/a/**".to_string(), "src/b/**".to_string()]
        );
        assert_eq!(
            expand_glob_alternates("{a,{b,c}}").unwrap(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        // Braces inside a character class are literal.
        assert_eq!(
            expand_glob_alternates("x[{]y").unwrap(),
            vec!["x[{]y".to_string()]
        );
        // Unbalanced braces pass through (validation rejects upstream).
        assert_eq!(
            expand_glob_alternates("a{b").unwrap(),
            vec!["a{b".to_string()]
        );

        // End to end: brace include becomes separate glob pathspecs.
        use crate::search::SearchQuery;
        let q = SearchQuery {
            pattern: "needle".into(),
            case_sensitive: true,
            whole_word: false,
            regex: false,
            include: vec!["*.{ts,tsx}".into()],
            exclude: vec![],
        };
        let args = git_grep_args(&q, None).unwrap();
        assert!(args.contains("':(glob)**/*.ts'"), "{args}");
        assert!(args.contains("':(glob)**/*.tsx'"), "{args}");
    }

    #[test]
    fn natural_cmp_edge_cases() {
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("", ""), Equal);
        assert_eq!(natural_cmp("", "a"), Less);
        assert_eq!(natural_cmp("a", ""), Greater);
        assert_eq!(natural_cmp("a02", "a2"), Equal);
        assert_eq!(natural_cmp("a10", "a2"), Greater);
        assert_eq!(natural_cmp("A1", "a1"), Less); // ASCII case tie-breaking
        assert_eq!(natural_cmp("file1", "file1a"), Less);
        assert_eq!(natural_cmp("café2", "café10"), Less);
        // u64 overflow falls back to lexicographical string comparison.
        assert_eq!(
            natural_cmp("999999999999999999999", "1000000000000000000000"),
            Greater
        );
    }
}
