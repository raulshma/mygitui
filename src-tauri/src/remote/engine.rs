//! Remote git engine: runs `git` on the device over the SSH exec channel
//! and parses porcelain output into the SAME DTO types the local libgit2
//! engine produces (`engine::types`) — that is what lets every panel work
//! unchanged against a remote repo.
//!
//! Command construction rules (SECURITY):
//! - fixed literals + values from typed IPC structs only;
//! - every FE/device-supplied string passes through
//!   [`crate::remote::quoting::shell_quote`] before interpolation;
//! - no `sh -c` wrappers, no `eval`, no secrets on command lines.
//!
//! Sync surface: like libgit2, all methods are synchronous and run on
//! blocking threads (op queue workers); each bridges into the async russh
//! world with `tauri::async_runtime::block_on`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use futures_util::stream::{self, StreamExt};
use serde_json::Value;

use super::parsers::{
    parse_batch_bodies, parse_batch_check, parse_bisect_log, parse_blame, parse_branches,
    parse_count_objects, parse_fsck_dangling, parse_index_entry, parse_log_records, parse_numstat,
    parse_raw, parse_rebase_todo, parse_ref_pairs, parse_reflog, parse_remote_branches,
    parse_stash_list, parse_status, parse_submodule_status, parse_tags, parse_transfer_line,
    parse_tree_entry, parse_updated_refs, parse_worktrees, split_patch, RawRow, StatusHeader,
    TransferProgress,
};
use super::quoting::{
    quote_device_path, quote_path_for_exec, shell_quote, shell_quote_all, windows_quote,
};
use super::transport::{
    windows_sftp_path, DeviceSession, ExecOutput, DEFAULT_EXEC_TIMEOUT, LONG_EXEC_TIMEOUT,
};
use crate::engine::git_engine::{FetchProgress, PushProgress};
use crate::engine::stats::{Contributor, DayCount};
use crate::engine::types::{
    BisectLogEntry, BisectMark, BisectState, BlameLine, BlameQuery, BlobInfo, BranchInfo,
    BranchTrashEntry, ChangeKind, CheckpointInfo, CommitInfo, CommitOptions, CommitSignature,
    ConflictFile, ConflictResolution, DiffHunk, DiffLine, DiffRenderOptions, DiffSide,
    FetchOptions, FileDiff, HookInfo, LfsLock, LfsStatus, LogFilter, MergeFavor, MergeMode,
    MergeOptions, MergeOutcome, MergeResult, NetStats, NoteInfo, PreviewFile, PreviewInfo,
    PullOptions, PushOptions, RebaseState, RebaseStep, ReflogEntry, RemoteBranchInfo, RemoteInfo,
    RepoHealth, RepoStatus, ResetKind, SigningInfo, SparseInfo, StageRequest, StageTarget,
    StashInfo, SubmoduleChange, SubmoduleInfo, TagInfo, WorktreeInfo, GITLINK_MODE, LINK_MODE,
    REGULAR_FILE_MODE, REGULAR_FILE_MODE_MASK,
};
use crate::filekind::{self, has_image_extension};
use crate::ipc::diff::READ_FILE_MAX_BYTES;
use crate::workspace::READ_RANGE_MAX_BYTES;

/// Hook kinds surfaced by the hooks panel (mirrors `engine/mutations.rs`).
const KNOWN_HOOKS: [&str; 5] = [
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "pre-push",
    "post-commit",
];

/// Checkpoint ref namespace (mirrors `engine/checkpoints.rs`).
const CHECKPOINT_PREFIX: &str = "refs/mygitui/checkpoints/";
const CHECKPOINT_MARKER: &str = "mygitui-checkpoint";

/// Deleted-branch trash namespace (mirrors `engine/trash.rs`).
const TRASH_PREFIX: &str = "refs/mygitui/trash/";

/// `git archive` responses bigger than this fail (protects host memory;
/// effectively 256 MiB — the transport's exec output cap fires first).
const ARCHIVE_CAP: usize = 512 * 1024 * 1024;

/// Untracked-file diff synthesis cap (mirrors the local engine's
/// `UNTRACKED_SYNTH_LIMIT`): bigger files show no hunks.
const UNTRACKED_SYNTH_LIMIT: usize = 1024 * 1024;

/// Mutable `(mode, size, link target)` slots of one side of a diff row.
fn side_slots_mut(
    file: &mut FileDiff,
    is_new: bool,
) -> (&mut Option<u32>, &mut Option<u64>, &mut Option<String>) {
    if is_new {
        (
            &mut file.new_mode,
            &mut file.new_size,
            &mut file.link_target,
        )
    } else {
        (
            &mut file.old_mode,
            &mut file.old_size,
            &mut file.old_link_target,
        )
    }
}

/// One worktree-side `lstat` of a diff path, for the metadata that raw
/// records do not carry (git never writes worktree blobs).
struct WorktreeStat {
    len: u64,
    is_link: bool,
    executable: bool,
    /// Stored link text, for a symlink.
    link_text: Option<String>,
}

/// The engine for one open remote repo: a live device session + the repo's
/// absolute POSIX path on that device.
pub struct RemoteGitEngine {
    pub session: Arc<DeviceSession>,
    /// Absolute POSIX workdir path on the device.
    pub root: String,
    /// Shared cached `git rev-parse --absolute-git-dir` result (pre-populated
    /// by `RemoteHandle` from discovery or populated lazily once).
    git_dir: Arc<OnceLock<String>>,
}

impl RemoteGitEngine {
    pub fn new(session: Arc<DeviceSession>, root: String) -> Self {
        Self::with_git_dir(session, root, Arc::new(OnceLock::new()))
    }

    pub fn with_git_dir(
        session: Arc<DeviceSession>,
        root: String,
        git_dir: Arc<OnceLock<String>>,
    ) -> Self {
        Self {
            session,
            root,
            git_dir,
        }
    }

    /// Cached absolute `.git` directory on the device.
    fn git_dir(&self) -> Result<&str, String> {
        if let Some(dir) = self.git_dir.get() {
            return Ok(dir.as_str());
        }
        let dir = self
            .git_out("rev-parse --absolute-git-dir")?
            .trim()
            .to_string();
        if dir.is_empty() {
            return Err("rev-parse --absolute-git-dir returned empty path".to_string());
        }
        let _ = self.git_dir.set(dir);
        Ok(self.git_dir.get().map(String::as_str).unwrap_or_default())
    }

    /// Discover the repo at/under `path` on the device: resolve the workdir
    /// toplevel, reject bare repos (same rules as local open), return
    /// (root, git_dir). Class method — usable before the engine exists.
    pub fn discover(session: &Arc<DeviceSession>, path: &str) -> Result<(String, String), String> {
        if windows_sftp_path(path).is_some() {
            return Self::discover_windows(session, path);
        }
        let quoted = shell_quote(path);
        let cmd = format!(
            "cd {q} 2>/dev/null || exit 64; \
             top=$(git --no-optional-locks rev-parse --show-toplevel) || exit 65; \
             bare=$(git --no-optional-locks rev-parse --is-bare-repository); \
             gdir=$(git --no-optional-locks rev-parse --absolute-git-dir); \
             printf '%s\\n%s\\n%s\\n' \"$top\" \"$bare\" \"$gdir\"",
            q = quoted
        );
        let out = tauri::async_runtime::block_on(session.exec(&cmd, DEFAULT_EXEC_TIMEOUT))?;
        if out.exit_code == 64 {
            return Err(format!("path not found on device: {path}"));
        }
        if out.exit_code != 0 {
            return Err(format!("not a git repository: {path}"));
        }
        let text = out.stdout_str();
        let mut lines = text.lines();
        let top = lines.next().unwrap_or("").trim().to_string();
        let bare = lines.next().unwrap_or("false").trim() == "true";
        let gdir = lines.next().unwrap_or("").trim().to_string();
        if bare {
            return Err(format!("bare repositories are not supported: {gdir}"));
        }
        if top.is_empty() || gdir.is_empty() {
            return Err(format!("repository discovery failed for {path}"));
        }
        Ok((top, gdir))
    }

    /// Windows-device discovery. A Windows OpenSSH default shell is usually
    /// cmd.exe (sometimes PowerShell), neither of which parses the POSIX
    /// probe above — `cd '/G:/…'` fails there and used to masquerade as
    /// "path not found". Existence is therefore checked over SFTP (the
    /// namespace browsing already uses), and git answers through three
    /// separate plain `git -C` invocations, which cmd.exe, PowerShell,
    /// and Git Bash all run identically. Returned paths are normalized
    /// back to the `/G:/…` SFTP form the tab root uses.
    fn discover_windows(
        session: &Arc<DeviceSession>,
        path: &str,
    ) -> Result<(String, String), String> {
        use russh_sftp::client::error::Error as SftpError;

        let sftp = tauri::async_runtime::block_on(session.sftp())?;
        match tauri::async_runtime::block_on(sftp.metadata(path)) {
            Ok(meta) if meta.file_type().is_dir() => {}
            // A file (or a refused stat) can never be a workdir; the SFTP
            // namespace is the same one browsing just listed, so a status
            // refusal here means the path is not there to open.
            Ok(_) => return Err(format!("path not found on device: {path}")),
            Err(SftpError::Status(_)) => {
                return Err(format!("path not found on device: {path}"));
            }
            Err(err) => {
                session.sftp_invalidate();
                return Err(format!("stat {path} on the device: {err}"));
            }
        }
        // Three single-command execs rather than one `&&` chain: `&&` is
        // not parseable by Windows PowerShell 5.1, the other common
        // OpenSSH default shell. Existence is already settled above, so
        // a failed toplevel probe means "not a git repository".
        let probe = |args: &str| {
            tauri::async_runtime::block_on(
                session.exec(&git_command(path, args), DEFAULT_EXEC_TIMEOUT),
            )
        };
        let top_out = probe("rev-parse --show-toplevel")?;
        if top_out.exit_code != 0 {
            return Err(format!("not a git repository: {path}"));
        }
        let top = top_out.stdout_str().trim().to_string();
        let bare_out = probe("rev-parse --is-bare-repository")?;
        if bare_out.exit_code != 0 {
            return Err(format!("repository discovery failed for {path}"));
        }
        let bare = bare_out.stdout_str().trim() == "true";
        let gdir_out = probe("rev-parse --absolute-git-dir")?;
        if gdir_out.exit_code != 0 {
            return Err(format!("repository discovery failed for {path}"));
        }
        let gdir = gdir_out.stdout_str().trim().to_string();
        if bare {
            return Err(format!("bare repositories are not supported: {gdir}"));
        }
        if top.is_empty() || gdir.is_empty() {
            return Err(format!("repository discovery failed for {path}"));
        }
        let top = windows_sftp_path(&top).unwrap_or(top);
        let gdir = windows_sftp_path(&gdir).unwrap_or(gdir);
        Ok((top, gdir))
    }

    // ---------- exec helpers (sync bridge) ----------

