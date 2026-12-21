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
                .map_err(|e| SftpOpError::from_sftp(&format!("read_dir {rel}"), e))?;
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
        let cmd = super::engine::git_command(&self.root, args);
        self.block(self.session.exec(&cmd, DEFAULT_EXEC_TIMEOUT))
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