    fn block<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        tauri::async_runtime::block_on(fut)
    }

    /// Build a `git` command line rooted at the repo. Every engine command
    /// runs on the POSIX lane ([`DeviceSession::exec_posix`]), so a Windows
    /// drive root is POSIX-quoted in native `C:/…` form (Git Bash resolves
    /// it); POSIX roots are unchanged.
    pub fn command(&self, args: &str) -> String {
        git_command_posix(&self.root, args)
    }

    fn exec_posix(&self, cmd: &str, timeout: std::time::Duration) -> Result<ExecOutput, String> {
        self.block(self.session.exec_posix(cmd, timeout))
    }

    fn exec_posix_with_stdin(
        &self,
        cmd: &str,
        stdin: Vec<u8>,
        timeout: std::time::Duration,
    ) -> Result<ExecOutput, String> {
        self.block(
            self.session
                .exec_posix_with_stdin(cmd, Some(stdin), timeout),
        )
    }

    fn exec_posix_stream(
        &self,
        cmd: &str,
        timeout: std::time::Duration,
        should_abort: impl Fn() -> bool + Send,
        on_line: impl FnMut(bool, &str) -> bool + Send,
    ) -> Result<ExecOutput, String> {
        self.block(
            self.session
                .exec_posix_stream(cmd, timeout, should_abort, on_line),
        )
    }

    fn git_raw(&self, args: &str, timeout: std::time::Duration) -> Result<ExecOutput, String> {
        let cmd = self.command(args);
        self.exec_posix(&cmd, timeout)
    }

    /// Run git; any non-zero exit is an `Err` carrying the stderr tail.
    fn git_checked(&self, args: &str, what: &str) -> Result<ExecOutput, String> {
        self.git_raw(args, DEFAULT_EXEC_TIMEOUT)?.checked(what)
    }

    /// Run git; returns stdout on success.
    fn git_out(&self, args: &str) -> Result<String, String> {
        Ok(self.git_checked(args, "git")?.stdout_str())
    }

    fn git_stdin(&self, args: &str, stdin: Vec<u8>, what: &str) -> Result<ExecOutput, String> {
        let cmd = self.command(args);
        self.exec_posix_with_stdin(&cmd, stdin, DEFAULT_EXEC_TIMEOUT)?
            .checked(what)
    }

    /// Stream binary stdout for output-producing git subcommands (`archive`,
    /// `bundle create -`) into a sibling temp file via `BufWriter<File>`,
    /// enforcing `ARCHIVE_CAP` and optional leading-bytes validation without
    /// buffering the entire payload in RAM, then rename over `destination`
    /// only after the stream, exit-code check, magic check, and flush succeed.
    fn git_stream_to_file(
        &self,
        args: &str,
        what: &str,
        destination: &std::path::Path,
        write_label: &str,
        magic_prefixes: Option<(&[&[u8]], &str)>,
    ) -> Result<(), String> {
        let cmd = self.command(args);
        let mut stream = AtomicFileStream::new(what, destination, write_label, magic_prefixes)?;
        let (exit_code, stderr) = self.block(self.session.exec_posix_to_writer(
            &cmd,
            LONG_EXEC_TIMEOUT,
            |chunk| stream.push_chunk(chunk),
        ))?;
        stream.finish(exit_code, stderr)
    }

    /// Probe a path's existence on the device (`[ -e ]`).
    pub fn path_exists(&self, abs_path: &str) -> bool {
        let cmd = format!("[ -e {} ]", quote_device_path(abs_path));
        self.exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)
            .map(|o| o.exit_code == 0)
            .unwrap_or(false)
    }

    fn head_sha(&self) -> Result<Option<String>, String> {
        let out = self.git_raw("rev-parse -q --verify HEAD", DEFAULT_EXEC_TIMEOUT)?;
        Ok(match out.exit_code {
            0 => Some(out.stdout_str().trim().to_string()),
            _ => None,
        })
    }

    fn current_branch(&self) -> Result<Option<String>, String> {
        let out = self.git_raw("rev-parse --abbrev-ref HEAD", DEFAULT_EXEC_TIMEOUT)?;
        let name = out.stdout_str().trim().to_string();
        Ok(match out.exit_code {
            0 if name != "HEAD" => Some(name),
            _ => None,
        })
    }

    // ---------- status ----------

    /// Sequencer/merge/bisect state probe: one exec, output lines
    /// `MERGE_HEAD` / `CHERRY_PICK_HEAD` / `REVERT_HEAD` / `REBASING` /
    /// `BISECTING`.
    fn state_probe(&self) -> Result<Vec<String>, String> {
        let gdir = self.git_dir()?;
        let cmd = format!(
            "d={}; \
             for n in MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD; do \
               [ -f \"$d/$n\" ] && echo \"$n\"; done; \
             {{ [ -d \"$d/rebase-merge\" ] || [ -d \"$d/rebase-apply\" ]; }} && echo REBASING; \
             [ -f \"$d/BISECT_LOG\" ] && echo BISECTING; \
             exit 0",
            quote_device_path(gdir)
        );
        let out = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("state probe")?;
        Ok(out
            .stdout_str()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    }

    pub fn status(&self, include_ignored: bool) -> Result<RepoStatus, String> {
        // -uall matches the local engine: untracked directories are listed
        // as individual files, not collapsed to `dir/`. `--ignored` (only
        // when the caller opted in, task 1.7) lists ignored dirs collapsed,
        // like the local engine's `recurse_ignored_dirs` off. Combine with
        // the in-progress state probe in one compound exec using the cached
        // git_dir.
        let ignored_flag = if include_ignored { " --ignored" } else { "" };
        let gdir = self.git_dir()?;
        let cmd = format!(
            "{} || exit $?; \
             printf '\\0___MYGITUI_STATE___\\n'; \
             d={}; \
             for n in MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD; do \
               [ -f \"$d/$n\" ] && echo \"$n\"; done; \
             {{ [ -d \"$d/rebase-merge\" ] || [ -d \"$d/rebase-apply\" ]; }} && echo REBASING; \
             [ -f \"$d/BISECT_LOG\" ] && echo BISECTING; \
             exit 0",
            self.command(&format!(
                "status --porcelain=v2 -z --branch -uall{ignored_flag}"
            )),
            quote_device_path(gdir),
        );
        let combined = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("status")?
            .stdout_str();
        let (raw, states) = parse_status_compound(&combined);
        let (header, entries) = parse_status(raw);
        let probe = crate::engine::in_progress::Probe {
            merge_head: states.iter().any(|s| s == "MERGE_HEAD"),
            rebase_dirs: states.iter().any(|s| s == "REBASING"),
            cherry_pick_head: states.iter().any(|s| s == "CHERRY_PICK_HEAD"),
            revert_head: states.iter().any(|s| s == "REVERT_HEAD"),
            bisect_log: states.iter().any(|s| s == "BISECTING"),
            ..crate::engine::in_progress::Probe::default()
        };
        let active = probe.in_progress();
        Ok(RepoStatus {
            branch: header_branch(&header),
            head: header_oid(&header),
            detached: header.head == "(detached)",
            ahead: header.ahead,
            behind: header.behind,
            merging: active == Some(crate::engine::in_progress::InProgress::Merging),
            rebasing: active == Some(crate::engine::in_progress::InProgress::Rebasing),
            sequencer: matches!(
                active,
                Some(
                    crate::engine::in_progress::InProgress::CherryPicking
                        | crate::engine::in_progress::InProgress::Reverting
                )
            ),
            bisecting: probe.bisecting(),
            entries,
        })
    }

    /// Cheap change-detection snapshot for the poller: HEAD sha + porcelain
    /// status (string; the caller compares). Parses `# branch.oid` directly
    /// from the `--branch` header to avoid a second SSH exec.
    pub fn change_fingerprint(&self) -> Result<Option<(String, String)>, String> {
        let status = self.git_out("status --porcelain=v2 --branch -uall")?;
        let head = parse_porcelain_v2_branch_oid(&status);
        Ok(Some((head, status)))
    }

    // ---------- refs / log / blame / diff ----------

    pub fn refs(&self) -> Result<Vec<(String, String)>, String> {
        let cmd = format!(
            "{} || exit $?; \
             h=$({} 2>/dev/null) && [ -n \"$h\" ] && printf 'HEAD\\t%s\\n' \"$h\"; \
             exit 0",
            self.command(
                "for-each-ref refs/heads refs/remotes refs/tags --format='%(refname:short)%09%(objectname)'"
            ),
            self.command("rev-parse -q --verify HEAD"),
        );
        let raw = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("refs")?
            .stdout_str();
        Ok(parse_ref_pairs(&raw))
    }

    pub fn log(
        &self,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
    ) -> Result<(Vec<CommitInfo>, Option<String>), String> {
        // Hard stream cap (`LogFilter::limit`), mirroring the local engine:
        // a capped page requests exactly the cap and emits no cursor, so the
        // stream ends there and a resumed page yields nothing.
        let stream_cap = filter.limit.filter(|l| *l > 0);
        if stream_cap.is_some() && after.is_some() {
            return Ok((Vec::new(), None));
        }
        let limit = stream_cap.map_or(limit, |cap| limit.min(cap));
        let capped = stream_cap.is_some();
        // `author_date` (task 1.13): git's `--since`/`--until` filter on the
        // COMMITTER clock, so `log_args` omits them in that mode and the
        // date bounds are applied here against the author time instead
        // (`CommitInfo` carries both clocks from the log format). One batch
        // may therefore yield a short page, so over-fetch in doubling
        // batches (refetching this page's window with a larger `-n`) until
        // the page fills or the window is exhausted; bounded so a
        // pathological author/committer skew cannot loop the device.
        let author_date_active = filter.author_date.unwrap_or(false)
            && (filter.after_unix.is_some() || filter.before_unix.is_some());
        // Pagination: cursors are opaque skip offsets (`skip:<n>`) because a
        // git CLI walk cannot resume "older than sha" from a single sha
        // (`^sha` subtracts the cursor's ancestors — the NEWER side).
        // `--skip` applies after every server-side filter, and the FE never
        // inspects the remote cursor (the stream loop echoes it back to the
        // engine), so the offset is self-contained across fresh engines.
        let start_offset = match after {
            None => 0usize,
            Some(cursor) => log_cursor_offset(cursor)
                .ok_or_else(|| format!("invalid remote log cursor `{cursor}`"))?,
        };
        let cursor_token = log_cursor_token(start_offset);
        let mut fetch = if capped { limit } else { limit + 1 };
        let (commits, next_offset) = loop {
            let args = log_args(filter, fetch, Some(cursor_token.as_str()));
            let raw = self.git_out(&args)?;
            let scanned = parse_log_records(&raw);
            let scanned_len = scanned.len();
            let exhausted = scanned_len < fetch;
            if !author_date_active {
                if scanned_len > limit {
                    break (
                        scanned.into_iter().take(limit).collect(),
                        Some(start_offset + limit),
                    );
                }
                // A short window that did not drain the walk (only possible
                // at the over-fetch bound) resumes after everything scanned;
                // a hard `filter.limit` cap ends the walk outright.
                let next = if exhausted || capped {
                    None
                } else {
                    Some(start_offset + scanned_len)
                };
                break (scanned, next);
            }
            // `author_date`: git's `--since`/`--until` filter on the
            // COMMITTER clock, so `log_args` omits them in that mode and the
            // date bounds are applied here against the author time instead
            // (`CommitInfo` carries both clocks from the log format). One
            // batch may therefore yield a short page, so over-fetch in
            // doubling batches (refetching this page's window with a larger
            // `-n`) until the page fills or the window is exhausted; bounded
            // so a pathological author/committer skew cannot loop the device.
            let filtered: Vec<(usize, CommitInfo)> = scanned
                .into_iter()
                .enumerate()
                .filter(|(_, commit)| author_date_matches(commit, filter))
                .collect();
            if filtered.len() > limit {
                let taken: Vec<(usize, CommitInfo)> = filtered.into_iter().take(limit).collect();
                // Resume after the last RETURNED commit's position in the
                // scan (excluded/out-of-range commits before it are consumed
                // too — the offset counts the raw git stream).
                let last_index = taken.last().map(|(idx, _)| *idx).unwrap_or(0);
                break (
                    taken.into_iter().map(|(_, commit)| commit).collect(),
                    Some(start_offset + last_index + 1),
                );
            }
            if exhausted || fetch >= 10_000 {
                let next = if !exhausted && !capped {
                    Some(start_offset + scanned_len)
                } else {
                    None
                };
                break (
                    filtered.into_iter().map(|(_, commit)| commit).collect(),
                    next,
                );
            }
            fetch = (fetch * 4).min(10_000);
        };
        let next_cursor = next_offset.map(log_cursor_token);
        Ok((commits, next_cursor))
    }

    /// Full commit message of `sha` (trailing newline stripped, matching the
    /// local engine's `commit_message`). `None` when the sha does not
    /// resolve to a commit on the device.
    pub fn commit_message(&self, sha: &str) -> Result<Option<String>, String> {
        match self.git_checked(
            &format!("show -s --format=%B {}", shell_quote(sha)),
            "commit_message",
        ) {
            Ok(out) => Ok(Some(out.stdout_str().trim_end_matches('\n').to_owned())),
            // Missing object: the stderr tail carries git's wording; treat
            // it as a probe miss (`None`), everything else stays an error.
            Err(err)
                if err.contains("unknown revision")
                    || err.contains("bad revision")
                    || err.contains("not a valid object name") =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Line-by-line origin of `path` (`git blame --porcelain`). The device's
    /// git CLI supports the whole query surface natively: `-w`, `--first-parent`,
    /// the `<oldest>..<from>` range, and `--ignore-revs-file` for
    /// `.git-blame-ignore-revs` (a missing file on the device surfaces as a
    /// git error, matching terminal behavior).
    pub fn blame(&self, path: &str, query: &BlameQuery) -> Result<Vec<BlameLine>, String> {
        let mut args = String::from("blame --porcelain");
        if query.ignore_whitespace {
            args.push_str(" -w");
        }
        if query.first_parent {
            args.push_str(" --first-parent");
        }
        if query.ignore_revs {
            args.push_str(" --ignore-revs-file .git-blame-ignore-revs");
        }
        match (&query.oldest, &query.from) {
            (Some(oldest), Some(from)) => args.push_str(&format!(
                " {}..{} --",
                shell_quote(oldest),
                shell_quote(from)
            )),
            (Some(oldest), None) => args.push_str(&format!(" {}..HEAD --", shell_quote(oldest))),
            (None, Some(from)) => args.push_str(&format!(" {} --", shell_quote(from))),
            (None, None) => args.push_str(" --"),
        }
        args.push(' ');
        args.push_str(&shell_quote(path));
        let raw = self.git_checked(&args, "blame")?.stdout_str();
        let mut lines = parse_blame(&raw);
        lines.sort_by_key(|l| l.line_no);
        Ok(lines)
    }

    /// `<rev>:<path>` (unquoted) naming one blob on a tree-ish diff side;
    /// worktree blobs are read over the workspace instead.
    fn side_spec(side: &DiffSide, path: &str) -> Result<String, String> {
        let rel = crate::remote::workspace::validate_rel_posix(path)?;
        Ok(match side {
            DiffSide::Worktree => {
                return Err(format!("`{path}`: worktree blobs read over the workspace"));
            }
            DiffSide::Index => format!(":0:{rel}"),
            DiffSide::Head => format!("HEAD:{rel}"),
            DiffSide::Commit(at) => format!("{at}:{rel}"),
        })
    }

    /// Raw bytes of one blob on a tree-ish diff side (`repo_blob`; image
    /// diffs). Worktree reads ride the workspace's SFTP reader in the
    /// command's closure, so this covers index/HEAD/commit sides only:
    /// `cat-file -s` guards the shared repo_read_file IPC cap first, then
    /// `cat-file blob` ships the bytes (binary-safe stdout, long timeout).
    pub fn blob(&self, side: &DiffSide, path: &str) -> Result<Vec<u8>, String> {
        let spec = shell_quote(&Self::side_spec(side, path)?);
        let cmd = format!(
            "s=$({}) || exit $?; \
             if [ \"$s\" -gt {READ_FILE_MAX_BYTES} ]; then printf '%s\\n' \"$s\" >&2; exit 66; fi; \
             {}",
            self.command(&format!("cat-file -s {spec}")),
            self.command(&format!("cat-file blob {spec}")),
        );
        let out = self.exec_posix(&cmd, LONG_EXEC_TIMEOUT)?;
        if out.exit_code == 66 {
            let size = out
                .stderr_str()
                .trim()
                .parse::<usize>()
                .map_err(|e| format!("blob size for `{path}`: {e}"))?;
            return Err(format!(
                "`{path}` is {} MB — larger than the {} MB read limit",
                size / (1024 * 1024),
                READ_FILE_MAX_BYTES / (1024 * 1024)
            ));
        }
        Ok(out.checked("cat-file blob")?.stdout)
    }

    /// `(mode bits, oid)` of a path on a tree-ish side — `ls-files -s` for
    /// the index, `ls-tree` for HEAD/commit — or `None` when absent. Paths
    /// are matched literally, never as pathspec globs.
    fn tree_entry(&self, side: &DiffSide, path: &str) -> Result<Option<(u32, String)>, String> {
        let rel = crate::remote::workspace::validate_rel_posix(path)?;
        let quoted = shell_quote(&rel);
        let (args, parse) = match side {
            DiffSide::Worktree => {
                return Err(format!("`{path}`: worktree blobs read over the workspace"));
            }
            DiffSide::Index => (
                format!("--literal-pathspecs ls-files -s -z -- {quoted}"),
                parse_index_entry as fn(&str) -> Option<(u32, String)>,
            ),
            DiffSide::Head => (
                format!("--literal-pathspecs ls-tree -z HEAD -- {quoted}"),
                parse_tree_entry as fn(&str) -> Option<(u32, String)>,
            ),
            DiffSide::Commit(at) => (
                format!(
                    "--literal-pathspecs ls-tree -z {} -- {quoted}",
                    shell_quote(at)
                ),
                parse_tree_entry as fn(&str) -> Option<(u32, String)>,
            ),
        };
        let raw = self.git_out(&args)?;
        Ok(parse(&raw))
    }

    /// Device twin of the tree side of `repo_blob_info` (ADR 0020): size,
    /// kind and MIME of a blob on a tree-ish side. `cat-file -s` names an
    /// over-cap blob without inflating it; the head alone is read for a
    /// regular blob, the whole (few-byte) body for a link.
    pub fn blob_info(&self, side: &DiffSide, path: &str) -> Result<BlobInfo, String> {
        let (mode, _oid) = self
            .tree_entry(side, path)?
            .ok_or_else(|| format!("`{path}` not found in `{side:?}`"))?;
        if mode == GITLINK_MODE {
            return Err(format!("`{path}` is a submodule (gitlink), not a file"));
        }
        if mode & REGULAR_FILE_MODE_MASK != REGULAR_FILE_MODE && mode != LINK_MODE {
            return Err(format!("`{path}` is not a file"));
        }
        let spec = shell_quote(&Self::side_spec(side, path)?);
        let size = self
            .git_out(&format!("cat-file -s {spec}"))?
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("blob size for `{path}`: {e}"))?;
        if mode == LINK_MODE {
            let target = self.blob(side, path)?;
            return Ok(BlobInfo {
                size,
                kind: filekind::FileKind::Symlink,
                mime: filekind::SYMLINK_MIME.to_string(),
                link_target: Some(String::from_utf8_lossy(&target).into_owned()),
            });
        }
        // Over the cap nothing crosses the wire but the verdict; otherwise
        // only the head does.
        let head = if size > filekind::PREVIEW_MAX_BYTES {
            Vec::new()
        } else {
            self.git_checked(
                &format!(
                    "cat-file blob {spec} | head -c {SNIFF}",
                    SNIFF = filekind::SNIFF_LEN
                ),
                "cat-file blob",
            )?
            .stdout
        };
        let classified = filekind::classify_sized(&head, size, std::path::Path::new(path));
        Ok(BlobInfo {
            size,
            kind: classified.kind,
            mime: classified.mime.to_string(),
            link_target: None,
        })
    }

    /// Device twin of the tree side of `repo_read_range`: `tail`/`head`
    /// slice the blob on the device so a hex page never ships a whole
    /// file. Each call is bounded by [`READ_RANGE_MAX_BYTES`], so an
    /// over-cap blob still gets its hex prefix here.
    pub fn blob_range(
        &self,
        side: &DiffSide,
        path: &str,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, String> {
        let length = length.min(READ_RANGE_MAX_BYTES);
        let spec = shell_quote(&Self::side_spec(side, path)?);
        let size = self
            .git_out(&format!("cat-file -s {spec}"))?
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("blob size for `{path}`: {e}"))?;
        if offset >= size {
            return Ok(Vec::new());
        }
        Ok(self
            .git_checked(
                &format!(
                    "cat-file blob {spec} | tail -c +{} | head -c {length}",
                    offset + 1
                ),
                "cat-file blob",
            )?
            .stdout)
    }

    /// Sizes of the named objects from one `git cat-file --batch-check`
    /// (nothing is inflated); objects the repo lacks are absent.
    fn object_sizes(&self, oids: &[String]) -> Result<HashMap<String, u64>, String> {
        if oids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut stdin = oids.join("\n");
        stdin.push('\n');
        let out = self.git_stdin(
            "cat-file --batch-check='%(objectname) %(objectsize)'",
            stdin.into_bytes(),
            "cat-file --batch-check",
        )?;
        Ok(parse_batch_check(&out.stdout_str()))
    }

    /// Content of a few small objects from one `git cat-file --batch`
    /// (binary-safe stdout), keyed by oid.
    fn object_bodies(&self, oids: &[String]) -> Result<HashMap<String, Vec<u8>>, String> {
        if oids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut stdin = oids.join("\n");
        stdin.push('\n');
        let out = self.git_stdin("cat-file --batch", stdin.into_bytes(), "cat-file --batch")?;
        Ok(parse_batch_bodies(&out.stdout))
    }

    /// Complete the change metadata that raw records only name (ADR
    /// 0020): content sizes, symlink targets and submodule commits per
    /// side. Tree sides read the object database — one `--batch-check`
    /// for every size, one `--batch` for the few link blobs — while the
    /// worktree side reads the device filesystem over SFTP, since git
    /// never writes those blobs.
    fn fill_diff_meta(
        &self,
        files: &mut [FileDiff],
        old: &DiffSide,
        new: &DiffSide,
    ) -> Result<(), String> {
        // (row, is_new, oid, mode) per tree side; (row, is_new, path)
        // per worktree side.
        let mut tree_sides: Vec<(usize, bool, String, u32)> = Vec::new();
        let mut worktree_sides: Vec<(usize, bool, String)> = Vec::new();
        for (idx, f) in files.iter().enumerate() {
            if f.old_mode == Some(GITLINK_MODE) || f.new_mode == Some(GITLINK_MODE) {
                // A gitlink names a commit; its "size" is no file size.
                continue;
            }
            for (is_new, mode, oid) in [
                (false, f.old_mode, f.old_oid.as_deref()),
                (true, f.new_mode, f.new_oid.as_deref()),
            ] {
                // A reversed range puts the worktree on the old side, where
                // a rename's worktree path is `old_path`.
                let path = if is_new {
                    f.path.as_str()
                } else {
                    f.old_path.as_deref().unwrap_or(f.path.as_str())
                };
                if matches!(if is_new { new } else { old }, DiffSide::Worktree) {
                    worktree_sides.push((idx, is_new, path.to_string()));
                } else if let (Some(mode), Some(oid)) = (mode, oid) {
                    tree_sides.push((idx, is_new, oid.to_string(), mode));
                }
            }
        }

        let oids: Vec<String> = {
            let mut seen: Vec<String> = Vec::new();
            for (_, _, oid, _) in &tree_sides {
                if !seen.contains(oid) {
                    seen.push(oid.clone());
                }
            }
            seen
        };
        let sizes = self.object_sizes(&oids)?;
        // Link blobs are a few bytes; only those under the range cap are read.
        let link_oids: Vec<String> = tree_sides
            .iter()
            .filter(|(_, _, oid, mode)| {
                *mode == LINK_MODE
                    && sizes
                        .get(oid)
                        .is_some_and(|s| *s <= READ_RANGE_MAX_BYTES as u64)
            })
            .map(|(_, _, oid, _)| oid.clone())
            .collect();
        let bodies = self.object_bodies(&link_oids)?;

        let root = self.root.clone();
        let stats: Vec<Option<WorktreeStat>> = self.block(async {
            let Ok(sftp) = self.session.sftp().await else {
                return (0..worktree_sides.len()).map(|_| None).collect();
            };
            stream::iter(worktree_sides.clone())
                .map(move |(_, _, rel)| {
                    let sftp = sftp.clone();
                    let root = root.clone();
                    async move {
                        let abs = format!("{root}/{rel}");
                        let meta = sftp.symlink_metadata(&abs).await.ok()?;
                        let is_link = meta.file_type().is_symlink();
                        let link_text = if is_link {
                            sftp.read_link(&abs).await.ok()
                        } else {
                            None
                        };
                        Some(WorktreeStat {
                            len: meta.len(),
                            is_link,
                            executable: meta.permissions().owner_exec,
                            link_text,
                        })
                    }
                })
                .buffered(16)
                .collect()
                .await
        });

        for ((idx, is_new, _), stat) in worktree_sides.iter().zip(stats) {
            let Some(stat) = stat else {
                continue;
            };
            let f = &mut files[*idx];
            let (mode, size, link) = side_slots_mut(f, *is_new);
            // Synthesized untracked rows carry no raw record: name the
            // mode from the filesystem.
            if mode.is_none() {
                *mode = Some(if stat.is_link {
                    LINK_MODE
                } else if stat.executable {
                    0o100755
                } else {
                    0o100644
                });
            }
            *size = Some(stat.len);
            if stat.is_link {
                *link = stat.link_text;
            }
        }
        for (idx, is_new, oid, mode) in tree_sides {
            let f = &mut files[idx];
            let (_, size, link) = side_slots_mut(f, is_new);
            *size = sizes.get(&oid).copied();
            if mode == LINK_MODE {
                *link = bodies
                    .get(&oid)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .map(str::to_string);
            }
        }
        for f in files.iter_mut() {
            if f.old_mode == Some(GITLINK_MODE) || f.new_mode == Some(GITLINK_MODE) {
                f.submodule = Some(SubmoduleChange {
                    old_commit: (f.old_mode == Some(GITLINK_MODE))
                        .then(|| f.old_oid.clone())
                        .flatten(),
                    new_commit: (f.new_mode == Some(GITLINK_MODE))
                        .then(|| f.new_oid.clone())
                        .flatten(),
                });
            }
        }
        Ok(())
    }

    pub fn diff(
        &self,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        render: DiffRenderOptions,
    ) -> Result<Vec<FileDiff>, String> {
        let range = diff_range(old, new)?;
        let pathspec = path_spec(paths);
        // Whitespace mode (task 1.9) + hunk context (task 1.8) mirror the
        // local engine's DiffOptions: `None` context = git's default `-U3`.
        let ws = render.whitespace.cli_flag();
        let context = diff_context_flag(render.context_lines);
        // 1) stats via numstat (authoritative counts + renames + binary).
        let stats_raw = self.git_out(&format!(
            "diff{ws} --find-renames --find-copies --numstat -z {range}{pathspec}"
        ))?;
        let rows = parse_numstat(&stats_raw);
        // 2) hunks via unified patch. Standard a/ b/ prefixes are kept:
        // split_patch keys patches by their b-side, and `git apply` strips
        // the prefix when staging hunks. quotePath=false keeps non-ASCII
        // paths byte-identical to the numstat/status paths.
        let patch_raw = self.git_out(&format!(
            "-c core.quotePath=false diff{ws} --find-renames --find-copies --no-color --no-ext-diff {context} {range}{pathspec}"
        ))?;
        let patches = split_patch(&patch_raw);
        let patch_by_path: HashMap<&str, _> =
            patches.iter().map(|p| (p.path.as_str(), p)).collect();
        // 3) change metadata via raw (ADR 0020): status letter, modes and
        // blob oids. Same rename detection as numstat, so records pair up
        // by path; the similarity score is dropped.
        let mut meta_by_path: HashMap<String, RawRow> =
            parse_raw(&self.git_out(&format!(
                "-c core.quotePath=false diff{ws} --find-renames --find-copies --raw -z --abbrev=40 --no-color --no-ext-diff {range}{pathspec}"
            ))?)
            .into_iter()
            .collect();
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut hunks = Vec::new();
            if let Some(patch) = patch_by_path.get(row.path.as_str()) {
                for raw_hunk in &patch.hunks {
                    if let Some(hunk) = parse_hunk(raw_hunk) {
                        hunks.push(hunk);
                    }
                }
            }
            let meta = meta_by_path.remove(&row.path).unwrap_or_default();
            out.push(FileDiff {
                path: row.path.clone(),
                old_path: row.old_path.clone(),
                binary: row.binary,
                is_image: has_image_extension(&row.path),
                additions: row.additions,
                deletions: row.deletions,
                hunks,
                status: meta.status,
                old_mode: meta.old_mode,
                new_mode: meta.new_mode,
                old_oid: meta.old_oid,
                new_oid: meta.new_oid,
                ..Default::default()
            });
        }
        // `git diff` never emits untracked files; the local engine includes
        // them (as all-added hunks) in every worktree diff, so mirror that.
        if matches!(new, DiffSide::Worktree) {
            self.append_untracked_diffs(&mut out, paths)?;
        }
        self.fill_diff_meta(&mut out, old, new)?;
        Ok(out)
    }

    /// List untracked (non-ignored) files and append a synthesized
    /// all-added [`FileDiff`] for each, reading content concurrently over SFTP.
    fn append_untracked_diffs(
        &self,
        out: &mut Vec<FileDiff>,
        paths: Option<&[String]>,
    ) -> Result<(), String> {
        let raw = self.git_out(&format!(
            "ls-files --others --exclude-standard -z{pathspec}",
            pathspec = path_spec(paths)
        ))?;
        let existing: HashSet<String> = out.iter().map(|f| f.path.clone()).collect();
        let untracked: Vec<String> = raw
            .split('\0')
            .filter(|p| !p.is_empty() && !existing.contains(*p))
            .map(str::to_string)
            .collect();
        if untracked.is_empty() {
            return Ok(());
        }
        let root = self.root.clone();
        let bytes_list: Vec<(String, Option<Vec<u8>>)> = self.block(async {
            use tokio::io::AsyncReadExt;
            let Ok(sftp) = self.session.sftp().await else {
                return untracked.into_iter().map(|p| (p, None)).collect();
            };
            stream::iter(untracked)
                .map(move |rel| {
                    let sftp = sftp.clone();
                    let abs = format!("{root}/{rel}");
                    async move {
                        // A link is never followed (ADR 0020): it is
                        // rendered by its kind, not as hunks of its target.
                        let is_link = sftp
                            .symlink_metadata(&abs)
                            .await
                            .map(|meta| meta.file_type().is_symlink())
                            .unwrap_or(false);
                        if is_link {
                            return (rel, None);
                        }
                        let bytes = async {
                            let mut file = sftp.open(&abs).await.ok()?;
                            let mut buf = Vec::new();
                            let mut chunk = vec![0u8; 64 * 1024];
                            while buf.len() <= UNTRACKED_SYNTH_LIMIT {
                                let n = file.read(&mut chunk).await.ok()?;
                                if n == 0 {
                                    break;
                                }
                                buf.extend_from_slice(&chunk[..n]);
                            }
                            Some(buf)
                        }
                        .await;
                        (rel, bytes)
                    }
                })
                .buffered(16)
                .collect()
                .await
        });
        for (path, bytes) in bytes_list {
            out.push(synthesize_untracked_diff(&path, bytes));
        }
        Ok(())
    }

    // ---------- staging / discard / commit ----------

    pub fn stage(&self, request: &StageRequest) -> Result<(), String> {
        // Render options the displayed diff was built with (tasks 1.8/1.9):
        // hunk recomputation below must use the same ws/context so indices
        // line up with the render, like the local `diffcore` path.
        let render = DiffRenderOptions {
            whitespace: request.whitespace.unwrap_or_default(),
            context_lines: request.context_lines,
        };
        self.stage_targets(&request.targets, request.unstage, render)?;
        let also_unstage: &[StageTarget] = request.also_unstage.as_deref().unwrap_or(&[]);
        if !also_unstage.is_empty() {
            // Opposite-direction phase (task 0.14), mirroring the local
            // engine: a failure here leaves the primary targets applied, so
            // say how many landed before it.
            let total = request.targets.len() + also_unstage.len();
            self.stage_targets(also_unstage, !request.unstage, render)
                .map_err(|e| {
                    format!(
                        "applied {} of {total} targets; failed: {e}",
                        request.targets.len()
                    )
                })?;
        }
        Ok(())
    }

    fn stage_targets(
        &self,
        targets: &[StageTarget],
        unstage: bool,
        render: DiffRenderOptions,
    ) -> Result<(), String> {
        // Whole-file targets go through add/reset; hunk/line targets via
        // patch surgery on the index (`git apply --cached`).
        let mut add_paths = Vec::new();
        let mut reset_paths = Vec::new();
        let mut hunks: Vec<&StageTarget> = Vec::new();
        for target in targets {
            match target {
                StageTarget::File(path) => {
                    if unstage {
                        reset_paths.push(path.clone());
                    } else {
                        add_paths.push(path.clone());
                    }
                }
                StageTarget::Hunk { .. } | StageTarget::Lines { .. } => hunks.push(target),
            }
        }
        if !add_paths.is_empty() {
            // No `-q`: `git add` has no --quiet (unknown switch → usage,
            // exit 129).
            self.git_checked(&format!("add --{}", quoted_paths(&add_paths)), "stage")?;
        }
        if !reset_paths.is_empty() {
            self.git_checked(
                &format!("reset -q HEAD --{}", quoted_paths(&reset_paths)),
                "unstage",
            )?;
        }
        for group in group_hunks_by_path(&hunks) {
            self.apply_hunk_patch(&group.0, &group.1, unstage, true, render)?;
        }
        Ok(())
    }

    /// Stage/discard selected hunks (and line ranges) by building a reduced
    /// patch from the worktree-vs-index diff and feeding `git apply`.
    fn apply_hunk_patch(
        &self,
        path: &str,
        indices: &[HunkSelection],
        reverse: bool,
        cached: bool,
        render: DiffRenderOptions,
    ) -> Result<(), String> {
        // indices: (hunk index within the file's recomputed diff, optional
        // new-side line ranges, expected fingerprint). The recomputation
        // carries the RENDER's ws/context options (tasks 1.8/1.9) so the
        // indices address the same hunks the user saw, and fingerprinted
        // selections are verified against it before anything applies.
        // Patch source mirrors the render direction: stage/discard read
        // the index→workdir diff; unstage (reverse + cached) reads the
        // staged HEAD→index diff (`--cached`) its indices were rendered
        // from.
        let ws = render.whitespace.cli_flag();
        let context = diff_context_flag(render.context_lines);
        let staged_patch = reverse && cached;
        let cached_flag = if staged_patch { " --cached" } else { "" };
        let patch_raw = self.git_out(&format!(
            "-c core.quotePath=false diff{ws} --no-color --no-ext-diff {context}{cached_flag} -- {}",
            literal_spec(path)
        ))?;
        let files = split_patch(&patch_raw);
        let file = files
            .iter()
            .find(|f| f.path == path)
            .ok_or_else(|| format!("no unstaged diff for {path}"))?;
        let mut body = file.header.clone();
        for (idx, ranges, fingerprint) in indices {
            let raw = file.hunks.get(*idx as usize).ok_or_else(|| {
                if fingerprint.is_some() {
                    format!(
                        "hunk {idx} not found in the current diff for `{path}` \
                         (a fingerprint was supplied — the file changed since \
                         the diff was rendered; refresh and retry)"
                    )
                } else {
                    format!("hunk {idx} not found in diff for {path}")
                }
            })?;
            if let Some(expected) = fingerprint {
                verify_hunk_fingerprint(path, *idx, raw, expected)?;
            }
            match ranges {
                None => body.push_str(raw),
                Some(ranges) => body.push_str(&filter_hunk_lines(raw, ranges)),
            }
        }
        if body.trim().is_empty() {
            return Ok(());
        }
        // With a whitespace mode active the recomputed patch's context
        // lines carry new-side whitespace; `--ignore-whitespace` lets the
        // device's git match them against the index (mirrors the local
        // engine's context normalization in `diffcore`).
        let ws_apply = if render.whitespace == crate::engine::types::WhitespaceMode::All {
            ""
        } else {
            " --ignore-whitespace"
        };
        // `nowarn` keeps the patch text verbatim (no whitespace fixing and no
        // warnings); `nofix` is not a valid git apply action (exit 129).
        let mut args = format!("apply --whitespace=nowarn --unidiff-zero{ws_apply}");
        if reverse {
            args.push_str(" --reverse");
        }
        if cached {
            args.push_str(" --cached");
        }
        self.git_stdin(&args, body.into_bytes(), "apply")?;
        Ok(())
    }

    pub fn discard(
        &self,
        targets: &[StageTarget],
        render: DiffRenderOptions,
    ) -> Result<(), String> {
        let mut paths = Vec::new();
        let mut hunks: Vec<&StageTarget> = Vec::new();
        for target in targets {
            match target {
                StageTarget::File(path) => paths.push(path.clone()),
                StageTarget::Hunk { .. } | StageTarget::Lines { .. } => hunks.push(target),
            }
        }
        if !paths.is_empty() {
            self.discard_files(&paths)?;
        }
        for group in group_hunks_by_path(&hunks) {
            self.apply_hunk_patch(&group.0, &group.1, true, false, render)?;
        }
        Ok(())
    }

    /// Batched whole-file discard with the local engine's semantics:
    /// * in HEAD — index and worktree return to HEAD;
    /// * not in HEAD — the index entry (if any) is dropped and the worktree
    ///   file deleted, so staged-new and plain untracked paths both work.
    ///
    /// Chunked at 200 paths per exec to stay well below `ARG_MAX`. Every
    /// pathspec is literal (`literal_spec`) so `*?[` characters are never
    /// globbed.
    fn discard_files(&self, paths: &[String]) -> Result<(), String> {
        const CHUNK_SIZE: usize = 200;
        for chunk in paths.chunks(CHUNK_SIZE) {
            let specs: String = chunk
                .iter()
                .map(|p| format!(" {}", literal_spec(p)))
                .collect();
            let ls_out = self.git_raw(
                &format!("ls-tree -z --name-only HEAD --{specs}"),
                DEFAULT_EXEC_TIMEOUT,
            )?;
            let in_head_raw = resolve_ls_tree_head_output(ls_out, || {
                self.git_raw("rev-parse --verify -q HEAD", DEFAULT_EXEC_TIMEOUT)
            })?;
            let in_head: HashSet<&str> =
                in_head_raw.split('\0').filter(|p| !p.is_empty()).collect();
            let mut tracked_specs = String::new();
            let mut untracked_specs = String::new();
            for p in chunk {
                if in_head.contains(p.as_str()) {
                    tracked_specs.push(' ');
                    tracked_specs.push_str(&literal_spec(p));
                } else {
                    untracked_specs.push(' ');
                    untracked_specs.push_str(&literal_spec(p));
                }
            }
            if !tracked_specs.is_empty() {
                self.git_checked(&format!("checkout -q HEAD --{tracked_specs}"), "discard")?;
            }
            if !untracked_specs.is_empty() {
                // `--ignore-unmatch`: plain untracked paths have no index entry;
                // `clean` then removes untracked files that `rm` skipped.
                let cmd = format!(
                    "{} && {}",
                    self.command(&format!("rm -q -f --ignore-unmatch --{untracked_specs}")),
                    self.command(&format!("clean -q -f -d --{untracked_specs}")),
                );
                self.exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
                    .checked("discard")?;
            }
        }
        Ok(())
    }

    pub fn commit(&self, opts: &CommitOptions) -> Result<String, String> {
        let mut args = String::from("commit -q -F -");
        if opts.amend {
            args.push_str(" --amend");
        }
        if opts.no_verify {
            args.push_str(" --no-verify");
        }
        if opts.no_sign == Some(true) {
            args.push_str(" --no-gpg-sign");
        }
        if opts.allow_empty {
            args.push_str(" --allow-empty");
        }
        if let Some(author) = &opts.author {
            args.push_str(&format!(
                " --author={} --date=@{}",
                shell_quote(&format!("{} <{}>", author.name, author.email)),
                author.time.max(0)
            ));
        }
        self.git_stdin(&args, opts.message.clone().into_bytes(), "commit")?;
        self.head_sha()?
            .ok_or_else(|| "commit succeeded but HEAD is missing".to_string())
    }

    pub fn signing_info(&self) -> Result<SigningInfo, String> {
        let out = self.git_raw(
            "config --get-regexp '^(gpg\\.format|commit\\.gpgsign|user\\.signingkey)$'",
            DEFAULT_EXEC_TIMEOUT,
        )?;
        // `git config --get-regexp` exits 1 when no keys match; treat that as
        // empty config.
        let raw = if out.exit_code == 0 {
            out.stdout_str()
        } else {
            String::new()
        };
        Ok(parse_signing_info(&raw))
    }

    pub fn hooks(&self) -> Result<Vec<HookInfo>, String> {
        // One shell pass: resolve the hooks dir (core.hooksPath aware), then
        // report presence + executability per known hook kind.
        let kinds = KNOWN_HOOKS
            .iter()
            .map(|k| shell_quote(k))
            .collect::<Vec<_>>()
            .join(" ");
        let cmd = format!(
            "d=$(git -C {} rev-parse --git-path hooks) || exit 1; \
             for k in {kinds}; do \
               if [ -e \"$d/$k\" ]; then \
                 if [ -x \"$d/$k\" ]; then echo \"$k 1 1\"; else echo \"$k 1 0\"; fi; \
               else echo \"$k 0 0\"; fi; \
             done",
            quote_device_path(&self.root)
        );
        let out = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("hooks probe")?;
        Ok(out
            .stdout_str()
            .lines()
            .filter_map(|line| {
                let mut f = line.split(' ');
                Some(HookInfo {
                    kind: f.next()?.to_string(),
                    present: f.next() == Some("1"),
                    executable: f.next() == Some("1"),
                })
            })
            .collect())
    }

    // ---------- branches / tags / remotes ----------

    pub fn branches(&self) -> Result<Vec<BranchInfo>, String> {
        Ok(parse_branches(&self.git_out(
            "for-each-ref refs/heads --format='%(refname:short)%09%(objectname)%09%(HEAD)%09%(upstream:short)%09%(upstream:track)'",
        )?))
    }

    pub fn branch_create(
        &self,
        name: &str,
        from: Option<&str>,
        checkout: bool,
    ) -> Result<(), String> {
        let from_arg = from
            .map(|f| format!(" {}", shell_quote(f)))
            .unwrap_or_default();
        self.git_checked(
            &format!("branch {}{}", shell_quote(name), from_arg),
            "branch create",
        )?;
        if checkout {
            self.git_checked(&format!("switch -q {}", shell_quote(name)), "switch")?;
        }
        Ok(())
    }

    pub fn branch_switch(&self, name: &str, force: bool) -> Result<(), String> {
        let flag = if force { " -f" } else { "" };
        self.git_checked(&format!("switch{flag} -q {}", shell_quote(name)), "switch")?;
        Ok(())
    }

    /// `git checkout --detach <sha>`: detach HEAD at the commit (matches the
    /// local engine's `checkout_commit`). Callers snapshot a checkpoint first.
    pub fn checkout_detach(&self, sha: &str) -> Result<(), String> {
        self.git_checked(
            &format!("checkout -q --detach {}", shell_quote(sha)),
            "checkout commit",
        )?;
        Ok(())
    }

    pub fn branch_is_merged(&self, name: &str, into: &str) -> Result<bool, String> {
        let out = self.git_raw(
            &format!(
                "merge-base --is-ancestor {} {}",
                shell_quote(name),
                shell_quote(into)
            ),
            DEFAULT_EXEC_TIMEOUT,
        )?;
        match out.exit_code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(format!("merge-base failed: {}", out.stderr_str().trim())),
        }
    }

    /// Merge base of two commitishes (three-dot compare anchor). git exits
    /// 1 with no output when the histories are unrelated — that is `None`,
    /// not an error, matching the local engine.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, String> {
        let out = self.git_raw(
            &format!("merge-base {} {}", shell_quote(a), shell_quote(b)),
            DEFAULT_EXEC_TIMEOUT,
        )?;
        match out.exit_code {
            0 => Ok(Some(out.stdout_str().trim().to_string())),
            1 => Ok(None),
            _ => Err(format!("merge-base failed: {}", out.stderr_str().trim())),
        }
    }

    /// Per sha, the remotes whose remote-tracking refs can reach it — the
    /// device twin of `engine/pushed.rs`. One read-only
    /// `branch -r --contains <sha> --format=%(refname)` exec per sha; the
    /// full refnames (`refs/remotes/<remote>/…`) fold into unique remote
    /// names. A failing exec (unknown sha, transport hiccup) flips that row
    /// to `unknown` instead of failing the batch — the UI takes the
    /// cautious "assume pushed" path per row.
    pub fn remote_contains(
        &self,
        shas: &[String],
    ) -> Result<Vec<crate::engine::types::RemoteContains>, String> {
        if shas.len() > crate::engine::pushed::MAX_SHAS {
            return Err(format!(
                "at most {} shas per remote-contains request (got {})",
                crate::engine::pushed::MAX_SHAS,
                shas.len()
            ));
        }
        let mut out = Vec::with_capacity(shas.len());
        for sha in shas {
            match self.git_out(&format!(
                "branch -r --contains {} --format=%(refname)",
                shell_quote(sha)
            )) {
                Ok(stdout) => {
                    let mut remotes: Vec<String> = stdout
                        .lines()
                        .filter_map(|line| {
                            line.trim()
                                .strip_prefix("refs/remotes/")
                                .and_then(|rest| rest.split('/').next())
                        })
                        .map(str::to_string)
                        .collect();
                    remotes.sort();
                    remotes.dedup();
                    out.push(crate::engine::types::RemoteContains {
                        sha: sha.clone(),
                        remotes,
                        unknown: false,
                    });
                }
                Err(_) => out.push(crate::engine::types::RemoteContains {
                    sha: sha.clone(),
                    remotes: Vec::new(),
                    unknown: true,
                }),
            }
        }
        Ok(out)
    }

    pub fn branch_delete(&self, name: &str, force: bool) -> Result<(), String> {
        // Same guard as the local engine (`engine/branches.rs`): git's own
        // refusal ("Cannot delete branch 'x' checked out at …") is a worktree
        // error — refuse it up front with the shared message instead.
        if self.current_branch()?.as_deref() == Some(name) {
            return Err(format!(
                "cannot delete the current branch `{name}`; switch away first"
            ));
        }
        // Safety net: snapshot under the trash ref before deleting (same
        // model as engine/trash.rs).
        let sha = self
            .git_out(&format!("rev-parse --verify {}", shell_quote(name)))?
            .trim()
            .to_string();
        let trash_id = format!("{}-{}", sanitize_ref_component(name), unix_millis());
        self.git_checked(
            &format!(
                "update-ref {} {}",
                shell_quote(&format!("{TRASH_PREFIX}{trash_id}")),
                shell_quote(&sha)
            ),
            "trash branch",
        )?;
        let flag = if force { "-D" } else { "-d" };
        self.git_checked(
            &format!("branch {flag} {}", shell_quote(name)),
            "branch delete",
        )?;
        Ok(())
    }

    pub fn branch_rename(&self, old: &str, new: &str) -> Result<(), String> {
        self.git_checked(
            &format!("branch -m {} {}", shell_quote(old), shell_quote(new)),
            "branch rename",
        )?;
        Ok(())
    }

    pub fn branch_checkout_remote(
        &self,
        remote: &str,
        name: &str,
        new_local: Option<&str>,
    ) -> Result<String, String> {
        let local = new_local.unwrap_or(name);
        self.git_checked(
            &format!(
                "switch -q -c {} --track {}/{}",
                shell_quote(local),
                shell_quote(remote),
                shell_quote(name)
            ),
            "checkout remote branch",
        )?;
        Ok(local.to_string())
    }

    pub fn remote_branches(&self) -> Result<Vec<RemoteBranchInfo>, String> {
        // Index local branches by their upstream ("origin/main") so mapping
        // onto remote branches is O(L + R) instead of O(L * R).
        let mut tracked_by_upstream: HashMap<String, String> = HashMap::new();
        for branch in self.branches()? {
            if let Some(upstream) = branch.upstream {
                tracked_by_upstream.insert(upstream, branch.name);
            }
        }
        let out: Vec<RemoteBranchInfo> = parse_remote_branches(
            &self.git_out("for-each-ref refs/remotes --format='%(refname)%09%(objectname)'")?,
        )
        .into_iter()
        .map(|(remote, name, sha)| {
            let key = format!("{remote}/{name}");
            let tracked_by = tracked_by_upstream.get(&key).cloned();
            RemoteBranchInfo {
                remote,
                name,
                sha,
                tracked_by,
            }
        })
        .collect();
        Ok(out)
    }

    pub fn tag_create(
        &self,
        name: &str,
        target: Option<&str>,
        message: Option<&str>,
    ) -> Result<(), String> {
        let target_arg = target
            .map(|t| format!(" {}", shell_quote(t)))
            .unwrap_or_default();
        let args = match message {
            Some(m) => format!(
                "tag -a {} -m{}{}",
                shell_quote(name),
                shell_quote(m),
                target_arg
            ),
            None => format!("tag {}{}", shell_quote(name), target_arg),
        };
        self.git_checked(&args, "tag create")?;
        Ok(())
    }

    pub fn tag_create_signed(
        &self,
        name: &str,
        target: Option<&str>,
        message: &str,
    ) -> Result<(), String> {
        let target_arg = target
            .map(|t| format!(" {}", shell_quote(t)))
            .unwrap_or_default();
        self.git_checked(
            &format!(
                "tag -s {} -m{}{}",
                shell_quote(name),
                shell_quote(message),
                target_arg
            ),
            "signed tag create",
        )?;
        Ok(())
    }

    pub fn tag_delete(&self, name: &str) -> Result<(), String> {
        self.git_checked(&format!("tag -d {}", shell_quote(name)), "tag delete")?;
        Ok(())
    }

    pub fn tag_list(&self) -> Result<Vec<TagInfo>, String> {
        Ok(parse_tags(&self.git_out(
            "for-each-ref refs/tags --format='%(refname)%09%(objectname)%09%(objecttype)%09%(*objectname)%09%(taggername)\u{1f}%(taggeremail)\u{1f}%(taggerdate:unix)\u{1f}%(taggerdate:iso-strict-local)\u{1f}%(contents:subject)'",
        )?))
    }

    pub fn remotes(&self) -> Result<Vec<RemoteInfo>, String> {
        let raw = self.git_out("remote -v")?;
        let mut out: Vec<RemoteInfo> = Vec::new();
        for line in raw.lines() {
            let mut f = line.split('\t');
            let name = f.next().unwrap_or("").to_string();
            let Some(url_part) = f.next() else { continue };
            let (url, kind) = match url_part.split_once(' ') {
                Some((u, k)) => (u, k),
                None => (url_part, ""),
            };
            match out.iter_mut().find(|r| r.name == name) {
                Some(entry) => {
                    if kind == "(push)" {
                        entry.push_url = Some(url.to_string());
                    }
                }
                None => out.push(RemoteInfo {
                    name,
                    url: url.to_string(),
                    push_url: if kind == "(push)" {
                        Some(url.to_string())
                    } else {
                        None
                    },
                }),
            }
        }
        Ok(out)
    }

    /// Record the SSH host key presented by `host:port` in the device
    /// user's `known_hosts` (first use only) — the device-side twin of the
    /// local `ssh_trust_host_key` recovery. `accept-new` still refuses a
    /// changed key, and the follow-up strict probe verifies the key
    /// landed before reporting success.
    pub fn trust_ssh_host_key(
        &self,
        host: &str,
        port: u16,
        user: Option<&str>,
    ) -> Result<(), String> {
        let destination = crate::remote::quoting::ssh_destination(host, port, user)?;
        let use_posix = self.net_use_posix();
        let probe = |checking: &str| -> Result<ExecOutput, String> {
            let port_arg = if port != 22 {
                format!(" -p {port}")
            } else {
                String::new()
            };
            let base = format!(
                "ssh -o BatchMode=yes -o StrictHostKeyChecking={checking} \
                 -o ConnectTimeout=10 -o ConnectionAttempts=1 -T{port_arg}"
            );
            if use_posix {
                self.exec_posix(
                    &format!("{base} {}", shell_quote(&destination)),
                    DEFAULT_EXEC_TIMEOUT,
                )
            } else {
                let cmd = format!("{base} {}", windows_quote(&destination));
                self.block(self.session.exec(&cmd, DEFAULT_EXEC_TIMEOUT))
            }
        };
        // Auth may fail (no authorized key yet); only the host-key verdict
        // in the strict probe's stderr decides success.
        let _ = probe("accept-new")?;
        let verified = probe("yes")?;
        let stderr = verified.stderr_str();
        if crate::engine::failure::is_host_key_error(&stderr) {
            let first = stderr
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("host key verification failed");
            return Err(format!(
                "ssh still does not trust the host key for {destination}: {first}"
            ));
        }
        Ok(())
    }

    pub fn remote_add(&self, name: &str, url: &str) -> Result<(), String> {
        self.git_checked(
            &format!("remote add {} {}", shell_quote(name), shell_quote(url)),
            "remote add",
        )?;
        Ok(())
    }

    pub fn remote_remove(&self, name: &str) -> Result<(), String> {
        self.git_checked(&format!("remote rm {}", shell_quote(name)), "remote remove")?;
        Ok(())
    }

    pub fn remote_set_url(&self, name: &str, url: &str, push: bool) -> Result<(), String> {
        let flag = if push { " --push" } else { "" };
        self.git_checked(
            &format!(
                "remote set-url{flag} {} {}",
                shell_quote(name),
                shell_quote(url)
            ),
            "remote set-url",
        )?;
        Ok(())
    }

    // ---------- network ----------

    pub fn fetch(
        &self,
        opts: &FetchOptions,
        progress: &mut (dyn FnMut(FetchProgress) + Send),
    ) -> Result<NetStats, String> {
        let mut args = String::from("fetch --progress");
        if opts.prune {
            args.push_str(" --prune");
        }
        if let Some(depth) = opts.depth {
            args.push_str(&format!(" --depth={depth}"));
        }
        // Device git supports `--unshallow` natively (no CLI routing needed
        // here — that is the local libgit2 engine's constraint).
        if opts.unshallow == Some(true) {
            args.push_str(" --unshallow");
        }
        args.push_str(&format!(" {}", shell_quote(&opts.remote)));
        for r in &opts.refs {
            args.push(' ');
            args.push_str(&shell_quote(r));
        }
        let use_posix = self.net_use_posix();
        let cmd = non_interactive_net_command(&self.root, &args, use_posix);
        let (output, transfer) = self.stream_net_with_progress(&cmd, use_posix, progress)?;
        // Parse before `checked` consumes the output: a failed `git fetch`
        // used to resolve Ok with refs parsed from its error output, so
        // treat non-zero exits as errors instead.
        let refs = parse_updated_refs(&output.stderr_str());
        checked_net(output, "fetch")?;
        Ok(NetStats {
            received_bytes: transfer.bytes,
            objects: transfer.objects_total,
            updated_refs: refs,
        })
    }

    pub fn pull(
        &self,
        opts: &PullOptions,
        progress: &mut (dyn FnMut(FetchProgress) + Send),
    ) -> Result<NetStats, String> {
        let mut args = String::from("pull --progress");
        if opts.rebase {
            args.push_str(" --rebase");
        }
        if opts.ff_only {
            args.push_str(" --ff-only");
        }
        args.push_str(&format!(" {}", shell_quote(&opts.remote)));
        if !opts.branch.is_empty() {
            args.push(' ');
            args.push_str(&shell_quote(&opts.branch));
        }
        let use_posix = self.net_use_posix();
        let cmd = non_interactive_net_command(&self.root, &args, use_posix);
        let (output, transfer) = self.stream_net_with_progress(&cmd, use_posix, progress)?;
        // Same exit-code guard as `fetch`.
        let refs = parse_updated_refs(&output.stderr_str());
        checked_net(output, "pull")?;
        Ok(NetStats {
            received_bytes: transfer.bytes,
            objects: transfer.objects_total,
            updated_refs: refs,
        })
    }

    pub fn push(
        &self,
        opts: &PushOptions,
        progress: &mut (dyn FnMut(PushProgress) + Send),
    ) -> Result<NetStats, String> {
        let mut args = String::from("push --progress");
        if opts.force {
            args.push_str(" --force");
        } else if opts.force_with_lease {
            if let Some(oid) = &opts.lease_expected {
                args.push(' ');
                args.push_str(&shell_quote(&format!(
                    "--force-with-lease=refs/heads/{}:{oid}",
                    opts.branch
                )));
            } else {
                args.push_str(" --force-with-lease");
            }
        }
        if opts.atomic {
            // One transaction for every ref in the push (`--atomic`): the
            // remote accepts all updates or rejects them all.
            args.push_str(" --atomic");
        }
        if opts.delete {
            args.push_str(" --delete");
        }
        if opts.tags {
            args.push_str(" --tags");
        }
        if opts.no_verify == Some(true) {
            args.push_str(" --no-verify");
        }
        args.push_str(&format!(" {}", shell_quote(&opts.remote)));
        if !opts.refs.is_empty() {
            for r in &opts.refs {
                args.push(' ');
                args.push_str(&shell_quote(r));
            }
        } else {
            let branch = if opts.branch.is_empty() {
                self.current_branch()?
                    .ok_or_else(|| "no current branch to push".to_string())?
            } else {
                opts.branch.clone()
            };
            args.push(' ');
            args.push_str(&shell_quote(&branch));
            if opts.set_upstream {
                args.push_str(" --set-upstream");
            }
        }
        let use_posix = self.net_use_posix();
        let cmd = non_interactive_net_command(&self.root, &args, use_posix);
        let mut transfer = TransferProgress::default();
        let mut on_line = |_is_stderr: bool, line: &str| {
            if let Some(p) = parse_transfer_line(line) {
                transfer = p;
                progress(PushProgress {
                    current: p.objects_received,
                    total: p.objects_total,
                    bytes: p.bytes,
                    message: "pushing".to_string(),
                });
            }
            true
        };
        let output = if use_posix {
            self.exec_posix_stream(&cmd, LONG_EXEC_TIMEOUT, || false, &mut on_line)?
        } else {
            self.block(
                self.session
                    .exec_stream(&cmd, LONG_EXEC_TIMEOUT, || false, &mut on_line),
            )?
        };
        // A rejected `git push` (protected branch, declined delete, auth
        // failure) exits non-zero — without this check the delete resolved
        // Ok and the FE toasted success while nothing was deleted.
        let output = checked_net(output, "push")?;
        Ok(NetStats {
            received_bytes: transfer.bytes,
            objects: transfer.objects_total,
            updated_refs: parse_updated_refs(&output.stderr_str()),
        })
    }

    /// Whether remote network commands should use the POSIX shell lane
    /// (`GIT_TERMINAL_PROMPT=0 GCM_INTERACTIVE=never`). Always `true` for
    /// non-Windows paths (zero extra probes); on Windows drive paths, checks
    /// the cached Git Bash bridge so `PosixSupport::Native` falls back to
    /// shell-neutral native syntax (`cmd.exe` / PowerShell).
    fn net_use_posix(&self) -> bool {
        if windows_sftp_path(&self.root).is_none() {
            return true;
        }
        self.block(self.session.posix_bridge_ready())
    }

    /// Run a non-interactive network git command (e.g. submodule update/add)
    /// and check its exit status with full-stderr `wincredman` annotation.
    fn net_checked(&self, args: &str, what: &str) -> Result<ExecOutput, String> {
        let use_posix = self.net_use_posix();
        let cmd = non_interactive_net_command(&self.root, args, use_posix);
        let out = if use_posix {
            self.exec_posix(&cmd, LONG_EXEC_TIMEOUT)?
        } else {
            self.block(self.session.exec(&cmd, LONG_EXEC_TIMEOUT))?
        };
        checked_net(out, what)
    }

    /// Shared fetch/pull streaming loop with live progress emission.
    /// Returns the buffered output plus the LAST parsed transfer-progress
    /// line: git's progress output carries the cumulative totals, and the
    /// CLI prints no end-of-transfer summary, so the final line is what the
    /// `NetStats` report.
    fn stream_net_with_progress(
        &self,
        cmd: &str,
        use_posix: bool,
        progress: &mut (dyn FnMut(FetchProgress) + Send),
    ) -> Result<(ExecOutput, TransferProgress), String> {
        let mut last = TransferProgress::default();
        let mut on_line = |_is_stderr: bool, line: &str| {
            if let Some(p) = parse_transfer_line(line) {
                last = p;
                progress(FetchProgress {
                    bytes: p.bytes,
                    objects_total: p.objects_total,
                    objects_received: p.objects_received,
                    done: p.done,
                });
            }
            true
        };
        let output = if use_posix {
            self.exec_posix_stream(cmd, LONG_EXEC_TIMEOUT, || false, &mut on_line)?
        } else {
            self.block(
                self.session
                    .exec_stream(cmd, LONG_EXEC_TIMEOUT, || false, &mut on_line),
            )?
        };
        Ok((output, last))
    }

    // ---------- stash ----------

    pub fn stash_list(&self) -> Result<Vec<StashInfo>, String> {
        let raw =
            self.git_out("stash list --format='%gd%x09%H%x09%P%x09%an%x09%ae%x09%at%x09%gs'")?;
        Ok(parse_stash_list(&raw)
            .into_iter()
            .map(|(index, sha, base_sha, message, author)| StashInfo {
                index,
                sha,
                message,
                author,
                base_sha,
            })
            .collect())
    }

    /// `git stash push` with the same option surface as the local engine:
    /// message, keep-index, untracked inclusion, and the `--` pathspec list
    /// (empty/None = all changes, like plain `git stash push`).
    pub fn stash_push(
        &self,
        message: Option<&str>,
        keep_index: bool,
        include_untracked: bool,
        paths: Option<&[String]>,
    ) -> Result<(), String> {
        let mut args = String::from("stash push -q");
        if let Some(m) = message {
            args.push_str(&format!(" -m{}", shell_quote(m)));
        }
        if keep_index {
            args.push_str(" --keep-index");
        }
        if include_untracked {
            args.push_str(" --include-untracked");
        }
        // Pathspecs need the `--` separator (they are not revs) and literal
        // mode so `a[1].txt` never globs (same rule as the diff pathspec).
        if let Some(paths) = paths.filter(|p| !p.is_empty()) {
            args.push_str(" --");
            for path in paths {
                args.push(' ');
                args.push_str(&literal_spec(path));
            }
        }
        self.git_checked(&args, "stash push")?;
        Ok(())
    }

    /// `git stash show <stash>`: file diffs between the stash's base (first
    /// parent) and the stash commit — the same shapes the local engine
    /// produces via the tree-to-tree diff.
    pub fn stash_show(&self, index: u32) -> Result<Vec<FileDiff>, String> {
        let stash = format!("stash@{{{index}}}");
        self.diff(
            &DiffSide::Commit(format!("{stash}^")),
            &DiffSide::Commit(stash),
            None,
            DiffRenderOptions::default(),
        )
    }

    /// git has no native stash rename and replacing the top reflog entry
    /// needs plumbing this engine does not run remotely; refuse explicitly
    /// (the FE shows it like any unsupported remote op).
    pub fn stash_rename(&self, _index: u32, _message: &str) -> Result<(), String> {
        Err("stash rename is not supported for remote projects".to_string())
    }

    /// `git stash apply [--index] <stash>`: `restore_index` re-instates the
    /// stashed index state (staged changes come back staged).
    pub fn stash_apply(&self, index: u32, restore_index: bool) -> Result<(), String> {
        let flag = if restore_index { " --index" } else { "" };
        self.git_checked(
            &format!("stash apply{flag} stash@{{{index}}}"),
            "stash apply",
        )?;
        Ok(())
    }

    pub fn stash_drop(&self, index: u32) -> Result<(), String> {
        self.git_checked(&format!("stash drop stash@{{{index}}}"), "stash drop")?;
        Ok(())
    }

    /// `git stash store -m <message> <sha>`: land an existing (relayed)
    /// commit on the Device's stash stack without applying it.
    pub fn stash_store(&self, sha: &str, message: &str) -> Result<(), String> {
        self.git_checked(
            &format!(
                "stash store -m {} {}",
                shell_quote(message),
                shell_quote(sha)
            ),
            "stash store",
        )?;
        Ok(())
    }

    pub fn stash_branch(&self, name: &str, index: u32) -> Result<(), String> {
        self.git_checked(
            &format!("stash branch {} 'stash@{{{index}}}'", shell_quote(name)),
            "stash branch",
        )?;
        Ok(())
    }

    // ---------- merge / conflicts / cherry-pick / revert / reset ----------

    pub fn merge_branch(&self, ref_name: &str, opts: &MergeOptions) -> Result<MergeResult, String> {
        let before = self.head_sha()?;
        let mut args = String::from("merge -q");
        if opts.no_ff {
            args.push_str(" --no-ff");
        }
        if opts.squash {
            args.push_str(" --squash");
        }
        if opts.no_commit {
            args.push_str(" --no-commit");
        }
        // `--ff-only` after `--no-ff`: git's last flag wins, so ff-only
        // takes precedence when both are set (mirrors the local engine).
        // The flag itself refuses diverged history before touching the
        // worktree/index; its error surfaces via `checked` below.
        if opts.ff_only {
            args.push_str(" --ff-only");
        }
        args.push_str(match opts.favor {
            MergeFavor::Ours => " -X ours",
            MergeFavor::Theirs => " -X theirs",
            MergeFavor::None => "",
        });
        // Caller-supplied merge message (blank = git's generated default,
        // mirroring the local engine's trim). `-m` seeds the merge commit
        // and, under `--no-commit`, MERGE_MSG; git ignores it for
        // fast-forward/squash results, so passing it uniformly is harmless.
        if let Some(message) = opts
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            args.push_str(" -m ");
            args.push_str(&shell_quote(message));
        }
        args.push(' ');
        args.push_str(&shell_quote(ref_name));
        // Up-to-date probe BEFORE merging: `merge-base --is-ancestor` is
        // plumbing, so the answer is locale-independent (git's human
        // "Already up to date" message is localized on the device and must
        // never be parsed).
        let up_to_date = self
            .git_raw(
                &format!("merge-base --is-ancestor {} HEAD", shell_quote(ref_name)),
                DEFAULT_EXEC_TIMEOUT,
            )
            .map(|o| o.exit_code == 0)
            .unwrap_or(false);
        if up_to_date {
            return Ok(MergeResult {
                outcome: MergeOutcome::UpToDate,
                conflicts: Vec::new(),
                new_head: before.clone(),
            });
        }
        let output = self.git_raw(&args, DEFAULT_EXEC_TIMEOUT)?;
        let conflicts = self.conflict_files()?;
        if !conflicts.is_empty() {
            return Ok(MergeResult {
                outcome: MergeOutcome::Conflicted,
                conflicts,
                new_head: self.head_sha()?,
            });
        }
        // A conflict-free non-zero exit is a real refusal (notably
        // `--ff-only` on diverged history, which git rejects before
        // touching anything): surface git's error instead of inferring
        // UpToDate/FastForward from the unchanged HEAD below.
        output.checked("merge")?;
        let after = self.head_sha()?;
        if opts.squash {
            return Ok(MergeResult {
                outcome: MergeOutcome::Squashed,
                conflicts,
                new_head: after.clone(),
            });
        }
        if opts.no_commit {
            return Ok(MergeResult {
                outcome: MergeOutcome::NoCommit,
                conflicts,
                new_head: after.clone(),
            });
        }
        let outcome = match (&before, &after) {
            (Some(b), Some(a)) if b == a => MergeOutcome::UpToDate,
            _ => {
                // New HEAD: two parents = real merge commit, else fast-forward.
                let parents = self
                    .git_out(&format!(
                        "rev-list --parents -n1 {}",
                        shell_quote(after.as_deref().unwrap_or("HEAD"))
                    ))?
                    .split_whitespace()
                    .count();
                if parents > 2 {
                    MergeOutcome::Merged
                } else {
                    MergeOutcome::FastForward
                }
            }
        };
        Ok(MergeResult {
            outcome,
            conflicts,
            new_head: after,
        })
    }

    pub fn merge_abort(&self) -> Result<(), String> {
        self.git_checked("merge --abort", "merge abort")?;
        Ok(())
    }

    pub fn sequencer_abort(&self) -> Result<(), String> {
        // cherry-pick --abort also covers revert sequences.
        self.git_checked("cherry-pick --abort", "sequencer abort")?;
        Ok(())
    }

    /// Conflicted paths with per-stage blob availability + the active
    /// sequencer kind.
    fn conflict_files(&self) -> Result<Vec<ConflictFile>, String> {
        let raw = self.git_out("ls-files -u -z")?;
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let source = self.sequencer_source()?;
        let mut out: Vec<ConflictFile> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for field in raw.split('\0').filter(|f| !f.is_empty()) {
            // <mode> <sha> <stage>\t<path>
            let Some((meta, path)) = field.split_once('\t') else {
                continue;
            };
            let stage: u32 = meta
                .split_whitespace()
                .nth(2)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            match seen.get(path).copied() {
                Some(idx) => {
                    let entry = &mut out[idx];
                    match stage {
                        1 => entry.has_base = true,
                        2 => entry.has_ours = true,
                        3 => entry.has_theirs = true,
                        _ => {}
                    }
                }
                None => {
                    let idx = out.len();
                    seen.insert(path.to_string(), idx);
                    out.push(ConflictFile {
                        path: path.to_string(),
                        has_base: stage == 1,
                        has_ours: stage == 2,
                        has_theirs: stage == 3,
                        source: source.clone(),
                    });
                }
            }
        }
        Ok(out)
    }

    pub fn conflicts(&self) -> Result<Vec<ConflictFile>, String> {
        self.conflict_files()
    }

    /// The shared `engine/in_progress.rs` precedence applied to the
    /// state probe's marker names. (This used to check MERGE_HEAD first —
    /// a hand-rolled precedence that drifted from the local rule and
    /// mislabeled a rebase's conflicts as "merge".)
    fn sequencer_source(&self) -> Result<String, String> {
        let states = self.state_probe()?;
        let probe = crate::engine::in_progress::Probe {
            merge_head: states.iter().any(|s| s == "MERGE_HEAD"),
            rebase_dirs: states.iter().any(|s| s == "REBASING"),
            cherry_pick_head: states.iter().any(|s| s == "CHERRY_PICK_HEAD"),
            revert_head: states.iter().any(|s| s == "REVERT_HEAD"),
            bisect_log: states.iter().any(|s| s == "BISECTING"),
            ..crate::engine::in_progress::Probe::default()
        };
        Ok(probe
            .in_progress()
            .map(|kind| kind.label().to_string())
            .unwrap_or_default())
    }

    pub fn conflict_resolve(
        &self,
        path: &str,
        resolution: ConflictResolution,
        custom_content: Option<Vec<u8>>,
    ) -> Result<(), String> {
        if let Some(content) = custom_content {
            self.write_file_bytes(path, &content)?;
        } else {
            let side = match resolution {
                ConflictResolution::Ours => "--ours",
                ConflictResolution::Theirs => "--theirs",
                // "both": keep the conflict-marker file as the user sees it.
                ConflictResolution::Both => {
                    self.git_checked(&format!("add --{}", literal_spec(path)), "resolve")?;
                    return Ok(());
                }
            };
            self.git_checked(
                &format!("checkout -q {side} -- {}", literal_spec(path)),
                "resolve",
            )?;
        }
        self.git_checked(&format!("add --{}", literal_spec(path)), "resolve")?;
        Ok(())
    }

    pub fn cherry_pick(&self, shas: &[String], no_commit: bool) -> Result<MergeResult, String> {
        self.sequencer_run("cherry-pick", shas, no_commit)
    }

    pub fn revert(&self, shas: &[String], no_commit: bool) -> Result<MergeResult, String> {
        self.sequencer_run("revert", shas, no_commit)
    }

    fn sequencer_run(
        &self,
        cmd: &str,
        shas: &[String],
        no_commit: bool,
    ) -> Result<MergeResult, String> {
        // No `-q`: neither cherry-pick nor revert takes --quiet.
        let mut args = cmd.to_string();
        if no_commit {
            args.push_str(" --no-commit");
        }
        for sha in shas {
            args.push(' ');
            args.push_str(&shell_quote(sha));
        }
        let output = self.git_raw(&args, DEFAULT_EXEC_TIMEOUT)?;
        let conflicts = self.conflict_files()?;
        if !conflicts.is_empty() {
            return Ok(MergeResult {
                outcome: MergeOutcome::Conflicted,
                conflicts,
                new_head: self.head_sha()?,
            });
        }
        if output.exit_code != 0 {
            return Err(format!("{cmd} failed: {}", output.stderr_str().trim()));
        }
        Ok(MergeResult {
            outcome: if no_commit {
                MergeOutcome::NoCommit
            } else {
                MergeOutcome::Merged
            },
            conflicts,
            new_head: self.head_sha()?,
        })
    }

    pub fn reset(&self, kind: ResetKind, to: &str) -> Result<(), String> {
        let flag = match kind {
            ResetKind::Soft => "--soft",
            ResetKind::Mixed => "--mixed",
            ResetKind::Hard => "--hard",
            ResetKind::Keep => "--keep",
            ResetKind::Merge => "--merge",
        };
        self.git_checked(&format!("reset -q {flag} {}", shell_quote(to)), "reset")?;
        Ok(())
    }

    // ---------- rebase ----------

    pub fn rebase_start(
        &self,
        plan: &[RebaseStep],
        onto: Option<&str>,
    ) -> Result<RebaseState, String> {
        for step in plan {
            if step.action == "reword" {
                return Err("reword during rebase is not supported on remote projects".to_string());
            }
            if step.action == "exec" {
                return Err("exec steps are not supported on remote projects".to_string());
            }
        }
        if plan.is_empty() {
            return Err("empty rebase plan".to_string());
        }
        let todo_lines: Vec<String> = plan
            .iter()
            .map(|s| {
                format!(
                    "{} {} {}",
                    s.action,
                    s.sha,
                    s.new_message.as_deref().unwrap_or("")
                )
            })
            .collect();
        // Base: explicit onto, else the parent of the earliest planned commit.
        let base = match onto {
            Some(o) => shell_quote(o),
            None => format!("{}^", shell_quote(&plan[0].sha)),
        };
        let script: String = shell_quote_all(todo_lines.iter().map(|s| s.as_str()));
        let cmd = format!(
            "t=$(mktemp /tmp/mygitui-todo.XXXXXX) || exit 1; \
             printf '%s\\n' {script} > \"$t\"; \
             GIT_SEQUENCE_EDITOR=\"cp \\\"$t\\\"\" git -C {} rebase -i {base}; \
             rc=$?; rm -f \"$t\"; exit $rc",
            quote_device_path(&self.root)
        );
        let output = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("rebase start")?;
        let _ = output;
        self.rebase_state()
    }

    pub fn rebase_state(&self) -> Result<RebaseState, String> {
        let gdir = self.git_dir()?;
        let cmd = format!(
            "d={}; \
             if [ ! -d \"$d/rebase-merge\" ] && [ ! -d \"$d/rebase-apply\" ]; then exit 0; fi; \
             printf 'ACTIVE\\n___MYGITUI_SEP___\\n'; \
             [ -f \"$d/rebase-merge/done\" ] && cat \"$d/rebase-merge/done\"; \
             printf '\\n___MYGITUI_SEP___\\n'; \
             [ -f \"$d/rebase-merge/git-rebase-todo\" ] && cat \"$d/rebase-merge/git-rebase-todo\"; \
             printf '\\n___MYGITUI_SEP___\\n'; \
             [ -f \"$d/rebase-merge/stopped-sha\" ] && cat \"$d/rebase-merge/stopped-sha\"; \
             printf '\\n___MYGITUI_SEP___\\n'; \
             [ -f \"$d/rebase-merge/amend\" ] && cat \"$d/rebase-merge/amend\"; \
             printf '\\n___MYGITUI_SEP___\\n'; \
             {} 2>/dev/null || true; \
             exit 0",
            quote_device_path(gdir),
            self.command("ls-files --unmerged"),
        );
        let raw = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("rebase state")?
            .stdout_str();
        Ok(parse_rebase_state_compound(&raw))
    }

    pub fn rebase_continue(&self) -> Result<RebaseState, String> {
        // Never hang waiting for an editor on the device.
        match self.git_checked("rebase --continue", "rebase continue") {
            Ok(_) => {}
            // "No rebase in progress" = the walk was already complete.
            Err(e) if e.contains("No rebase in progress") => {}
            Err(e) => return Err(e),
        }
        self.rebase_state()
    }

    /// `git rebase --skip`: drop the stopped step (a conflicted pick or
    /// failed exec records nothing) and report the new sequencer state.
    pub fn rebase_skip(&self) -> Result<RebaseState, String> {
        self.git_checked("rebase --skip", "rebase skip")?;
        self.rebase_state()
    }

    pub fn rebase_abort(&self) -> Result<(), String> {
        self.git_checked("rebase --abort", "rebase abort")?;
        Ok(())
    }

    // ---------- bisect ----------

    pub fn bisect_start(
        &self,
        bad: Option<&str>,
        good: Option<&str>,
    ) -> Result<BisectState, String> {
        let mut args = String::from("bisect start");
        if let Some(b) = bad {
            args.push(' ');
            args.push_str(&shell_quote(b));
        }
        if let Some(g) = good {
            args.push(' ');
            args.push_str(&shell_quote(g));
        }
        self.git_checked(&args, "bisect start")?;
        self.bisect_state()
    }

    pub fn bisect_mark(&self, mark: BisectMark, rev: Option<&str>) -> Result<BisectState, String> {
        let word = match mark {
            BisectMark::Good => "good",
            BisectMark::Bad => "bad",
            BisectMark::Skip => "skip",
        };
        let rev_arg = rev
            .map(|r| format!(" {}", shell_quote(r)))
            .unwrap_or_default();
        self.git_checked(&format!("bisect {word}{rev_arg}"), "bisect mark")?;
        self.bisect_state()
    }

    pub fn bisect_reset(&self) -> Result<(), String> {
        self.git_checked("bisect reset", "bisect reset")?;
        Ok(())
    }

    pub fn bisect_log(&self) -> Result<Vec<BisectLogEntry>, String> {
        let raw = self.git_out("bisect log")?;
        Ok(parse_bisect_log(&raw)
            .into_iter()
            .map(|(mark, sha)| BisectLogEntry {
                mark,
                sha,
                at: 0, // `git bisect log` carries no timestamps
            })
            .collect())
    }

    pub fn bisect_state(&self) -> Result<BisectState, String> {
        let gdir = self.git_dir()?;
        let cmd = format!(
            "d={}; \
             if [ ! -f \"$d/BISECT_LOG\" ]; then exit 0; fi; \
             printf 'ACTIVE\\n___MYGITUI_SEP___\\n'; \
             {} 2>/dev/null || true; \
             printf '\\n___MYGITUI_SEP___\\n'; \
             {} 2>/dev/null || true; \
             printf '\\n___MYGITUI_SEP___\\n'; \
             [ -f \"$d/BISECT_START\" ] && cat \"$d/BISECT_START\"; \
             exit 0",
            quote_device_path(gdir),
            self.command("bisect log"),
            self.command("rev-parse -q --verify HEAD"),
        );
        let raw = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("bisect state")?
            .stdout_str();
        let mut state = parse_bisect_state_compound(&raw);
        if !state.active {
            return Ok(state);
        }
        // g/b come from the device's BISECT_LOG — quoted like any
        // remote-derived value, not trusted as rev syntax.
        if let (Some(g), b) = (&state.good, &state.bad) {
            if !b.is_empty() {
                state.remaining = self
                    .git_out(&format!(
                        "rev-list --count {}..{}",
                        shell_quote(g),
                        shell_quote(b)
                    ))?
                    .trim()
                    .parse()
                    .unwrap_or(0);
            }
        }
        Ok(state)
    }

    // ---------- checkpoints + previews ----------

    pub fn checkpoint_create(&self, reason: &str) -> Result<CheckpointInfo, String> {
        let branch = self.current_branch()?;
        let branch_label = branch.clone().unwrap_or_else(|| "detached".to_string());
        let reason = reason.chars().take(48).collect::<String>();
        // Snapshot the FULL workdir (incl. untracked, respecting
        // .gitignore) via a temporary index — the local engine's
        // workdir_snapshot_tree, done with plumbing commands.
        let cmd = format!(
            "tmpidx=$(mktemp /tmp/mygitui-idx.XXXXXX) || exit 1; \
             export GIT_INDEX_FILE=\"$tmpidx\"; \
             git -C {root} read-tree HEAD 2>/dev/null; \
             git -C {root} add -A >/dev/null || {{ rm -f \"$tmpidx\"; exit 1; }}; \
             tree=$(git -C {root} write-tree) || {{ rm -f \"$tmpidx\"; exit 1; }}; \
             rm -f \"$tmpidx\"; \
             if [ -n \"$(git -C {root} rev-parse -q --verify HEAD)\" ]; then \
               git -C {root} commit-tree \"$tree\" -p HEAD -m {msg}; \
             else \
               git -C {root} commit-tree \"$tree\" -m {msg}; \
             fi",
            root = quote_device_path(&self.root),
            msg = shell_quote(&format!(
                "checkpoint: {reason}\n\n{CHECKPOINT_MARKER}\nbranch: {branch_label}\nworktree: yes\n"
            )),
        );
        let out = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("checkpoint create")?;
        let sha = out.stdout_str().trim().to_string();
        if sha.is_empty() {
            return Err("checkpoint snapshot failed".to_string());
        }
        let id = format!("{}-{}", sanitize_ref_component(&reason), unix_millis());
        let ref_name = format!("{CHECKPOINT_PREFIX}{id}");
        self.git_checked(
            &format!(
                "update-ref {} {}",
                shell_quote(&ref_name),
                shell_quote(&sha)
            ),
            "checkpoint ref",
        )?;
        Ok(CheckpointInfo {
            id,
            reason: reason.to_string(),
            ref_name,
            created_at: unix_secs(),
            branch,
            has_worktree_state: true,
        })
    }

    pub fn checkpoints(&self) -> Result<Vec<CheckpointInfo>, String> {
        let raw = self.git_out(&format!(
            "for-each-ref {} --format='%(refname)%09%(objectname)%09%(committerdate:unix)%09%(contents)'",
            shell_quote(&format!("{CHECKPOINT_PREFIX}*")),
        ))?;
        Ok(parse_checkpoints_output(&raw))
    }

    pub fn checkpoint_restore(&self, id: &str) -> Result<(), String> {
        let ref_name = format!("{CHECKPOINT_PREFIX}{id}");
        let sha = self
            .git_out(&format!("rev-parse --verify {}", shell_quote(&ref_name)))?
            .trim()
            .to_string();
        if sha.is_empty() {
            return Err(format!("checkpoint `{id}` not found"));
        }
        // Safety first: snapshot the about-to-be-destroyed state.
        self.checkpoint_create("pre-restore")?;
        // index + worktree := snapshot tree (force), then drop files created
        // after the snapshot (exact-restore semantics, mirrors
        // force + recreate_missing + remove_untracked).
        let cmd = format!(
            "git -C {root} read-tree --reset -u {sha}^{{tree}} && git -C {root} clean -qfd",
            root = quote_device_path(&self.root),
            sha = shell_quote(&sha)
        );
        self.exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("checkpoint restore")?;
        Ok(())
    }

    pub fn checkpoint_gc(&self, older_than_days: u32) -> Result<u32, String> {
        let entries = self.checkpoints()?;
        let cutoff = unix_secs() - i64::from(older_than_days) * 86_400;
        let (stdin, deleted) = build_checkpoint_gc_stdin(&entries, cutoff);
        if deleted > 0 {
            self.git_stdin("update-ref --stdin", stdin.into_bytes(), "checkpoint gc")?;
        }
        Ok(deleted)
    }

    pub fn ops_preview(&self, kind: &str, params: &Value) -> Result<PreviewInfo, String> {
        let param = |key: &str| -> Option<String> {
            params.get(key).and_then(|v| v.as_str()).map(String::from)
        };
        match kind {
            "reset_hard" => {
                let target = param("target").unwrap_or_else(|| "HEAD".to_string());
                let raw = self.git_out(&format!(
                    "diff --name-status --no-prefix -z {}",
                    shell_quote(&target)
                ))?;
                Ok(PreviewInfo {
                    kind: kind.to_string(),
                    summary: format!("Hard reset to {target}"),
                    files: name_status_rows(&raw),
                })
            }
            "clean" => {
                let raw = self.git_out("clean -nd")?;
                let files: Vec<PreviewFile> = raw
                    .lines()
                    .filter_map(|l| l.strip_prefix("Would remove "))
                    .map(|p| PreviewFile {
                        path: p.trim().to_string(),
                        change: "deleted".to_string(),
                    })
                    .collect();
                Ok(PreviewInfo {
                    kind: kind.to_string(),
                    summary: format!("Remove {} untracked files", files.len()),
                    files,
                })
            }
            "checkout_force" => {
                let target = param("target").unwrap_or_else(|| "HEAD".to_string());
                let raw = self.git_out(&format!(
                    "diff --name-status --no-prefix -z HEAD {}",
                    shell_quote(&target)
                ))?;
                Ok(PreviewInfo {
                    kind: kind.to_string(),
                    summary: format!("Force checkout {target}"),
                    files: name_status_rows(&raw),
                })
            }
            "branch_delete" => {
                // The FE sends `{ name, into }` (the local engine's param
                // contract); accept the legacy `branch` key too.
                let branch = param("name")
                    .or_else(|| param("branch"))
                    .ok_or("branch_delete preview needs name")?;
                let into = param("into").unwrap_or_else(|| "HEAD".to_string());
                // Merged/unmerged must match the local preview's string
                // contract (`preview_branch_delete` in engine/checkpoints.rs):
                // the FE's `isMergedPreview` checks `merged`-prefixed summary
                // + empty files to route confirm vs. force-delete.
                if self.branch_is_merged(&branch, &into)? {
                    return Ok(PreviewInfo {
                        kind: kind.to_string(),
                        summary: format!("merged into {into}"),
                        files: Vec::new(),
                    });
                }
                // Unmerged: list the commits that would become unreachable,
                // capped (same shape as the local engine: sha + subject).
                let raw = self.git_out(&format!(
                    "log --format='%H%x09%s' {}..{}",
                    shell_quote(&into),
                    shell_quote(&branch)
                ))?;
                let files: Vec<PreviewFile> = raw
                    .lines()
                    .take(100)
                    .filter_map(|line| line.split_once('\t'))
                    .map(|(sha, subject)| PreviewFile {
                        path: sha.to_string(),
                        change: subject.to_string(),
                    })
                    .collect();
                Ok(PreviewInfo {
                    kind: kind.to_string(),
                    summary: format!("UNMERGED: {} commits would be unreachable", files.len()),
                    files,
                })
            }
            other => Err(format!("unknown preview kind `{other}`")),
        }
    }

    /// Checkpoint safety guard used by destructive IPC commands.
    pub fn guard_checkpoint(&self, reason: &str) -> Result<CheckpointInfo, String> {
        self.checkpoint_create(reason)
    }

    // ---------- health / maintenance / archive / sparse / lfs ----------

    pub fn repo_health(&self) -> Result<RepoHealth, String> {
        let cmd = format!(
            "d=$(git -C {root} rev-parse --absolute-git-dir) || exit 1; \
             git -C {root} count-objects -v; \
             echo \"GIT_SIZE $(du -sk \"$d\" | cut -f1)\"; \
             echo \"WT_SIZE $(du -sk {root} | cut -f1)\"; \
             [ -f \"$d/objects/info/commit-graph\" ] && echo \"CG_SIZE $(wc -c < \"$d/objects/info/commit-graph\")\"; \
             [ -f \"$d/packed-refs\" ] && echo PACKED_REFS; \
             [ -f \"$d/gc.log\" ] && echo \"GC_TIME $(stat -c %Y \"$d/gc.log\" 2>/dev/null || stat -f %m \"$d/gc.log\" 2>/dev/null)\"; \
             exit 0",
            root = quote_device_path(&self.root)
        );
        let out = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("health probe")?;
        let text = out.stdout_str();
        let (loose, _loose_bytes, packs, pack_bytes, _in_pack) = parse_count_objects(&text);
        let git_size = find_line_value(&text, "GIT_SIZE");
        let wt_total = find_line_value(&text, "WT_SIZE");
        let health = RepoHealth {
            git_size_bytes: git_size * 1024,
            worktree_size_bytes: wt_total.saturating_sub(git_size) * 1024,
            loose_objects: loose,
            packed_objects: Some(pack_bytes),
            pack_files: packs,
            has_commit_graph: text.contains("CG_SIZE"),
            commit_graph_bytes: find_line_value(&text, "CG_SIZE"),
            packed_refs: text.contains("PACKED_REFS"),
            last_gc: i64::try_from(find_line_value(&text, "GC_TIME")).ok(),
            fsck_dangling: None,
            fsck_samples: Vec::new(),
        };
        Ok(health)
    }

    pub fn fsck_dangling(&self) -> Result<(u64, Vec<String>), String> {
        let raw = self.git_out("fsck --no-progress --dangling")?;
        let samples: Vec<String> = parse_fsck_dangling(&raw).into_iter().take(10).collect();
        let count = raw.lines().filter(|l| l.starts_with("dangling ")).count() as u64;
        Ok((count, samples))
    }

    pub fn maintenance_run(&self, op: &str) -> Result<String, String> {
        // Mirrors the local engine's summary for the Health panel.
        if op == "count_objects" {
            let raw = self.git_out("count-objects -v")?;
            let (loose, _loose_bytes, _packs, pack_bytes, _in_pack) = parse_count_objects(&raw);
            return Ok(format!(
                "loose objects: {loose}, packed size: {} KiB",
                pack_bytes / 1024
            ));
        }
        let args = match op {
            "gc" => "gc --quiet",
            "prune" => "prune --verbose",
            "commit_graph" => "commit-graph write --reachable --split=replace",
            "pack_refs" => "pack-refs --all --prune",
            "fsck" => "fsck --no-progress",
            other => return Err(format!("unknown maintenance op `{other}`")),
        };
        let out = self.git_raw(args, LONG_EXEC_TIMEOUT)?;
        Ok(format!(
            "exit {} {}",
            out.exit_code,
            out.stdout_str().trim()
        ))
    }

    /// `git archive` streamed directly to a LOCAL destination file over SSH.
    pub fn archive(
        &self,
        spec: &str,
        format: &str,
        destination: &std::path::Path,
    ) -> Result<(), String> {
        if !format
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("invalid archive format".to_string());
        }
        let args = format!(
            "archive --format={} {}",
            shell_quote(format),
            shell_quote(spec)
        );
        self.git_stream_to_file(&args, "git archive", destination, "write archive", None)
    }

    /// `git bundle create` streamed directly to a LOCAL destination file: the
    /// bundle is written to the device's stdout (`git bundle create -`),
    /// travels over SSH, and streams into `out_path` without buffering the
    /// whole bundle in memory.
    pub fn bundle(
        &self,
        out_path: &std::path::Path,
        refs: &[String],
        all: bool,
    ) -> Result<(), String> {
        if all && !refs.is_empty() {
            return Err("bundle takes either `all` or explicit refs, not both".into());
        }
        if !all && refs.is_empty() {
            return Err("bundle requires either `all` or at least one ref".into());
        }
        let mut args = String::from("bundle create -");
        if all {
            args.push_str(" --all");
        }
        for r in refs {
            args.push(' ');
            args.push_str(&shell_quote(r));
        }
        const BUNDLE_MAGICS: &[&[u8]] = &[b"# v2 git bundle", b"# v3 git bundle"];
        self.git_stream_to_file(
            &args,
            "git bundle",
            out_path,
            "write bundle",
            Some((
                BUNDLE_MAGICS,
                "device git refused `bundle create -` (older git?)",
            )),
        )
    }

    /// `git fetch <bundle_path> <refspecs...>` on the Device — the receiving
    /// half of a bundle relay. `bundle_path` must already exist on the
    /// Device (the Client uploads the bundle first).
    pub fn fetch_bundle(&self, bundle_path: &str, refspecs: &[String]) -> Result<(), String> {
        let mut args = format!("fetch {}", shell_quote(bundle_path));
        for r in refspecs {
            args.push(' ');
            args.push_str(&shell_quote(r));
        }
        let out = self.git_raw(&args, LONG_EXEC_TIMEOUT)?;
        if out.exit_code != 0 {
            return Err(format!(
                "git fetch from bundle failed ({}): {}",
                out.exit_code,
                out.stderr_str().trim()
            ));
        }
        Ok(())
    }

    pub fn sparse_info(&self) -> Result<SparseInfo, String> {
        let enabled = self
            .git_raw(
                "config --get --bool core.sparseCheckout",
                DEFAULT_EXEC_TIMEOUT,
            )?
            .stdout_str()
            .trim()
            == "true";
        let mut cone = false;
        let mut patterns = Vec::new();
        if enabled {
            let out = self.git_raw("sparse-checkout list", DEFAULT_EXEC_TIMEOUT)?;
            if out.exit_code == 0 {
                for line in out.stdout_str().lines() {
                    let l = line.trim();
                    if l.is_empty() {
                        continue;
                    }
                    if l == "/*/" || l == "!" || l.ends_with("/**") {
                        // cone-ish marker; keep the literal line either way
                    }
                    if l == "/*/" {
                        cone = true;
                    }
                    patterns.push(l.to_string());
                }
            }
        }
        Ok(SparseInfo {
            enabled,
            cone,
            patterns,
        })
    }

    pub fn sparse_apply(&self, patterns: &[String], add: bool) -> Result<(), String> {
        let sub = if add { "add" } else { "set" };
        let args = format!(
            "sparse-checkout {sub} --{}",
            patterns
                .iter()
                .map(|p| format!(" {}", shell_quote(p)))
                .collect::<String>()
        );
        self.git_checked(&args, "sparse-checkout")?;
        Ok(())
    }

    pub fn lfs_status(&self) -> Result<LfsStatus, String> {
        let ver_out = self.git_raw("lfs version", DEFAULT_EXEC_TIMEOUT).ok();
        let installed = ver_out.as_ref().is_some_and(|o| o.exit_code == 0);
        let version = ver_out
            .filter(|o| o.exit_code == 0)
            .map(|o| o.stdout_str().trim().to_string())
            .filter(|v| !v.is_empty());
        let mut tracked = Vec::new();
        if installed {
            // Patterns declared `filter=lfs` in tracked .gitattributes files,
            // collected in a single compound exec (grep exit code 1 = no match).
            let cmd = format!(
                "cd {} && {} | while IFS= read -r f; do \
                   [ -n \"$f\" ] && grep -h 'filter=lfs' -- \"$f\" 2>/dev/null || true; \
                 done; exit 0",
                quote_device_path(&self.root),
                self.command("ls-files -- '*.gitattributes'"),
            );
            if let Ok(out) = self.exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT) {
                tracked = parse_lfs_tracked_patterns(&out.stdout_str());
            }
        }
        Ok(LfsStatus {
            installed,
            version,
            tracked_patterns: tracked,
        })
    }

    pub fn lfs_run(&self, subcommand: &str) -> Result<String, String> {
        const ALLOWED: [&str; 4] = ["fetch", "pull", "push", "checkout"];
        if !ALLOWED.contains(&subcommand) {
            return Err(format!("unsupported git-lfs subcommand `{subcommand}`"));
        }
        let out = self.git_raw(&format!("lfs {subcommand}"), LONG_EXEC_TIMEOUT)?;
        Ok(out.stdout_str().trim().to_string())
    }

    /// `git lfs locks` on the device (Phase 5): JSON preferred, the
    /// maintenance parser handles the plain-text fallback. Requires
    /// git-lfs on the device, like every other lfs lane.
    pub fn lfs_locks(&self) -> Result<Vec<LfsLock>, String> {
        let raw = self
            .git_out("lfs locks --json")
            .or_else(|_| self.git_out("lfs locks"))?;
        Ok(crate::maintenance::parse_lfs_locks(&raw))
    }

    /// `git lfs lock <path>` on the device (returns git-lfs's output line).
    /// shell_quote covers the transport; the empty/option-shaped guard
    /// mirrors the local lane before git's own flag parsing sees it.
    pub fn lfs_lock(&self, path: &str) -> Result<String, String> {
        if !crate::maintenance::cli_arg_ok(path) {
            return Err(format!("invalid lfs lock path `{path}`"));
        }
        let out = self.git_checked(&format!("lfs lock {}", shell_quote(path)), "lfs lock")?;
        Ok(out.stdout_str().trim().to_string())
    }

    /// `git lfs unlock <path>` on the device.
    pub fn lfs_unlock(&self, path: &str) -> Result<String, String> {
        if !crate::maintenance::cli_arg_ok(path) {
            return Err(format!("invalid lfs lock path `{path}`"));
        }
        let out = self.git_checked(&format!("lfs unlock {}", shell_quote(path)), "lfs unlock")?;
        Ok(out.stdout_str().trim().to_string())
    }

    // ---------- worktrees / submodules / reflog / trash ----------

    pub fn worktrees(&self) -> Result<Vec<WorktreeInfo>, String> {
        Ok(parse_worktrees(&self.git_out("worktree list --porcelain")?))
    }

    pub fn worktree_add(
        &self,
        path: &str,
        branch: Option<&str>,
        new_branch: Option<&str>,
        from_remote: Option<&str>,
    ) -> Result<(), String> {
        let mut args = String::from("worktree add");
        if let Some(nb) = new_branch {
            args.push_str(&format!(" -b {}", shell_quote(nb)));
        }
        args.push(' ');
        args.push_str(&quote_device_path(path));
        if let Some(b) = branch {
            args.push(' ');
            args.push_str(&shell_quote(b));
        }
        if let Some(spec) = from_remote {
            // `<remote>/<branch>` shorthand as the start point: git's DWIM
            // creates a local branch named after the remote branch at the
            // tracking tip and checks it out in the new worktree (the local
            // lane does the same via `create_branch_at_tracking`; here git
            // handles it, minus the upstream configuration which
            // `worktree add` cannot set).
            args.push(' ');
            args.push_str(&shell_quote(spec));
        }
        self.git_checked(&args, "worktree add")?;
        Ok(())
    }

    /// `git worktree lock [--reason <r>] <path>` (Phase 5). git refuses the
    /// main worktree on its own ("The main working tree cannot be locked"),
    /// matching the local lane's guard.
    pub fn worktree_lock(&self, path: &str, reason: Option<&str>) -> Result<(), String> {
        let mut args = String::from("worktree lock");
        if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
            args.push_str(&format!(" --reason {}", shell_quote(reason)));
        }
        args.push(' ');
        args.push_str(&quote_device_path(path));
        self.git_checked(&args, "worktree lock")?;
        Ok(())
    }

    /// `git worktree unlock <path>` (Phase 5).
    pub fn worktree_unlock(&self, path: &str) -> Result<(), String> {
        self.git_checked(
            &format!("worktree unlock {}", quote_device_path(path)),
            "worktree unlock",
        )?;
        Ok(())
    }

    pub fn worktree_remove(&self, name: &str, force: bool) -> Result<(), String> {
        let flag = if force { " --force" } else { "" };
        self.git_checked(
            &format!("worktree remove{} {}", flag, quote_device_path(name)),
            "worktree remove",
        )?;
        Ok(())
    }

    pub fn worktree_prune(&self) -> Result<(), String> {
        self.git_checked("worktree prune -v", "worktree prune")?;
        Ok(())
    }

    pub fn submodules(&self) -> Result<Vec<SubmoduleInfo>, String> {
        let raw = self.git_out("submodule status --recursive")?;
        let urls = self
            .git_out("config --get-regexp '^submodule\\..*\\.url$'")
            .ok();
        let mut out = Vec::new();
        for (status, sha, path) in parse_submodule_status(&raw) {
            let name = path.clone();
            let url = urls
                .as_deref()
                .and_then(|u| {
                    u.lines().find_map(|l| {
                        let (k, v) = l.split_once(' ')?;
                        let key = k.strip_prefix("submodule.")?.strip_suffix(".url")?;
                        // `submodule status` paths are relative; config keys
                        // use the submodule NAME (usually == path).
                        if key == name || path.ends_with(key) {
                            Some(v.to_string())
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_default();
            let initialized = status != '-';
            let head_sha = if initialized { Some(sha.clone()) } else { None };
            let status_text = match status {
                '+' => "new commits",
                'U' => "merge conflicts",
                'T' => "modified content",
                ' ' => "",
                _ => "",
            }
            .to_string();
            out.push(SubmoduleInfo {
                path,
                name,
                url,
                head_sha,
                recorded_sha: sha,
                initialized,
                status: status_text,
            })
        }
        Ok(out)
    }

    pub fn submodule_update(&self, init: bool, recursive: bool) -> Result<(), String> {
        let mut args = String::from("submodule update");
        if init {
            args.push_str(" --init");
        }
        if recursive {
            args.push_str(" --recursive");
        }
        self.net_checked(&args, "submodule update")?;
        Ok(())
    }

    /// `git -C <path> checkout -q <sha>` on the Device: detach the
    /// submodule's HEAD without touching the superproject gitlink.
    pub fn submodule_checkout(&self, path: &str, sha: &str) -> Result<(), String> {
        self.git_checked(
            &format!(
                "-C {} checkout -q {}",
                quote_device_path(path),
                shell_quote(sha)
            ),
            "submodule checkout",
        )?;
        Ok(())
    }

    /// `git update-ref refs/heads/<name> <new> [<old>]` on the Device:
    /// fast-forward a local branch ref without checking it out.
    pub fn update_ref(
        &self,
        refname: &str,
        new_oid: &str,
        old_oid: Option<&str>,
    ) -> Result<(), String> {
        let mut args = format!(
            "update-ref {} {}",
            shell_quote(refname),
            shell_quote(new_oid)
        );
        if let Some(old) = old_oid {
            args.push(' ');
            args.push_str(&shell_quote(old));
        }
        self.git_checked(&args, "update-ref")?;
        Ok(())
    }

    pub fn submodule_sync(&self, recursive: bool) -> Result<(), String> {
        let flag = if recursive { " --recursive" } else { "" };
        self.git_checked(&format!("submodule sync{flag}"), "submodule sync")?;
        Ok(())
    }

    /// `git submodule add [--name <name>] <url> <path>` on the device
    /// (Phase 5). Same guard family as the local lane: option-shaped URLs
    /// never reach git's flag parser.
    pub fn submodule_add(&self, url: &str, path: &str, name: Option<&str>) -> Result<(), String> {
        if !crate::maintenance::clone_args_ok(url, path) {
            return Err("invalid submodule url/path".into());
        }
        let mut args = String::from("submodule add");
        if let Some(name) = name {
            if !crate::maintenance::cli_arg_ok(name) {
                return Err(format!("invalid submodule name `{name}`"));
            }
            args.push_str(&format!(" --name {}", shell_quote(name)));
        }
        args.push(' ');
        args.push_str(&shell_quote(url));
        args.push(' ');
        args.push_str(&shell_quote(path));
        self.net_checked(&args, "submodule add")?;
        Ok(())
    }

    /// `git submodule deinit -f -- <path>` on the device (unregister + empty
    /// workdir; index and `.gitmodules` untouched, like the local lane).
    pub fn submodule_deinit(&self, path: &str) -> Result<(), String> {
        if path.is_empty() {
            return Err("submodule path required".into());
        }
        self.git_checked(
            &format!("submodule deinit -f -- {}", shell_quote(path)),
            "submodule deinit",
        )?;
        Ok(())
    }

    // ---------- git notes (Phase 5) ----------

    /// Every note attached to `sha`, one entry per notes ref holding one.
    /// `git notes --ref <r> show <sha>` fails when that ref holds no note —
    /// the failure just skips the ref.
    pub fn commit_notes(&self, sha: &str) -> Result<Vec<NoteInfo>, String> {
        let cmd = format!(
            "{} | while IFS= read -r r; do \
               [ -z \"$r\" ] && continue; \
               t=$({} --ref=\"$r\" show {} 2>/dev/null) || continue; \
               printf '___MYGITUI_NOTE___%s\\n%s\\n___MYGITUI_NOTE_END___\\n' \"$r\" \"$t\"; \
             done; exit 0",
            self.command("for-each-ref --format='%(refname)' refs/notes/"),
            self.command("notes"),
            shell_quote(sha),
        );
        let raw = self
            .exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("commit notes")?
            .stdout_str();
        Ok(parse_commit_notes_compound(&raw))
    }

    /// `git notes add --ref <r> -m <text> <sha>` on the device. Multi-line
    /// text is safe: shell_quote single-quotes the value (newlines live
    /// inside the quoted argument, never as shell separators).
    pub fn note_add(&self, sha: &str, text: &str, note_ref: Option<&str>) -> Result<(), String> {
        let r = note_ref
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or(crate::maintenance::DEFAULT_NOTES_REF);
        self.git_checked(
            &format!(
                "notes --ref={} add -m {} {}",
                shell_quote(r),
                shell_quote(text),
                shell_quote(sha)
            ),
            "notes add",
        )?;
        Ok(())
    }

    /// `git notes remove --ref <r> <sha>` on the device.
    pub fn note_remove(&self, sha: &str, note_ref: Option<&str>) -> Result<(), String> {
        let r = note_ref
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or(crate::maintenance::DEFAULT_NOTES_REF);
        self.git_checked(
            &format!("notes --ref={} remove {}", shell_quote(r), shell_quote(sha)),
            "notes remove",
        )?;
        Ok(())
    }

    pub fn reflog(&self, limit: usize) -> Result<Vec<ReflogEntry>, String> {
        let raw = self.git_out(&format!(
            "reflog --format='%H%x09%at%x09%an%x09%ae%x09%gs' -n {limit}"
        ))?;
        Ok(parse_reflog(&raw)
            .into_iter()
            .map(|(old_sha, new_sha, signature, message)| ReflogEntry {
                old_sha,
                new_sha,
                signature,
                message,
            })
            .collect())
    }

    pub fn branch_trash_list(&self) -> Result<Vec<BranchTrashEntry>, String> {
        let raw = self.git_out(&format!(
            "for-each-ref {} --format='%(refname)%09%(objectname)%09%(committerdate:unix)'",
            shell_quote(&format!("{TRASH_PREFIX}*")),
        ))?;
        Ok(raw
            .lines()
            .filter_map(|line| {
                let mut f = line.split('\t');
                let full = f.next()?;
                let id = full.strip_prefix(TRASH_PREFIX)?;
                let sha = f.next()?.to_string();
                let deleted_at: i64 = f.next()?.parse().ok()?;
                let name = strip_trash_suffix(id).to_string();
                Some(BranchTrashEntry {
                    id: id.to_string(),
                    name,
                    sha,
                    deleted_at,
                })
            })
            .collect())
    }

    pub fn branch_trash_restore(&self, id: &str) -> Result<(), String> {
        let ref_name = format!("{TRASH_PREFIX}{id}");
        let sha = self
            .git_out(&format!("rev-parse --verify {}", shell_quote(&ref_name)))?
            .trim()
            .to_string();
        if sha.is_empty() {
            return Err(format!("trash entry `{id}` not found"));
        }
        let name = strip_trash_suffix(id).to_string();
        self.git_checked(
            &format!("branch {} {}", shell_quote(&name), shell_quote(&sha)),
            "trash restore",
        )?;
        self.git_checked(
            &format!("update-ref -d {}", shell_quote(&ref_name)),
            "trash cleanup",
        )?;
        Ok(())
    }

    // ---------- stats / describe / signatures / gitignore / clean ----------

    pub fn commit_activity(
        &self,
        max_days: u32,
        author: Option<&str>,
    ) -> Result<Vec<DayCount>, String> {
        // Committer-local day buckets come straight from the device's
        // `--date=short` (device timezone, matching the local engine's
        // committer-tz bucketing closely enough for the activity chart).
        let raw = self.git_out(&format!(
            "log{} --branches --tags --remotes --since={max_days}.days.ago --date=short --format='%cd%x09%an%x09%ae'",
            internal_ref_exclude_args()
        ))?;
        Ok(parse_commit_activity(&raw, author))
    }

    pub fn contributor_stats(&self, max_days: u32) -> Result<Vec<Contributor>, String> {
        let raw = self.git_out(&format!(
            "log{} --branches --tags --remotes --since={max_days}.days.ago --date=short --format='%an%x09%ae%x09%cd'",
            internal_ref_exclude_args()
        ))?;
        Ok(parse_contributor_stats(&raw))
    }

    pub fn describe(&self, spec: &str) -> Result<String, String> {
        let out = self.git_raw(
            &format!("describe --tags {}", shell_quote(spec)),
            DEFAULT_EXEC_TIMEOUT,
        )?;
        if out.exit_code == 0 {
            let d = out.stdout_str().trim().to_string();
            if !d.is_empty() {
                return Ok(d);
            }
        }
        // Fallback: short sha (matches the local engine).
        self.git_out(&format!("rev-parse --short {}", shell_quote(spec)))
            .map(|s| s.trim().to_string())
    }

    pub fn autosquash_plan(&self, base: &str) -> Result<Vec<RebaseStep>, String> {
        let raw = self.git_out(&format!(
            "log --reverse --format='%H%x09%s' {}..HEAD",
            shell_quote(base)
        ))?;
        Ok(raw
            .lines()
            .filter_map(|l| {
                let (sha, subject) = l.split_once('\t')?;
                let action = if subject.starts_with("fixup!") {
                    "fixup"
                } else if subject.starts_with("squash!") {
                    "squash"
                } else {
                    return None;
                };
                Some(RebaseStep {
                    sha: sha.to_string(),
                    action: action.to_string(),
                    new_message: None,
                })
            })
            .collect())
    }

    pub fn commit_signature(&self, sha: &str) -> Result<CommitSignature, String> {
        let raw = self
            .git_out(&format!("cat-file commit {}", shell_quote(sha)))?
            .to_string();
        let signed = raw.contains("\ngpgsig ") || raw.starts_with("gpgsig ");
        let (kind, valid, detail) = if !signed {
            (None, None, String::new())
        } else if raw.contains("SSH SIGNATURE") {
            let out = self.git_raw(
                &format!("verify-commit {}", shell_quote(sha)),
                DEFAULT_EXEC_TIMEOUT,
            )?;
            (
                Some(crate::engine::types::SignatureKind::Ssh),
                Some(out.exit_code == 0),
                out.stderr_str().trim().to_string(),
            )
        } else {
            let out = self.git_raw(
                &format!("verify-commit {}", shell_quote(sha)),
                DEFAULT_EXEC_TIMEOUT,
            )?;
            (
                Some(crate::engine::types::SignatureKind::Gpg),
                Some(out.exit_code == 0),
                out.stderr_str().trim().to_string(),
            )
        };
        Ok(CommitSignature {
            signed,
            kind,
            valid,
            detail,
        })
    }

    // ---------- files (SFTP-backed primitives used by IPC + actions) ----------

    /// Replace a workdir file's content over SFTP (create/truncate + write).
    /// The path is untrusted (FE-supplied, e.g. the conflict editor), so the
    /// same gates as every other remote writer apply: worktree-relative, no
    /// `..`, never inside `.git`.
    fn write_file_bytes(&self, rel_path: &str, content: &[u8]) -> Result<(), String> {
        let rel = super::workspace::validate_rel_posix(rel_path)?;
        if rel.split('/').any(|c| c == ".git") {
            return Err(format!("refusing to write inside .git: {rel_path}"));
        }
        let abs = format!("{}/{}", self.root, rel);
        self.block(async {
            let sftp = self.session.sftp().await?;
            let mut file = sftp
                .create(&abs)
                .await
                .map_err(|e| format!("sftp open {abs}: {e}"))?;
            use tokio::io::AsyncWriteExt;
            file.write_all(content)
                .await
                .map_err(|e| format!("sftp write {abs}: {e}"))?;
            file.flush()
                .await
                .map_err(|e| format!("sftp flush {abs}: {e}"))?;
            Ok::<(), String>(())
        })
    }

    pub fn gitignore_add(&self, pattern: &str) -> Result<(), String> {
        // Idempotent append: exact-line dedupe.
        let cmd = format!(
            "f={}; touch \"$f\"; grep -qxF {} \"$f\" || printf '%s\\n' {} >> \"$f\"",
            quote_device_path(&format!("{}/.gitignore", self.root)),
            shell_quote(pattern),
            shell_quote(pattern)
        );
        self.exec_posix(&cmd, DEFAULT_EXEC_TIMEOUT)?
            .checked("gitignore add")?;
        Ok(())
    }

    /// Append a whole template block to .gitignore in one exec (exact-line
    /// dedupe per line).
    pub fn gitignore_append_block(&self, text: &str) -> Result<(), String> {
        let mut payload = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                payload.push_str(trimmed);
                payload.push('\n');
            }
        }
        if payload.is_empty() {
            return Ok(());
        }
        let cmd = format!(
            "f={}; touch \"$f\" || exit $?; \
             while IFS= read -r line; do \
               [ -z \"$line\" ] && continue; \
               grep -qxF -- \"$line\" \"$f\" || printf '%s\\n' \"$line\" >> \"$f\" || exit $?; \
             done",
            quote_device_path(&format!("{}/.gitignore", self.root)),
        );
        self.exec_posix_with_stdin(&cmd, payload.into_bytes(), DEFAULT_EXEC_TIMEOUT)?
            .checked("gitignore append block")?;
        Ok(())
    }

    pub fn repo_clean(&self, paths: &[String]) -> Result<u32, String> {
        let args = format!("clean -qfd --{}", quoted_paths(paths));
        let out = self.git_raw(&args, DEFAULT_EXEC_TIMEOUT)?;
        if out.exit_code != 0 {
            return Err(format!("clean failed: {}", out.stderr_str().trim()));
        }
        // -q suppresses "Removing" lines; count via dry-run first would race.
        // Return 0 — the FE shows success/failure, count is best-effort.
        let _ = out;
        Ok(0)
    }
}

// ---------------------------------------------------------------------------
// free helpers (pure, unit-testable)
// ---------------------------------------------------------------------------

/// Build a `git` command line: `git --no-optional-locks -C '<root>' <args>`.
/// `--no-optional-locks` stops status/diff from opportunistically writing
/// the index on the device (never fight the user's own git there).
/// A Windows drive root is quoted in native form (see
/// [`quote_path_for_exec`]) so the same line runs under cmd.exe,
/// PowerShell, and Git Bash; `-C` keeps it a single command with no
/// shell constructs for the shell to disagree about.
pub fn git_command(root: &str, args: &str) -> String {
    format!(
        "git --no-optional-locks -C {} {}",
        quote_path_for_exec(root),
        args
    )
}

/// Build a `git` command line for the POSIX lane (a POSIX device's login
/// shell, or the Git Bash bridge on Windows): the root is POSIX-quoted,
/// normalizing a Windows drive path to its native `C:/…` form. On POSIX
/// devices the result is identical to [`git_command`].
pub fn git_command_posix(root: &str, args: &str) -> String {
    format!(
        "git --no-optional-locks -C {} {}",
        quote_device_path(root),
        args
    )
}

/// Build a remote network `git` command (`fetch` / `pull` / `push` /
/// `submodule`) that disables interactive credential prompts. When
/// `use_posix_shell` is true, prepends `GIT_TERMINAL_PROMPT=0` and
/// `GCM_INTERACTIVE=never` (POSIX shell syntax); when false (Windows
/// `cmd.exe` / PowerShell fallback without Git Bash), emits native quoting
/// and relies on the shell-neutral `-c credential.interactive=false` flag.
pub fn non_interactive_net_command(root: &str, args: &str, use_posix_shell: bool) -> String {
    let args = format!("-c credential.interactive=false {args}");
    if use_posix_shell {
        format!(
            "GIT_TERMINAL_PROMPT=0 GCM_INTERACTIVE=never {}",
            git_command_posix(root, &args)
        )
    } else {
        git_command(root, &args)
    }
}

/// Check a remote network command's exit status, inspecting the FULL stderr
/// before `ExecOutput::checked` truncates it to the last 400 bytes so
/// `wincredman` failures are reliably annotated.
pub(crate) fn checked_net(output: ExecOutput, what: &str) -> Result<ExecOutput, String> {
    if output.exit_code == 0 {
        return Ok(output);
    }
    let full_stderr = output.stderr_str();
    let err = output.checked(what).unwrap_err();
    Err(annotate_remote_net_error(err, &full_stderr))
}

/// Append actionable guidance when Windows Credential Manager (`wincredman`)
/// fails inside a non-interactive SSH session, or when ssh refuses the
/// remote's host key. Uses the single sentinel predicates in
/// `engine::failure`. The host-key annotations repeat the classification
/// anchor phrases so the diagnosis still classifies when `checked`
/// truncated the leading ssh lines from `err`.
pub fn annotate_remote_net_error(err: String, full_stderr: &str) -> String {
    if crate::engine::failure::is_wincredman_ssh_error(full_stderr) {
        format!(
            "{err} — Windows Credential Manager ('wincredman') is unavailable in non-interactive SSH sessions. \
             Switch the remote URL to SSH, or configure a credential store that works in non-interactive SSH \
             sessions on the remote Windows machine (note: DPAPI also fails under public-key S4U logons)."
        )
    } else if crate::engine::failure::is_host_key_changed(full_stderr) {
        format!(
            "{err} — remote host identification has changed: the SSH host key presented by the remote \
             differs from the one pinned in known_hosts on this machine, so it was not auto-trusted. \
             Verify the new key out-of-band (e.g. with `ssh -v` in a terminal on this machine) before \
             replacing the pinned key."
        )
    } else if crate::engine::failure::is_host_key_error(full_stderr) {
        format!(
            "{err} — host key verification failed: the remote's SSH host key is not trusted on this \
             machine (no entry in known_hosts, and a non-interactive session cannot answer ssh's \
             first-contact prompt). Trust it on this machine (e.g. `ssh -o StrictHostKeyChecking=accept-new \
             <remote>`) or use the recovery action that records it and retries."
        )
    } else {
        err
    }
}

fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Sanitize a reason/branch name for use inside a ref component.
fn sanitize_ref_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "checkpoint".to_string()
    } else {
        trimmed
    }
}

/// `trash/<name>-<millis>` → name (strip the `-<13-digit>` suffix).
fn strip_trash_suffix(id: &str) -> &str {
    let bytes = id.as_bytes();
    let mut cut = id.len();
    while cut > 0 && bytes[cut - 1].is_ascii_digit() {
        cut -= 1;
    }
    if cut > 0 && bytes[cut - 1] == b'-' {
        cut -= 1;
    }
    if cut == 0 {
        id
    } else {
        &id[..cut]
    }
}

fn header_branch(header: &StatusHeader) -> Option<String> {
    match header.head.as_str() {
        "(detached)" | "" => None,
        name => Some(name.to_string()),
    }
}

fn header_oid(header: &StatusHeader) -> Option<String> {
    match header.oid.as_str() {
        "(initial)" | "" => None,
        oid => Some(oid.to_string()),
    }
}

/// `-U<n>` context flag for a requested context (task 1.8); `None` keeps
/// git's default by spelling it out (`-U3`), matching the local engine's
/// libgit2 default.
fn diff_context_flag(context_lines: Option<u32>) -> String {
    format!("-U{}", context_lines.unwrap_or(3))
}

/// ` -- 'a' 'b'` pathspec suffix (empty when no paths).
fn path_spec(paths: Option<&[String]>) -> String {
    match paths {
        Some(p) if !p.is_empty() => format!(" --{}", quoted_paths(p)),
        _ => String::new(),
    }
}

fn quoted_paths(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| format!(" {}", literal_spec(p)))
        .collect()
}

/// Shell-quoted pathspec pinned to literal matching. Status paths are real
/// file names, but plain pathspecs glob — a file named `a[1].txt` would
/// match `a1.txt` instead (or nothing at all), breaking stage/discard.
fn literal_spec(path: &str) -> String {
    shell_quote(&format!(":(literal){path}"))
}

/// Map a DiffSide pair onto `git diff` argument shapes. `Worktree` has no
/// tree-ish; `Index` is expressed with `--cached`; `-R` reverses when the
/// FE asks for the unnatural direction.
pub fn diff_range(old: &DiffSide, new: &DiffSide) -> Result<String, String> {
    use DiffSide::{Commit, Head, Index, Worktree};
    let args = match (old, new) {
        (Index, Worktree) => String::new(),
        (Worktree, Index) => "-R".to_string(),
        (Head, Index) => "--cached".to_string(),
        (Index, Head) => "--cached -R".to_string(),
        (Head, Worktree) => "HEAD".to_string(),
        (Worktree, Head) => "-R HEAD".to_string(),
        (Commit(a), Worktree) => shell_quote(a),
        (Worktree, Commit(a)) => format!("-R {}", shell_quote(a)),
        (Commit(a), Index) => format!("--cached {}", shell_quote(a)),
        (Index, Commit(a)) => format!("--cached -R {}", shell_quote(a)),
        (Commit(a), Head) => format!("{} HEAD", shell_quote(a)),
        (Head, Commit(a)) => format!("-R HEAD {}", shell_quote(a)),
        (Commit(a), Commit(b)) => format!("{} {}", shell_quote(a), shell_quote(b)),
        _ => return Err("identical diff sides".to_string()),
    };
    Ok(args)
}

/// Ref globs that must stay out of every walk, stats pass and decoration:
/// mygitui's internal refs (undo checkpoints, trash tips), the stash,
/// agent sessions, and other tool-internal refs. The local engine filters
/// the same refs via `short_ref_name` (`engine/libgit2.rs`); git applies
/// `--exclude` to the ref selectors that FOLLOW it, so these flags must
/// precede `--branches`, `--tags`, `--remotes`, etc.
pub const INTERNAL_REF_GLOBS: &[&str] = &[
    "refs/mygitui/*",
    "refs/stash",
    "refs/antigravity/*",
    "refs/sessions/*",
    "refs/notes/*",
    "refs/gemini/*",
    "refs/t3/*",
];

/// Shell-quoted `--exclude` args for [`INTERNAL_REF_GLOBS`].
pub fn internal_ref_exclude_args() -> String {
    let mut args = String::new();
    for glob in INTERNAL_REF_GLOBS {
        args.push_str(" --exclude=");
        args.push_str(&shell_quote(glob));
    }
    args
}

/// All-added hunks from an untracked device file, mirroring the local
/// engine's `untracked_file_hunk`: the one classifier decides what gets
/// line hunks, anything else is rendered by its File kind; 1 MiB cap.
fn synthesize_untracked_diff(path: &str, bytes: Option<Vec<u8>>) -> FileDiff {
    let mut file = FileDiff {
        path: path.to_string(),
        is_image: has_image_extension(path),
        status: Some(ChangeKind::Untracked),
        ..Default::default()
    };
    let Some(bytes) = bytes else {
        return file;
    };
    if bytes.len() > UNTRACKED_SYNTH_LIMIT {
        return file;
    }
    if !crate::engine::libgit2::untracked_is_text(&bytes, path) {
        file.binary = true;
        return file;
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut split: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        split.pop();
    }
    let lines: Vec<DiffLine> = split
        .iter()
        .enumerate()
        .map(|(idx, line)| DiffLine {
            old_no: None,
            new_no: Some((idx + 1) as u32),
            origin: '+',
            text: line.trim_end_matches('\r').to_owned(),
            highlights: Vec::new(),
        })
        .collect();
    file.additions = lines.len() as u32;
    file.hunks = vec![DiffHunk {
        old_start: 0,
        new_start: 1,
        lines,
    }];
    file
}

fn parse_status_compound(raw: &str) -> (&str, Vec<String>) {
    const MARKER: &str = "\0___MYGITUI_STATE___\n";
    let Some((status_raw, states_raw)) = raw.split_once(MARKER) else {
        return (raw, Vec::new());
    };
    let states = states_raw
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    (status_raw, states)
}

fn parse_signing_info(raw: &str) -> SigningInfo {
    let mut format = "openpgp".to_string();
    let mut active = false;
    let mut key_id: Option<String> = None;
    for line in raw.lines() {
        let Some((k, v)) = line.split_once(' ') else {
            match line.trim() {
                "gpg.format" => format = "openpgp".to_string(),
                "commit.gpgsign" => active = false,
                "user.signingkey" => key_id = None,
                _ => {}
            }
            continue;
        };
        let v = v.trim();
        match k {
            "gpg.format" => {
                format = if v.is_empty() {
                    "openpgp".to_string()
                } else {
                    v.to_string()
                };
            }
            "commit.gpgsign" => active = v == "true",
            "user.signingkey" => key_id = (!v.is_empty()).then(|| v.to_string()),
            _ => {}
        }
    }
    SigningInfo {
        active,
        key_id,
        format,
    }
}

fn parse_rebase_state_compound(raw: &str) -> RebaseState {
    const SEP: &str = "___MYGITUI_SEP___";
    let mut sections = raw.split(SEP);
    let active = sections.next().unwrap_or("").trim() == "ACTIVE";
    if !active {
        return RebaseState {
            active: false,
            plan: Vec::new(),
            current: 0,
            paused_for_edit: false,
            paused_for_conflict: false,
            paused_for_exec: false,
            exec_error: None,
            rewritten: Vec::new(),
        };
    }
    let done = parse_rebase_todo(sections.next().unwrap_or(""));
    let todo = parse_rebase_todo(sections.next().unwrap_or(""));
    let stopped = sections.next().unwrap_or("").trim().to_string();
    let amend = !sections.next().unwrap_or("").trim().is_empty();
    let conflicted = !sections.next().unwrap_or("").trim().is_empty();
    let mut plan: Vec<RebaseStep> = done
        .into_iter()
        .map(|(action, sha, message)| RebaseStep {
            sha,
            action,
            new_message: if message.is_empty() {
                None
            } else {
                Some(message)
            },
        })
        .collect();
    plan.extend(todo.into_iter().map(|(action, sha, message)| RebaseStep {
        sha,
        action,
        new_message: if message.is_empty() {
            None
        } else {
            Some(message)
        },
    }));
    let current = plan
        .iter()
        .position(|s| !stopped.is_empty() && s.sha.starts_with(&stopped))
        .unwrap_or_else(|| plan.len().saturating_sub(1));
    RebaseState {
        active: true,
        plan,
        current,
        paused_for_edit: amend,
        paused_for_conflict: conflicted,
        paused_for_exec: false,
        exec_error: None,
        rewritten: Vec::new(),
    }
}

fn parse_bisect_state_compound(raw: &str) -> BisectState {
    const SEP: &str = "___MYGITUI_SEP___";
    let mut sections = raw.split(SEP);
    let active = sections.next().unwrap_or("").trim() == "ACTIVE";
    if !active {
        return BisectState::default();
    }
    let log_raw = sections.next().unwrap_or("");
    let marks: Vec<BisectLogEntry> = parse_bisect_log(log_raw)
        .into_iter()
        .map(|(mark, sha)| BisectLogEntry { mark, sha, at: 0 })
        .collect();
    let bad = marks
        .iter()
        .rev()
        .find(|m| m.mark == "bad")
        .map(|m| m.sha.clone())
        .unwrap_or_default();
    let good = marks
        .iter()
        .rev()
        .find(|m| m.mark == "good")
        .map(|m| m.sha.clone());
    let skipped: Vec<String> = marks
        .iter()
        .filter(|m| m.mark == "skip")
        .map(|m| m.sha.clone())
        .collect();
    let head = sections.next().unwrap_or("").trim();
    let current = if head.is_empty() {
        None
    } else {
        Some(head.to_string())
    };
    let start = sections.next().unwrap_or("").trim().to_string();
    let is_sha = start.len() == 40 && start.chars().all(|c| c.is_ascii_hexdigit());
    BisectState {
        active: true,
        bad,
        good,
        current,
        remaining: 0,
        skipped,
        orig_head: start.clone(),
        orig_branch: if start.is_empty() || is_sha {
            None
        } else {
            Some(start)
        },
        log: marks,
    }
}

fn parse_commit_notes_compound(raw: &str) -> Vec<NoteInfo> {
    const START: &str = "___MYGITUI_NOTE___";
    const END: &str = "\n___MYGITUI_NOTE_END___\n";
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(pos) = rest.find(START) {
        let after_start = &rest[pos + START.len()..];
        let Some((ref_name, body_and_rest)) = after_start.split_once('\n') else {
            break;
        };
        let Some((text, next)) = body_and_rest.split_once(END) else {
            break;
        };
        out.push(NoteInfo {
            r#ref: ref_name.trim().to_string(),
            text: format!("{text}\n"),
        });
        rest = next;
    }
    out
}

fn parse_lfs_tracked_patterns(raw: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut tracked = Vec::new();
    for line in raw.lines() {
        if let Some(pattern) = line.split_whitespace().next() {
            let pattern = pattern.trim_matches('"').to_string();
            if !pattern.is_empty() && seen.insert(pattern.clone()) {
                tracked.push(pattern);
            }
        }
    }
    tracked
}

/// Extract `# branch.oid <sha>` from `git status --porcelain=v2 --branch`
/// output. Unborn repos (`(initial)`) and missing headers map to `""` so
/// `PollEvent.head_moved` behaves identically to `rev-parse -q --verify HEAD`.
fn parse_porcelain_v2_branch_oid(status: &str) -> String {
    for line in status.lines() {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            let oid = oid.trim();
            return if oid == "(initial)" {
                String::new()
            } else {
                oid.to_string()
            };
        }
        if !line.starts_with('#') {
            break;
        }
    }
    String::new()
}

fn parse_commit_activity(raw: &str, author: Option<&str>) -> Vec<DayCount> {
    let needle = author.map(|a| a.to_ascii_lowercase());
    let mut counts: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for line in raw.lines() {
        let mut f = line.split('\t');
        let Some(day) = f.next() else { continue };
        let name = f.next().unwrap_or("");
        let email = f.next().unwrap_or("");
        if let Some(needle) = &needle {
            let hay = format!("{name} {email}").to_ascii_lowercase();
            if !hay.contains(needle) {
                continue;
            }
        }
        *counts.entry(day.to_string()).or_insert(0) += 1;
    }
    let mut days: Vec<(String, u32)> = counts.into_iter().collect();
    days.sort_by(|a, b| a.0.cmp(&b.0));
    days.into_iter()
        .map(|(day, count)| DayCount { day, count })
        .collect()
}

fn parse_contributor_stats(raw: &str) -> Vec<Contributor> {
    let mut by_author: std::collections::HashMap<(String, String), Contributor> =
        std::collections::HashMap::new();
    for line in raw.lines() {
        let mut f = line.split('\t');
        let Some(name) = f.next() else { continue };
        let Some(email) = f.next() else { continue };
        let Some(day) = f.next() else { continue };
        match by_author.entry((name.to_string(), email.to_string())) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let c = entry.get_mut();
                c.count += 1;
                if day < c.first_day.as_str() {
                    c.first_day = day.to_string();
                }
                if day > c.last_day.as_str() {
                    c.last_day = day.to_string();
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Contributor {
                    name: name.to_string(),
                    email: email.to_string(),
                    count: 1,
                    first_day: day.to_string(),
                    last_day: day.to_string(),
                });
            }
        }
    }
    let mut out: Vec<Contributor> = by_author.into_values().collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    out
}

/// The `author_date` bounds (task 1.13) checked against a parsed commit's
/// AUTHOR time — the remote twin of the local engine's date predicate.
/// (`log_args` cannot express this: git's `--since`/`--until` always use
/// the committer clock, so in `author_date` mode they are omitted there
/// and applied client-side in [`RemoteGit::log`].)
pub fn author_date_matches(commit: &CommitInfo, filter: &LogFilter) -> bool {
    if let Some(after_unix) = filter.after_unix {
        if commit.author.time < after_unix {
            return false;
        }
    }
    if let Some(before_unix) = filter.before_unix {
        if commit.author.time > before_unix {
            return false;
        }
    }
    true
}

/// Cursor prefix for the remote log pagination token. Remote cursors are
/// opaque skip offsets (`skip:<n>`); legacy-ish non-token cursors still go
/// through the old `^<rev>` path in [`log_args`].
const LOG_CURSOR_PREFIX: &str = "skip:";

fn log_cursor_token(offset: usize) -> String {
    format!("{LOG_CURSOR_PREFIX}{offset}")
}

fn log_cursor_offset(cursor: &str) -> Option<usize> {
    cursor.strip_prefix(LOG_CURSOR_PREFIX)?.parse().ok()
}

/// Log args: format + filters + pagination (`limit` = page size; `after` =
/// cursor token from the previous page, or a legacy revision).
pub fn log_args(filter: &LogFilter, limit: usize, after: Option<&str>) -> String {
    let mut args = String::from(
        "log --format='%H%x00%P%x00%an%x00%ae%x00%at%x00%ai%x00%cn%x00%ce%x00%ct%x00%ci%x00%D%x00%s%x01'",
    );
    if filter.regex {
        args.push_str(" -E");
    } else {
        args.push_str(" -F");
    }
    // `-i` (task 1.13 `regex_case_insensitive`): case-insensitive grep.
    // Only meaningful with a grep pattern; mirrors the local engine, where
    // the flag affects the regex text search only.
    if filter.regex_case_insensitive.unwrap_or(false) && filter.text.is_some() {
        args.push_str(" -i");
    }
    if let Some(text) = &filter.text {
        args.push_str(&format!(" --grep={}", shell_quote(text)));
    }
    if filter.invert_grep.unwrap_or(false) && filter.text.is_some() {
        args.push_str(" --invert-grep");
    }
    if let Some(author) = &filter.author {
        args.push_str(&format!(" --author={}", shell_quote(author)));
    }
    if let Some(committer) = &filter.committer {
        args.push_str(&format!(" --committer={}", shell_quote(committer)));
    }
    // `--since`/`--until` are committer-clock in git; in `author_date`
    // mode they are omitted here and post-filtered on the author time in
    // `RemoteGit::log` (see `author_date_matches`).
    if !filter.author_date.unwrap_or(false) {
        if let Some(after_unix) = filter.after_unix {
            args.push_str(&format!(" --since=@{after_unix}"));
        }
        if let Some(before_unix) = filter.before_unix {
            args.push_str(&format!(" --until=@{before_unix}"));
        }
    }
    if filter.first_parent.unwrap_or(false) {
        args.push_str(" --first-parent");
    }
    match filter.merge_mode.unwrap_or_default() {
        MergeMode::All => {}
        MergeMode::Merges => args.push_str(" --merges"),
        MergeMode::NoMerges => args.push_str(" --no-merges"),
    }
    if let Some(p) = &filter.pickaxe {
        args.push_str(&format!(" -S{}", shell_quote(p)));
    }
    if let Some(p) = &filter.pickaxe_regex {
        args.push_str(&format!(" -G{}", shell_quote(p)));
    }
    if !filter.refs.is_empty() {
        for r in &filter.refs {
            args.push(' ');
            args.push_str(&shell_quote(r));
        }
    } else {
        args.push_str(&internal_ref_exclude_args());
        args.push_str(" --branches --tags --remotes");
    }
    // `^ref` exclusions (task 1.13 `exclude_refs`): hide everything
    // reachable from each listed root (the FE range input's `A..B` /
    // `A...B` conversions land here too).
    for excluded in filter.exclude_refs.as_deref().unwrap_or(&[]) {
        let excluded = excluded.trim();
        if !excluded.is_empty() {
            args.push_str(&format!(" ^{}", shell_quote(excluded)));
        }
    }
    if let Some(cursor) = after {
        if let Some(offset) = log_cursor_offset(cursor) {
            // Skip-based resume: keeps walking OLDER commits from the same
            // filtered, ordered stream (git applies `--skip` after filters).
            args.push_str(&format!(" --skip {offset}"));
        } else {
            args.push_str(&format!(" ^{}", shell_quote(cursor)));
        }
    }
    args.push_str(&format!(" -n {limit}"));
    // Multi-pathspec supersedes the single-path field when non-empty
    // (documented on LogFilter.paths). `--follow` tracks ONE path through
    // renames (git's own `--follow` is single-path-only), so it is kept for
    // a single-path walk and dropped when several paths are in effect —
    // the local engine ignores it there the same way.
    let explicit_paths = filter.paths.as_deref().unwrap_or_default();
    let paths: Vec<&String> = if explicit_paths.is_empty() {
        filter.path.iter().collect()
    } else {
        explicit_paths.iter().collect()
    };
    if paths.len() == 1 {
        if filter.follow {
            args.push_str(" --follow");
        }
        args.push_str(&format!(" -- {}", shell_quote(paths[0])));
    } else if !paths.is_empty() {
        args.push_str(" --");
        for path in paths {
            args.push(' ');
            args.push_str(&shell_quote(path));
        }
    }
    args
}

/// Parse one raw unified hunk into a DiffHunk (line numbers tracked from
/// the @@ header).
pub fn parse_hunk(raw: &str) -> Option<crate::engine::types::DiffHunk> {
    use crate::engine::types::{DiffHunk, DiffLine};
    let header_end = raw.find('\n')?;
    let header = &raw[..header_end];
    let body = &raw[header_end + 1..];
    let ranges: Vec<&str> = header
        .trim_start_matches("@@")
        .trim_end_matches("@@")
        .trim()
        .split(' ')
        .filter(|r| r.starts_with('-') || r.starts_with('+'))
        .collect();
    if ranges.len() < 2 {
        return None;
    }
    let parse_start = |r: &str| -> u32 {
        r[1..]
            .split(',')
            .next()
            .unwrap_or("0")
            .trim()
            .parse()
            .unwrap_or(0)
    };
    let (mut old_no, mut new_no) = (parse_start(ranges[0]), parse_start(ranges[1]));
    let mut lines = Vec::new();
    for line in body.split('\n').filter(|l| !l.is_empty()) {
        match line.chars().next() {
            Some('+') => {
                lines.push(DiffLine {
                    old_no: None,
                    new_no: Some(new_no),
                    origin: '+',
                    text: line[1..].to_string(),
                    highlights: Vec::new(),
                });
                new_no += 1;
            }
            Some('-') => {
                lines.push(DiffLine {
                    old_no: Some(old_no),
                    new_no: None,
                    origin: '-',
                    text: line[1..].to_string(),
                    highlights: Vec::new(),
                });
                old_no += 1;
            }
            Some(' ') => {
                lines.push(DiffLine {
                    old_no: Some(old_no),
                    new_no: Some(new_no),
                    origin: ' ',
                    text: line[1..].to_string(),
                    highlights: Vec::new(),
                });
                old_no += 1;
                new_no += 1;
            }
            Some('\\') => {} // "\ No newline at end of file"
            _ => {}
        }
    }
    Some(DiffHunk {
        old_start: parse_start(ranges[0]),
        new_start: parse_start(ranges[1]),
        lines,
    })
}

/// Reduce a raw hunk to the lines covered by new-side `ranges`, with a
/// recomputed header (partial-hunk staging).
pub fn filter_hunk_lines(raw: &str, ranges: &[(u32, u32)]) -> String {
    let Some(parsed) = parse_hunk(raw) else {
        return String::new();
    };
    let in_range = |no: Option<u32>| -> bool {
        no.map(|n| ranges.iter().any(|(s, e)| n >= *s && n <= *e))
            .unwrap_or(false)
    };
    let kept: Vec<_> = parsed
        .lines
        .iter()
        .filter(|l| match l.origin {
            '+' => in_range(l.new_no),
            '-' => true, // removals always accompany their context selection
            _ => in_range(l.new_no) || in_range(l.old_no),
        })
        .collect();
    if kept.is_empty() {
        return String::new();
    }
    let old_count = kept.iter().filter(|l| l.origin != '+').count();
    let new_count = kept.iter().filter(|l| l.origin != '-').count();
    let old_start = kept
        .iter()
        .find(|l| l.origin != '+')
        .and_then(|l| l.old_no)
        .unwrap_or(parsed.old_start.max(1));
    let new_start = kept
        .iter()
        .find(|l| l.origin != '-')
        .and_then(|l| l.new_no)
        .unwrap_or(parsed.new_start.max(1));
    let mut out = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n");
    for l in kept {
        out.push_str(&format!("{}{}\n", l.origin, l.text));
    }
    out
}

/// One per-file hunk selection: (hunk index within the file's recomputed
/// diff, optional new-side line ranges, expected render-time fingerprint).
/// The fingerprint is verified against the recomputed patch in
/// `apply_hunk_patch` (same canonical spec as the local `diffcore` lane)
/// so a stale remote render can never silently stage the wrong hunk.
type HunkSelection = (u32, Option<Vec<(u32, u32)>>, Option<String>);

/// Group hunk targets by path, preserving hunk order per path.
fn group_hunks_by_path<'a>(targets: &'a [&'a StageTarget]) -> Vec<(String, Vec<HunkSelection>)> {
    let mut out: Vec<(String, Vec<HunkSelection>)> = Vec::new();
    for t in targets {
        match t {
            StageTarget::Hunk {
                path,
                hunk,
                fingerprint,
            } => match out.iter_mut().find(|(p, _)| p == path) {
                Some((_, list)) => list.push((*hunk, None, fingerprint.clone())),
                None => out.push((path.clone(), vec![(*hunk, None, fingerprint.clone())])),
            },
            StageTarget::Lines {
                path,
                hunk,
                ranges,
                fingerprint,
            } => {
                let ranges: Vec<(u32, u32)> = ranges.iter().map(|r| (r.start, r.end)).collect();
                match out.iter_mut().find(|(p, _)| p == path) {
                    Some((_, list)) => list.push((*hunk, Some(ranges), fingerprint.clone())),
                    None => out.push((
                        path.clone(),
                        vec![(*hunk, Some(ranges), fingerprint.clone())],
                    )),
                }
            }
            StageTarget::File(_) => {}
        }
    }
    out
}

/// The canonical hunk fingerprint ([`crate::diffcore::hunk_fingerprint`],
/// shared byte-exact with the FE helper) over one raw unified hunk from a
/// recomputed `git diff` patch, or None when the hunk doesn't parse.
fn raw_hunk_fingerprint(raw: &str) -> Option<String> {
    let hunk = parse_hunk(raw)?;
    let refs: Vec<(char, &str)> = hunk
        .lines
        .iter()
        .map(|line| (line.origin, line.text.as_str()))
        .collect();
    Some(crate::diffcore::hunk_fingerprint(
        hunk.old_start,
        hunk.new_start,
        &refs,
    ))
}

/// Reject a fingerprinted selection whose recomputed hunk fingerprint
/// differs from the render-time one (mirrors `diffcore::verify_fingerprints`
/// error text). Unfingerprinted selections never reach here.
fn verify_hunk_fingerprint(path: &str, idx: u32, raw: &str, expected: &str) -> Result<(), String> {
    let actual = raw_hunk_fingerprint(raw).ok_or_else(|| {
        format!(
            "hunk {idx} unreadable in the current diff for `{path}` \
             (a fingerprint was supplied — the file changed since the \
             diff was rendered; refresh and retry)"
        )
    })?;
    if actual != expected {
        return Err(format!(
            "hunk fingerprint mismatch for `{path}` hunk {idx}: \
             expected {expected}, actual {actual} — the file changed \
             since the diff was rendered; refresh and retry"
        ));
    }
    Ok(())
}

/// `--name-status -z` records → PreviewFiles.
fn name_status_rows(raw: &str) -> Vec<PreviewFile> {
    let fields: Vec<&str> = raw.split('\0').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let status = fields[i];
        if status.is_empty() {
            i += 1;
            continue;
        }
        let change = match status {
            "A" => "added",
            "D" => "deleted",
            _ => "modified",
        };
        if status == "R" || status == "C" {
            if let (Some(old), Some(new)) = (fields.get(i + 1), fields.get(i + 2)) {
                out.push(PreviewFile {
                    path: new.to_string(),
                    change: change.to_string(),
                });
                let _ = old;
            }
            i += 3;
        } else {
            if let Some(p) = fields.get(i + 1) {
                out.push(PreviewFile {
                    path: p.to_string(),
                    change: change.to_string(),
                });
            }
            i += 2;
        }
    }
    out
}

/// First `KEY <value>` line in a probe dump.
fn find_line_value(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{key} "))?.trim().parse().ok())
        .unwrap_or(0)
}

/// `checkpoint: reason\n\nmarker\nbranch: b\nworktree: yes` → (reason, branch).
fn parse_checkpoint_message(message: &str) -> (String, Option<String>) {
    let mut reason = String::new();
    let mut branch = None;
    for (i, line) in message.lines().enumerate() {
        if i == 0 {
            reason = line
                .strip_prefix("checkpoint: ")
                .unwrap_or(line)
                .to_string();
        }
        if let Some(b) = line.strip_prefix("branch: ") {
            branch = match b {
                "detached" => None,
                other => Some(other.to_string()),
            };
        }
    }
    (reason, branch)
}

/// Parse `git for-each-ref refs/mygitui/checkpoints/*` lines into sorted
/// [`CheckpointInfo`] entries. Preserves the full `refs/mygitui/checkpoints/...`
/// ref name in `ref_name` and the stripped suffix in `id` (matching
/// `checkpoint_create` and the local engine).
fn parse_checkpoints_output(raw: &str) -> Vec<CheckpointInfo> {
    let mut out: Vec<CheckpointInfo> = raw
        .lines()
        .filter_map(|line| {
            let mut f = line.splitn(4, '\t');
            let full_ref = f.next()?;
            let id = full_ref.strip_prefix(CHECKPOINT_PREFIX)?.to_string();
            let _sha = f.next()?;
            let created_at: i64 = f.next()?.parse().ok()?;
            let message = f.next().unwrap_or("");
            let (reason, branch) = parse_checkpoint_message(message);
            Some(CheckpointInfo {
                id,
                reason,
                ref_name: full_ref.to_string(),
                created_at,
                branch,
                has_worktree_state: true,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.ref_name.cmp(&a.ref_name))
    });
    out
}

/// Build the `git update-ref --stdin` delete batch and deleted count for
/// [`RemoteGitEngine::checkpoint_gc`]. Keeps the newest entry (index 0) as the
/// safety floor and always writes full `refs/mygitui/checkpoints/...` ref names.
fn build_checkpoint_gc_stdin(entries: &[CheckpointInfo], cutoff: i64) -> (String, u32) {
    let mut deleted = 0u32;
    let mut stdin = String::new();
    for (index, ckpt) in entries.iter().enumerate() {
        // The newest checkpoint always survives (safety floor).
        if index == 0 || ckpt.created_at >= cutoff {
            continue;
        }
        stdin.push_str("delete ");
        if ckpt.ref_name.starts_with(CHECKPOINT_PREFIX) {
            stdin.push_str(&ckpt.ref_name);
        } else {
            stdin.push_str(CHECKPOINT_PREFIX);
            stdin.push_str(&ckpt.id);
        }
        stdin.push('\n');
        deleted += 1;
    }
    (stdin, deleted)
}

/// Interpret `git ls-tree -z --name-only HEAD -- ...` output for
/// [`RemoteGitEngine::discard_files`].
///
/// Only an unborn `HEAD` (`rev-parse --verify -q HEAD` exits `1`) is allowed
/// to yield an empty `in_head` list; if `HEAD` exists (`0`) or the probe
/// itself errors (e.g. exit `128`), surface `ls-tree`'s error so tracked files
/// are never misclassified as untracked and deleted.
fn resolve_ls_tree_head_output(
    ls_out: ExecOutput,
    probe_head: impl FnOnce() -> Result<ExecOutput, String>,
) -> Result<String, String> {
    if ls_out.exit_code == 0 {
        return Ok(ls_out.stdout_str());
    }
    let head_check = probe_head()?;
    if head_check.exit_code == 1 {
        Ok(String::new())
    } else {
        ls_out.checked("discard").map(|_| String::new())
    }
}

fn make_sibling_temp_file(
    destination: &std::path::Path,
    write_label: &str,
) -> Result<(std::path::PathBuf, std::fs::File), String> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".mygitui-tmp-{pid}-{seq}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{write_label}: {e}")),
        }
    }
    Err(format!("{write_label}: failed to allocate temporary file"))
}

fn commit_temp_file(
    tmp_path: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    match std::fs::rename(tmp_path, destination) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(destination)?;
            std::fs::rename(tmp_path, destination)
        }
        Err(e) => Err(e),
    }
}

/// Atomic sibling-temp-file sink for [`RemoteGitEngine::git_stream_to_file`]:
/// streams chunks into a unique temp file in `destination`'s directory,
/// enforces `ARCHIVE_CAP` and optional leading magic bytes, and renames over
/// `destination` only in [`Self::finish`] after exit-code check, magic check,
/// and flush all succeed. Dropping before commit removes only the temp file,
/// leaving any pre-existing `destination` intact.
struct AtomicFileStream<'a> {
    what: &'a str,
    destination: &'a std::path::Path,
    write_label: &'a str,
    magic_prefixes: Option<(&'a [&'a [u8]], &'a str)>,
    max_magic: usize,
    prefix_buf: Vec<u8>,
    magic_ok: bool,
    writer: Option<std::io::BufWriter<std::fs::File>>,
    tmp_path: Option<std::path::PathBuf>,
    written: usize,
}

impl<'a> AtomicFileStream<'a> {
    fn new(
        what: &'a str,
        destination: &'a std::path::Path,
        write_label: &'a str,
        magic_prefixes: Option<(&'a [&'a [u8]], &'a str)>,
    ) -> Result<Self, String> {
        // The sibling temp file needs an existing parent; destinations
        // under not-yet-created run folders are normal (QA-ALIGN-5).
        if let Some(parent) = destination.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{write_label}: {e}"))?;
            }
        }
        let max_magic = magic_prefixes
            .map(|(prefixes, _)| prefixes.iter().map(|p| p.len()).max().unwrap_or(0))
            .unwrap_or(0);
        let magic_ok = magic_prefixes.is_none();
        let mut stream = Self {
            what,
            destination,
            write_label,
            magic_prefixes,
            max_magic,
            prefix_buf: Vec::with_capacity(max_magic),
            magic_ok,
            writer: None,
            tmp_path: None,
            written: 0,
        };
        if magic_ok {
            stream.open_temp_writer()?;
        }
        Ok(stream)
    }

    fn open_temp_writer(&mut self) -> Result<(), String> {
        let (path, file) = make_sibling_temp_file(self.destination, self.write_label)?;
        self.tmp_path = Some(path);
        self.writer = Some(std::io::BufWriter::with_capacity(64 * 1024, file));
        Ok(())
    }

    fn magic_matches(&self, buf: &[u8]) -> bool {
        match self.magic_prefixes {
            Some((prefixes, _)) => prefixes.iter().any(|p| buf.starts_with(p)),
            None => true,
        }
    }

    fn push_chunk(&mut self, chunk: &[u8]) -> Result<(), String> {
        use std::io::Write as _;

        self.written = self.written.saturating_add(chunk.len());
        if self.written > ARCHIVE_CAP {
            return Err(format!("{} exceeds 512 MiB", self.what));
        }
        if !self.magic_ok {
            self.prefix_buf.extend_from_slice(chunk);
            if self.prefix_buf.len() < self.max_magic {
                return Ok(());
            }
            if !self.magic_matches(&self.prefix_buf) {
                return Err(self.magic_prefixes.unwrap().1.to_string());
            }
            self.magic_ok = true;
            self.open_temp_writer()?;
            if let Some(w) = self.writer.as_mut() {
                w.write_all(&self.prefix_buf)
                    .map_err(|e| format!("{}: {e}", self.write_label))?;
            }
            self.prefix_buf.clear();
            return Ok(());
        }
        if let Some(w) = self.writer.as_mut() {
            w.write_all(chunk)
                .map_err(|e| format!("{}: {e}", self.write_label))?;
        }
        Ok(())
    }

    fn finish(mut self, exit_code: u32, stderr: Vec<u8>) -> Result<(), String> {
        use std::io::Write as _;

        ExecOutput {
            stdout: Vec::new(),
            stderr,
            exit_code,
        }
        .checked(self.what)?;
        // Anything left in `prefix_buf` here means the stream ended (or was
        // under `max_magic` bytes total) before validation ran in `push_chunk`.
        if !self.magic_ok {
            if !self.magic_matches(&self.prefix_buf) {
                return Err(self.magic_prefixes.unwrap().1.to_string());
            }
            self.open_temp_writer()?;
            if let Some(w) = self.writer.as_mut() {
                w.write_all(&self.prefix_buf)
                    .map_err(|e| format!("{}: {e}", self.write_label))?;
            }
        }
        if let Some(mut w) = self.writer.take() {
            w.flush()
                .map_err(|e| format!("{}: {e}", self.write_label))?;
            drop(w);
        }
        if let Some(path) = self.tmp_path.take() {
            if let Err(e) = commit_temp_file(&path, self.destination) {
                let _ = std::fs::remove_file(&path);
                return Err(format!("{}: {e}", self.write_label));
            }
        }
        Ok(())
    }
}

impl Drop for AtomicFileStream<'_> {
    fn drop(&mut self) {
        // Close the file handle before unlinking (required on Windows).
        drop(self.writer.take());
        if let Some(path) = self.tmp_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_spec_pins_glob_metacharacters() {
        assert_eq!(literal_spec("a[1].txt"), "':(literal)a[1].txt'");
        assert_eq!(literal_spec("it's *"), "':(literal)it'\\''s *'");
    }

    #[test]
    fn git_command_posix_quotes_roots_for_the_posix_lane() {
        assert_eq!(
            git_command_posix("/G:/Code/SimDeAcua", "status --porcelain -z"),
            "git --no-optional-locks -C 'G:/Code/SimDeAcua' status --porcelain -z"
        );
        assert_eq!(
            git_command_posix(r"C:\Code\X", "status --porcelain -z"),
            "git --no-optional-locks -C 'C:/Code/X' status --porcelain -z"
        );
        assert_eq!(
            git_command_posix("/home/u/repo", "status --porcelain -z"),
            "git --no-optional-locks -C '/home/u/repo' status --porcelain -z"
        );
    }

    #[test]
    fn git_command_quotes_windows_roots_natively() {
        assert_eq!(
            git_command("/G:/Code/SimDeAcua", "status --porcelain -z"),
            "git --no-optional-locks -C \"G:/Code/SimDeAcua\" status --porcelain -z"
        );
        assert_eq!(
            git_command("/home/u/repo", "status --porcelain -z"),
            "git --no-optional-locks -C '/home/u/repo' status --porcelain -z"
        );
    }

    // -- internal-ref exclusions (checkpoints / trash / stash / agent sessions) ----------------

    #[test]
    fn log_args_all_branches_excludes_internal_refs() {
        let args = log_args(&LogFilter::default(), 500, None);
        // git applies --exclude to the ref selectors that FOLLOW it, so the
        // flags must land before `--branches`.
        let exclude = args.find("--exclude=").expect("exclusions present");
        let branches = args
            .find(" --branches --tags --remotes")
            .expect("branches present");
        assert!(
            exclude < branches,
            "exclusions must precede ref selectors: {args}"
        );
        assert!(!args.contains("--all"), "--all must not be present: {args}");
        // Quoted so the remote shell never glob-expands the `*`.
        assert!(args.contains("--exclude='refs/mygitui/*'"), "{args}");
        assert!(args.contains("--exclude='refs/stash'"), "{args}");
        assert!(args.contains("--exclude='refs/antigravity/*'"), "{args}");
        assert!(args.contains("--exclude='refs/sessions/*'"), "{args}");
        assert!(args.contains("--exclude='refs/notes/*'"), "{args}");
        assert!(args.contains("--exclude='refs/gemini/*'"), "{args}");
        assert!(args.contains("--exclude='refs/t3/*'"), "{args}");
    }

    #[test]
    fn log_args_branch_scope_has_no_exclusions() {
        let filter = LogFilter {
            refs: vec!["main".to_string()],
            ..Default::default()
        };
        let args = log_args(&filter, 500, None);
        assert!(!args.contains("--all"), "{args}");
        assert!(!args.contains("--branches"), "{args}");
        assert!(!args.contains("--exclude"), "{args}");
        assert!(args.contains(" 'main'"), "{args}");
    }

    #[test]
    fn exclude_args_are_shell_quoted() {
        assert_eq!(
            internal_ref_exclude_args(),
            " --exclude='refs/mygitui/*' --exclude='refs/stash' --exclude='refs/antigravity/*' --exclude='refs/sessions/*' --exclude='refs/notes/*' --exclude='refs/gemini/*' --exclude='refs/t3/*'",
        );
    }

    // -- multi-pathspec log filter (Phase 5 item 47) ------------------------

    #[test]
    fn log_args_emit_every_path_quoted_after_the_separator() {
        let filter = LogFilter {
            paths: Some(vec!["src/main.rs".into(), "weird name".into()]),
            ..Default::default()
        };
        let args = log_args(&filter, 100, None);
        assert!(args.contains(" -- 'src/main.rs' 'weird name'"), "{args}");
        assert!(!args.contains("--follow"), "{args}");
        assert!(!args.contains("--literal"), "plain pathspec parity: {args}");
    }

    #[test]
    fn log_args_multi_path_supersedes_single_path() {
        let filter = LogFilter {
            path: Some("f.txt".into()),
            paths: Some(vec!["g.txt".into()]),
            ..Default::default()
        };
        let args = log_args(&filter, 100, None);
        assert!(args.contains(" -- 'g.txt'"), "{args}");
        assert!(!args.contains("'f.txt'"), "paths wins over path: {args}");
    }

    /// Documented choice: `--follow` survives only a single-path walk.
    #[test]
    fn log_args_follow_applies_to_single_path_only() {
        let single = LogFilter {
            path: Some("f.txt".into()),
            follow: true,
            ..Default::default()
        };
        assert!(log_args(&single, 100, None).contains(" --follow"));

        let multi = LogFilter {
            paths: Some(vec!["f.txt".into(), "g.txt".into()]),
            follow: true,
            ..Default::default()
        };
        let args = log_args(&multi, 100, None);
        assert!(
            !args.contains("--follow"),
            "follow dropped for multi: {args}"
        );

        // A one-entry `paths` still counts as a single-path walk.
        let lone = LogFilter {
            paths: Some(vec!["f.txt".into()]),
            follow: true,
            ..Default::default()
        };
        let args = log_args(&lone, 100, None);
        assert!(args.contains(" --follow"), "{args}");
        assert!(args.contains(" -- 'f.txt'"), "{args}");
    }

    // -- history filter parity batch 1 (task 1.13) ---------------------------

    #[test]
    fn log_args_translate_batch1_filters() {
        let filter = LogFilter {
            refs: vec!["main".into()],
            first_parent: Some(true),
            merge_mode: Some(MergeMode::Merges),
            exclude_refs: Some(vec!["feature".into(), "old".into()]),
            text: Some("fix".into()),
            invert_grep: Some(true),
            committer: Some("carol@test".into()),
            regex_case_insensitive: Some(true),
            ..Default::default()
        };
        let args = log_args(&filter, 100, None);
        assert!(args.contains(" --first-parent"), "{args}");
        assert!(args.contains(" --merges"), "{args}");
        assert!(args.contains(" ^'feature'"), "{args}");
        assert!(args.contains(" ^'old'"), "{args}");
        assert!(args.contains(" --invert-grep"), "{args}");
        assert!(args.contains(" --committer='carol@test'"), "{args}");
        assert!(args.contains(" -i"), "{args}");

        let no_merges = LogFilter {
            merge_mode: Some(MergeMode::NoMerges),
            ..Default::default()
        };
        let args = log_args(&no_merges, 100, None);
        assert!(args.contains(" --no-merges"), "{args}");
        assert!(!args.contains(" --merges"), "{args}");
    }

    /// `author_date`: the CLI `--since`/`--until` (committer clock) are
    /// omitted and the bounds move to the client-side author-time check.
    #[test]
    fn log_args_author_date_omits_since_until_and_postfilter_matches() {
        let filter = LogFilter {
            after_unix: Some(1_650_000_000),
            before_unix: Some(1_800_000_000),
            author_date: Some(true),
            ..Default::default()
        };
        let args = log_args(&filter, 100, None);
        assert!(!args.contains("--since"), "{args}");
        assert!(!args.contains("--until"), "{args}");

        let mut commit = CommitInfo {
            sha: "abc".into(),
            parents: vec![],
            author: crate::engine::types::GitSignature {
                name: "Alice".into(),
                email: "alice@test.local".into(),
                time: 1_600_000_000, // before the after-bound (author clock)
                offset_minutes: 0,
            },
            committer: crate::engine::types::GitSignature {
                name: "Alice".into(),
                email: "alice@test.local".into(),
                time: 1_700_000_000, // inside the bounds (committer clock)
                offset_minutes: 0,
            },
            summary: "divergent".into(),
            refs: vec![],
        };
        assert!(
            !author_date_matches(&commit, &filter),
            "author clock rejects"
        );
        commit.author.time = 1_700_000_000;
        assert!(
            author_date_matches(&commit, &filter),
            "author clock accepts"
        );

        // Default (committer clock): bounds stay on the CLI.
        let plain = LogFilter {
            after_unix: Some(1_650_000_000),
            ..Default::default()
        };
        let args = log_args(&plain, 100, None);
        assert!(args.contains("--since=@1650000000"), "{args}");
    }

    #[test]
    fn log_args_skip_cursor_resumes_with_skip_offset() {
        let args = log_args(&LogFilter::default(), 50, Some("skip:120"));
        assert!(args.contains(" --skip 120"), "{args}");
        assert!(!args.contains("^'skip:120'"), "{args}");
        assert_eq!(log_cursor_offset("skip:120"), Some(120));
        assert_eq!(log_cursor_token(7), "skip:7");
        assert_eq!(log_cursor_offset("deadbeef"), None);
        // Legacy non-token cursors keep the old revision-exclusion spelling.
        let legacy = log_args(&LogFilter::default(), 50, Some("deadbeef"));
        assert!(legacy.contains(" ^'deadbeef'"), "{legacy}");
    }

    #[test]
    fn log_args_requests_subject_not_full_body() {
        let args = log_args(&LogFilter::default(), 50, None);
        assert!(args.contains("%x00%s%x01"), "expected %s in format: {args}");
        assert!(!args.contains("%B"), "unexpected %B in format: {args}");
    }

    #[test]
    fn remote_raw_hunk_fingerprint_matches_pinned_vector() {
        // Same fixture as `diffcore::fingerprint_tests` (shared byte-exact
        // with the FE helper): keep/old/new/new2/tail, starts 1/1.
        let raw = "@@ -1,3 +1,4 @@\n keep\n-old\n+new\n+new2\n tail\n";
        assert_eq!(
            raw_hunk_fingerprint(raw).as_deref(),
            Some("e601e3266c754f02")
        );
        assert!(verify_hunk_fingerprint("a.txt", 0, raw, "e601e3266c754f02").is_ok());
        let err = verify_hunk_fingerprint("a.txt", 2, raw, "0000000000000000").unwrap_err();
        assert!(err.contains("fingerprint mismatch"), "{err}");
        assert!(err.contains("hunk 2"), "{err}");
    }

    #[test]
    fn group_hunks_by_path_carries_fingerprints() {
        let targets = [
            StageTarget::Hunk {
                path: "a.txt".into(),
                hunk: 0,
                fingerprint: Some("fp-a".into()),
            },
            StageTarget::Lines {
                path: "a.txt".into(),
                hunk: 1,
                ranges: vec![crate::engine::types::LineRange { start: 2, end: 3 }],
                fingerprint: Some("fp-b".into()),
            },
            StageTarget::Hunk {
                path: "b.txt".into(),
                hunk: 0,
                fingerprint: None,
            },
            StageTarget::File("c.txt".into()),
        ];
        let refs: Vec<&StageTarget> = targets.iter().collect();
        let groups = group_hunks_by_path(&refs);
        assert_eq!(groups.len(), 2, "{groups:?}");
        assert_eq!(groups[0].0, "a.txt");
        assert_eq!(
            groups[0].1,
            vec![
                (0, None, Some("fp-a".to_string())),
                (1, Some(vec![(2, 3)]), Some("fp-b".to_string())),
            ]
        );
        assert_eq!(groups[1].0, "b.txt");
        assert_eq!(groups[1].1, vec![(0, None, None)]);
    }

    #[test]
    fn parse_porcelain_v2_branch_oid_handles_normal_initial_and_missing() {
        let normal = "# branch.oid 0123456789abcdef0123456789abcdef01234567\n# branch.head main\n";
        assert_eq!(
            parse_porcelain_v2_branch_oid(normal),
            "0123456789abcdef0123456789abcdef01234567"
        );
        let unborn = "# branch.oid (initial)\n# branch.head main\n? README.md\n";
        assert_eq!(parse_porcelain_v2_branch_oid(unborn), "");
        let missing = "? untracked.txt\n";
        assert_eq!(parse_porcelain_v2_branch_oid(missing), "");
    }

    #[test]
    fn parse_status_compound_splits_porcelain_and_states() {
        let raw = "# branch.head main\0? new.txt\0___MYGITUI_STATE___\nMERGE_HEAD\nBISECTING\n";
        let (porcelain, states) = parse_status_compound(raw);
        assert_eq!(porcelain, "# branch.head main\0? new.txt");
        assert_eq!(states, vec!["MERGE_HEAD", "BISECTING"]);
    }

    #[test]
    fn parse_signing_info_defaults_and_overrides() {
        let empty = parse_signing_info("");
        assert!(!empty.active);
        assert_eq!(empty.key_id, None);
        assert_eq!(empty.format, "openpgp");

        let configured = parse_signing_info(
            "gpg.format ssh\ncommit.gpgsign true\nuser.signingkey key1\nuser.signingkey key2\n",
        );
        assert!(configured.active);
        assert_eq!(configured.format, "ssh");
        assert_eq!(configured.key_id.as_deref(), Some("key2"));
    }

    #[test]
    fn parse_rebase_state_compound_inactive_and_active() {
        let inactive = parse_rebase_state_compound("");
        assert!(!inactive.active);
        assert!(inactive.plan.is_empty());

        let active_raw = concat!(
            "ACTIVE\n___MYGITUI_SEP___\n",
            "pick aaaaaaa first\n",
            "\n___MYGITUI_SEP___\n",
            "reword bbbbbbb second\n",
            "\n___MYGITUI_SEP___\n",
            "bbbbbbb",
            "\n___MYGITUI_SEP___\n",
            "yes",
            "\n___MYGITUI_SEP___\n",
            "100644 deadbeef 1\tfile.rs\n",
        );
        let state = parse_rebase_state_compound(active_raw);
        assert!(state.active);
        assert_eq!(state.plan.len(), 2);
        assert_eq!(state.current, 1);
        assert!(state.paused_for_edit);
        assert!(state.paused_for_conflict);
    }

    #[test]
    fn parse_bisect_state_compound_inactive_and_active() {
        let inactive = parse_bisect_state_compound("");
        assert!(!inactive.active);

        let active_raw = concat!(
            "ACTIVE\n___MYGITUI_SEP___\n",
            "git bisect start\n",
            "git bisect bad 1111111111111111111111111111111111111111\n",
            "git bisect good 2222222222222222222222222222222222222222\n",
            "\n___MYGITUI_SEP___\n",
            "3333333333333333333333333333333333333333\n",
            "\n___MYGITUI_SEP___\n",
            "main\n",
        );
        let state = parse_bisect_state_compound(active_raw);
        assert!(state.active);
        assert_eq!(state.bad, "1111111111111111111111111111111111111111");
        assert_eq!(
            state.good.as_deref(),
            Some("2222222222222222222222222222222222222222")
        );
        assert_eq!(
            state.current.as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
        assert_eq!(state.orig_branch.as_deref(), Some("main"));
    }

    #[test]
    fn parse_commit_notes_compound_extracts_multiple_notes() {
        let raw = concat!(
            "___MYGITUI_NOTE___refs/notes/commits\nfirst line\nsecond line\n___MYGITUI_NOTE_END___\n",
            "___MYGITUI_NOTE___refs/notes/review\nLGTM\n___MYGITUI_NOTE_END___\n",
        );
        let notes = parse_commit_notes_compound(raw);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].r#ref, "refs/notes/commits");
        assert_eq!(notes[0].text, "first line\nsecond line\n");
        assert_eq!(notes[1].r#ref, "refs/notes/review");
        assert_eq!(notes[1].text, "LGTM\n");
    }

    #[test]
    fn parse_lfs_tracked_patterns_dedupes_and_strips_quotes() {
        let raw =
            "\"*.psd\" filter=lfs diff=lfs merge=lfs -text\n*.bin filter=lfs\n*.psd filter=lfs\n";
        assert_eq!(parse_lfs_tracked_patterns(raw), vec!["*.psd", "*.bin"]);
    }

    #[test]
    fn parse_commit_activity_and_contributor_stats_aggregate_correctly() {
        let activity = parse_commit_activity(
            "2026-01-02\tAlice\ta@x.com\n2026-01-01\tBob\tb@x.com\n2026-01-02\tAlice\ta@x.com\n",
            Some("alice"),
        );
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].day, "2026-01-02");
        assert_eq!(activity[0].count, 2);

        let stats = parse_contributor_stats(
            "Alice\ta@x.com\t2026-01-05\nBob\tb@x.com\t2026-01-02\nAlice\ta@x.com\t2026-01-01\n",
        );
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].name, "Alice");
        assert_eq!(stats[0].count, 2);
        assert_eq!(stats[0].first_day, "2026-01-01");
        assert_eq!(stats[0].last_day, "2026-01-05");
        assert_eq!(stats[1].name, "Bob");
        assert_eq!(stats[1].count, 1);
    }

    #[test]
    fn parse_signing_info_empty_local_overrides_clear_global_values() {
        let cleared_with_space = parse_signing_info(
            "gpg.format ssh\ncommit.gpgsign true\nuser.signingkey key1\ngpg.format \nuser.signingkey \n",
        );
        assert!(cleared_with_space.active);
        assert_eq!(cleared_with_space.format, "openpgp");
        assert_eq!(cleared_with_space.key_id, None);

        let cleared_bare = parse_signing_info(
            "gpg.format ssh\ncommit.gpgsign true\nuser.signingkey key1\ngpg.format\nuser.signingkey\ncommit.gpgsign false\n",
        );
        assert!(!cleared_bare.active);
        assert_eq!(cleared_bare.format, "openpgp");
        assert_eq!(cleared_bare.key_id, None);
    }

    #[test]
    fn parse_checkpoints_preserves_full_ref_name_and_gc_uses_full_refs() {
        let raw = concat!(
            "refs/mygitui/checkpoints/old-100\t1111111\t1000\tcheckpoint: old\n",
            "refs/mygitui/checkpoints/mid-200\t2222222\t2000\tcheckpoint: mid\n",
            "refs/mygitui/checkpoints/new-300\t3333333\t3000\tcheckpoint: new\n",
        );
        let parsed = parse_checkpoints_output(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].id, "new-300");
        assert_eq!(parsed[0].ref_name, "refs/mygitui/checkpoints/new-300");
        assert_eq!(parsed[2].id, "old-100");
        assert_eq!(parsed[2].ref_name, "refs/mygitui/checkpoints/old-100");

        // Cutoff 2500 deletes `mid-200` and `old-100`, keeping `new-300`.
        let (stdin, deleted) = build_checkpoint_gc_stdin(&parsed, 2500);
        assert_eq!(deleted, 2);
        assert_eq!(
            stdin,
            "delete refs/mygitui/checkpoints/mid-200\ndelete refs/mygitui/checkpoints/old-100\n"
        );

        // Cutoff beyond all timestamps still keeps index 0 as the safety floor.
        let (stdin_all_old, deleted_all_old) = build_checkpoint_gc_stdin(&parsed, 9999);
        assert_eq!(deleted_all_old, 2);
        assert!(
            !stdin_all_old.contains("new-300"),
            "newest checkpoint must survive GC: {stdin_all_old}"
        );
    }

    #[test]
    fn resolve_ls_tree_head_output_distinguishes_unborn_head_from_errors() {
        let ok_out = ExecOutput {
            exit_code: 0,
            stdout: b"tracked.txt\0".to_vec(),
            stderr: Vec::new(),
        };
        let resolved = resolve_ls_tree_head_output(ok_out, || {
            panic!("HEAD probe must not run when ls-tree succeeds")
        })
        .expect("ok ls-tree");
        assert_eq!(resolved, "tracked.txt\0");

        // Unborn HEAD (`rev-parse --verify -q HEAD` exits 1) -> empty set.
        let unborn_ls = ExecOutput {
            exit_code: 128,
            stdout: Vec::new(),
            stderr: b"fatal: Not a valid object name HEAD\n".to_vec(),
        };
        let unborn = resolve_ls_tree_head_output(unborn_ls, || {
            Ok(ExecOutput {
                exit_code: 1,
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        })
        .expect("unborn HEAD yields empty tracked set");
        assert!(unborn.is_empty());

        // Existing HEAD (`rev-parse` exits 0) -> ls-tree failure MUST error
        // instead of treating tracked files as untracked.
        let err_ls = ExecOutput {
            exit_code: 128,
            stdout: Vec::new(),
            stderr: b"fatal: unable to read tree\n".to_vec(),
        };
        let err = resolve_ls_tree_head_output(err_ls, || {
            Ok(ExecOutput {
                exit_code: 0,
                stdout: b"0123456789abcdef0123456789abcdef01234567\n".to_vec(),
                stderr: Vec::new(),
            })
        })
        .expect_err("ls-tree failure with valid HEAD must return Err");
        assert!(err.contains("unable to read tree"), "got: {err}");

        // Broken repo (`rev-parse` exits 128) -> must also error.
        let broken_ls = ExecOutput {
            exit_code: 128,
            stdout: Vec::new(),
            stderr: b"fatal: not a git repository\n".to_vec(),
        };
        let broken = resolve_ls_tree_head_output(broken_ls, || {
            Ok(ExecOutput {
                exit_code: 128,
                stdout: Vec::new(),
                stderr: b"fatal: not a git repository\n".to_vec(),
            })
        })
        .expect_err("broken repo probe must return Err");
        assert!(broken.contains("not a git repository"), "got: {broken}");
    }

    #[test]
    fn atomic_file_stream_preserves_existing_destination_on_failure_and_replaces_on_success() {
        let dir =
            std::env::temp_dir().join(format!("mygitui-remote-stream-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("export.bundle");
        std::fs::write(&dest, b"pre-existing-precious-data").unwrap();

        let temp_files_in = |d: &std::path::Path| -> usize {
            std::fs::read_dir(d)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(".mygitui-tmp-"))
                .count()
        };

        // 1) Non-zero exit after writing partial chunks must preserve `dest`
        //    and leave zero temp files behind.
        {
            let mut stream =
                AtomicFileStream::new("git archive", &dest, "write archive", None).unwrap();
            stream.push_chunk(b"partial archive bytes").unwrap();
            let err = stream
                .finish(128, b"fatal: archive aborted".to_vec())
                .expect_err("non-zero exit must fail");
            assert!(err.contains("archive aborted"), "got: {err}");
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"pre-existing-precious-data");
        assert_eq!(temp_files_in(&dir), 0);

        // 2) Transport drop mid-stream (stream dropped before finish) must
        //    preserve `dest` and clean up the sibling temp file.
        {
            let mut stream =
                AtomicFileStream::new("git archive", &dest, "write archive", None).unwrap();
            stream.push_chunk(b"partial").unwrap();
            assert_eq!(temp_files_in(&dir), 1);
            // Drop without calling `finish` (simulates SSH drop / error).
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"pre-existing-precious-data");
        assert_eq!(temp_files_in(&dir), 0);

        // 3) Invalid magic bytes must fail without touching `dest`.
        const BUNDLE_MAGICS: &[&[u8]] = &[b"# v2 git bundle", b"# v3 git bundle"];
        {
            let mut stream = AtomicFileStream::new(
                "git bundle",
                &dest,
                "write bundle",
                Some((BUNDLE_MAGICS, "bad bundle header")),
            )
            .unwrap();
            let err = stream
                .push_chunk(b"not a git bundle header at all")
                .expect_err("bad magic must fail");
            assert_eq!(err, "bad bundle header");
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"pre-existing-precious-data");
        assert_eq!(temp_files_in(&dir), 0);

        // 4) Successful multi-chunk stream atomically replaces `dest`.
        {
            let mut stream = AtomicFileStream::new(
                "git bundle",
                &dest,
                "write bundle",
                Some((BUNDLE_MAGICS, "bad bundle header")),
            )
            .unwrap();
            stream.push_chunk(b"# v2 git ").unwrap();
            stream.push_chunk(b"bundle\n").unwrap();
            stream.push_chunk(b"PACK-PAYLOAD").unwrap();
            stream.finish(0, Vec::new()).expect("valid stream succeeds");
        }
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"# v2 git bundle\nPACK-PAYLOAD"
        );
        assert_eq!(temp_files_in(&dir), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_interactive_net_command_disables_prompts() {
        let cmd = non_interactive_net_command(
            "/G:/Code/My Repo",
            "push --progress 'origin' 'main'",
            true,
        );
        assert!(cmd.starts_with("GIT_TERMINAL_PROMPT=0 GCM_INTERACTIVE=never git "));
        assert!(cmd.contains("-C 'G:/Code/My Repo'"));
        assert!(cmd.contains("-c credential.interactive=false push --progress 'origin' 'main'"));

        let native = non_interactive_net_command(
            "/G:/Code/My Repo",
            "push --progress 'origin' 'main'",
            false,
        );
        assert!(native.starts_with("git --no-optional-locks -C \"G:/Code/My Repo\" "));
        assert!(!native.contains("GIT_TERMINAL_PROMPT=0"));
        assert!(native.contains("-c credential.interactive=false push --progress 'origin' 'main'"));
    }

    #[test]
    fn annotate_remote_net_error_explains_wincredman_over_ssh() {
        let raw = "push failed (exit 128): fatal: Unable to persist credentials with the 'wincredman' credential store.".to_string();
        let annotated = annotate_remote_net_error(raw.clone(), &raw);
        assert!(annotated.starts_with(&raw));
        assert!(annotated.contains("non-interactive SSH"));
        assert!(annotated.contains("Switch the remote URL to SSH"));
        assert!(annotated.contains("DPAPI also fails under public-key S4U logons"));

        // Long stderr where `ExecOutput::checked` truncated the leading wincredman line.
        let full_stderr = format!(
            "fatal: Unable to persist credentials with the 'wincredman' credential store.\n{}",
            "x".repeat(500)
        );
        let truncated = format!("push failed (exit 128): …{}", "x".repeat(400));
        let from_full = annotate_remote_net_error(truncated.clone(), &full_stderr);
        assert!(from_full.contains("non-interactive SSH"), "{from_full}");

        let other = "push failed (exit 1): non-fast-forward".to_string();
        assert_eq!(annotate_remote_net_error(other.clone(), &other), other);
    }

    #[test]
    fn annotate_remote_net_error_explains_untrusted_and_changed_host_keys() {
        // Unknown host key (the first-connection case): the annotation
        // names the known_hosts fix and keeps the classification anchor
        // even when the leading ssh line was truncated away.
        let unknown_full = format!(
            "Host key verification failed.\nfatal: Could not read from remote repository.\n{}",
            "x".repeat(500)
        );
        let truncated = format!("fetch failed (exit 128): …{}", "x".repeat(400));
        let annotated = annotate_remote_net_error(truncated, &unknown_full);
        assert!(
            annotated.contains("host key verification failed"),
            "{annotated}"
        );
        assert!(annotated.contains("known_hosts"), "{annotated}");
        assert!(annotated.contains("not trusted"), "{annotated}");

        // Changed host key: warn and refuse to suggest auto-trust.
        let changed =
            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed."
                .to_string();
        let annotated = annotate_remote_net_error(changed.clone(), &changed);
        assert!(
            annotated.contains("remote host identification has changed"),
            "{annotated}"
        );
        assert!(annotated.contains("not auto-trusted"), "{annotated}");
    }
}
