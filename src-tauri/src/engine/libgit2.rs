//! `Libgit2Engine`: the primary `GitEngine` implementation, backed by git2-rs.
//!
//! All operations are synchronous (git2 is not async); IPC commands wrap them
//! in `tauri::async_runtime::spawn_blocking`. `CliEngine` (system git) exists
//! as a fallback for capabilities libgit2 cannot reach — everything in this
//! module is what the M1 read path needs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use git2::{
    BlameOptions, Branch, Commit, Delta, Diff, DiffFindOptions, DiffOptions, FileMode, ObjectType,
    Oid, Patch, Reference, Repository, Signature, StatusOptions,
};
use imara_diff::{Algorithm, Diff as WordDiff, InternedInput, TokenSource};
use parking_lot::Mutex;

use super::git_engine::{
    CheckoutProgress, EngineError, EngineResult, FetchProgress, GitEngine, PushProgress,
};
use super::paths::{refuse_outside_symlink, validate_workdir_path};
use super::types::{
    BlameLine, BlameQuery, BlobInfo, BranchInfo, ChangeKind, CommitInfo, CommitOptions, DiffHunk,
    DiffLine, DiffRenderOptions, DiffSide, FetchOptions, FileCounts, FileDiff, GitSignature,
    HookInfo, LogFilter, MergeMode, NetStats, PullOptions, PushOptions, RemoteBranchInfo,
    RemoteInfo, RepoStatus, SigningInfo, StageRequest, StageTarget, StatusEntry, SubmoduleChange,
    TagInfo, GITLINK_MODE, LINK_MODE,
};
use crate::filekind::{self, FileKind};
// Shared IPC read cap (`repo_read_file`): blame materializes the same file.
use crate::ipc::diff::READ_FILE_MAX_BYTES;

/// Lines longer than this (bytes) skip the imara-diff word pass; the whole
/// line is already visually marked as changed.
const WORD_DIFF_MAX_BYTES: usize = 1000;

/// Safety cap on how many commits `log` will scan past while looking for the
/// `after` pagination cursor before giving up.
const LOG_CURSOR_SCAN_LIMIT: usize = 100_000;

/// `log_with_cancel` checkpoint cadence: the cancel closure is consulted at
/// entry, then every this many examined commits in the filter/pickaxe scan
/// (and every 1024 walked commits while building the topological order), so
/// a superseded page aborts promptly without a closure call per commit.
const LOG_CANCEL_EVERY_COMMITS: usize = 64;
const LOG_CANCEL_EVERY_WALKED: usize = 1024;
/// Inside one commit's pickaxe patch scan, checkpoints every this many
/// deltas (a single huge commit must not outrun a cancel either).
const LOG_CANCEL_EVERY_DELTAS: usize = 32;

/// True when a `log_with_cancel` token (if any) reports cancellation.
fn log_cancelled(cancel: Option<&dyn Fn() -> bool>) -> bool {
    cancel.is_some_and(|is_cancelled| is_cancelled())
}

/// Largest topological order kept for cursor paging. Streaming walks the DAG
/// once per head set instead of rebuilding it on every 500-commit page; the
/// cap only bounds the cache footprint on enormous histories (20 bytes/commit:
/// ~40 MB at the limit).
const LOG_ORDER_CACHE_MAX_COMMITS: usize = 2_000_000;

/// Clear rejection for a file above the shared repo_read_file IPC cap
/// (`crate::ipc::diff::READ_FILE_MAX_BYTES`): blame materializes the
/// whole final file, and a multi-GB blob must fail instead of freezing
/// the UI. The FE blame view toasts command errors, so this surfaces
/// like any other blame failure.
fn blame_too_large(path: &str, bytes: u64) -> EngineError {
    EngineError::Invalid(format!(
        "`{path}` is {} MB — larger than the {} MB blame limit",
        bytes / (1024 * 1024),
        crate::ipc::diff::READ_FILE_MAX_BYTES / (1024 * 1024)
    ))
}

/// Stream `[offset, offset + length)` of blob `id` (`total` bytes) out
/// of `git cat-file`: drain `offset` bytes, take `length`, kill the
/// child so a small slice of a huge blob never inflates the rest.
/// `expected` is derived from `total`, so a short read means the child
/// failed rather than the blob simply ending.
fn blob_slice_via_cat_file(
    repo: &Repository,
    id: git2::Oid,
    total: u64,
    offset: u64,
    length: usize,
) -> EngineResult<Vec<u8>> {
    use std::io::Read;
    if offset >= total || length == 0 {
        return Ok(Vec::new());
    }
    let mut child = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(repo.path())
        .args(["cat-file", "blob", &id.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| EngineError::Invalid(format!("spawning `git cat-file`: {e}")))?;
    let mut pipe = child.stdout.take().expect("stdout piped above");
    let read_fail =
        |e: std::io::Error| EngineError::Invalid(format!("reading `git cat-file` output: {e}"));
    let mut remaining_skip = offset;
    let mut scratch = [0u8; 8192];
    while remaining_skip > 0 {
        let want = remaining_skip.min(scratch.len() as u64) as usize;
        match pipe.read(&mut scratch[..want]) {
            Ok(0) => break,
            Ok(n) => remaining_skip -= n as u64,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(read_fail(e));
            }
        }
    }
    let mut out = Vec::new();
    let take_result = pipe.by_ref().take(length as u64).read_to_end(&mut out);
    let _ = child.kill();
    let _ = child.wait();
    take_result.map_err(read_fail)?;
    let expected = (total.saturating_sub(offset)).min(length as u64) as usize;
    if out.len() < expected {
        return Err(EngineError::Invalid(format!(
            "`git cat-file blob {id}` yielded {} of {expected} bytes",
            out.len()
        )));
    }
    Ok(out)
}

/// Same rejection for `blob` (image diffs): both diff sides materialize
/// whole blobs, so the shared repo_read_file IPC cap applies identically.
fn blob_too_large(path: &str, bytes: u64) -> EngineError {
    EngineError::Invalid(format!(
        "`{path}` is {} MB — larger than the {} MB read limit",
        bytes / (1024 * 1024),
        crate::ipc::diff::READ_FILE_MAX_BYTES / (1024 * 1024)
    ))
}

/// Per-line blame attribution (owned, so the ignore-revs pass can splice).
#[derive(Debug, Clone)]
struct BlameOrigin {
    sha: String,
    signature: GitSignature,
    final_sha: String,
    final_signature: GitSignature,
    ignored: bool,
}

/// One blame hunk flattened into the model fields (the git2 hunk borrows the
/// blame, so slices own the data and let the ignore-revs pass splice runs).
struct BlameSlice {
    /// First line of the hunk in the final file (1-based).
    final_start: u32,
    lines: usize,
    /// Commit that introduced the content (what `.git-blame-ignore-revs`
    /// lists and what the FE colors by).
    sha: String,
    signature: GitSignature,
    final_sha: String,
    final_signature: GitSignature,
}

/// Blame `path` as it existed at `newest` — the parent-side history run the
/// ignore-revs re-attribution pass splices from.
fn blame_at_newest<'r>(
    repo: &'r Repository,
    path: &str,
    newest: Oid,
) -> Result<git2::Blame<'r>, git2::Error> {
    let mut opts = BlameOptions::new();
    opts.newest_commit(newest);
    repo.blame_file(Path::new(path), Some(&mut opts))
}

/// Copy a blame hunk into an owned slice.
fn blame_slice(hunk: git2::BlameHunk<'_>) -> BlameSlice {
    BlameSlice {
        final_start: hunk.final_start_line() as u32,
        lines: hunk.lines_in_hunk(),
        sha: hunk.orig_commit_id().to_string(),
        signature: sig_opt_to_model(hunk.orig_signature()),
        final_sha: hunk.final_commit_id().to_string(),
        final_signature: sig_opt_to_model(hunk.final_signature()),
    }
}

/// Full-length commit shas from `.git-blame-ignore-revs` at the workdir
/// root (git's ignore format: one sha per line, `#` comments and blanks
/// allowed). Shorter/abbreviated shas and garbage lines are skipped the way
/// the parser treats them, and a missing file yields an empty set — the
/// flag then costs one fs read per blame.
fn blame_ignore_set(repo: &Repository) -> std::collections::HashSet<String> {
    let Some(workdir) = repo.workdir() else {
        return std::collections::HashSet::new();
    };
    let Ok(text) = std::fs::read_to_string(workdir.join(".git-blame-ignore-revs")) else {
        return std::collections::HashSet::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| line.len() == 40 && line.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|line| line.to_ascii_lowercase())
        .collect()
}

/// Consumer id for callers that do not name a stream slot (`log()` /
/// `log_with_cancel()`); also the normalization target for an empty id.
const DEFAULT_LOG_CONSUMER: &str = "default";

/// Per-consumer resume cursors kept on one cached order (task 2.6). The
/// cap bounds dead stream slots on long-lived engines; the least recently
/// paged consumer is evicted first (its next page falls back to the
/// position scan in `resume_index`, still correct). Entries die with
/// their cached order, so an LRU order eviction clears its cursors too.
const LOG_CURSOR_MAX_CONSUMERS: usize = 8;

/// Normalize a caller-supplied consumer id: empty names `"default"`.
fn normalize_log_consumer(consumer: &str) -> &str {
    if consumer.is_empty() {
        DEFAULT_LOG_CONSUMER
    } else {
        consumer
    }
}

/// Bounded LRU map from consumer id to its last returned `(oid, index)`
/// on one cached order. Insertion order is recency order (oldest first);
/// `put` refreshes an existing key to most-recent. A plain `Vec` — the
/// bound is 8, so linear scans beat a hash map's setup here.
#[derive(Debug, Default)]
struct ConsumerCursors {
    entries: Vec<(String, (Oid, usize))>,
}

impl ConsumerCursors {
    fn get(&self, consumer: &str) -> Option<(Oid, usize)> {
        let consumer = normalize_log_consumer(consumer);
        self.entries
            .iter()
            .find(|(id, _)| id == consumer)
            .map(|(_, cursor)| *cursor)
    }

    fn put(&mut self, consumer: &str, cursor: (Oid, usize)) {
        let consumer = normalize_log_consumer(consumer);
        if let Some(pos) = self.entries.iter().position(|(id, _)| id == consumer) {
            self.entries.remove(pos);
        }
        self.entries.push((consumer.to_owned(), cursor));
        while self.entries.len() > LOG_CURSOR_MAX_CONSUMERS {
            self.entries.remove(0); // least recently paged
        }
    }
}

/// A topological order for one exact walk shape. The order is derived
/// only from the reachable commits, so it stays valid until a head moves
/// (commits are immutable). `cursors` lets each consumer's next page
/// resume in O(1) instead of re-scanning from the newest commit.
///
/// The identity is `(heads, excludes, first_parent)`, NOT heads alone
/// (task 1.13): `exclude_refs` hides a whole reachable subtree and
/// `first_parent` prunes every non-first parent edge, so both change the
/// reachable SET the order is built over. Keying on heads alone would
/// serve a plain walk's order to an excluding/first-parent page (and vice
/// versa). Per-commit predicates (`merge_mode`, `committer`, …) stay out
/// of the key on purpose: they filter the cached order, they do not
/// reshape it. `excludes` is stored sorted + deduped so equivalent
/// exclusion sets share one entry regardless of FE ordering.
struct CachedLogOrder {
    repo_path: PathBuf,
    /// Heads in emission order (part of the identity of this order).
    heads: Vec<Oid>,
    /// Sorted/deduped hidden roots (`^ref` exclusions).
    excludes: Vec<Oid>,
    /// Whether the order follows only first-parent edges.
    first_parent: bool,
    order: Arc<Vec<Oid>>,
    /// Per-consumer resume cursors (task 2.6), keyed by the stream
    /// consumer id the IPC layer threaded through `log_for_consumer`.
    cursors: ConsumerCursors,
}

struct LogOrderCache {
    /// Bounded LRU (most recently used last): the main log alternates with
    /// filtered/popout views that each carry their own head set — a single
    /// slot thrashed the walk on every such switch.
    entries: Vec<CachedLogOrder>,
}

/// Orders kept across concurrent log views. Beyond this, streams re-walk
/// the DAG per page (still correct, just slower). Scope note (task 2.7):
/// the cache lives on the per-repo engine instance (`RepoHandle` builds
/// one `Libgit2Engine` per open repo), so the bound is per repo in
/// practice, not global across tabs; each retained order is additionally
/// capped at [`LOG_ORDER_CACHE_MAX_COMMITS`] commits (~40 MB at the cap),
/// which is what keeps 4 entries a conscious bound rather than a memory
/// risk on huge histories.
const LOG_ORDER_MAX_ENTRIES: usize = 4;

/// Snapshot of a cache hit: the order clone (cheap, `Arc`) plus the cursor to
/// resume from when the caller asked for the next page.
struct LogOrderHit {
    order: Arc<Vec<Oid>>,
    last_cursor: Option<(Oid, usize)>,
}

impl LogOrderCache {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

pub struct Libgit2Engine {
    log_order: Mutex<LogOrderCache>,
}

impl Libgit2Engine {
    pub const fn new() -> Self {
        Self {
            log_order: Mutex::new(LogOrderCache::new()),
        }
    }

    /// Cached order for `repo_path` + walk shape (`heads`, `excludes`,
    /// `first_parent`), when still valid. A hit bumps the entry to the
    /// most-recently-used slot and resolves the resume cursor for
    /// `consumer` (task 2.6): that consumer's own last page on this
    /// order, so interleaved streams resume O(1) independently. A
    /// consumer with no recorded cursor (new, or evicted past
    /// [`LOG_CURSOR_MAX_CONSUMERS`]) gets `None` and its page falls back
    /// to the `resume_index` position scan.
    fn cached_log_order(
        &self,
        repo_path: &Path,
        heads: &[Oid],
        excludes: &[Oid],
        first_parent: bool,
        consumer: &str,
    ) -> Option<LogOrderHit> {
        let mut cache = self.log_order.lock();
        let index = cache.entries.iter().position(|e| {
            e.repo_path == repo_path
                && e.heads == heads
                && e.excludes == excludes
                && e.first_parent == first_parent
        })?;
        let entry = cache.entries.remove(index);
        let hit = LogOrderHit {
            order: entry.order.clone(),
            last_cursor: entry.cursors.get(consumer),
        };
        cache.entries.push(entry);
        Some(hit)
    }

    /// Remember an order for subsequent pages of the same walk.
    fn store_log_order(
        &self,
        repo_path: &Path,
        heads: &[Oid],
        excludes: &[Oid],
        first_parent: bool,
        order: Arc<Vec<Oid>>,
    ) {
        if order.len() > LOG_ORDER_CACHE_MAX_COMMITS {
            return;
        }
        let mut cache = self.log_order.lock();
        cache.entries.retain(|e| {
            e.repo_path != repo_path
                || e.heads != heads
                || e.excludes != excludes
                || e.first_parent != first_parent
        });
        if cache.entries.len() >= LOG_ORDER_MAX_ENTRIES {
            cache.entries.remove(0); // least recently used
        }
        cache.entries.push(CachedLogOrder {
            repo_path: repo_path.to_path_buf(),
            heads: heads.to_vec(),
            excludes: excludes.to_vec(),
            first_parent,
            order,
            cursors: ConsumerCursors::default(),
        });
    }

    /// Record `consumer`'s last returned cursor on the still-current
    /// order (a concurrent walk may have replaced it; then this is
    /// simply skipped). Other consumers' cursors on the same order are
    /// untouched (task 2.6).
    fn remember_log_cursor(&self, order: &Arc<Vec<Oid>>, consumer: &str, oid: Oid, index: usize) {
        let mut cache = self.log_order.lock();
        if let Some(entry) = cache
            .entries
            .iter_mut()
            .find(|e| Arc::ptr_eq(&e.order, order))
        {
            entry.cursors.put(consumer, (oid, index));
        }
    }
}

impl Default for Libgit2Engine {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// status helpers
// ---------------------------------------------------------------------------

fn kind_from_status(delta_status: git2::Delta) -> ChangeKind {
    match delta_status {
        Delta::Added => ChangeKind::Added,
        Delta::Deleted => ChangeKind::Deleted,
        Delta::Modified => ChangeKind::Modified,
        Delta::Renamed => ChangeKind::Renamed,
        Delta::Copied => ChangeKind::Copied,
        Delta::Untracked => ChangeKind::Untracked,
        Delta::Conflicted => ChangeKind::Conflicted,
        Delta::Ignored => ChangeKind::Ignored,
        Delta::Typechange => ChangeKind::Typechanged,
        _ => ChangeKind::Modified,
    }
}

fn delta_path(delta: &git2::DiffDelta<'_>) -> Option<String> {
    delta
        .new_file()
        .path()
        .or_else(|| delta.old_file().path())
        .map(|p| p.to_string_lossy().into_owned())
}

fn delta_old_path(delta: &git2::DiffDelta<'_>) -> Option<String> {
    match delta.status() {
        Delta::Renamed | Delta::Copied | Delta::Deleted => delta
            .old_file()
            .path()
            .map(|p| p.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// Branch name of HEAD, also handling unborn HEAD (symbolic ref only).
/// `head` is the caller's single `repo.head()` resolution — status feeds
/// the same reference to the branch name, the HEAD oid and ahead/behind.
fn head_branch_name(repo: &Repository, head: Option<&Reference<'_>>) -> Option<String> {
    if let Some(head) = head {
        return head.shorthand().ok().map(str::to_owned);
    }
    let sym = repo
        .find_reference("HEAD")
        .ok()
        .and_then(|r| r.symbolic_target().ok().flatten().map(str::to_owned))?;
    sym.rsplit('/').next().map(str::to_owned)
}

/// Memoized `graph_ahead_behind`: the counts are a pure function of the two
/// commit oids (commits are immutable), so entries never go stale. Status
/// recomputes HEAD's numbers on every watcher batch and the branch panel
/// walks one pair per branch — a stale fork on a big repo costs a full DAG
/// walk each refresh without this. Keyed by oid pair only (oids identify
/// commits across repos); cleared wholesale when full, entries are tiny.
/// Memoized ahead/behind counts, keyed by commit-oid pair.
type AheadBehindCache = HashMap<(Oid, Oid), (u32, u32)>;

pub(crate) fn graph_ahead_behind_cached(
    repo: &Repository,
    local: Oid,
    remote: Oid,
) -> EngineResult<(u32, u32)> {
    static CACHE: Mutex<Option<AheadBehindCache>> = Mutex::new(None);
    const CACHE_MAX_ENTRIES: usize = 8192;

    let hit = {
        let cache = CACHE.lock();
        cache
            .as_ref()
            .and_then(|m| m.get(&(local, remote)).copied())
    };
    if let Some(counts) = hit {
        return Ok(counts);
    }
    let counts = repo.graph_ahead_behind(local, remote)?;
    let counts = (counts.0 as u32, counts.1 as u32);
    let mut cache = CACHE.lock();
    let map = cache.get_or_insert_with(HashMap::new);
    if map.len() >= CACHE_MAX_ENTRIES {
        map.clear();
    }
    map.insert((local, remote), counts);
    Ok(counts)
}

/// ahead/behind of HEAD's branch vs its configured upstream (0/0 when none).
fn ahead_behind(repo: &Repository, head: Option<&Reference<'_>>) -> (u32, u32) {
    let head = match head {
        Some(h) => h,
        None => return (0, 0),
    };
    let local = match head.target() {
        Some(oid) => oid,
        None => return (0, 0),
    };
    let upstream = match Branch::wrap(head.clone()).upstream() {
        Ok(up) => up,
        Err(_) => return (0, 0),
    };
    let remote_oid = match upstream.get().target() {
        Some(oid) => oid,
        None => return (0, 0),
    };
    graph_ahead_behind_cached(repo, local, remote_oid).unwrap_or((0, 0))
}

/// The shared in-progress machine (`engine/in_progress.rs`) flattened to
/// the `RepoStatus` booleans.
fn in_progress_flags(probe: &super::in_progress::Probe) -> (bool, bool, bool) {
    let active = probe.in_progress();
    (
        active == Some(super::in_progress::InProgress::Merging),
        active == Some(super::in_progress::InProgress::Rebasing),
        matches!(
            active,
            Some(
                super::in_progress::InProgress::CherryPicking
                    | super::in_progress::InProgress::Reverting
            )
        ),
    )
}

// ---------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------

fn sig_to_model(sig: Signature<'_>) -> GitSignature {
    GitSignature {
        name: sig.name().unwrap_or_default().to_owned(),
        email: sig.email().unwrap_or_default().to_owned(),
        time: sig.when().seconds(),
        offset_minutes: sig.when().offset_minutes(),
    }
}

fn sig_opt_to_model(sig: Option<Signature<'_>>) -> GitSignature {
    sig.map(sig_to_model).unwrap_or(GitSignature {
        name: String::new(),
        email: String::new(),
        time: 0,
        offset_minutes: 0,
    })
}

/// `refs/heads/main` -> `main`, `refs/remotes/origin/main` -> `origin/main`,
/// `refs/tags/v1.0.0` -> `v1.0.0`; `None` for anything else.
fn short_ref_name(full: &str) -> Option<&str> {
    ["refs/heads/", "refs/remotes/", "refs/tags/"]
        .iter()
        .find_map(|prefix| full.strip_prefix(prefix))
}

/// Component-wise prefix match: `src` matches `src` and `src/main.py`
/// but not `srcx/file.py`.
fn path_matches(path: &str, filter: &str) -> bool {
    let filter = filter.trim_end_matches(['/', '\\']);
    if filter.is_empty() {
        return true;
    }
    path == filter
        || path
            .strip_prefix(filter)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn paths_allow(path: Option<&str>, old_path: Option<&str>, paths: Option<&[String]>) -> bool {
    let Some(filters) = paths else {
        return true;
    };
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| {
        path.map(|p| path_matches(p, f)).unwrap_or(false)
            || old_path.map(|p| path_matches(p, f)).unwrap_or(false)
    })
}

/// Resolve a commit-ish string to a commit (propagates errors as `Invalid`).
fn resolve_commit<'r>(repo: &'r Repository, spec: &str) -> EngineResult<Commit<'r>> {
    let obj = repo
        .revparse_single(spec)
        .map_err(|e| EngineError::Invalid(format!("cannot resolve `{spec}`: {e}")))?;
    obj.peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("`{spec}` is not a commit: {e}")))
}

/// Well-known oid of git's empty tree (the tree with no entries). Commit
/// detail diffs a root commit against it; it is a *tree* object, not a
/// commit, and may not exist in a given repo's object database yet.
const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// `(blob id, raw mode)` of `path` on a stored side (index or tree);
/// the side→entry resolution `blob_info` and `blob_range` share.
fn side_entry_id(repo: &Repository, side: &DiffSide, path: &str) -> EngineResult<(git2::Oid, u32)> {
    match side {
        DiffSide::Worktree => Err(EngineError::Invalid(
            "worktree side has no stored entry".into(),
        )),
        DiffSide::Index => {
            let index = repo.index()?;
            let entry = index
                .get_path(Path::new(path), 0)
                .ok_or_else(|| EngineError::Invalid(format!("`{path}` not found in the index")))?;
            Ok((entry.id, entry.mode))
        }
        DiffSide::Head | DiffSide::Commit(_) => {
            let tree = side_tree(repo, side)?.ok_or_else(|| {
                EngineError::Invalid(format!("`{path}` not found: side has no tree"))
            })?;
            let entry = tree.get_path(Path::new(path)).map_err(|e| {
                EngineError::Invalid(format!("`{path}` not found in `{side:?}`: {e}"))
            })?;
            Ok((entry.id(), entry.filemode() as u32))
        }
    }
}

/// Resolve a diff side to a tree. `None` means "empty tree" (unborn HEAD).
fn side_tree<'r>(repo: &'r Repository, side: &DiffSide) -> EngineResult<Option<git2::Tree<'r>>> {
    match side {
        DiffSide::Worktree | DiffSide::Index => Ok(None),
        DiffSide::Head => match repo.head() {
            Ok(head) => Ok(Some(head.peel_to_tree()?)),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        },
        DiffSide::Commit(spec) if spec.eq_ignore_ascii_case(EMPTY_TREE_OID) => {
            // The empty-tree oid does not peel to a commit (so
            // `resolve_commit` would reject it) and the object may be
            // absent from this repo's odb. Materialize it instead:
            // `treebuilder(None)` with no entries writes the well-known
            // empty tree (a no-op write when it already exists), then
            // load it back — the same pattern as `checkpoints::head_tree`.
            let oid = repo.treebuilder(None)?.write()?;
            Ok(Some(repo.find_tree(oid)?))
        }
        DiffSide::Commit(spec) => {
            let commit = resolve_commit(repo, spec)?;
            let tree = commit
                .tree()
                .map_err(|e| EngineError::Invalid(format!("`{spec}` has no tree: {e}")))?;
            Ok(Some(tree))
        }
    }
}

fn tree_of<'r>(commit: &Commit<'r>) -> EngineResult<git2::Tree<'r>> {
    Ok(commit.tree()?)
}

/// One cached snapshot of every ref: per-ref tip commit oids plus the sha ->
/// decorations map. `log` needs both on every page; the expensive part —
/// peeling each ref to its commit (an ODB read per ref, annotated tags a
/// peel chain) — runs once per ref-set change instead of once per page. On
/// a hit, a page pays only the reference iteration + target reads and a
/// vector compare. Served behind an `Arc` so hits share the peeled tips and
/// decorations without deep-cloning them.
struct RefsCacheEntry {
    repo_path: PathBuf,
    /// Raw snapshot: (full ref name, ref target oid — tag objects included)
    /// plus the HEAD label. The whole entry is keyed on this.
    raw: Vec<(String, Oid)>,
    head_label: Option<String>,
    /// Peeled tips: (full ref name, commit oid).
    tips: Vec<(String, Oid)>,
    decos: HashMap<Oid, Vec<String>>,
}

static REFS_CACHE: Mutex<Vec<Arc<RefsCacheEntry>>> = Mutex::new(Vec::new());
/// Repos whose snapshot is retained; bounded so multi-repo tabs cannot grow
/// it without limit. Streams on more repos than this simply re-peel.
const REFS_CACHE_MAX_REPOS: usize = 8;

fn refs_cached(repo: &Repository) -> EngineResult<Arc<RefsCacheEntry>> {
    // Raw pass: no ODB reads. Every ref contributes its fully-resolved
    // direct target — symbolic chains (e.g. `origin/HEAD` ->
    // `origin/main`) resolve through `reference.resolve()`, so a moved
    // target invalidates the snapshot and chained symbolic refs stay in
    // the tips (matching what a peel of the reference produced). HEAD is
    // captured separately with its decoration label.
    let mut raw: Vec<(String, Oid)> = Vec::new();
    for reference in repo.references()?.flatten() {
        let Ok(name) = reference.name() else {
            continue;
        };
        let name = name.to_owned();
        if let Some(oid) = reference.resolve().ok().and_then(|r| r.target()) {
            raw.push((name, oid));
        }
    }
    let head = repo.head().ok();
    let head_oid = head.as_ref().and_then(|h| h.target());
    let head_label = head.as_ref().map(|h| {
        if repo.head_detached().unwrap_or(false) {
            "HEAD".to_string()
        } else {
            format!("HEAD -> {}", h.shorthand().unwrap_or("HEAD"))
        }
    });

    let repo_path = repo.path().to_path_buf();
    {
        let cache = REFS_CACHE.lock();
        if let Some(entry) = cache.iter().find(|e| e.repo_path == repo_path) {
            if entry.raw == raw && entry.head_label == head_label {
                return Ok(entry.clone());
            }
        }
    }

    // Miss: peel once and build. `decos` is the previous behavior verbatim;
    // `tips` feeds the log head set (and `refs`).
    let mut tips: Vec<(String, Oid)> = Vec::with_capacity(raw.len());
    let mut map: HashMap<Oid, Vec<String>> = HashMap::new();
    for (name, target) in &raw {
        let Ok(commit) = repo
            .find_object(*target, None)
            .and_then(|o| o.peel_to_commit())
        else {
            continue;
        };
        let short = match short_ref_name(name) {
            Some(s) => s,
            None => continue,
        };
        tips.push((name.clone(), commit.id()));
        map.entry(commit.id()).or_default().push(short.to_owned());
    }
    if let (Some(oid), Some(label)) = (head_oid, &head_label) {
        map.entry(oid).or_default().push(label.clone());
    }
    // Deterministic order: HEAD decoration first, then alphabetical.
    for names in map.values_mut() {
        names.sort_by(|a, b| {
            let ah = a.starts_with("HEAD");
            let bh = b.starts_with("HEAD");
            bh.cmp(&ah).then_with(|| a.cmp(b))
        });
    }

    let entry = Arc::new(RefsCacheEntry {
        repo_path,
        raw,
        head_label,
        tips,
        decos: map,
    });
    let mut cache = REFS_CACHE.lock();
    cache.retain(|e| e.repo_path != entry.repo_path);
    if cache.len() >= REFS_CACHE_MAX_REPOS {
        cache.remove(0);
    }
    cache.push(entry.clone());
    Ok(entry)
}

fn commit_info(commit: &Commit<'_>, decos: &HashMap<Oid, Vec<String>>) -> CommitInfo {
    let summary = match commit.summary() {
        Ok(Some(s)) => s.to_owned(),
        // libgit2's summary is None when the message has no clean first
        // line (leading newlines); fall back to the raw message's first
        // line like the remote parser does.
        _ => commit
            .message()
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned(),
    };
    CommitInfo {
        sha: commit.id().to_string(),
        parents: commit.parent_ids().map(|p| p.to_string()).collect(),
        author: sig_to_model(commit.author()),
        committer: sig_to_model(commit.committer()),
        summary,
        refs: decos.get(&commit.id()).cloned().unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// word-level highlights (imara-diff)
// ---------------------------------------------------------------------------

/// Reusable word-diff scratch buffers, hoisted across the hunk loop in
/// [`file_from_delta`]: a token-byte arena, the token ranges, and the
/// changed-range outputs clear per line pair instead of reallocating.
/// Tokens are copied into the arena, so nothing borrows the diff lines
/// being highlighted.
#[derive(Default)]
struct WordScratch {
    /// Token bytes for the current line pair (old side first, then new).
    arena: String,
    /// Byte ranges of each side's tokens within the arena.
    old_ranges: Vec<(u32, u32)>,
    new_ranges: Vec<(u32, u32)>,
    /// Changed-token ranges for the output highlights.
    old_out: Vec<(u32, u32)>,
    new_out: Vec<(u32, u32)>,
}

/// Byte ranges (start, end) for word-level highlighting.
type ByteRanges = Vec<(u32, u32)>;

/// Byte ranges of the changed words on each side of a modified line pair,
/// computed through `scratch` (cleared per call) and returned as owned
/// ranges for the `DiffLine` slots.
fn word_highlights_scratch(
    scratch: &mut WordScratch,
    old: &str,
    new: &str,
) -> (ByteRanges, ByteRanges) {
    if old.len() > WORD_DIFF_MAX_BYTES || new.len() > WORD_DIFF_MAX_BYTES {
        return (Vec::new(), Vec::new());
    }
    let WordScratch {
        arena,
        old_ranges,
        new_ranges,
        old_out,
        new_out,
    } = scratch;
    // One copy of both lines into the reused arena; token ranges point
    // into it.
    arena.clear();
    arena.push_str(old);
    let old_len = arena.len();
    arena.push_str(new);
    scan_word_tokens(&arena[..old_len], old_ranges);
    scan_word_tokens(&arena[old_len..], new_ranges);
    if old_ranges.is_empty() && new_ranges.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if old_ranges.is_empty() || new_ranges.is_empty() {
        // One side has no words at all: highlight the whole other line
        // (the empty side's range comes out empty, as before).
        full_line_range_into(old, old_out);
        full_line_range_into(new, new_out);
        return (std::mem::take(old_out), std::mem::take(new_out));
    }

    // Tokens stream straight out of the arena: no per-pair token vectors.
    let input = InternedInput::new(
        ArenaTokens {
            arena: &arena[..old_len],
            ranges: &old_ranges[..],
        },
        ArenaTokens {
            arena: &arena[old_len..],
            ranges: &new_ranges[..],
        },
    );
    let mut diff = WordDiff::compute(Algorithm::Myers, &input);
    diff.postprocess_no_heuristic(&input);

    old_out.clear();
    new_out.clear();
    for hunk in diff.hunks() {
        for t in hunk.before.start..hunk.before.end {
            let i = t as usize;
            if !arena[old_ranges[i].0 as usize..old_ranges[i].1 as usize]
                .trim()
                .is_empty()
            {
                old_out.push(old_ranges[i]);
            }
        }
        for t in hunk.after.start..hunk.after.end {
            let i = t as usize;
            let (start, end) = new_ranges[i];
            if !arena[old_len + start as usize..old_len + end as usize]
                .trim()
                .is_empty()
            {
                new_out.push((start, end));
            }
        }
    }
    // Hunks and in-hunk token indices arrive strictly ascending, so the
    // pushed ranges are already sorted: coalesce in place — no sort, no
    // second buffer.
    coalesce_ranges(old_out);
    coalesce_ranges(new_out);
    (std::mem::take(old_out), std::mem::take(new_out))
}

/// Scan a line into word-ish token byte ranges. A token is a maximal run of
/// alphanumeric/underscore characters, or a maximal run of everything else
/// (punctuation, whitespace).
fn scan_word_tokens(line: &str, ranges: &mut Vec<(u32, u32)>) {
    ranges.clear();
    let mut start = 0usize;
    let mut current_is_word: Option<bool> = None;
    for (idx, ch) in line.char_indices() {
        let is_word = ch.is_alphanumeric() || ch == '_';
        match current_is_word {
            None => {
                start = idx;
                current_is_word = Some(is_word);
            }
            Some(prev) if prev == is_word => {}
            Some(_) => {
                ranges.push((start as u32, idx as u32));
                start = idx;
                current_is_word = Some(is_word);
            }
        }
    }
    if current_is_word.is_some() {
        ranges.push((start as u32, line.len() as u32));
    }
}

/// Word tokens sliced from the scratch arena on demand (the old precomputed
/// `Vec<&str>` allocated per line pair).
struct ArenaTokens<'a> {
    arena: &'a str,
    ranges: &'a [(u32, u32)],
}

struct ArenaTokenIter<'a> {
    arena: &'a str,
    iter: std::slice::Iter<'a, (u32, u32)>,
}

impl<'a> Iterator for ArenaTokenIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let &(start, end) = self.iter.next()?;
        Some(&self.arena[start as usize..end as usize])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl ExactSizeIterator for ArenaTokenIter<'_> {}

impl<'a> TokenSource for ArenaTokens<'a> {
    type Token = &'a str;
    type Tokenizer = ArenaTokenIter<'a>;

    fn tokenize(&self) -> Self::Tokenizer {
        ArenaTokenIter {
            arena: self.arena,
            iter: self.ranges.iter(),
        }
    }

    fn estimate_tokens(&self) -> u32 {
        self.ranges.len() as u32
    }
}

/// Highlight range covering the non-whitespace part of a line, written
/// into `out` (cleared).
fn full_line_range_into(text: &str, out: &mut ByteRanges) {
    out.clear();
    let bytes = text.as_bytes();
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|p| p + 1)
        .unwrap_or(0);
    if start < end {
        out.push((start as u32, end as u32));
    }
}

/// Merge touching ranges so renderers draw one block per changed region.
/// The input is already sorted ascending; a single read/write cursor
/// replaces the previous `sort_unstable` + second allocation.
fn coalesce_ranges(ranges: &mut ByteRanges) {
    if ranges.is_empty() {
        return;
    }
    let mut write = 1;
    for read in 1..ranges.len() {
        let (start, end) = ranges[read];
        let last = &mut ranges[write - 1];
        if last.1 >= start {
            last.1 = last.1.max(end);
        } else {
            ranges[write] = (start, end);
            write += 1;
        }
    }
    ranges.truncate(write);
}

/// Fill word-level highlights for the '-'/'+' runs of one hunk's lines.
fn highlight_hunk(lines: &mut [DiffLine], scratch: &mut WordScratch) {
    let mut i = 0;
    while i < lines.len() {
        if lines[i].origin != '-' {
            i += 1;
            continue;
        }
        let del_start = i;
        while i < lines.len() && lines[i].origin == '-' {
            i += 1;
        }
        let del_end = i;
        while i < lines.len() && lines[i].origin == '+' {
            i += 1;
        }
        let add_end = i;

        // Split in place: computing straight into the two sub-slices skips
        // the per-pair intermediate buffer.
        let (dels, adds) = lines[del_start..add_end].split_at_mut(del_end - del_start);
        let pairs = dels.len().max(adds.len());
        for k in 0..pairs {
            let has_del = k < dels.len();
            let has_add = k < adds.len();
            if has_del && has_add {
                let (old_highlights, new_highlights) =
                    word_highlights_scratch(scratch, &dels[k].text, &adds[k].text);
                dels[k].highlights = old_highlights;
                adds[k].highlights = new_highlights;
            } else if has_del {
                let mut range = Vec::new();
                full_line_range_into(&dels[k].text, &mut range);
                dels[k].highlights = range;
            } else if has_add {
                let mut range = Vec::new();
                full_line_range_into(&adds[k].text, &mut range);
                adds[k].highlights = range;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// diff conversion
// ---------------------------------------------------------------------------

/// Shared `DiffOptions` for [`build_diff`]: worktree diffs show untracked
/// files as additions (GUI parity); `render` carries the whitespace mode
/// (task 1.9) and hunk context (task 1.8) resolved from the diff query.
fn diff_opts(new: &DiffSide, render: DiffRenderOptions) -> DiffOptions {
    let mut opts = DiffOptions::new();
    if matches!(new, DiffSide::Worktree) {
        opts.include_untracked(true).recurse_untracked_dirs(true);
    }
    // A file ↔ symlink ↔ gitlink change is one `T` row, as git reports it
    // (ADR 0020); without this libgit2 splits it into a delete + add pair.
    opts.include_typechange(true);
    render.apply_to(&mut opts);
    opts
}

/// The raw (pre-rename-detection) diff for a side pair.
fn diff_raw<'r>(
    repo: &'r Repository,
    old: &DiffSide,
    new: &DiffSide,
    opts: &mut DiffOptions,
) -> EngineResult<Diff<'r>> {
    Ok(match (old, new) {
        (DiffSide::Index, DiffSide::Worktree) => repo.diff_index_to_workdir(None, Some(opts))?,
        (DiffSide::Index, DiffSide::Commit(_) | DiffSide::Head) => {
            // "What changed since <commit>?" over staged content: materialize
            // the index to a tree and diff tree-to-tree (git writes the same
            // throwaway tree object for `git diff --cached <commit>`).
            let index_tree_oid = repo.index()?.write_tree()?;
            let index_tree = repo.find_tree(index_tree_oid)?;
            let new_tree = side_tree(repo, new)?;
            repo.diff_tree_to_tree(Some(&index_tree), new_tree.as_ref(), Some(opts))?
        }
        (_, DiffSide::Index) => {
            let old_tree = side_tree(repo, old)?;
            repo.diff_tree_to_index(old_tree.as_ref(), None, Some(opts))?
        }
        (_, DiffSide::Worktree) => {
            let old_tree = side_tree(repo, old)?;
            repo.diff_tree_to_workdir_with_index(old_tree.as_ref(), Some(opts))?
        }
        (_, DiffSide::Commit(_) | DiffSide::Head) => {
            let old_tree = side_tree(repo, old)?;
            let new_tree = side_tree(repo, new)?;
            repo.diff_tree_to_tree(old_tree.as_ref(), new_tree.as_ref(), Some(opts))?
        }
    })
}

fn build_diff<'r>(
    repo: &'r Repository,
    old: &DiffSide,
    new: &DiffSide,
    render: DiffRenderOptions,
    paths: Option<&[String]>,
) -> EngineResult<Diff<'r>> {
    // Single-path fast path: a pathspec-restricted diff (literal strings —
    // `disable_pathspec_match` routes the paths through the iterators, so
    // names with glob chars like `[id].svelte` match exactly and directory
    // filters keep the component-prefix semantics `paths_allow` applies
    // below) skips the whole-repo scan; and when no delta could ever join
    // the rename-detector's Added+Deleted pair, the `find_similar` pass is
    // skipped too. The returned diffs are filtered again by `paths_allow` in
    // `file_from_delta`, so the restricted view only needs to be a superset
    // of what that match accepts.
    if let Some(paths) = paths.filter(|p| !p.is_empty()) {
        let literal: Vec<&str> = paths
            .iter()
            .map(|p| p.trim_end_matches(['/', '\\']))
            .filter(|p| !p.is_empty())
            .collect();
        if !literal.is_empty() {
            let mut opts = diff_opts(new, render);
            opts.disable_pathspec_match(true);
            for path in &literal {
                opts.pathspec(path);
            }
            let diff = diff_raw(repo, old, new, &mut opts)?;
            let rename_candidate = (0..diff.deltas().len()).any(|idx| {
                diff.get_delta(idx)
                    .is_some_and(|d| matches!(d.status(), Delta::Added | Delta::Deleted))
            });
            if !rename_candidate {
                return Ok(diff);
            }
            // An Added/Deleted delta exists (a rename candidate): fall
            // through to the full diff + rename detection below.
        }
    }
    let mut opts = diff_opts(new, render);
    let mut diff = diff_raw(repo, old, new, &mut opts)?;
    // Rename detection (`git diff --find-renames` behavior); libgit2 does
    // not run it implicitly.
    let mut find = DiffFindOptions::new();
    find.renames(true)
        .copies(true)
        .rename_threshold(50)
        .copy_threshold(50);
    diff.find_similar(Some(&mut find))?;
    Ok(diff)
}

/// Untracked files carry no patch from libgit2; build an "all added" hunk by
/// reading the workdir file — text only: anything the classifier says is
/// not text (image, PDF, binary, …) gets no line hunks and is rendered by
/// its File kind instead, and a link is never followed. Returns `None`
/// and skips files larger than 1 MiB (rendered by kind as well).
const UNTRACKED_SYNTH_LIMIT: u64 = 1024 * 1024;

fn untracked_file_hunk(repo: &Repository, path: &str) -> Option<(bool, Vec<DiffHunk>, u32)> {
    let workdir = repo.workdir()?;
    let file_path = workdir.join(path);
    let Ok(meta) = std::fs::symlink_metadata(&file_path) else {
        return None;
    };
    if meta.file_type().is_symlink() || meta.len() > UNTRACKED_SYNTH_LIMIT {
        return None;
    }
    let Ok(bytes) = std::fs::read(&file_path) else {
        return None;
    };
    if !untracked_is_text(&bytes, path) {
        return Some((true, Vec::new(), 0)); // rendered by kind
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut split: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        split.pop();
    }
    let mut lines = Vec::with_capacity(split.len());
    for (i, line) in split.iter().enumerate() {
        lines.push(DiffLine {
            old_no: None,
            new_no: Some(i as u32 + 1),
            origin: '+',
            text: line.trim_end_matches('\r').to_owned(),
            highlights: Vec::new(),
        });
    }
    let additions = lines.len() as u32;
    let hunks = vec![DiffHunk {
        old_start: 0,
        new_start: 1,
        lines,
    }];
    Some((false, hunks, additions))
}

/// Whether an untracked file gets line hunks: valid UTF-8 text per the one
/// classifier (so a non-UTF-8 file is never shown as lossy text). Shared
/// with the remote engine's untracked synthesis.
pub(crate) fn untracked_is_text(bytes: &[u8], path: &str) -> bool {
    use crate::filekind::FileKind;
    matches!(
        crate::filekind::classify(bytes, true, Path::new(path)).kind,
        FileKind::Text | FileKind::Markdown
    )
}

/// Change-kind metadata for one delta (ADR 0020): what git already knows
/// without reading content — status, modes, blob ids and sizes (from the
/// ODB header, never the body) — plus the stored link text and gitlink
/// commits where the modes say so.
struct DeltaChange {
    status: ChangeKind,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    old_size: Option<u64>,
    new_size: Option<u64>,
    old_oid: Option<String>,
    new_oid: Option<String>,
    old_link_target: Option<String>,
    link_target: Option<String>,
    submodule: Option<SubmoduleChange>,
}

/// Git file mode as the raw bits (`0o100644`), `None` for a side that
/// does not exist (libgit2 reports mode 0 there).
fn delta_mode(file: &git2::DiffFile<'_>) -> Option<u32> {
    match file.mode() {
        FileMode::Unreadable => None,
        mode => Some(u32::from(mode)),
    }
}

/// Content size of one side: the ODB header for a known blob (a worktree
/// file's id may name an object that was never written), else the file
/// on disk, else unknown.
fn delta_size(repo: &Repository, file: &git2::DiffFile<'_>) -> Option<u64> {
    // Mode 0 (Unreadable) is a side that does not exist — e.g. the old
    // side of an untracked delta, whose path still names a worktree file.
    if file.mode() == FileMode::Unreadable {
        return None;
    }
    // A gitlink names a commit; its "size" is not a file size.
    if file.mode() == FileMode::Commit {
        return None;
    }
    let id = file.id();
    if !id.is_zero() {
        if let Ok((size, _)) = repo.odb().and_then(|odb| odb.read_header(id)) {
            return Some(size as u64);
        }
    }
    let path = file.path()?;
    let workdir = repo.workdir()?;
    std::fs::symlink_metadata(workdir.join(path))
        .ok()
        .map(|meta| meta.len())
}

/// Stored link text for a symlink side: the blob when it has one (link
/// blobs are a few bytes), the link itself for a worktree-side link.
fn delta_link_target(repo: &Repository, file: &git2::DiffFile<'_>) -> Option<String> {
    let id = file.id();
    if !id.is_zero() {
        if let Ok(blob) = repo.find_blob(id) {
            return Some(String::from_utf8_lossy(blob.content()).into_owned());
        }
    }
    let path = file.path()?;
    let workdir = repo.workdir()?;
    std::fs::read_link(workdir.join(path))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

fn delta_oid(file: &git2::DiffFile<'_>) -> Option<String> {
    let id = file.id();
    (!id.is_zero()).then(|| id.to_string())
}

fn delta_change(repo: &Repository, delta: &git2::DiffDelta<'_>) -> DeltaChange {
    let (old, new) = (delta.old_file(), delta.new_file());
    let link = |file: &git2::DiffFile<'_>| file.mode() == FileMode::Link;
    let gitlink = |file: &git2::DiffFile<'_>| file.mode() == FileMode::Commit;
    DeltaChange {
        status: kind_from_status(delta.status()),
        old_mode: delta_mode(&old),
        new_mode: delta_mode(&new),
        old_size: delta_size(repo, &old),
        new_size: delta_size(repo, &new),
        old_oid: delta_oid(&old),
        new_oid: delta_oid(&new),
        old_link_target: link(&old).then(|| delta_link_target(repo, &old)).flatten(),
        link_target: link(&new).then(|| delta_link_target(repo, &new)).flatten(),
        submodule: (gitlink(&old) || gitlink(&new)).then_some(SubmoduleChange {
            old_commit: gitlink(&old).then(|| old.id().to_string()),
            new_commit: gitlink(&new).then(|| new.id().to_string()),
        }),
    }
}

/// Count-only twin of [`untracked_file_hunk`] for `status_counts`: same
/// size guard and text verdict, but no `Vec<DiffLine>` build — the
/// caller discards the hunks anyway. Line count = `'\n'` count plus a
/// trailing partial line (empty file = 0), mirroring the split semantics
/// above (a trailing newline does not invent an extra line).
fn untracked_file_count(repo: &Repository, path: &str) -> Option<(bool, u32)> {
    let workdir = repo.workdir()?;
    let file_path = workdir.join(path);
    let meta = std::fs::symlink_metadata(&file_path).ok()?;
    if meta.file_type().is_symlink() || meta.len() > UNTRACKED_SYNTH_LIMIT {
        return None;
    }
    let bytes = std::fs::read(&file_path).ok()?;
    if !untracked_is_text(&bytes, path) {
        return Some((true, 0));
    }
    if bytes.is_empty() {
        return Some((false, 0));
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count() as u32;
    let lines = if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    };
    Some((false, lines))
}

impl Libgit2Engine {
    /// Build (but do not materialize) the diff for [`GitEngine::diff`]-shaped
    /// inputs. `Ok(None)` = no deltas possible (workdir as base, identical
    /// sides). The IPC diff stream pages over the returned diff with
    /// [`file_from_delta`] so patch construction streams; [`GitEngine::diff`]
    /// keeps the collect-all behavior for in-process callers.
    pub(crate) fn diff_build<'r>(
        &self,
        repo: &'r Repository,
        old: &DiffSide,
        new: &DiffSide,
        ignore_ws: bool,
    ) -> EngineResult<Option<Diff<'r>>> {
        self.diff_build_with_options(
            repo,
            old,
            new,
            DiffRenderOptions::from_legacy_ignore_ws(ignore_ws),
        )
    }

    /// [`diff_build`] with resolved render options (whitespace mode + hunk
    /// context, tasks 1.8/1.9).
    pub(crate) fn diff_build_with_options<'r>(
        &self,
        repo: &'r Repository,
        old: &DiffSide,
        new: &DiffSide,
        render: DiffRenderOptions,
    ) -> EngineResult<Option<Diff<'r>>> {
        self.diff_build_paths_with_options(repo, old, new, render, None)
    }

    /// [`diff_build`] restricted to `paths` when the caller asked for a
    /// subset: the restriction reaches `build_diff` so a single-file request
    /// avoids the whole-repo scan and rename pass (see the fast path there).
    #[allow(dead_code)] // legacy bool-shaped entry; used by tests only
    pub(crate) fn diff_build_paths<'r>(
        &self,
        repo: &'r Repository,
        old: &DiffSide,
        new: &DiffSide,
        ignore_ws: bool,
        paths: Option<&[String]>,
    ) -> EngineResult<Option<Diff<'r>>> {
        self.diff_build_paths_with_options(
            repo,
            old,
            new,
            DiffRenderOptions::from_legacy_ignore_ws(ignore_ws),
            paths,
        )
    }

    /// [`diff_build_paths`] with resolved render options.
    pub(crate) fn diff_build_paths_with_options<'r>(
        &self,
        repo: &'r Repository,
        old: &DiffSide,
        new: &DiffSide,
        render: DiffRenderOptions,
        paths: Option<&[String]>,
    ) -> EngineResult<Option<Diff<'r>>> {
        match (old, new) {
            (DiffSide::Worktree, _) | (DiffSide::Index, DiffSide::Index) => return Ok(None),
            _ => {}
        }
        build_diff(repo, old, new, render, paths).map(Some)
    }
}

/// Materialize every delta of a built diff into [`FileDiff`]s. Shared by the
/// diff IPC surface and `stash_show` (same conversion, tree-to-tree diff).
pub(crate) fn diff_to_files(
    repo: &Repository,
    diff: &Diff<'_>,
    paths: Option<&[String]>,
) -> EngineResult<Vec<FileDiff>> {
    let mut files = Vec::new();
    for idx in 0..diff.deltas().len() {
        if let Some(file) = file_from_delta(repo, diff, idx, paths)? {
            files.push(file);
        }
    }
    Ok(files)
}

/// Build one `FileDiff` from delta `idx` — patch materialization included.
/// `Ok(None)` when the delta is filtered out by `paths`. Split out of
/// [`diff_to_files`] so the IPC diff stream can page while later files are
/// still building instead of materializing the whole diff first.
pub(crate) fn file_from_delta(
    repo: &Repository,
    diff: &Diff<'_>,
    idx: usize,
    paths: Option<&[String]>,
) -> EngineResult<Option<FileDiff>> {
    let Some(delta) = diff.get_delta(idx) else {
        return Ok(None);
    };
    let path = delta_path(&delta);
    let old_path = delta_old_path(&delta);
    // Path filtering first: building a patch is the expensive part and a
    // single-file request over a dirty repo would otherwise pay for every
    // changed file.
    if !paths_allow(path.as_deref(), old_path.as_deref(), paths) {
        return Ok(None);
    }
    let path = path.unwrap_or_default();

    // Build the patch before reading the delta flags: libgit2 populates
    // the BINARY flag while loading the patch content.
    let patch = Patch::from_diff(diff, idx)?;
    let mut binary = delta.flags().contains(git2::DiffFlags::BINARY);
    let is_image = crate::filekind::has_image_extension(&path);
    let mut hunks = Vec::new();
    let mut additions = 0u32;
    let mut deletions = 0u32;

    if !binary {
        if let Some(patch) = patch {
            // One set of word-diff buffers shared by every hunk of the file
            // (cleared per line pair inside `highlight_hunk`).
            let mut word_scratch = WordScratch::default();
            for h in 0..patch.num_hunks() {
                let (hunk, line_count) = patch.hunk(h)?;
                let mut lines = Vec::with_capacity(line_count);
                for l in 0..line_count {
                    let line = patch.line_in_hunk(h, l)?;
                    let origin = line.origin();
                    if !matches!(origin, '+' | '-' | ' ') {
                        continue; // e.g. "\ No newline at end of file"
                    }
                    if origin == '+' {
                        additions += 1;
                    } else if origin == '-' {
                        deletions += 1;
                    }
                    let text = String::from_utf8_lossy(line.content());
                    let text = text.trim_end_matches(['\n', '\r']).to_owned();
                    lines.push(DiffLine {
                        old_no: line.old_lineno(),
                        new_no: line.new_lineno(),
                        origin,
                        text,
                        highlights: Vec::new(),
                    });
                }
                highlight_hunk(&mut lines, &mut word_scratch);
                hunks.push(DiffHunk {
                    old_start: hunk.old_start(),
                    new_start: hunk.new_start(),
                    lines,
                });
            }
        }
    }

    // Untracked deltas get no patch from libgit2: synthesize an all-added
    // hunk from the workdir file so the UI has content to show.
    if delta.status() == Delta::Untracked && hunks.is_empty() && !binary {
        if let Some((is_binary, synth, adds)) = untracked_file_hunk(repo, &path) {
            binary = is_binary;
            additions = adds;
            hunks = synth;
        }
    }

    let DeltaChange {
        status,
        old_mode,
        new_mode,
        old_size,
        new_size,
        old_oid,
        new_oid,
        old_link_target,
        link_target,
        submodule,
    } = delta_change(repo, &delta);
    Ok(Some(FileDiff {
        path,
        old_path,
        binary,
        is_image,
        additions,
        deletions,
        hunks,
        status: Some(status),
        old_mode,
        new_mode,
        old_size,
        new_size,
        old_oid,
        new_oid,
        old_link_target,
        link_target,
        submodule,
    }))
}

// ---------------------------------------------------------------------------
// log path filtering
// ---------------------------------------------------------------------------

/// Start index (exclusive) for an `after` cursor over `order`.
///
/// Frontend cursors are full lowercase SHAs, so the normal path is a direct
/// `Oid` comparison (and, for this consumer's immediately preceding page, an
/// O(1) hit on its per-consumer `last_cursor` — task 2.6; interleaved
/// consumers no longer evict each other into the position scan below).
/// Abbreviated/opaque cursors keep the historical first-prefix-match
/// semantics, including the scan budget.
fn resume_index(
    order: &[Oid],
    after: &str,
    last_cursor: Option<(Oid, usize)>,
) -> EngineResult<usize> {
    let is_full_sha = after.len() == 40
        && after
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if is_full_sha {
        if let Ok(oid) = Oid::from_str(after) {
            if let Some((last_oid, index)) = last_cursor {
                if last_oid == oid && order.get(index) == Some(&oid) {
                    return Ok(index + 1);
                }
            }
            if let Some(index) = order.iter().position(|candidate| *candidate == oid) {
                return Ok(index + 1);
            }
            return Err(cursor_not_found(after));
        }
    }

    // Abbreviated/opaque cursors keep the historical first-prefix-match
    // semantics — minus the per-candidate hex String: oids hex-encode into
    // one reused stack buffer (40 bytes) and compare by prefix.
    let after_bytes = after.as_bytes();
    let mut hex_buf = [0u8; 40];
    for (index, oid) in order.iter().enumerate() {
        hex_encode_into(oid.as_bytes(), &mut hex_buf);
        if hex_buf.starts_with(after_bytes) {
            return Ok(index + 1);
        }
        if index >= LOG_CURSOR_SCAN_LIMIT {
            break;
        }
    }
    Err(cursor_not_found(after))
}

/// Hex-encode `bytes` (20 oid bytes) lowercase into `out` (40 bytes).
fn hex_encode_into(bytes: &[u8], out: &mut [u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, byte) in bytes.iter().enumerate() {
        out[i * 2] = HEX[(byte >> 4) as usize];
        out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
}

fn cursor_not_found(after: &str) -> EngineError {
    EngineError::Invalid(format!(
        "log cursor `{after}` not found within {LOG_CURSOR_SCAN_LIMIT} commits"
    ))
}

/// Outcome of filtering one log-walk candidate.
enum LogMatch {
    /// Every filter accepted the commit.
    Pass,
    /// A filter rejected it; the walk continues.
    Skip,
    /// The per-page pickaxe budget ran out before the candidate could be
    /// examined.
    Budget,
}

/// Allocation-free case-insensitive `contains` for the log text/author
/// predicates: `needle_lower` is already lowercased (Unicode-aware, at
/// compile time in [`LogPredicates::new`]). ASCII haystack+needle take a
/// byte-wise fold with no allocation; anything non-ASCII falls back to
/// the allocating `to_lowercase` haystack — the common case (ASCII
/// names/messages) stops paying 2–3 String allocs per examined commit.
fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hay = haystack.as_bytes();
        let needle = needle_lower.as_bytes();
        if needle.len() > hay.len() {
            return false;
        }
        return hay
            .windows(needle.len())
            .any(|win| win.eq_ignore_ascii_case(needle));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// The per-commit `LogFilter` predicates, compiled once per `log()` page and
/// shared by the paginated and capped walk loops so both filter identically.
struct LogPredicates {
    text: Option<String>,
    text_regex: Option<regex::Regex>,
    /// Lowercased needle (git matches `--author` case-insensitively).
    author: Option<String>,
    /// Lowercased needle (git matches `--committer` case-insensitively).
    committer: Option<String>,
    pickaxe_regex: Option<regex::Regex>,
    /// `core.ignorecase`: path filters may only take the tree-lookup
    /// short-circuit when pathspec matching is case-sensitive (the git
    /// default).
    ignorecase: bool,
}

impl LogPredicates {
    fn new(repo: &Repository, filter: &LogFilter) -> EngineResult<Self> {
        // Regex mode: compile once (task 1.13: `-i` =
        // `regex_case_insensitive`; case-sensitive otherwise, git `--grep`
        // semantics); invalid patterns fail fast with a friendly message.
        let text_regex = if filter.regex {
            filter
                .text
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(|t| {
                    regex::RegexBuilder::new(t)
                        .case_insensitive(filter.regex_case_insensitive.unwrap_or(false))
                        .build()
                        .map_err(|e| EngineError::Invalid(format!("invalid regex `{t}`: {e}")))
                })
                .transpose()?
        } else {
            None
        };
        // Pickaxe -G (M12): compiled once per walk, same fail-fast treatment
        // for invalid patterns as the `regex` log filter above.
        let pickaxe_regex = filter
            .pickaxe_regex
            .as_deref()
            .filter(|r| !r.is_empty())
            .map(|r| {
                regex::Regex::new(r)
                    .map_err(|e| EngineError::Invalid(format!("invalid pickaxe regex `{r}`: {e}")))
            })
            .transpose()?;
        let ignorecase = repo
            .config()
            .and_then(|c| c.get_bool("core.ignorecase"))
            .unwrap_or(false);
        Ok(Self {
            text: filter
                .text
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(str::to_lowercase),
            text_regex,
            author: filter
                .author
                .as_deref()
                .filter(|a| !a.is_empty())
                .map(str::to_lowercase),
            committer: filter
                .committer
                .as_deref()
                .filter(|c| !c.is_empty())
                .map(str::to_lowercase),
            pickaxe_regex,
            ignorecase,
        })
    }

    /// Applies every `LogFilter` field to one walk candidate. `follow_path`
    /// advances with renames FIRST — it is stateful (the followed name
    /// shifts to its historical spelling), so a rename on a commit a later
    /// filter rejects is still tracked. Everything else is side-effect-free
    /// and runs cheapest-first: the O(1) metadata filters, then the plain
    /// path filter, then the per-commit tree-diff pickaxe pass (with its
    /// per-page scan budget).
    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        commit: &Commit<'_>,
        follow_path: &mut Option<String>,
        effective_paths: &[String],
        pickaxe_examined: &mut usize,
        author_scratch: &mut String,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> EngineResult<LogMatch> {
        // `--follow` rename tracking is STATEFUL and must see every
        // commit first (a rename on a commit a later filter rejects still
        // shifts the followed name) — it stays ahead of everything. The
        // plain pathspec check is side-effect-free, so it runs AFTER the
        // O(1) metadata filters below (see the doc comment): combined
        // author/date+path scans then reject on metadata without paying
        // per-commit tree lookups for commits that never matched anyway.
        if let Some(current) = follow_path {
            if !commit_follows_path(repo, commit, current) {
                return Ok(LogMatch::Skip);
            }
        }

        // Date bounds: committer time by default (git `--since`/`--until`);
        // `author_date` (task 1.13) switches the compared clock to the
        // author time — the two diverge on cherry-picks/rebases/amends.
        let date_when = if filter.author_date.unwrap_or(false) {
            commit.author().when().seconds()
        } else {
            commit.committer().when().seconds()
        };
        if let Some(after_unix) = filter.after_unix {
            if date_when < after_unix {
                return Ok(LogMatch::Skip);
            }
        }
        if let Some(before_unix) = filter.before_unix {
            if date_when > before_unix {
                return Ok(LogMatch::Skip);
            }
        }

        // Merge predicate (task 1.13): parent count only — O(1), no walk
        // reshaping, so it runs post-cache like the other metadata filters.
        match filter.merge_mode.unwrap_or_default() {
            MergeMode::All => {}
            MergeMode::Merges if commit.parent_count() < 2 => {
                return Ok(LogMatch::Skip);
            }
            MergeMode::NoMerges if commit.parent_count() >= 2 => {
                return Ok(LogMatch::Skip);
            }
            _ => {}
        }

        if let Some(author_filter) = &self.author {
            // Reused buffer for the `"{name} <{email}>"` haystack; the
            // Unicode-aware lowercasing stays a per-commit allocation.
            let sig = commit.author();
            author_scratch.clear();
            author_scratch.push_str(sig.name().unwrap_or_default());
            author_scratch.push_str(" <");
            author_scratch.push_str(sig.email().unwrap_or_default());
            author_scratch.push('>');
            if !contains_case_insensitive(author_scratch, author_filter) {
                return Ok(LogMatch::Skip);
            }
        }

        if let Some(committer_filter) = &self.committer {
            // Same reused haystack buffer as the author check above (the
            // two filters run sequentially, never nested).
            let sig = commit.committer();
            author_scratch.clear();
            author_scratch.push_str(sig.name().unwrap_or_default());
            author_scratch.push_str(" <");
            author_scratch.push_str(sig.email().unwrap_or_default());
            author_scratch.push('>');
            if !contains_case_insensitive(author_scratch, committer_filter) {
                return Ok(LogMatch::Skip);
            }
        }

        // Text/regex search, then `--invert-grep` (task 1.13) flips the
        // outcome. No text filter in effect => nothing to invert.
        let text_hit: Option<bool> = if let Some(re) = &self.text_regex {
            // Summary first: it is the message's first line and the common
            // match, so the full message is only scanned on a miss.
            let summary = commit.summary().ok().flatten().unwrap_or_default();
            Some(re.is_match(summary) || re.is_match(commit.message().unwrap_or_default()))
        } else if let Some(text_filter) = &self.text {
            let summary = commit.summary().ok().flatten().unwrap_or_default();
            Some(
                contains_case_insensitive(summary, text_filter)
                    || contains_case_insensitive(commit.message().unwrap_or_default(), text_filter),
            )
        } else {
            None
        };
        if let Some(hit) = text_hit {
            // `hit == invert_grep` covers both directions: a plain miss
            // (false == false) and an inverted hit (true == true) skip.
            if hit == filter.invert_grep.unwrap_or(false) {
                return Ok(LogMatch::Skip);
            }
        }

        // Plain pathspec filter (side-effect-free; `--follow` already ran
        // first above): tree lookups per candidate, so it sits after every
        // O(1) metadata/text reject and before the tree-diff pickaxe pass.
        // Skipped entirely under `--follow` (the stateful pass subsumes it).
        if follow_path.is_none()
            && !effective_paths.is_empty()
            && !commit_touches_paths(repo, commit, effective_paths, self.ignorecase)?
        {
            return Ok(LogMatch::Skip);
        }

        // Unified pickaxe (-S / -G): the commit's patch must add or remove
        // the needle (-S) AND match the regex (-G) — git requires both when
        // they are given together, so do we, in ONE tree-diff + patch pass.
        // One scan budget covers both: each candidate's patch is examined
        // at most once per page.
        let pickaxe_s = filter.pickaxe.as_deref().filter(|p| !p.is_empty());
        if pickaxe_s.is_some() || self.pickaxe_regex.is_some() {
            if *pickaxe_examined >= LOG_CURSOR_SCAN_LIMIT {
                return Ok(LogMatch::Budget);
            }
            *pickaxe_examined += 1;
            if !commit_matches_pickaxe(
                repo,
                commit,
                pickaxe_s,
                self.pickaxe_regex.as_ref(),
                cancel,
            )? {
                return Ok(LogMatch::Skip);
            }
        }

        Ok(LogMatch::Pass)
    }
}

/// One side of a `tree.get_path` lookup for the merkle short-circuits.
/// `Some(inner)` is the answer (the inner `None` = absent from this tree);
/// the outer `None` means "cannot decide by tree lookup" — a lookup error
/// other than absence (non-canonical path shape and the like), where the
/// caller keeps the full diff path.
fn tree_entry_at<'r>(
    tree: Option<&git2::Tree<'r>>,
    path: &Path,
) -> Option<Option<git2::TreeEntry<'r>>> {
    let Some(tree) = tree else {
        return Some(None);
    };
    match tree.get_path(path) {
        Ok(entry) => Some(Some(entry)),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Some(None),
        Err(_) => None,
    }
}

/// A tree (directory) entry is invisible to delta path matching: the
/// short-circuits treat it as absent.
fn visible_entry<'e>(entry: Option<git2::TreeEntry<'e>>) -> Option<git2::TreeEntry<'e>> {
    entry.filter(|e| e.kind() != Some(ObjectType::Tree))
}

/// Does `commit` change anything matching any of `paths` (plain pathspec
/// diff; DiffOptions accepts multiple pathspecs, matching
/// `git log -- <p1> <p2>` where one hit suffices)?
///
/// Plain literal pathspecs (no glob metacharacters, canonical form) are
/// decided first by a `tree.get_path` OID comparison — O(tree depth) per
/// path instead of a whole-tree diff — and the pathspec diff only runs when
/// a glob path needs it. Only safe under `!core.ignorecase` (get_path is
/// case-sensitive, pathspec matching would not be).
fn commit_touches_paths(
    repo: &Repository,
    commit: &Commit<'_>,
    paths: &[String],
    ignorecase: bool,
) -> EngineResult<bool> {
    let tree = tree_of(commit)?;
    let parent_tree = commit.parent(0).ok().map(|p| tree_of(&p)).transpose()?;
    if !ignorecase {
        if let Some(touched) = commit_touches_paths_merkle(parent_tree.as_ref(), &tree, paths) {
            return Ok(touched);
        }
    }
    let mut opts = DiffOptions::new();
    for path in paths {
        opts.pathspec(path);
    }
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))?;
    Ok(diff.deltas().len() > 0)
}

/// The `tree.get_path` short-circuit for [`commit_touches_paths`]: for
/// every path, absence on both sides or identical OID+filemode proves the
/// path untouched (directories included — a subtree with the same OID
/// yields no pathspec deltas); any appearance, disappearance or content
/// change proves it touched. `None` when at least one path is a glob or
/// non-canonical and needs the real pathspec diff.
fn commit_touches_paths_merkle(
    parent_tree: Option<&git2::Tree<'_>>,
    tree: &git2::Tree<'_>,
    paths: &[String],
) -> Option<bool> {
    for path in paths {
        if path.is_empty()
            || path.contains(['*', '?', '[', '\\'])
            || path.starts_with(['/', ':'])
            || path.ends_with('/')
        {
            return None; // glob / pathspec-magic / non-canonical: full diff
        }
        let canonical = Path::new(path.as_str());
        let parent_entry = tree_entry_at(parent_tree, canonical)?;
        let child_entry = tree_entry_at(Some(tree), canonical)?;
        match (parent_entry, child_entry) {
            (None, None) => {}
            (Some(p), Some(c)) if p.id() == c.id() && p.filemode() == c.filemode() => {}
            _ => return Some(true),
        }
    }
    Some(false)
}

/// Count non-overlapping occurrences of `needle` in `haystack` (the unit
/// git's `-S` occurrence-count comparison sums over; empty needle = 0).
fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut i = 0usize;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            count += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    count
}

/// Unified pickaxe test for one commit (task 1.14, git semantics):
/// - `-S`: the needle's occurrence COUNT must change. Occurrences are
///   counted (non-overlapping) in every `+` line and every `-` line of the
///   commit's patch; the commit matches when the two totals differ. A pure
///   move of a line containing the needle removes and re-adds the same
///   count, so it does NOT match — unlike the pre-1.14 "any +/- line
///   contains the needle" test. (True git counts occurrences in the file
///   before/after; +/- line counts agree whenever the diff is line-based,
///   which is the approximation the task specifies.)
/// - `-G`: the regex is applied to each `+`/`-` line INDIVIDUALLY (trailing
///   newline stripped, so `^`/`$` bind to the line edges without `(?m)`);
///   any one matching line suffices. It is NOT matched against the
///   concatenated patch buffer, so a pattern cannot span lines.
///
/// Like git's classic pickaxe this applies no rename detection — the +/-
/// line content is identical either way, while `find_similar` adds an
/// O(files × candidates) pass per commit. The diff carries no context
/// lines (only '+'/'-' lines are scanned).
fn commit_matches_pickaxe(
    repo: &Repository,
    commit: &Commit<'_>,
    needle: Option<&str>,
    re: Option<&regex::Regex>,
    cancel: Option<&dyn Fn() -> bool>,
) -> EngineResult<bool> {
    let mut opts = DiffOptions::new();
    opts.context_lines(0).interhunk_lines(0);
    let tree = tree_of(commit)?;
    let parent_tree = commit.parent(0).ok().map(|p| tree_of(&p)).transpose()?;
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))?;
    let needle_bytes = needle.map(str::as_bytes);
    let mut added_count = 0usize;
    let mut removed_count = 0usize;
    let mut regex_hit = false;
    for delta_idx in 0..diff.deltas().len() {
        if delta_idx % LOG_CANCEL_EVERY_DELTAS == 0 && delta_idx > 0 && log_cancelled(cancel) {
            return Err(EngineError::Cancelled);
        }
        let patch = match Patch::from_diff(&diff, delta_idx)? {
            Some(patch) => patch,
            None => continue, // binary delta
        };
        for hunk_idx in 0..patch.num_hunks() {
            for line_idx in 0..patch.num_lines_in_hunk(hunk_idx)? {
                let line = patch.line_in_hunk(hunk_idx, line_idx)?;
                let origin = line.origin();
                if origin != '+' && origin != '-' {
                    continue;
                }
                let content = line.content();
                if let Some(needle_bytes) = needle_bytes {
                    let n = count_occurrences(content, needle_bytes);
                    if origin == '+' {
                        added_count += n;
                    } else {
                        removed_count += n;
                    }
                }
                if !regex_hit {
                    if let Some(re) = re {
                        // Per-line match (task 1.14): strip the trailing line
                        // terminator so `^`/`$` anchor at the line's edges.
                        // Borrowed when the line is valid UTF-8; only invalid
                        // sequences allocate.
                        let lossy = String::from_utf8_lossy(content);
                        let text = lossy
                            .strip_suffix('\n')
                            .map(|s| s.strip_suffix('\r').unwrap_or(s))
                            .unwrap_or(&lossy);
                        if re.is_match(text) {
                            regex_hit = true;
                        }
                    }
                }
            }
        }
    }
    // -S absent (regex-only pass) counts as satisfied; both present require
    // the count change AND the per-line regex match (git intersects them).
    let needle_ok = needle_bytes.is_none() || added_count != removed_count;
    Ok(needle_ok && re.is_none_or(|_| regex_hit))
}

/// `--follow` support: does `commit` touch the followed path (`current`),
/// shifting it to its historical name when the commit renamed it, so older
/// commits are matched under that name?
///
/// A Merkle short-circuit decides most commits from the path's
/// `tree.get_path` entries in the parent and child trees — O(tree depth)
/// instead of a full-tree diff with rename detection (which then only runs
/// for the 1–5 commits that could have renamed something INTO the followed
/// name). Directory entries are filtered so directory inputs keep the
/// diff's exact-path semantics (a delta never carries a directory path).
fn commit_follows_path(repo: &Repository, commit: &Commit<'_>, current: &mut String) -> bool {
    let tree = match tree_of(commit) {
        Ok(t) => t,
        Err(_) => return false,
    };
    let parent_tree = commit.parent(0).ok().and_then(|p| tree_of(&p).ok());
    if !current.is_empty()
        && !current.contains('\\')
        && !current.starts_with('/')
        && !current.ends_with('/')
    {
        let canonical = Path::new(current.as_str());
        if let (Some(parent_entry), Some(child_entry)) = (
            tree_entry_at(parent_tree.as_ref(), canonical),
            tree_entry_at(Some(&tree), canonical),
        ) {
            match (visible_entry(parent_entry), visible_entry(child_entry)) {
                (None, None) => return false,
                // Same blob (or link) at the same mode: nothing changed here,
                // and `find_similar` cannot reclassify a same-path delta
                // (no `break_rewrites`).
                (Some(p), Some(c)) if p.id() == c.id() && p.filemode() == c.filemode() => {
                    return false;
                }
                (Some(_), Some(_)) => return true,
                // Deleted: a deletion (or a rename away, which the delta
                // matching also counts as touched) at `current`.
                (Some(_), None) => return true,
                // Root commit: nothing to rename against — added here.
                (None, Some(_)) if parent_tree.is_none() => return true,
                // Added or renamed IN at this commit: only the delta knows
                // the old name — run the full diff + rename pass below.
                (None, Some(_)) => {}
            }
        }
    }
    let mut diff = match repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let mut find = DiffFindOptions::new();
    find.renames(true).copies(false);
    if diff.find_similar(Some(&mut find)).is_err() {
        return false;
    }
    let mut touched = false;
    for delta in diff.deltas() {
        let new_path = delta
            .new_file()
            .path()
            .map(|p| p.to_string_lossy().into_owned());
        let old_path = delta
            .old_file()
            .path()
            .map(|p| p.to_string_lossy().into_owned());
        if delta.status() == Delta::Renamed && new_path.as_deref() == Some(current.as_str()) {
            if let Some(old) = old_path {
                *current = old;
            }
            touched = true;
        } else if new_path.as_deref() == Some(current.as_str())
            || old_path.as_deref() == Some(current.as_str())
        {
            touched = true;
        }
    }
    touched
}

// ---------------------------------------------------------------------------
// GitEngine
// ---------------------------------------------------------------------------

/// Inline parent list over dense u32 indices: almost every commit has 0–2
/// parents, so the common shapes need no per-commit heap allocation.
#[cfg_attr(test, derive(Debug))]
enum Parents {
    Zero,
    One(u32),
    Two(u32, u32),
    Many(Vec<u32>),
}

impl Parents {
    fn for_each(&self, mut f: impl FnMut(u32)) {
        match self {
            Parents::Zero => {}
            Parents::One(a) => f(*a),
            Parents::Two(a, b) => {
                f(*a);
                f(*b);
            }
            Parents::Many(list) => list.iter().copied().for_each(&mut f),
        }
    }
}

/// Collect the reachable DAG and order it git `--topo-order` style.
/// libgit2's TOPOLOGICAL|TIME pops the newest ready commit, which interleaves
/// history lines: a merged branch tip lands under the NEXT mainline commit
/// instead of directly under its merge, and the commit-graph curves tangle.
/// git keeps each line contiguous; in-degree counting with a LIFO ready stack
/// reproduces that. The result is cached by the caller across log pages.
///
/// The walk assigns dense u32 indices (a flat oid vec + one oid→index map)
/// so the sort loop indexes plain vecs instead of hashing 20-byte oids per
/// edge. Parents outside the walk (shallow/grafted boundaries) intern like
/// any commit, carry no parents, and are emitted once their child releases
/// them — the oid-keyed form did the same. (Candidate = reachable &&
/// !hidden, folded into the `live` vec below so the sort loop never
/// re-hashes oids per edge.)
fn topo_order(
    repo: &Repository,
    heads: &[Oid],
    excludes: &[Oid],
    first_parent: bool,
    cancel: Option<&dyn Fn() -> bool>,
) -> EngineResult<Vec<Oid>> {
    let mut walk = repo.revwalk()?;
    // Discovery order is irrelevant: the reachable set is sort-independent
    // and emission order is fully determined below (head-time seeding +
    // parent push order). The default time-sort would parse every commit
    // to sort by committer time, then this function re-reads each commit
    // via `find_commit` anyway — Sort::NONE skips that whole pass.
    walk.set_sorting(git2::Sort::NONE)?;
    for oid in heads {
        walk.push(*oid)?;
    }
    // `^ref` exclusions (task 1.13): hide everything reachable from an
    // excluded root — the revwalk never yields those commits at all.
    for oid in excludes {
        walk.hide(*oid)?;
    }
    let mut oids: Vec<Oid> = Vec::with_capacity(heads.len());
    let mut index_of: HashMap<Oid, u32> = HashMap::with_capacity(heads.len());
    let mut parent_lists: Vec<Parents> = Vec::new();
    let intern = |oid: Oid,
                  oids: &mut Vec<Oid>,
                  index_of: &mut HashMap<Oid, u32>,
                  parent_lists: &mut Vec<Parents>|
     -> u32 {
        *index_of.entry(oid).or_insert_with(|| {
            oids.push(oid);
            parent_lists.push(Parents::Zero);
            (oids.len() - 1) as u32
        })
    };
    let mut walked = 0usize;
    for oid in walk {
        // Cheap checkpoint: the DAG build on a huge repo is the one log
        // phase that can run long before the filter scan starts.
        walked += 1;
        if walked == LOG_CANCEL_EVERY_WALKED {
            walked = 0;
            if log_cancelled(cancel) {
                return Err(EngineError::Cancelled);
            }
        }
        let oid = oid?;
        let commit = repo.find_commit(oid)?;
        let idx = intern(oid, &mut oids, &mut index_of, &mut parent_lists);
        let mut list = Parents::Zero;
        // `--first-parent` (task 1.13): record ONLY the first-parent edge.
        // Side-branch commits are still yielded by the revwalk, but with no
        // pruned edge pointing at them they are neither seeded (unless they
        // are a walk head themselves — git follows the first-parent chain
        // from EACH root) nor released, so the whole side line stays out
        // of the order. This is edge pruning in the DAG build, not a
        // predicate over the full order.
        // Iterate the parent iterator directly into the builder — the
        // intermediate Vec alloc'd once per commit (100k+ allocations on
        // the cold build) only to fold into `Parents` immediately.
        let parent_ids = commit.parent_ids();
        let parent_iter: Box<dyn Iterator<Item = Oid> + '_> = if first_parent {
            Box::new(parent_ids.take(1))
        } else {
            Box::new(parent_ids)
        };
        for parent in parent_iter {
            let p = intern(parent, &mut oids, &mut index_of, &mut parent_lists);
            list = match list {
                Parents::Zero => Parents::One(p),
                Parents::One(a) => Parents::Two(a, p),
                Parents::Two(a, b) => Parents::Many(vec![a, b, p]),
                Parents::Many(mut many) => {
                    many.push(p);
                    Parents::Many(many)
                }
            };
        }
        parent_lists[idx as usize] = list;
    }

    // Reachable set from the heads over the (possibly first-parent-pruned)
    // edges. Two kinds of interned nodes must stay OUT of the order even
    // though their edges were counted above:
    // - first-parent side lines: yielded by the revwalk, but no pruned edge
    //   points at them (unless a head seeds their own chain), so they are
    //   unreachable — and their outgoing edges must not hold their parents'
    //   in-degree forever (a side commit's parent is usually also a
    //   mainline ancestor).
    // - excluded subtrees: `hide` keeps them out of the walk, but a hidden
    //   commit still gets interned as a walked commit's parent (a phantom
    //   with no parent list). Enumerate the hidden set with its own
    //   revwalk (only when exclusions exist) so phantoms reachable from an
    //   excluded root — git's `^ref` semantics hide the root's whole
    //   ancestry — never emit. (Shallow-boundary phantoms are in no hidden
    //   set and keep the pre-1.13 emit-on-release behaviour.)
    let mut reachable = vec![false; oids.len()];
    let mut stack: Vec<u32> = heads
        .iter()
        .filter_map(|oid| index_of.get(oid).copied())
        .collect();
    while let Some(idx) = stack.pop() {
        if reachable[idx as usize] {
            continue;
        }
        reachable[idx as usize] = true;
        parent_lists[idx as usize].for_each(|parent| stack.push(parent));
    }
    let mut hidden: HashSet<Oid> = HashSet::new();
    if !excludes.is_empty() {
        let mut hide_walk = repo.revwalk()?;
        for oid in excludes {
            hide_walk.push(*oid)?;
        }
        for oid in hide_walk {
            hidden.insert(oid?);
        }
    }
    // Fold hidden into a per-index bool ONCE: `topo_candidate` otherwise
    // hashes the 20-byte oid per edge (~3 lookups/commit on the cold
    // build), while this pass is one hash per interned node. Nodes
    // interned later (head-seeding fallbacks) are never hidden heads —
    // a hidden head was already yielded-or-not by the walk; seed them
    // `false` in the closure below to keep the vecing panic-free.
    let mut live: Vec<bool> = oids
        .iter()
        .enumerate()
        .map(|(i, oid)| reachable[i] && !hidden.contains(oid))
        .collect();
    let is_live = |idx: u32, live: &[bool]| live.get(idx as usize).copied().unwrap_or(false);
    // In-degree = number of unemitted children (candidate edges only).
    let mut indegree: Vec<u32> = vec![0; oids.len()];
    for (idx, parents) in parent_lists.iter().enumerate() {
        if !is_live(idx as u32, &live) {
            continue;
        }
        parents.for_each(|parent| {
            if is_live(parent, &live) {
                indegree[parent as usize] += 1;
            }
        });
    }

    // Seed the ready stack newest-first (heads unsorted would emit stale
    // branch tips before HEAD). Sort heads by committer time descending,
    // then push reversed so the newest sits on top. Heads that are
    // ancestors of other heads are not ready yet; they enter through
    // the in-degree path.
    let mut ready_heads: Vec<(i64, u32)> = heads
        .iter()
        .map(|oid| {
            let when = repo
                .find_commit(*oid)
                .map(|c| c.committer().when().seconds())
                .unwrap_or(i64::MIN);
            // Heads are always part of the walk; the fallback interns rather
            // than panicking if a head oid somehow never appeared.
            let idx = *index_of.entry(*oid).or_insert_with(|| {
                let fresh = oids.len() as u32;
                oids.push(*oid);
                parent_lists.push(Parents::Zero);
                indegree.push(0);
                // Never live: a head the walk never yielded (e.g. hidden)
                // must stay out of the order (see `live` above).
                live.push(false);
                fresh
            });
            (when, idx)
        })
        .collect();
    ready_heads.sort_unstable_by_key(|&(when, _)| std::cmp::Reverse(when));
    let mut ready: Vec<u32> = ready_heads
        .into_iter()
        .rev()
        .filter(|&(_, idx)| is_live(idx, &live) && indegree[idx as usize] == 0)
        .map(|(_, idx)| idx)
        .collect();

    let mut ordered: Vec<Oid> = Vec::with_capacity(oids.len());
    while let Some(idx) = ready.pop() {
        ordered.push(oids[idx as usize]);
        // Parents pushed in order: for a merge, the later parent
        // (the merged branch tip) lands on top, so its line emits
        // right under the merge before the first parent's line
        // resumes — git's "keep lines together" behavior.
        parent_lists[idx as usize].for_each(|parent| {
            if !is_live(parent, &live) {
                return;
            }
            let degree = &mut indegree[parent as usize];
            *degree -= 1;
            if *degree == 0 {
                ready.push(parent);
            }
        });
    }
    Ok(ordered)
}

/// Hard cap on one `repo_status_counts` request (task 1.1): the FE batches
/// at 200 paths, so 500 leaves headroom while bounding a single diff pair.
pub(crate) const STATUS_COUNTS_MAX_PATHS: usize = 500;

/// Running per-path counts while both diff sides are folded into one map.
#[derive(Default)]
struct PathCountsAcc {
    index_additions: u32,
    index_deletions: u32,
    index_binary: bool,
    worktree_additions: u32,
    worktree_deletions: u32,
    worktree_binary: bool,
}

/// Fold one side's deltas into `out`, counting `+`/`-` origins per patch
/// (the same walk [`file_from_delta`] makes, minus text/wrapping work).
/// Binary is read from the delta flags AFTER `Patch::from_diff` — libgit2
/// only populates `DiffFlags::BINARY` once the patch loads, and a `None`
/// patch is a binary delta by definition. Untracked deltas get no patch,
/// so they reuse the same synthesized all-added count as the diff viewer.
fn collect_side_counts(
    repo: &Repository,
    diff: &Diff<'_>,
    is_index: bool,
    out: &mut HashMap<String, PathCountsAcc>,
) -> EngineResult<()> {
    for idx in 0..diff.deltas().len() {
        let Some(delta) = diff.get_delta(idx) else {
            continue;
        };
        let Some(path) = delta_path(&delta) else {
            continue;
        };
        // A gitlink (submodule) delta has no patch and no lines — report
        // 0/0, not "binary".
        let gitlink = delta.old_file().mode() == git2::FileMode::Commit
            || delta.new_file().mode() == git2::FileMode::Commit;
        let patch = Patch::from_diff(diff, idx)?;
        let mut binary =
            !gitlink && (patch.is_none() || delta.flags().contains(git2::DiffFlags::BINARY));
        let (mut additions, mut deletions) = (0u32, 0u32);
        if !binary {
            if let Some(patch) = patch {
                // C-side counting: one call replaces the hunk/line FFI
                // walk (context lines were ignored anyway).
                let (_context, adds, dels) = patch.line_stats()?;
                additions = adds as u32;
                deletions = dels as u32;
            }
            if delta.status() == Delta::Untracked && additions == 0 && deletions == 0 {
                if let Some((is_binary, adds)) = untracked_file_count(repo, &path) {
                    binary = is_binary;
                    additions = adds;
                }
            }
        }
        let acc = out.entry(path).or_default();
        if is_index {
            acc.index_additions = additions;
            acc.index_deletions = deletions;
            acc.index_binary = binary;
        } else {
            acc.worktree_additions = additions;
            acc.worktree_deletions = deletions;
            acc.worktree_binary = binary;
        }
    }
    Ok(())
}

impl Libgit2Engine {
    /// Per-file +/- counts for `paths` (task 1.1): HEAD→index and
    /// index→workdir diffs restricted to exactly those pathspecs, so the
    /// diff cost tracks the requested window, never the whole worktree.
    /// Rename detection mirrors `status` (`renames_head_to_index` /
    /// `renames_index_to_workdir`): callers asking about a rename pass the
    /// entry's `old_path` next to its new path so the pairing is visible
    /// inside the restricted diff. Every deduped requested path comes back
    /// (zeros when clean), in request order.
    pub(crate) fn status_counts_impl(
        &self,
        repo: &Repository,
        paths: &[String],
    ) -> EngineResult<Vec<FileCounts>> {
        let mut requested: Vec<String> = Vec::new();
        for path in paths {
            let path = path.trim_end_matches(['/', '\\']);
            if !path.is_empty() && !requested.iter().any(|seen| seen == path) {
                requested.push(path.to_string());
            }
        }
        if requested.len() > STATUS_COUNTS_MAX_PATHS {
            return Err(EngineError::Invalid(format!(
                "repo_status_counts accepts at most {STATUS_COUNTS_MAX_PATHS} paths (got {}); batch the request",
                requested.len()
            )));
        }
        if requested.is_empty() {
            return Ok(Vec::new());
        }

        let mut opts = DiffOptions::new();
        // Literal pathspecs (same reasoning as `build_diff`): glob chars in
        // real filenames must match exactly, and the engine skips the
        // whole-repo scan for restricted iterations.
        opts.disable_pathspec_match(true);
        for path in &requested {
            opts.pathspec(path);
        }

        let index = repo.index()?;
        let head_tree = match repo.head() {
            Ok(head) => Some(head.peel_to_tree()?),
            Err(e)
                if matches!(
                    e.code(),
                    git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
                ) =>
            {
                None
            }
            Err(e) => return Err(e.into()),
        };

        let mut accs: HashMap<String, PathCountsAcc> = HashMap::new();

        let mut index_diff =
            repo.diff_tree_to_index(head_tree.as_ref(), Some(&index), Some(&mut opts))?;
        let mut find = DiffFindOptions::new();
        find.renames(true);
        index_diff.find_similar(Some(&mut find))?;
        collect_side_counts(repo, &index_diff, true, &mut accs)?;

        let mut wt_opts = DiffOptions::new();
        wt_opts.disable_pathspec_match(true);
        for path in &requested {
            wt_opts.pathspec(path);
        }
        wt_opts.include_untracked(true).recurse_untracked_dirs(true);
        let mut wt_diff = repo.diff_index_to_workdir(Some(&index), Some(&mut wt_opts))?;
        let mut find = DiffFindOptions::new();
        find.renames(true);
        wt_diff.find_similar(Some(&mut find))?;
        collect_side_counts(repo, &wt_diff, false, &mut accs)?;

        Ok(requested
            .into_iter()
            .map(|path| {
                let acc = accs.remove(&path).unwrap_or_default();
                FileCounts {
                    path,
                    index_additions: (!acc.index_binary).then_some(acc.index_additions),
                    index_deletions: (!acc.index_binary).then_some(acc.index_deletions),
                    worktree_additions: (!acc.worktree_binary).then_some(acc.worktree_additions),
                    worktree_deletions: (!acc.worktree_binary).then_some(acc.worktree_deletions),
                }
            })
            .collect())
    }
}

impl GitEngine for Libgit2Engine {
    fn status(&self, repo: &Repository, paths: Option<&[String]>) -> EngineResult<RepoStatus> {
        let mut opts = StatusOptions::new();
        opts.include_untracked(true)
            .recurse_untracked_dirs(true)
            // Ignored entries ride along (kind `Ignored`) so the Status
            // panel can offer its opt-in Ignored group; they never count as
            // changes anywhere the entries are folded into counts.
            // `recurse_ignored_dirs(false)` (the libgit2 default, stated
            // explicitly) keeps an ignored directory a single collapsed
            // entry instead of one row per file inside it — a
            // `node_modules/` flood must not explode the payload (pinned
            // by the status_typechange_ignored_tests below).
            .include_ignored(true)
            .recurse_ignored_dirs(false)
            .renames_head_to_index(true)
            .renames_index_to_workdir(true)
            // Gitlinks show up in the working-copy list like VSCode does:
            // a dirty/uninitialized submodule is a change to the superproject.
            .exclude_submodules(false);
        if let Some(paths) = paths {
            // Same pathspec semantics (default fnmatch) the incremental
            // merge's removal step uses via `git2::Pathspec`.
            for path in paths {
                opts.pathspec(path.as_str());
            }
        }

        let statuses = repo.statuses(Some(&mut opts))?;
        let mut entries = Vec::with_capacity(statuses.len());
        for entry in statuses.iter() {
            let idx_delta = entry.head_to_index();
            let wt_delta = entry.index_to_workdir();

            let mut index = idx_delta
                .as_ref()
                .map(|d| kind_from_status(d.status()))
                .unwrap_or(ChangeKind::Unmodified);
            if entry.status().is_conflicted() {
                index = ChangeKind::Conflicted;
            }
            let worktree = wt_delta
                .as_ref()
                .map(|d| kind_from_status(d.status()))
                .unwrap_or(ChangeKind::Unmodified);

            if index == ChangeKind::Unmodified && worktree == ChangeKind::Unmodified {
                continue;
            }

            let path = idx_delta
                .as_ref()
                .and_then(|d| delta_path(d))
                .or_else(|| wt_delta.as_ref().and_then(|d| delta_path(d)))
                .unwrap_or_else(|| entry.path().map(str::to_owned).unwrap_or_default());
            let old_path = idx_delta
                .as_ref()
                .and_then(|d| delta_old_path(d))
                .or_else(|| wt_delta.as_ref().and_then(|d| delta_old_path(d)));

            entries.push(StatusEntry {
                path,
                old_path,
                index,
                worktree,
            });
        }

        // One HEAD resolution feeds the branch name, the HEAD oid and
        // ahead/behind (each used to re-read HEAD).
        let head_ref = repo.head().ok();
        let detached = repo.head_detached().unwrap_or(false);
        let branch = if detached {
            None
        } else {
            head_branch_name(repo, head_ref.as_ref())
        };
        let head = head_ref
            .as_ref()
            .and_then(|h| h.target())
            .map(|oid| oid.to_string());
        let (ahead, behind) = ahead_behind(repo, head_ref.as_ref());
        let probe = super::in_progress::Probe::from_gitdir(repo.path(), repo.state());
        let (merging, rebasing, sequencer) = in_progress_flags(&probe);

        Ok(RepoStatus {
            branch,
            head,
            detached,
            ahead,
            behind,
            merging,
            rebasing,
            sequencer,
            bisecting: probe.bisecting(),
            entries,
        })
    }

    fn diff(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        ignore_ws: bool,
    ) -> EngineResult<Vec<FileDiff>> {
        self.diff_with_options(
            repo,
            old,
            new,
            paths,
            DiffRenderOptions::from_legacy_ignore_ws(ignore_ws),
        )
    }

    fn diff_with_options(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        render: DiffRenderOptions,
    ) -> EngineResult<Vec<FileDiff>> {
        let Some(diff) = self.diff_build_paths_with_options(repo, old, new, render, paths)? else {
            return Ok(Vec::new());
        };
        diff_to_files(repo, &diff, paths)
    }

    /// Lazy override: build the diff once (delta list + rename detection),
    /// then construct each file's patch on demand — the caller can ship
    /// pages while later files are still building.
    fn diff_stream(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        ignore_ws: bool,
        on_file: &mut dyn FnMut(FileDiff) -> bool,
    ) -> EngineResult<()> {
        self.diff_stream_with_options(
            repo,
            old,
            new,
            paths,
            DiffRenderOptions::from_legacy_ignore_ws(ignore_ws),
            on_file,
        )
    }

    fn diff_stream_with_options(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        render: DiffRenderOptions,
        on_file: &mut dyn FnMut(FileDiff) -> bool,
    ) -> EngineResult<()> {
        let Some(diff) = self.diff_build_paths_with_options(repo, old, new, render, paths)? else {
            return Ok(());
        };
        for idx in 0..diff.deltas().len() {
            if let Some(file) = file_from_delta(repo, &diff, idx, paths)? {
                if !on_file(file) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn log(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
    ) -> EngineResult<(Vec<CommitInfo>, Option<String>)> {
        self.log_for_consumer(repo, filter, limit, after, DEFAULT_LOG_CONSUMER, None)
    }

    fn log_with_cancel(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> EngineResult<(Vec<CommitInfo>, Option<String>)> {
        self.log_for_consumer(repo, filter, limit, after, DEFAULT_LOG_CONSUMER, cancel)
    }

    fn log_for_consumer(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
        consumer: &str,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> EngineResult<(Vec<CommitInfo>, Option<String>)> {
        let consumer = normalize_log_consumer(consumer);
        // Superseded before the page even starts: answer immediately
        // instead of building the order / scanning the pickaxe.
        if log_cancelled(cancel) {
            return Err(EngineError::Cancelled);
        }
        // Hard stream cap (`LogFilter::limit`): a capped page emits NO
        // cursor, so a resumed page can only be a stale continuation of a
        // stream that already ended.
        let stream_cap = filter.limit.filter(|l| *l > 0);
        if stream_cap.is_some() && after.is_some() {
            return Ok((Vec::new(), None));
        }
        let limit = stream_cap.map_or(limit, |cap| limit.min(cap));
        if limit == 0 {
            return Ok((Vec::new(), after.map(str::to_owned)));
        }
        let predicates = LogPredicates::new(repo, filter)?;

        // One ref snapshot feeds BOTH the head set and the decorations (it
        // used to be built twice per page).
        let refs = refs_cached(repo)?;

        // Collect the reachable DAG, then order it git `--topo-order` style
        // below. libgit2's TOPOLOGICAL|TIME pops the newest ready commit,
        // which interleaves history lines: a merged branch tip lands under
        // the NEXT mainline commit instead of directly under its merge, and
        // the commit-graph curves tangle. git keeps each line contiguous;
        // we reproduce that with in-degree counting and a LIFO ready stack.
        let mut heads: Vec<Oid> = Vec::new();
        {
            let mut pushed: HashSet<Oid> = HashSet::new();
            if filter.refs.is_empty() {
                // Cached ref tips: the references() pass and peels are
                // shared with the decorations map and reused across pages
                // of the same ref set. Stash commits live in the Stash
                // panel: interleaving the merge-shaped WIP/index/untracked
                // triples here derails the commit-graph lanes (their base
                // commit is often weeks old, holding a lane open across
                // the whole graph).
                for (name, oid) in &refs.tips {
                    if name.starts_with("refs/stash") {
                        continue;
                    }
                    if pushed.insert(*oid) {
                        heads.push(*oid);
                    }
                }
                if let Ok(head) = repo.head() {
                    if let Some(oid) = head.target() {
                        if pushed.insert(oid) {
                            heads.push(oid);
                        }
                    }
                }
            } else {
                for spec in &filter.refs {
                    let oid = resolve_commit(repo, spec)?.id();
                    if pushed.insert(oid) {
                        heads.push(oid);
                    }
                }
            }
        }
        if heads.is_empty() {
            return Ok((Vec::new(), None));
        }

        // `^ref` exclusions (task 1.13) resolve to hidden roots up front
        // (unknown refs fail like unknown `refs` roots do). Sorted +
        // deduped so the topo-order cache key below is canonical
        // regardless of the order the FE listed them in.
        let mut excludes: Vec<Oid> = Vec::new();
        for spec in filter.exclude_refs.as_deref().unwrap_or(&[]) {
            let spec = spec.trim();
            if spec.is_empty() {
                continue;
            }
            excludes.push(resolve_commit(repo, spec)?.id());
        }
        excludes.sort_unstable();
        excludes.dedup();

        // Pages of one stream share a head set, so the expensive DAG walk +
        // topological order is built once and reused; only the (cheap) page
        // cursor advances. A head change derives a new key and rebuilds.
        // A capped lookup skips this entirely (see the lazy walk below): the
        // order materialises the heads' WHOLE ancestry, which a
        // single-commit probe must not pay for.
        let (order, start): (Option<Arc<Vec<Oid>>>, usize) = match stream_cap {
            Some(_) => (None, 0),
            None => {
                let (order, cached_cursor) = match self.cached_log_order(
                    repo.path(),
                    &heads,
                    &excludes,
                    filter.first_parent.unwrap_or(false),
                    consumer,
                ) {
                    Some(hit) => (hit.order, hit.last_cursor),
                    None => {
                        let order = Arc::new(topo_order(
                            repo,
                            &heads,
                            &excludes,
                            filter.first_parent.unwrap_or(false),
                            cancel,
                        )?);
                        self.store_log_order(
                            repo.path(),
                            &heads,
                            &excludes,
                            filter.first_parent.unwrap_or(false),
                            order.clone(),
                        );
                        (order, None)
                    }
                };
                let start = match after {
                    Some(cursor) => resume_index(&order, cursor, cached_cursor)?,
                    None => 0,
                };
                (Some(order), start)
            }
        };

        let mut follow_path = if filter.follow {
            filter.path.clone()
        } else {
            None
        };
        // Effective path filter: `paths` (multi-pathspec) supersedes `path`
        // when non-empty (documented on LogFilter.paths). `follow` tracks ONE
        // path through renames, so it only ever applies to a single-path
        // walk: when several paths are in effect it is ignored (matching
        // git's single-path-only `--follow`), and the followed path then
        // moves out of `effective_paths` into `follow_path` so the loop
        // below never applies both.
        let mut effective_paths: Vec<String> =
            match filter.paths.as_deref().filter(|p| !p.is_empty()) {
                Some(paths) => paths.to_vec(),
                None if follow_path.is_some() => {
                    Vec::new() // single path + follow: handled by commit_follows_path
                }
                None => filter.path.clone().into_iter().collect(),
            };
        if filter.follow && effective_paths.len() == 1 {
            follow_path = Some(effective_paths.remove(0));
        }

        let mut commits: Vec<CommitInfo> = Vec::new();
        let mut next_cursor = None;
        // Pickaxe budget: a patch scan per candidate commit is ~2.6ms; cap
        // the examined count so huge-repo queries stay responsive (the FE
        // keeps streaming pages, so the budget applies per page request).
        let mut pickaxe_examined = 0usize;
        // Cancel checkpoints in both scan loops below (every
        // `LOG_CANCEL_EVERY_COMMITS` examined candidates).
        let mut examined_since_cancel_check = 0usize;
        // Buffer reused across the whole walk (author/committer haystack)
        // instead of reallocating per commit.
        let mut author_scratch = String::new();

        if stream_cap.is_some() {
            // Capped lookup (`LogFilter::limit`): walk lazily from the heads
            // and stop at the first `limit` matches. libgit2's TOPOLOGICAL
            // sort yields children before parents, so a single head comes
            // out first and the walk is dropped after one commit read.
            let mut walk = repo.revwalk()?;
            walk.set_sorting(git2::Sort::TOPOLOGICAL)?;
            for oid in &heads {
                walk.push(*oid)?;
            }
            // Same walk shaping as the topo path (task 1.13): hidden roots
            // never yield, and first-parent simplification keeps only the
            // first-parent chain. (No order cache here — the capped walk
            // is lazy and stops at the cap.)
            for oid in &excludes {
                walk.hide(*oid)?;
            }
            if filter.first_parent.unwrap_or(false) {
                walk.simplify_first_parent()?;
            }
            for oid in walk {
                examined_since_cancel_check += 1;
                if examined_since_cancel_check == LOG_CANCEL_EVERY_COMMITS {
                    examined_since_cancel_check = 0;
                    if log_cancelled(cancel) {
                        return Err(EngineError::Cancelled);
                    }
                }
                let commit = repo.find_commit(oid?)?;
                match predicates.matches(
                    repo,
                    filter,
                    &commit,
                    &mut follow_path,
                    &effective_paths,
                    &mut pickaxe_examined,
                    &mut author_scratch,
                    cancel,
                )? {
                    // Single page by contract: a budget-exhausted capped
                    // lookup returns what it has, without a cursor.
                    LogMatch::Budget => break,
                    LogMatch::Skip => continue,
                    LogMatch::Pass => {}
                }
                commits.push(commit_info(&commit, &refs.decos));
                if commits.len() >= limit {
                    break;
                }
            }
            return Ok((commits, None));
        }

        let order = order.expect("uncapped log walks carry a topological order");
        for (index, oid) in order.iter().copied().enumerate().skip(start) {
            examined_since_cancel_check += 1;
            if examined_since_cancel_check == LOG_CANCEL_EVERY_COMMITS {
                examined_since_cancel_check = 0;
                if log_cancelled(cancel) {
                    return Err(EngineError::Cancelled);
                }
            }
            let commit = repo.find_commit(oid)?;

            match predicates.matches(
                repo,
                filter,
                &commit,
                &mut follow_path,
                &effective_paths,
                &mut pickaxe_examined,
                &mut author_scratch,
                cancel,
            )? {
                LogMatch::Budget => {
                    // Budget exhausted: the caller resumes from the last
                    // examined commit, so the stream continues in a fresh
                    // page instead of silently dropping the rest of the
                    // walk. The cursor advances every page, so this stays
                    // finite.
                    next_cursor = Some(commit.id().to_string());
                    self.remember_log_cursor(&order, consumer, oid, index);
                    break;
                }
                LogMatch::Skip => continue,
                LogMatch::Pass => {}
            }

            commits.push(commit_info(&commit, &refs.decos));
            if commits.len() >= limit {
                // `commit_info` already built the sha; reuse it for the
                // cursor instead of hex-encoding the oid a second time.
                next_cursor = Some(commits.last().unwrap().sha.clone());
                self.remember_log_cursor(&order, consumer, oid, index);
                break;
            }
        }

        Ok((commits, next_cursor))
    }

    fn commit_message(&self, repo: &Repository, sha: &str) -> EngineResult<Option<String>> {
        let commit = match repo.revparse_single(sha) {
            Ok(obj) => match obj.peel_to_commit() {
                Ok(commit) => commit,
                // Resolvable but not a commit (blob/tree/tag without one).
                Err(_) => return Ok(None),
            },
            // Unknown sha/revision: `None`, not an error (the FE probes for
            // details of commits it already saw, which may be gone).
            Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some(
            commit
                .message()
                .unwrap_or_default()
                .trim_end_matches('\n')
                .to_owned(),
        ))
    }

    fn blame(
        &self,
        repo: &Repository,
        path: &str,
        query: &BlameQuery,
    ) -> EngineResult<Vec<BlameLine>> {
        let target_commit = match query.from.as_deref() {
            Some(spec) => Some(resolve_commit(repo, spec)?),
            None => {
                // Default target is HEAD (contract: "from commit-ish or HEAD").
                // On an unborn HEAD there is nothing to blame yet.
                repo.head().ok().and_then(|head| head.peel_to_commit().ok())
            }
        };
        let newest = target_commit.as_ref().map(|commit| commit.id());
        let oldest = match query.oldest.as_deref() {
            Some(spec) => Some(resolve_commit(repo, spec)?.id()),
            None => None,
        };

        // Blame maps hunks onto the *final* file; read that file's lines.
        // Checked BEFORE the (potentially slow) blame computation: refuse
        // to materialize unbounded files — a multi-GB blob must fail with
        // a clear error instead of freezing the UI. Same threshold and
        // error style as the repo_read_file IPC cap (shared constant).
        let content: Vec<u8> = match &target_commit {
            Some(commit) => {
                let tree = tree_of(commit)?;
                let entry = tree.get_path(Path::new(path)).map_err(|e| {
                    EngineError::Invalid(format!(
                        "`{path}` not found in `{}`: {e}",
                        query.from.as_deref().unwrap_or_default()
                    ))
                })?;
                if entry.kind() != Some(ObjectType::Blob) {
                    // Tree / gitlink entries keep the historical peel path
                    // (and its verbatim "not a blob" error).
                    let blob = entry.to_object(repo)?.peel_to_blob().map_err(|e| {
                        EngineError::Invalid(format!("`{path}` is not a blob: {e}"))
                    })?;
                    let len = blob.size() as u64;
                    if len > READ_FILE_MAX_BYTES {
                        return Err(blame_too_large(path, len));
                    }
                    blob.content().to_vec()
                } else {
                    // Blob per the tree entry: size straight from the ODB
                    // header, without decompressing an out-of-bounds body.
                    let len = repo.odb()?.read_header(entry.id())?.0 as u64;
                    if len > READ_FILE_MAX_BYTES {
                        return Err(blame_too_large(path, len));
                    }
                    repo.find_blob(entry.id())?.content().to_vec()
                }
            }
            None => {
                let workdir = repo
                    .workdir()
                    .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
                let full = workdir.join(path);
                if let Ok(meta) = std::fs::metadata(&full) {
                    if meta.len() > READ_FILE_MAX_BYTES {
                        return Err(blame_too_large(path, meta.len()));
                    }
                }
                std::fs::read(full)?
            }
        };

        // One blame run over the file with the query's filters; `oldest_bound`
        // overrides the query's bound (the ignore-revs pass re-runs with a
        // deeper bound each pass). Slices keep the hunk shape so the
        // ignore-revs pass can re-run and splice by final line range.
        let run_blame = |oldest_bound: Option<Oid>| -> EngineResult<Vec<BlameSlice>> {
            let mut opts = BlameOptions::new();
            if let Some(oid) = newest {
                opts.newest_commit(oid);
            }
            let bound = oldest_bound.or(oldest);
            if let Some(oid) = bound {
                opts.oldest_commit(oid);
            }
            if query.ignore_whitespace {
                opts.ignore_whitespace(true);
            }
            if query.first_parent {
                opts.first_parent(true);
            }
            let blame = repo.blame_file(Path::new(path), Some(&mut opts))?;
            Ok(blame.iter().map(blame_slice).collect())
        };

        // Decode once: the line count, the ignore-revs lookups and the
        // output texts all share this lossy view of the blob bytes.
        let decoded = String::from_utf8_lossy(&content);
        let mut lines: Vec<&str> = decoded.split('\n').collect();
        // `split('\n')` yields a trailing empty element for a
        // newline-ended file; drop it so line numbers line up.
        if content.ends_with(b"\n") {
            lines.pop();
        }
        let total_lines = lines.len();

        // Per-final-line attribution; filled from the first blame run, then
        // spliced by the ignore-revs pass.
        let mut origin: Vec<Option<BlameOrigin>> = vec![None; total_lines];
        for slice in run_blame(None)? {
            for i in 0..slice.lines {
                let idx = slice.final_start as usize - 1 + i;
                if let Some(slot) = origin.get_mut(idx) {
                    *slot = Some(BlameOrigin {
                        sha: slice.sha.clone(),
                        signature: slice.signature.clone(),
                        final_sha: slice.final_sha.clone(),
                        final_signature: slice.final_signature.clone(),
                        ignored: false,
                    });
                }
            }
        }

        // Ignore-revs post-filter (libgit2 has no --ignore-revs-file, and
        // its oldest_commit floor cannot exclude a mid-history commit). For
        // every line attributed to a listed commit I, blame the file AS IT
        // EXISTED AT I's first parent — a history that excludes I — and take
        // that run's attribution for the line (same line number: final-file
        // and parent-file coordinates line up for formatting-only commits,
        // which is what ignore files exist for). Lines beyond the parent's
        // file (content I genuinely added) keep I and are flagged `ignored`
        // so the FE can render "ignored commit". Each pass descends strictly
        // below the matched commit, so the loop terminates on its own; the
        // cap only guards pathological ignore files.
        if query.ignore_revs {
            let ignore = blame_ignore_set(repo);
            for _ in 0..64 {
                let Some(ignored_sha) = origin.iter().find_map(|o| {
                    o.as_ref()
                        .filter(|o| !o.ignored && ignore.contains(o.sha.as_str()))
                        .map(|o| o.sha.clone())
                }) else {
                    break;
                };
                let mark = |origin: &mut Vec<Option<BlameOrigin>>| {
                    for o in origin.iter_mut().flatten() {
                        if o.sha == ignored_sha {
                            o.ignored = true;
                        }
                    }
                };
                let Ok(oid) = Oid::from_str(&ignored_sha) else {
                    break;
                };
                let Ok(commit) = repo.find_commit(oid) else {
                    break; // listed but unreachable: keep the attribution
                };
                let Ok(parent_oid) = commit.parent_id(0) else {
                    mark(&mut origin); // root commit listed: nothing earlier
                    break;
                };
                let Ok(re_blame) = blame_at_newest(repo, path, parent_oid) else {
                    // path predates the parent's tree shape (added later):
                    // keep the attribution, flagged as ignored
                    mark(&mut origin);
                    continue;
                };

                // Re-attribute only the lines the ignored commit owns: a
                // 1-based `get_line` replaces the full-length parent
                // attribution vector this pass used to build. `None` =
                // the line does not exist in the parent's file (content
                // the ignored commit genuinely added) — keep the
                // attribution, flagged as ignored.
                for (idx, slot) in origin.iter_mut().enumerate() {
                    let owned = slot
                        .as_ref()
                        .is_some_and(|o| o.sha == ignored_sha && !o.ignored);
                    if !owned {
                        continue;
                    }
                    *slot = match re_blame.get_line(idx + 1) {
                        Some(hunk) => Some(BlameOrigin {
                            sha: hunk.orig_commit_id().to_string(),
                            signature: sig_opt_to_model(hunk.orig_signature()),
                            final_sha: hunk.final_commit_id().to_string(),
                            final_signature: sig_opt_to_model(hunk.final_signature()),
                            ignored: false,
                        }),
                        None => slot.clone().map(|mut o| {
                            o.ignored = true;
                            o
                        }),
                    };
                }
            }
        }

        // Consumed by move: the per-line attribution data was cloned once
        // per line when filling `origin`; moving it here skips the second
        // clone pass (line numbers ascend with the slots, so no sort).
        let mut out = Vec::with_capacity(total_lines);
        for (idx, origin_slot) in origin.into_iter().enumerate() {
            let Some(o) = origin_slot else { continue };
            let text = lines[idx].trim_end_matches('\r').to_owned();
            out.push(BlameLine {
                line_no: idx as u32 + 1,
                sha: o.sha,
                signature: o.signature,
                final_sha: o.final_sha,
                final_signature: o.final_signature,
                text,
                ignored: o.ignored,
            });
        }
        Ok(out)
    }

    fn blob(&self, repo: &Repository, side: &DiffSide, path: &str) -> EngineResult<Vec<u8>> {
        // Read-only lookup, but the same relative/`..`-free rules as the
        // workdir writers apply (shared `engine::paths` validation) so a
        // hostile path cannot even reach the tree/index lookup.
        let workdir = repo
            .workdir()
            .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
        validate_workdir_path(workdir, path)?;

        let guarded = |bytes: &[u8]| -> EngineResult<Vec<u8>> {
            let len = bytes.len() as u64;
            if len > READ_FILE_MAX_BYTES {
                return Err(blob_too_large(path, len));
            }
            Ok(bytes.to_vec())
        };

        match side {
            DiffSide::Worktree => {
                let full = workdir.join(Path::new(path));
                // A link out of the workdir is refused, not followed
                // (ADR 0020); one that stays inside reads its target.
                refuse_outside_symlink(workdir, &full, path).map_err(EngineError::Invalid)?;
                let meta = std::fs::metadata(&full).map_err(|_| {
                    EngineError::Invalid(format!("`{path}` not found in the working tree"))
                })?;
                if !meta.is_file() {
                    return Err(EngineError::Invalid(format!(
                        "`{path}` is not a regular file"
                    )));
                }
                if meta.len() > READ_FILE_MAX_BYTES {
                    return Err(blob_too_large(path, meta.len()));
                }
                std::fs::read(full)
                    .map_err(|e| EngineError::Invalid(format!("reading `{path}` failed: {e}")))
            }
            DiffSide::Index => {
                let index = repo.index()?;
                let entry = index.get_path(Path::new(path), 0).ok_or_else(|| {
                    EngineError::Invalid(format!("`{path}` not found in the index"))
                })?;
                // Size from the ODB header before decompressing the body.
                let len = repo.odb()?.read_header(entry.id)?.0 as u64;
                if len > READ_FILE_MAX_BYTES {
                    return Err(blob_too_large(path, len));
                }
                repo.find_blob(entry.id)
                    .map(|b| b.content().to_vec())
                    .map_err(Into::into)
            }
            DiffSide::Head | DiffSide::Commit(_) => {
                // None = unborn HEAD: nothing to read the blob from.
                let tree = side_tree(repo, side)?.ok_or_else(|| {
                    EngineError::Invalid(format!("`{path}` not found: side has no tree"))
                })?;
                let entry = tree.get_path(Path::new(path)).map_err(|e| {
                    EngineError::Invalid(format!("`{path}` not found in `{side:?}`: {e}"))
                })?;
                if entry.kind() != Some(ObjectType::Blob) {
                    // Tree / gitlink entries keep the historical peel path
                    // (and its verbatim "not a blob" error).
                    let blob = entry.to_object(repo)?.peel_to_blob().map_err(|e| {
                        EngineError::Invalid(format!("`{path}` is not a blob: {e}"))
                    })?;
                    return guarded(blob.content());
                }
                // Blob per the tree entry: size straight from the ODB
                // header, without decompressing an out-of-bounds body.
                let len = repo.odb()?.read_header(entry.id())?.0 as u64;
                if len > READ_FILE_MAX_BYTES {
                    return Err(blob_too_large(path, len));
                }
                repo.find_blob(entry.id())
                    .map(|b| b.content().to_vec())
                    .map_err(Into::into)
            }
        }
    }

    /// Worktree sides go through the workspace primitives (bounded head
    /// read, symlink containment); tree/index sides classify the blob.
    fn blob_info(&self, repo: &Repository, side: &DiffSide, path: &str) -> EngineResult<BlobInfo> {
        let workdir = repo
            .workdir()
            .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
        validate_workdir_path(workdir, path)?;
        if matches!(side, DiffSide::Worktree) {
            return crate::workspace::worktree_blob_info(workdir, path)
                .map_err(EngineError::Invalid);
        }
        let (id, mode) = side_entry_id(repo, side, path)?;
        if mode == GITLINK_MODE {
            return Err(EngineError::Invalid(format!(
                "`{path}` is a submodule (gitlink), not a file"
            )));
        }
        // Size from the ODB header, then the shared size rule: a blob over
        // the preview cap is never inflated just to name it.
        let len = repo.odb()?.read_header(id)?.0 as u64;
        if mode == LINK_MODE {
            let target = repo.find_blob(id)?.content().to_vec();
            return Ok(BlobInfo {
                size: len,
                kind: FileKind::Symlink,
                mime: filekind::SYMLINK_MIME.to_string(),
                link_target: Some(String::from_utf8_lossy(&target).into_owned()),
            });
        }
        let head = if len > READ_FILE_MAX_BYTES {
            Vec::new()
        } else {
            repo.find_blob(id)?.content().to_vec()
        };
        let classified = filekind::classify_sized(&head, len, Path::new(path));
        Ok(BlobInfo {
            size: len,
            kind: classified.kind,
            mime: classified.mime.to_string(),
            link_target: None,
        })
    }

    /// A stored blob has no libgit2 seek — a packed object inflates only
    /// whole — so the slice streams out of `git cat-file` instead: the
    /// pipe is drained for `offset` bytes, `length` bytes are taken, and
    /// the child is killed, whatever the blob's size (the hex prefix of
    /// an over-cap packed blob included). `git` missing or failing falls
    /// back to the capped whole read, which refuses over the cap.
    fn blob_range(
        &self,
        repo: &Repository,
        side: &DiffSide,
        path: &str,
        offset: u64,
        length: usize,
    ) -> EngineResult<Vec<u8>> {
        if matches!(side, DiffSide::Worktree) {
            let workdir = repo
                .workdir()
                .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
            validate_workdir_path(workdir, path)?;
            return crate::workspace::read_range_impl(workdir, path, offset, length)
                .map(|(slice, _)| slice)
                .map_err(EngineError::Invalid);
        }
        let (id, _mode) = side_entry_id(repo, side, path)?;
        let total = repo.odb()?.read_header(id)?.0 as u64;
        match blob_slice_via_cat_file(repo, id, total, offset, length) {
            Ok(slice) => Ok(slice),
            Err(_) if total <= READ_FILE_MAX_BYTES => {
                let content = repo.find_blob(id)?.content().to_vec();
                let start = offset.min(content.len() as u64) as usize;
                let end = start.saturating_add(length).min(content.len());
                Ok(content[start..end].to_vec())
            }
            Err(e) => Err(e),
        }
    }

    fn refs(&self, repo: &Repository) -> EngineResult<Vec<(String, String)>> {
        // Served from the same snapshot `log` uses: the peels run once per
        // ref-set change instead of on every panel refresh. `refs_cached`'s
        // raw pass resolves each reference through its full symbolic chain,
        // so the tips match what a `peel_to_commit()` per reference
        // produced. The raw pass still re-reads the refs every call, so a
        // moved ref misses the snapshot and re-peels.
        let entry = refs_cached(repo)?;
        let mut out: Vec<(String, String)> = entry
            .tips
            .iter()
            .map(|(name, oid)| {
                (
                    short_ref_name(name).unwrap_or(name.as_str()).to_owned(),
                    oid.to_string(),
                )
            })
            .collect();
        out.sort();
        Ok(out)
    }

    // ---------- M2: mutations — forwarded to engine/{mutations,branches,netops}.rs ----------

    fn stage(&self, repo: &Repository, req: &StageRequest) -> EngineResult<()> {
        self.stage_impl(repo, req)
    }

    fn stage_all(&self, repo: &Repository, unstage: bool) -> EngineResult<()> {
        self.stage_all_impl(repo, unstage)
    }

    fn discard(&self, repo: &Repository, targets: &[StageTarget]) -> EngineResult<()> {
        self.discard_impl(repo, targets)
    }

    fn discard_with_options(
        &self,
        repo: &Repository,
        targets: &[StageTarget],
        render: DiffRenderOptions,
    ) -> EngineResult<()> {
        self.discard_impl_with_options(repo, targets, render)
    }

    fn commit(&self, repo: &Repository, opts: &CommitOptions) -> EngineResult<String> {
        self.commit_impl(repo, opts)
    }

    fn signing_info(&self, repo: &Repository) -> EngineResult<SigningInfo> {
        self.signing_info_impl(repo)
    }

    fn hooks(&self, repo: &Repository) -> EngineResult<Vec<HookInfo>> {
        self.hooks_impl(repo)
    }

    fn branches(&self, repo: &Repository) -> EngineResult<Vec<BranchInfo>> {
        self.branches_impl(repo)
    }

    fn branch_create(
        &self,
        repo: &Repository,
        name: &str,
        from: Option<&str>,
        checkout: bool,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        self.branch_create_impl(repo, name, from, checkout, progress)
    }

    fn branch_switch(
        &self,
        repo: &Repository,
        name: &str,
        force: bool,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        self.branch_switch_impl(repo, name, force, progress)
    }

    fn checkout_commit(
        &self,
        repo: &Repository,
        sha: &str,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        self.commit_checkout_impl(repo, sha, progress)
    }

    fn branch_is_merged(&self, repo: &Repository, name: &str, into: &str) -> EngineResult<bool> {
        self.branch_is_merged_impl(repo, name, into)
    }

    fn merge_base(&self, repo: &Repository, a: &str, b: &str) -> EngineResult<Option<String>> {
        self.merge_base_impl(repo, a, b)
    }

    fn branch_delete(&self, repo: &Repository, name: &str, force: bool) -> EngineResult<()> {
        self.branch_delete_impl(repo, name, force)
    }

    fn branch_rename(&self, repo: &Repository, old: &str, new: &str) -> EngineResult<()> {
        self.branch_rename_impl(repo, old, new)
    }

    fn tag_create(
        &self,
        repo: &Repository,
        name: &str,
        target: Option<&str>,
        message: Option<&str>,
    ) -> EngineResult<()> {
        self.tag_create_impl(repo, name, target, message)
    }

    fn tag_delete(&self, repo: &Repository, name: &str) -> EngineResult<()> {
        self.tag_delete_impl(repo, name)
    }

    fn tag_list(&self, repo: &Repository) -> EngineResult<Vec<TagInfo>> {
        self.tags_impl(repo)
    }

    fn remote_branches(&self, repo: &Repository) -> EngineResult<Vec<RemoteBranchInfo>> {
        self.remote_branches_impl(repo)
    }

    fn branch_checkout_remote(
        &self,
        repo: &Repository,
        remote: &str,
        name: &str,
        new_local: Option<&str>,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<String> {
        self.branch_checkout_remote_impl(repo, remote, name, new_local, progress)
    }

    fn remotes(&self, repo: &Repository) -> EngineResult<Vec<RemoteInfo>> {
        self.remotes_impl(repo)
    }

    fn remote_add(&self, repo: &Repository, name: &str, url: &str) -> EngineResult<()> {
        self.remote_add_impl(repo, name, url)
    }

    fn remote_remove(&self, repo: &Repository, name: &str) -> EngineResult<()> {
        self.remote_remove_impl(repo, name)
    }

    fn remote_set_url(
        &self,
        repo: &Repository,
        name: &str,
        url: &str,
        push: bool,
    ) -> EngineResult<()> {
        self.remote_set_url_impl(repo, name, url, push)
    }

    fn fetch(
        &self,
        repo: &Repository,
        opts: &FetchOptions,
        progress: &mut dyn FnMut(FetchProgress),
    ) -> EngineResult<NetStats> {
        self.fetch_impl(repo, opts, progress)
    }

    fn pull(
        &self,
        repo: &Repository,
        opts: &PullOptions,
        progress: &mut dyn FnMut(FetchProgress),
    ) -> EngineResult<NetStats> {
        self.pull_impl(repo, opts, progress)
    }

    fn push(
        &self,
        repo: &Repository,
        opts: &PushOptions,
        progress: &mut dyn FnMut(PushProgress),
    ) -> EngineResult<NetStats> {
        self.push_impl(repo, opts, progress)
    }
}

// ---------------------------------------------------------------------------
// M12 tests: pickaxe -G (this file's other M12 work lives in signing.rs /
// bisect.rs so lanes never share an impl block).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod m12_pickaxe_tests {
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Repository, RepositoryInitOptions};

    use super::*;

    static ENGINE: Libgit2Engine = Libgit2Engine::new();

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("mygitui-pickaxe-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let dir = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }

    struct Fixture {
        repo: Repository,
        _dir: Option<TempDir>,
    }

    fn init_fixture(name: &str) -> Fixture {
        let dir = TempDir::new(name);
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(dir.path(), &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Pickaxe Test")?;
                c.set_str("user.email", "pickaxe@test.local")?;
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        Fixture {
            repo,
            _dir: Some(dir),
        }
    }

    fn commit_file(repo: &Repository, path: &str, content: &str, message: &str) -> String {
        let file = repo.workdir().unwrap().join(path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(file, content).expect("write file");
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add all");
        index.write().expect("write index");
        let tree_oid = index.write_tree().expect("write tree");
        let tree = repo.find_tree(tree_oid).expect("tree");
        let sig = repo.signature().expect("signature");
        let mut parents = Vec::new();
        if let Ok(head) = repo.head() {
            parents.push(head.peel_to_commit().expect("head commit"));
        }
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit")
            .to_string()
    }

    /// c1 base; c2 adds "alpha NEEDLE" to f.txt; c3 adds "NEEDLE" to a new
    /// g.txt (patch has no "alpha"); c4 edits the "alpha NEEDLE" line to
    /// "alpha NEEDLE v2" (removes the old line, adds a new one — the NEEDLE
    /// occurrence count is unchanged, 1 -> 1, so task 1.14's `-S` count
    /// semantics must NOT match c4, while `-G` still matches its lines).
    fn token_fixture(name: &str) -> (Fixture, [String; 4]) {
        let fx = init_fixture(name);
        let c1 = commit_file(&fx.repo, "f.txt", "one\ntwo\n", "c1 base");
        let c2 = commit_file(
            &fx.repo,
            "f.txt",
            "one\ntwo\nalpha NEEDLE\n",
            "c2 add token",
        );
        let c3 = commit_file(&fx.repo, "g.txt", "NEEDLE only\n", "c3 other file");
        let c4 = commit_file(
            &fx.repo,
            "f.txt",
            "one\ntwo\nalpha NEEDLE v2\n",
            "c4 edit token",
        );
        (fx, [c1, c2, c3, c4])
    }

    fn shas(commits: &[CommitInfo]) -> Vec<String> {
        commits.iter().map(|c| c.sha.clone()).collect()
    }

    #[test]
    fn pickaxe_regex_matches_only_patch_matching_commits() {
        let (fx, [c1, c2, _c3, c4]) = token_fixture("regex");

        // -G "alpha NEEDLE$": c2 added the line, c4 removed it; c3's patch
        // (g.txt) has no "alpha".
        let filter = LogFilter {
            pickaxe_regex: Some("(?m)alpha NEEDLE$".into()),
            ..Default::default()
        };
        let (commits, _) = ENGINE.log(&fx.repo, &filter, 100, None).expect("log");
        assert_eq!(
            shas(&commits),
            [c4.as_str(), c2.as_str()],
            "-G matches c2 and c4"
        );

        // The base commit touches nothing matching.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe_regex: Some("alpha".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(shas(&commits), [c4.as_str(), c2.as_str()]);
        let _ = c1;
    }

    #[test]
    fn pickaxe_regex_and_substring_intersect() {
        let (fx, [c1, c2, c3, c4]) = token_fixture("intersect");

        // -S alone (task 1.14 count semantics): commits whose patch changes
        // the NEEDLE occurrence count — c2 (0 -> 1) and c3 (0 -> 1). c4
        // edits "alpha NEEDLE" to "alpha NEEDLE v2" (1 -> 1): no match.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe: Some("NEEDLE".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(
            shas(&commits),
            [c3.as_str(), c2.as_str()],
            "-S count change"
        );

        // -S "NEEDLE" + -G "alpha" (both set: git requires both) = c2 only:
        // c3's NEEDLE patch never mentions alpha, and c4's alpha lines match
        // -G but its NEEDLE count is unchanged so -S rejects it.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe: Some("NEEDLE".into()),
                    pickaxe_regex: Some("alpha".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(shas(&commits), [c2.as_str()], "S+G intersection");
        let _ = (c1, c3, c4);
    }

    #[test]
    fn pickaxe_regex_invalid_pattern_fails_fast() {
        let (fx, _) = token_fixture("invalid");
        let filter = LogFilter {
            pickaxe_regex: Some("alpha(".into()),
            ..Default::default()
        };
        match ENGINE.log(&fx.repo, &filter, 10, None) {
            Err(EngineError::Invalid(msg)) => {
                assert!(msg.contains("invalid pickaxe regex"), "{msg}")
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    /// A pre-cancelled token (superseded stream) aborts the pickaxe page at
    /// the entry checkpoint with `EngineError::Cancelled` instead of
    /// running the scan to completion; a clear token runs the identical
    /// filter normally (task 0.9).
    #[test]
    fn pickaxe_log_pre_cancelled_returns_cancelled() {
        let (fx, [_c1, c2, c3, c4]) = token_fixture("cancelled");
        let filter = LogFilter {
            pickaxe: Some("NEEDLE".into()),
            ..Default::default()
        };

        match ENGINE.log_with_cancel(&fx.repo, &filter, 100, None, Some(&|| true)) {
            Err(EngineError::Cancelled) => {}
            other => panic!("expected EngineError::Cancelled, got {other:?}"),
        }

        let (commits, _) = ENGINE
            .log_with_cancel(&fx.repo, &filter, 100, None, Some(&|| false))
            .expect("clear token runs the pickaxe");
        // -S count semantics (task 1.14): c4 keeps the NEEDLE count at 1.
        assert_eq!(shas(&commits), [c3.as_str(), c2.as_str()]);
        let _ = c4;
    }

    #[test]
    fn pickaxe_regex_empty_pattern_is_ignored() {
        let (fx, [c1, c2, c3, c4]) = token_fixture("empty");
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe_regex: Some(String::new()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(
            shas(&commits),
            [c4.as_str(), c3.as_str(), c2.as_str(), c1.as_str()],
            "no filter applied"
        );
    }

    // -- task 1.14: correct pickaxe semantics -------------------------------

    /// `-S` pure move: c2 moves the NEEDLE line from the top of f.txt to the
    /// bottom (the patch removes and re-adds the same line: occurrence
    /// count 1 -> 1), so only c1 (which introduced the line, 0 -> 1) matches.
    /// The pre-1.14 any-line test would have matched c2 as well.
    #[test]
    fn pickaxe_s_pure_move_does_not_match() {
        let fx = init_fixture("s-move");
        let c1 = commit_file(&fx.repo, "f.txt", "NEEDLE\none\ntwo\n", "c1 base");
        let _c2 = commit_file(&fx.repo, "f.txt", "one\ntwo\nNEEDLE\n", "c2 move line");

        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe: Some("NEEDLE".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(
            shas(&commits),
            [c1.as_str()],
            "-S matches only the commit that changed the occurrence count"
        );
    }

    /// `-S` count change: c2 edits 1 -> 2 occurrences (match), c3 edits the
    /// line keeping 2 occurrences (no match), c4 removes both (match).
    #[test]
    fn pickaxe_s_matches_occurrence_count_changes() {
        let fx = init_fixture("s-count");
        let c1 = commit_file(&fx.repo, "f.txt", "token\n", "c1 base");
        let c2 = commit_file(&fx.repo, "f.txt", "token token\n", "c2 double");
        let _c3 = commit_file(&fx.repo, "f.txt", "token token edited\n", "c3 reword");
        let c4 = commit_file(&fx.repo, "f.txt", "other\n", "c4 remove");

        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe: Some("token".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(
            shas(&commits),
            [c4.as_str(), c2.as_str(), c1.as_str()],
            "-S matches count changes only (c3 keeps 2 -> 2)"
        );
    }

    /// `-G` is per-line (task 1.14): `beta$` (no `(?m)`) matches c2's added
    /// `beta` line even though it is not at the end of the patch buffer,
    /// and a cross-line pattern `(?s)one\ntwo` matches nothing (the old
    /// concatenated-buffer match would have hit c3).
    #[test]
    fn pickaxe_g_matches_per_line_not_concatenated_buffer() {
        let fx = init_fixture("g-per-line");
        let _c1 = commit_file(&fx.repo, "f.txt", "x\n", "c1 base");
        let c2 = commit_file(&fx.repo, "f.txt", "x\nbeta\ngamma\n", "c2 beta");
        let _c3 = commit_file(
            &fx.repo,
            "f.txt",
            "x\nbeta\ngamma\none\ntwo\n",
            "c3 one two",
        );

        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe_regex: Some("beta$".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(shas(&commits), [c2.as_str()], "anchored per-line -G match");

        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe_regex: Some("(?s)one\ntwo".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert!(
            commits.is_empty(),
            "-G must not span lines: {:?}",
            shas(&commits)
        );

        // Sanity: a plain per-line pattern still finds c3's added lines.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    pickaxe_regex: Some("^two$".into()),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(shas(&commits), [_c3.as_str()]);
    }

    // -- multi-pathspec log filter (Phase 5 item 47) ------------------------

    /// The token fixture commits alternate files: c1/c2/c4 touch `f.txt`,
    /// c3 touches `g.txt` — exactly the either/or shape a two-path filter
    /// needs.
    #[test]
    fn log_two_path_filter_returns_commits_touching_either() {
        let (fx, [c1, c2, c3, c4]) = token_fixture("multi-path");

        // Single path still narrows to its own commits.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    paths: Some(vec!["g.txt".into()]),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(shas(&commits), [c3.as_str()], "g.txt only: c3");

        // Two pathspecs: the union, newest first.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    paths: Some(vec!["f.txt".into(), "g.txt".into()]),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(
            shas(&commits),
            [c4.as_str(), c3.as_str(), c2.as_str(), c1.as_str()],
            "either path matches"
        );

        // `paths` supersedes `path` when both are set.
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    path: Some("f.txt".into()),
                    paths: Some(vec!["g.txt".into()]),
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(shas(&commits), [c3.as_str()], "paths wins over path");
    }

    /// Documented choice (LogFilter.follow): rename following is
    /// single-path-only — with several paths in effect `follow` is ignored
    /// and the walk degrades to a plain either-or pathspec match.
    #[test]
    fn log_multi_path_ignores_follow() {
        let (fx, [c1, c2, c3, c4]) = token_fixture("multi-follow");
        let (commits, _) = ENGINE
            .log(
                &fx.repo,
                &LogFilter {
                    paths: Some(vec!["f.txt".into(), "g.txt".into()]),
                    follow: true, // must NOT derail the multi-path walk
                    ..Default::default()
                },
                100,
                None,
            )
            .expect("log");
        assert_eq!(
            shas(&commits),
            [c4.as_str(), c3.as_str(), c2.as_str(), c1.as_str()],
            "same result as without follow"
        );
        let _ = (c1, c2, c3, c4);
    }

    /// Blame refuses to materialize a file above the shared repo_read_file
    /// IPC cap (committed blob and unborn-HEAD workdir file) instead of
    /// reading unbounded bytes.
    #[test]
    fn blame_refuses_oversized_files() {
        let oversized = READ_FILE_MAX_BYTES + 1;

        // Committed blob above the cap (HEAD is the default blame target).
        let fx = init_fixture("blame-cap");
        commit_file(&fx.repo, "small.txt", "one\ntwo\n", "c1 base");
        let lines = ENGINE
            .blame(&fx.repo, "small.txt", &BlameQuery::default())
            .expect("small file blames");
        assert_eq!(lines.len(), 2);
        let big = fx.repo.workdir().unwrap().join("big.bin");
        std::fs::write(&big, vec![b'x'; oversized as usize]).expect("write big file");
        // Stage + commit the big file WITHOUT rewriting it (commit_file
        // would overwrite the content under test).
        {
            let mut index = fx.repo.index().expect("index");
            index.add_path(Path::new("big.bin")).expect("add big");
            index.write().expect("write index");
            let tree = fx
                .repo
                .find_tree(index.write_tree().expect("tree"))
                .expect("tree");
            let sig = fx.repo.signature().expect("signature");
            let parent = fx.repo.head().unwrap().peel_to_commit().unwrap();
            fx.repo
                .commit(Some("HEAD"), &sig, &sig, "c2 big file", &tree, &[&parent])
                .expect("commit");
        }
        match ENGINE.blame(&fx.repo, "big.bin", &BlameQuery::default()) {
            Err(EngineError::Invalid(msg)) => {
                assert!(msg.contains("blame limit"), "{msg}");
                assert!(msg.contains("32 MB"), "{msg}");
            }
            other => panic!("expected Invalid for oversized blob, got {other:?}"),
        }

        // Workdir arm: unborn HEAD (no commits) reads the file from disk.
        let fx2 = init_fixture("blame-cap-unborn");
        let big2 = fx2.repo.workdir().unwrap().join("big.bin");
        std::fs::write(&big2, vec![b'x'; oversized as usize]).expect("write big file");
        match ENGINE.blame(&fx2.repo, "big.bin", &BlameQuery::default()) {
            Err(EngineError::Invalid(msg)) => assert!(msg.contains("blame limit"), "{msg}"),
            other => panic!("expected Invalid for oversized workdir file, got {other:?}"),
        }
        let _ = std::fs::remove_file(&big);
        let _ = std::fs::remove_file(&big2);
    }
}

// ===== perf: R11 / R9 — dense-index topo parity, log-order LRU =====

#[cfg(test)]
mod perf_parity_tests {
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Repository, RepositoryInitOptions};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("mygitui-topo-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let dir = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }

    fn init_repo(name: &str) -> (TempDir, Repository) {
        let dir = TempDir::new(name);
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(dir.path(), &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Topo Test")?;
                c.set_str("user.email", "topo@test.local")?;
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        (dir, repo)
    }

    fn commit_file(
        repo: &Repository,
        path: &str,
        content: &str,
        message: &str,
        extra_parents: &[String],
    ) -> String {
        let file = repo.workdir().unwrap().join(path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(file, content).expect("write file");
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add all");
        index.write().expect("write index");
        let tree_oid = index.write_tree().expect("write tree");
        let tree = repo.find_tree(tree_oid).expect("tree");
        let sig = repo.signature().expect("signature");
        let mut parents = Vec::new();
        if let Ok(head) = repo.head() {
            parents.push(head.peel_to_commit().expect("head commit"));
        }
        for spec in extra_parents {
            let commit = repo
                .revparse_single(spec)
                .expect("extra parent")
                .peel_to_commit()
                .expect("extra parent commit");
            parents.push(commit);
        }
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit")
            .to_string()
    }

    /// The oid-keyed topological order, kept verbatim as the reference the
    /// dense-index rewrite must match byte for byte.
    fn topo_order_reference(repo: &Repository, heads: &[Oid]) -> EngineResult<Vec<Oid>> {
        let mut walk = repo.revwalk()?;
        for oid in heads {
            walk.push(*oid)?;
        }
        let mut parents_of: HashMap<Oid, Box<[Oid]>> = HashMap::with_capacity(heads.len());
        for oid in walk {
            let oid = oid?;
            let commit = repo.find_commit(oid)?;
            parents_of.insert(oid, commit.parent_ids().collect());
        }

        let mut indegree: HashMap<Oid, u32> = HashMap::with_capacity(parents_of.len());
        for parents in parents_of.values() {
            for parent in parents.iter() {
                *indegree.entry(*parent).or_insert(0) += 1;
            }
        }

        let mut ready_heads: Vec<(i64, Oid)> = heads
            .iter()
            .map(|oid| {
                let when = repo
                    .find_commit(*oid)
                    .map(|c| c.committer().when().seconds())
                    .unwrap_or(i64::MIN);
                (when, *oid)
            })
            .collect();
        ready_heads.sort_unstable_by_key(|&(when, _)| std::cmp::Reverse(when));
        let mut ready: Vec<Oid> = ready_heads
            .into_iter()
            .rev()
            .map(|(_, oid)| oid)
            .filter(|oid| indegree.get(oid).is_none_or(|d| *d == 0))
            .collect();

        let mut ordered: Vec<Oid> = Vec::with_capacity(parents_of.len());
        while let Some(oid) = ready.pop() {
            ordered.push(oid);
            if let Some(parents) = parents_of.get(&oid) {
                for parent in parents.iter() {
                    let Some(degree) = indegree.get_mut(parent) else {
                        continue;
                    };
                    *degree -= 1;
                    if *degree == 0 {
                        indegree.remove(parent);
                        ready.push(*parent);
                    }
                }
            }
        }
        Ok(ordered)
    }

    /// Three lines of development, two merges and one octopus merge — the
    /// tie-breaking shape (committer-time-sorted heads, LIFO parent stack,
    /// parents pushed in order) both implementations must reproduce.
    #[test]
    fn topo_order_matches_the_oid_keyed_reference_on_merge_heavy_graphs() {
        let (_dir, repo) = init_repo("octopus");
        let m1 = commit_file(&repo, "main.txt", "m1\n", "m1", &[]);
        let m2 = commit_file(&repo, "main.txt", "m2\n", "m2", &[]);
        let f1 = commit_file(&repo, "feat.txt", "f1\n", "f1", std::slice::from_ref(&m1));
        let f2 = commit_file(&repo, "feat.txt", "f2\n", "f2", std::slice::from_ref(&f1));
        let s1 = commit_file(&repo, "side.txt", "s1\n", "s1", std::slice::from_ref(&m2));
        let t1 = commit_file(&repo, "third.txt", "t1\n", "t1", std::slice::from_ref(&m1));
        let merge1 = commit_file(
            &repo,
            "main.txt",
            "merged\n",
            "merge m2+f2",
            std::slice::from_ref(&f2),
        );
        let merge2 = commit_file(
            &repo,
            "main.txt",
            "octopus\n",
            "octopus merge",
            &[s1.clone(), t1.clone()],
        );
        let u1 = commit_file(&repo, "u.txt", "u1\n", "u1", std::slice::from_ref(&s1));
        let merge3 = commit_file(
            &repo,
            "main.txt",
            "last\n",
            "merge u",
            std::slice::from_ref(&u1),
        );

        let heads_of = |specs: &[&str]| -> Vec<Oid> {
            specs
                .iter()
                .map(|s| {
                    repo.revparse_single(s)
                        .expect("head")
                        .peel_to_commit()
                        .expect("commit")
                        .id()
                })
                .collect()
        };
        for specs in [
            vec!["HEAD"],
            vec!["HEAD", &u1],
            vec!["HEAD", &m1],
            vec![&m1, "HEAD"], // flipped order exercises the head sort
            vec!["HEAD", &s1],
            vec!["HEAD", &f2],
            vec!["HEAD", &u1, &t1, &f2],
        ] {
            let heads = heads_of(&specs);
            let dense = topo_order(&repo, &heads, &[], false, None).expect("dense topo");
            let reference = topo_order_reference(&repo, &heads).expect("reference topo");
            assert_eq!(
                dense.len(),
                reference.len(),
                "same reachability for {specs:?}"
            );
            assert_eq!(dense, reference, "byte-identical order for heads {specs:?}");
        }
        let _ = (merge1, merge2, merge3);
    }

    /// The log-order cache keeps four orders (one per concurrent view) and
    /// evicts the least recently used.
    #[test]
    fn log_order_cache_is_a_bounded_lru() {
        let engine = Libgit2Engine::new();
        let repo_path = Path::new("/tmp/mygitui-log-order-lru");
        let oid = |n: u8| Oid::from_bytes(&[n; 20]).expect("oid");
        let heads = |n: u8| vec![oid(n)];
        let order = |n: u8| Arc::new(vec![oid(n)]);

        for n in 1..=4 {
            engine.store_log_order(repo_path, &heads(n), &[], false, order(n));
        }
        // A hit bumps the entry to most-recently-used.
        assert!(engine
            .cached_log_order(repo_path, &heads(1), &[], false, "default")
            .is_some());
        // Capacity exceeded: the LRU entry (2) goes, not the bumped 1.
        engine.store_log_order(repo_path, &heads(5), &[], false, order(5));
        assert!(engine
            .cached_log_order(repo_path, &heads(2), &[], false, "default")
            .is_none());
        for n in [1u8, 3, 4, 5] {
            assert!(
                engine
                    .cached_log_order(repo_path, &heads(n), &[], false, "default")
                    .is_some(),
                "entry {n} still cached"
            );
        }

        // The cursor lands on the order it belongs to (Arc identity), and
        // is keyed by consumer (task 2.6): another consumer on the same
        // order sees no cursor (its page falls back to the position
        // scan), and paging as that consumer does not clobber this one.
        let kept = order(6);
        engine.store_log_order(repo_path, &heads(6), &[], false, kept.clone());
        engine.remember_log_cursor(&kept, "log:history", oid(9), 7);
        let hit = engine
            .cached_log_order(repo_path, &heads(6), &[], false, "log:history")
            .expect("hit");
        assert_eq!(hit.last_cursor, Some((oid(9), 7)));
        assert!(Arc::ptr_eq(&hit.order, &kept));
        let other = engine
            .cached_log_order(repo_path, &heads(6), &[], false, "log:popout-history")
            .expect("hit");
        assert_eq!(other.last_cursor, None, "popout has paged nothing yet");
        engine.remember_log_cursor(&kept, "log:popout-history", oid(8), 3);
        assert_eq!(
            engine
                .cached_log_order(repo_path, &heads(6), &[], false, "log:history")
                .expect("hit")
                .last_cursor,
            Some((oid(9), 7)),
            "popout paging must not evict the main-history cursor"
        );
        assert_eq!(
            engine
                .cached_log_order(repo_path, &heads(6), &[], false, "log:popout-history")
                .expect("hit")
                .last_cursor,
            Some((oid(8), 3))
        );
    }

    /// The per-consumer cursor map is bounded at
    /// [`LOG_CURSOR_MAX_CONSUMERS`] with least-recently-paged eviction,
    /// and an empty consumer id folds into `"default"` (task 2.6).
    #[test]
    fn consumer_cursors_are_bounded_lru_and_default_folded() {
        let oid = |n: u8| Oid::from_bytes(&[n; 20]).expect("oid");
        let mut cursors = ConsumerCursors::default();
        for n in 0..LOG_CURSOR_MAX_CONSUMERS {
            cursors.put(&format!("c{n}"), (oid(n as u8 + 1), n));
        }
        // Refreshing c0 makes it most-recent, so the next new consumer
        // evicts c1 (now the oldest), not c0.
        cursors.put("c0", (oid(99), 0));
        cursors.put("newcomer", (oid(42), 1));
        assert_eq!(cursors.get("c0"), Some((oid(99), 0)));
        assert_eq!(cursors.get("c1"), None, "oldest consumer evicted");
        assert_eq!(cursors.get("newcomer"), Some((oid(42), 1)));
        assert_eq!(
            cursors.entries.len(),
            LOG_CURSOR_MAX_CONSUMERS,
            "bound holds"
        );
        // Empty folds into the default key both ways.
        cursors.put("", (oid(7), 7));
        assert_eq!(cursors.get("default"), Some((oid(7), 7)));
        assert_eq!(cursors.get(""), Some((oid(7), 7)));
    }

    /// Two consumers paging the SAME heads alternately (main history +
    /// popout) each resume from their own cursor slot: pages are correct
    /// throughout, and the stored per-consumer cursors prove the O(1)
    /// `resume_index` hit is what each following page resolves through
    /// (task 2.6 — with the old single slot, the second consumer's page
    /// overwrote the first's cursor on every alternation).
    #[test]
    fn interleaved_consumers_resume_from_their_own_cursors() {
        let (_dir, repo) = init_repo("cursor-interleave");
        // c1..=c10 oldest→newest; the walk order is newest-first.
        let shas: Vec<String> = (1..=10)
            .map(|i| {
                commit_file(
                    &repo,
                    "f.txt",
                    &format!("content {i}\n"),
                    &format!("c{i}"),
                    &[],
                )
            })
            .collect();
        let newest_first: Vec<&str> = shas.iter().rev().map(String::as_str).collect();
        let engine = Libgit2Engine::new();
        let filter = LogFilter::default();

        // Alternate page-sized-asymmetric walks: main 3 at a time,
        // popout 2 at a time, same heads, strictly interleaved.
        let mut main_seen: Vec<String> = Vec::new();
        let mut popout_seen: Vec<String> = Vec::new();
        let mut main_cursor: Option<String> = None;
        let mut popout_cursor: Option<String> = None;
        let mut main_done = false;
        let mut popout_done = false;
        while !(main_done && popout_done) {
            if !main_done {
                let (page, next) = engine
                    .log_for_consumer(
                        &repo,
                        &filter,
                        3,
                        main_cursor.as_deref(),
                        "log:history",
                        None,
                    )
                    .expect("main page");
                main_seen.extend(page.iter().map(|c| c.sha.clone()));
                main_done = next.is_none();
                main_cursor = next;
            }
            if !popout_done {
                let (page, next) = engine
                    .log_for_consumer(
                        &repo,
                        &filter,
                        2,
                        popout_cursor.as_deref(),
                        "log:popout-history",
                        None,
                    )
                    .expect("popout page");
                popout_seen.extend(page.iter().map(|c| c.sha.clone()));
                popout_done = next.is_none();
                popout_cursor = next;
            }
        }
        assert_eq!(main_seen, newest_first, "main walk is complete + ordered");
        assert_eq!(
            popout_seen, newest_first,
            "popout walk is complete + ordered"
        );

        // O(1)-resume evidence: each consumer's slot holds its own last
        // full-page oid (main paged 3+3+3+1 — recorded at c2; popout
        // paged 2×5 — recorded at c1), NOT whichever consumer paged
        // most recently overall — the single-slot bug this replaces.
        let head_oid = Oid::from_str(shas.last().expect("head")).expect("head oid");
        let main_hit = engine
            .cached_log_order(repo.path(), &[head_oid], &[], false, "log:history")
            .expect("order cached");
        let popout_hit = engine
            .cached_log_order(repo.path(), &[head_oid], &[], false, "log:popout-history")
            .expect("order cached");
        assert_eq!(main_hit.order.len(), 10);
        assert_eq!(
            main_hit.last_cursor,
            Some((Oid::from_str(&shas[1]).expect("c2 oid"), 8)),
            "main slot is its own last full page (c2), not popout's"
        );
        assert_eq!(
            popout_hit.last_cursor,
            Some((Oid::from_str(&shas[0]).expect("c1 oid"), 9)),
            "popout slot is its own last full page (c1)"
        );
        assert!(main_hit.last_cursor.is_some(), "main slot recorded");
        assert!(popout_hit.last_cursor.is_some(), "popout slot recorded");
        // The recorded (oid, index) pairs are self-consistent: the oid
        // sits at the recorded index in the shared order — exactly what
        // `resume_index`'s O(1) branch validates before trusting them.
        for hit in [&main_hit, &popout_hit] {
            let (oid, index) = hit.last_cursor.expect("recorded cursor");
            assert_eq!(hit.order.get(index), Some(&oid));
        }
    }
}

// ===== task 1.13: history filter parity (batch 1) =====

#[cfg(test)]
mod log_filter_parity_tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Oid, Repository, RepositoryInitOptions, Signature, Time};

    use super::*;

    static ENGINE: Libgit2Engine = Libgit2Engine::new();

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("mygitui-logfilter-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let dir = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }

    struct Fixture {
        repo: Repository,
        _dir: Option<TempDir>,
    }

    fn init_fixture(name: &str) -> Fixture {
        let dir = TempDir::new(name);
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(dir.path(), &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Filter Test")?;
                c.set_str("user.email", "filter@test.local")?;
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        Fixture {
            repo,
            _dir: Some(dir),
        }
    }

    fn sig(name: &'static str, email: &'static str, ts: i64) -> Signature<'static> {
        Signature::new(name, email, &Time::new(ts, 0)).expect("signature")
    }

    /// Commit exactly `files` (the known fixture file set) on `update_ref`
    /// with explicit parents/signatures — the workdir index is cleared and
    /// re-staged per commit so absent files stay absent.
    #[allow(clippy::too_many_arguments)]
    fn commit_files(
        repo: &Repository,
        update_ref: &str,
        files: &[(&str, &str)],
        parents: &[Oid],
        message: &str,
        author: &Signature,
        committer: &Signature,
    ) -> String {
        let workdir = repo.workdir().expect("workdir");
        for known in ["f.txt", "main.txt", "feat.txt"] {
            if !files.iter().any(|(p, _)| *p == known) {
                let _ = std::fs::remove_file(workdir.join(known));
            }
        }
        for (path, content) in files {
            std::fs::write(workdir.join(path), content).expect("write fixture file");
        }
        let mut index = repo.index().expect("index");
        index.clear().expect("clear index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add all");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("tree");
        let parent_commits: Vec<Commit<'_>> = parents
            .iter()
            .map(|oid| repo.find_commit(*oid).expect("parent"))
            .collect();
        let parent_refs: Vec<&Commit<'_>> = parent_commits.iter().collect();
        repo.commit(
            Some(update_ref),
            author,
            committer,
            message,
            &tree,
            &parent_refs,
        )
        .expect("commit")
        .to_string()
    }

    /// Merge-heavy fixture: c1 base on main; cmain on main (committer Carol,
    /// author Alice); cfeat1 -> cfeat2 on `feature` (branched from c1);
    /// merge of feature into main. Returns [c1, cmain, cfeat1, cfeat2, merge].
    fn merge_fixture(name: &str) -> (Fixture, [String; 5]) {
        let fx = init_fixture(name);
        let ts = 1_700_000_000;
        let alice = sig("Alice Author", "alice@test.local", ts);
        let carol = sig("Carol Committer", "carol@test.local", ts);
        let c1 = commit_files(
            &fx.repo,
            "refs/heads/main",
            &[("f.txt", "base\n")],
            &[],
            "base commit",
            &alice,
            &alice,
        );
        let cmain = commit_files(
            &fx.repo,
            "refs/heads/main",
            &[("f.txt", "base\n"), ("main.txt", "main work\n")],
            &[Oid::from_str(&c1).unwrap()],
            "main work",
            &alice,
            &carol,
        );
        let cfeat1 = commit_files(
            &fx.repo,
            "refs/heads/feature",
            &[("f.txt", "base\n"), ("feat.txt", "feature one\n")],
            &[Oid::from_str(&c1).unwrap()],
            "feature one",
            &alice,
            &alice,
        );
        let cfeat2 = commit_files(
            &fx.repo,
            "refs/heads/feature",
            &[
                ("f.txt", "base\n"),
                ("feat.txt", "feature one\nfeature two\n"),
            ],
            &[Oid::from_str(&cfeat1).unwrap()],
            "feature two",
            &alice,
            &alice,
        );
        let merge = commit_files(
            &fx.repo,
            "refs/heads/main",
            &[
                ("f.txt", "base\n"),
                ("main.txt", "main work\n"),
                ("feat.txt", "feature one\nfeature two\n"),
            ],
            &[
                Oid::from_str(&cmain).unwrap(),
                Oid::from_str(&cfeat2).unwrap(),
            ],
            "Merge branch 'feature'",
            &alice,
            &alice,
        );
        (fx, [c1, cmain, cfeat1, cfeat2, merge])
    }

    fn log_shas(repo: &Repository, filter: &LogFilter) -> Vec<String> {
        let (commits, _) = ENGINE.log(repo, filter, 100, None).expect("log");
        commits.iter().map(|c| c.sha.clone()).collect()
    }

    fn as_set(shas: &[String]) -> HashSet<&str> {
        shas.iter().map(String::as_str).collect()
    }

    #[test]
    fn first_parent_excludes_side_branch_commits() {
        let (fx, [c1, cmain, cfeat1, cfeat2, merge]) = merge_fixture("first-parent");
        let plain = LogFilter {
            refs: vec![merge.clone()],
            ..Default::default()
        };
        assert_eq!(log_shas(&fx.repo, &plain).len(), 5, "sanity: full walk");

        let filter = LogFilter {
            first_parent: Some(true),
            ..plain.clone()
        };
        assert_eq!(
            log_shas(&fx.repo, &filter),
            [merge.as_str(), cmain.as_str(), c1.as_str()],
            "first-parent chain only: merge -> main -> base"
        );
        let _ = (cfeat1, cfeat2);
    }

    #[test]
    fn merges_only_and_no_merges() {
        let (fx, [c1, cmain, cfeat1, cfeat2, merge]) = merge_fixture("merge-mode");
        let base = LogFilter {
            refs: vec![merge.clone()],
            ..Default::default()
        };
        let merges = LogFilter {
            merge_mode: Some(MergeMode::Merges),
            ..base.clone()
        };
        assert_eq!(log_shas(&fx.repo, &merges), [merge.as_str()]);

        let no_merges = LogFilter {
            merge_mode: Some(MergeMode::NoMerges),
            ..base
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &no_merges)),
            [
                c1.as_str(),
                cmain.as_str(),
                cfeat1.as_str(),
                cfeat2.as_str()
            ]
            .into_iter()
            .collect::<HashSet<_>>()
        );
    }

    #[test]
    fn exclude_refs_hide_reachable_subtree() {
        let (fx, [_c1, cmain, cfeat1, cfeat2, merge]) = merge_fixture("exclude-refs");
        // By branch name: the whole feature side disappears INCLUDING the
        // shared base c1 — git's `B ^A` hides A's entire reachable set,
        // and c1 is reachable from `feature`.
        let by_name = LogFilter {
            refs: vec![merge.clone()],
            exclude_refs: Some(vec!["feature".into()]),
            ..Default::default()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &by_name)),
            [merge.as_str(), cmain.as_str()]
                .into_iter()
                .collect::<HashSet<_>>()
        );
        // By sha: hiding cmain also hides its ancestor c1.
        let by_sha = LogFilter {
            refs: vec![merge.clone()],
            exclude_refs: Some(vec![cmain.clone()]),
            ..Default::default()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &by_sha)),
            [merge.as_str(), cfeat1.as_str(), cfeat2.as_str()]
                .into_iter()
                .collect::<HashSet<_>>()
        );
    }

    #[test]
    fn invert_grep_flips_text_and_regex_matches() {
        let (fx, [c1, cmain, cfeat1, cfeat2, merge]) = merge_fixture("invert");
        let base = LogFilter {
            refs: vec![merge.clone()],
            text: Some("main work".into()),
            ..Default::default()
        };
        assert_eq!(log_shas(&fx.repo, &base), [cmain.as_str()]);

        let inverted = LogFilter {
            invert_grep: Some(true),
            ..base.clone()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &inverted)),
            [
                c1.as_str(),
                cfeat1.as_str(),
                cfeat2.as_str(),
                merge.as_str()
            ]
            .into_iter()
            .collect::<HashSet<_>>(),
            "invert keeps every non-matching commit"
        );

        let regex_inverted = LogFilter {
            text: Some("^main".into()),
            regex: true,
            invert_grep: Some(true),
            ..LogFilter {
                refs: vec![merge.clone()],
                ..Default::default()
            }
        };
        assert!(
            !log_shas(&fx.repo, &regex_inverted).contains(&cmain),
            "regex + invert also drops the matching commit"
        );
        let _ = regex_inverted;
    }

    #[test]
    fn committer_filter_matches_committer_signature() {
        let (fx, [c1, cmain, cfeat1, cfeat2, merge]) = merge_fixture("committer");
        let by_email = LogFilter {
            refs: vec![merge.clone()],
            committer: Some("carol@test".into()),
            ..Default::default()
        };
        assert_eq!(log_shas(&fx.repo, &by_email), [cmain.as_str()]);

        // Case-insensitive substring (git --committer parity with --author).
        let by_name = LogFilter {
            committer: Some("CAROL".into()),
            ..by_email
        };
        assert_eq!(log_shas(&fx.repo, &by_name), [cmain.as_str()]);

        let alice = LogFilter {
            refs: vec![merge.clone()],
            committer: Some("alice".into()),
            ..Default::default()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &alice)),
            [
                c1.as_str(),
                cfeat1.as_str(),
                cfeat2.as_str(),
                merge.as_str()
            ]
            .into_iter()
            .collect::<HashSet<_>>(),
            "cmain's committer is Carol; everyone else's is Alice"
        );
    }

    #[test]
    fn regex_case_insensitive_flag() {
        let (fx, [_c1, cmain, _cf1, _cf2, merge]) = merge_fixture("regex-ci");
        let sensitive = LogFilter {
            refs: vec![merge.clone()],
            text: Some("MAIN WORK".into()),
            regex: true,
            ..Default::default()
        };
        assert!(
            log_shas(&fx.repo, &sensitive).is_empty(),
            "case-sensitive regex does not match"
        );
        let insensitive = LogFilter {
            regex_case_insensitive: Some(true),
            ..sensitive
        };
        assert_eq!(log_shas(&fx.repo, &insensitive), [cmain.as_str()]);
    }

    /// `author_date`: c2's author time (2020) predates the bound while its
    /// committer time (2023) passes it — the two clocks must diverge.
    #[test]
    fn author_date_uses_author_clock() {
        let fx = init_fixture("author-date");
        let old = 1_600_000_000; // 2020
        let new = 1_700_000_000; // 2023
        let bound = 1_650_000_000;
        let old_sig = |name: &'static str, email: &'static str| sig(name, email, old);
        let new_sig = |name: &'static str, email: &'static str| sig(name, email, new);
        let alice_old = old_sig("Alice Author", "alice@test.local");
        let alice_new = new_sig("Alice Author", "alice@test.local");
        let c1 = commit_files(
            &fx.repo,
            "refs/heads/main",
            &[("f.txt", "one\n")],
            &[],
            "c1 old",
            &alice_old,
            &alice_old,
        );
        let c2 = commit_files(
            &fx.repo,
            "refs/heads/main",
            &[("f.txt", "two\n")],
            &[Oid::from_str(&c1).unwrap()],
            "c2 divergent",
            &alice_old,
            &alice_new,
        );
        let c3 = commit_files(
            &fx.repo,
            "refs/heads/main",
            &[("f.txt", "three\n")],
            &[Oid::from_str(&c2).unwrap()],
            "c3 new",
            &alice_new,
            &alice_new,
        );

        // After-bound: committer clock keeps c2, author clock drops it.
        let after = LogFilter {
            refs: vec![c3.clone()],
            after_unix: Some(bound),
            ..Default::default()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &after)),
            [c2.as_str(), c3.as_str()]
                .into_iter()
                .collect::<HashSet<_>>()
        );
        let after_author = LogFilter {
            author_date: Some(true),
            ..after.clone()
        };
        assert_eq!(log_shas(&fx.repo, &after_author), [c3.as_str()]);

        // Before-bound: mirror image.
        let before = LogFilter {
            refs: vec![c3.clone()],
            before_unix: Some(bound),
            ..Default::default()
        };
        assert_eq!(log_shas(&fx.repo, &before), [c1.as_str()]);
        let before_author = LogFilter {
            author_date: Some(true),
            ..before
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &before_author)),
            [c1.as_str(), c2.as_str()]
                .into_iter()
                .collect::<HashSet<_>>()
        );
    }

    /// The capped lazy walk (no topo cache) honours the same walk shaping:
    /// first-parent simplification + hidden roots apply there too.
    #[test]
    fn capped_walk_honours_first_parent_and_excludes() {
        let (fx, [_c1, cmain, _cf1, _cf2, merge]) = merge_fixture("capped-shape");
        let fp = LogFilter {
            refs: vec![merge.clone()],
            first_parent: Some(true),
            limit: Some(10),
            ..Default::default()
        };
        let shas = log_shas(&fx.repo, &fp);
        assert_eq!(shas.len(), 3, "merge + mainline only: {shas:?}");
        assert_eq!(shas[0], merge);
        assert_eq!(shas[1], cmain);

        let excluded = LogFilter {
            refs: vec![merge.clone()],
            exclude_refs: Some(vec!["feature".into()]),
            limit: Some(10),
            ..Default::default()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &excluded)),
            [merge.as_str(), cmain.as_str()]
                .into_iter()
                .collect::<HashSet<_>>()
        );
    }

    /// Same heads, different walk-shaping filters, sequential calls on one
    /// engine: the topo-order cache must key on excludes + first_parent,
    /// or a plain walk's order would poison the shaped ones (task 1.13).
    #[test]
    fn topo_cache_keys_on_excludes_and_first_parent() {
        let (fx, [c1, cmain, _cf1, _cf2, merge]) = merge_fixture("cache-key");
        let plain = LogFilter {
            refs: vec![merge.clone()],
            ..Default::default()
        };
        assert_eq!(log_shas(&fx.repo, &plain).len(), 5);

        let excluded = LogFilter {
            exclude_refs: Some(vec!["feature".into()]),
            ..plain.clone()
        };
        assert_eq!(
            as_set(&log_shas(&fx.repo, &excluded)),
            [merge.as_str(), cmain.as_str()]
                .into_iter()
                .collect::<HashSet<_>>(),
            "excludes must not reuse the plain cached order (^feature also hides base c1)"
        );

        let first_parent = LogFilter {
            first_parent: Some(true),
            ..plain.clone()
        };
        assert_eq!(
            log_shas(&fx.repo, &first_parent),
            [merge.as_str(), cmain.as_str(), c1.as_str()]
        );

        // And back to plain: still the full walk.
        assert_eq!(log_shas(&fx.repo, &plain).len(), 5);
    }
}

// ===== status: typechange kind + ignored inclusion (tasks 1.6/1.7) =====

#[cfg(test)]
mod status_typechange_ignored_tests {
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Repository, RepositoryInitOptions};

    use super::*;

    static ENGINE: Libgit2Engine = Libgit2Engine::new();

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("mygitui-status17-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let dir = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }

    fn init_repo(name: &str) -> (TempDir, Repository) {
        let dir = TempDir::new(name);
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(dir.path(), &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Status17 Test")?;
                c.set_str("user.email", "status17@test.local")?;
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        (dir, repo)
    }

    fn commit_all(repo: &Repository, message: &str) {
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add all");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("find tree");
        let sig = repo.signature().expect("signature");
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
            .expect("commit");
    }

    #[test]
    fn ignored_entries_present_and_dir_collapsed() {
        let (_dir, repo) = init_repo("ignored-collapse");
        let root = repo.workdir().unwrap().to_path_buf();
        std::fs::write(root.join("tracked.txt"), "x\n").expect("write tracked");
        std::fs::write(root.join(".gitignore"), "node_modules/\n*.log\n").expect("gitignore");
        commit_all(&repo, "init");

        // A massive ignored directory plus one loose ignored file: with
        // `recurse_ignored_dirs(false)` the directory must collapse to a
        // single entry, so 5k files cannot flood the status payload.
        let nm = root.join("node_modules/pkg");
        std::fs::create_dir_all(&nm).expect("create node_modules");
        for i in 0..5_000 {
            std::fs::write(nm.join(format!("f{i}.js")), "x").expect("write ignored file");
        }
        std::fs::write(root.join("debug.log"), "log").expect("write log");

        let status = ENGINE.status(&repo, None).expect("status");
        let ignored: Vec<&StatusEntry> = status
            .entries
            .iter()
            .filter(|e| e.worktree == ChangeKind::Ignored)
            .collect();
        assert!(
            ignored.len() <= 2,
            "ignored dir collapsed (<= dir + loose file), got {}: {:?}",
            ignored.len(),
            ignored.iter().map(|e| &e.path).collect::<Vec<_>>()
        );
        assert!(
            ignored.iter().any(|e| e.path.starts_with("node_modules")),
            "collapsed ignored dir present: {:?}",
            ignored.iter().map(|e| &e.path).collect::<Vec<_>>()
        );
        assert!(
            ignored.iter().any(|e| e.path == "debug.log"),
            "loose ignored file present: {:?}",
            ignored.iter().map(|e| &e.path).collect::<Vec<_>>()
        );
        // Ignored entries never carry an index-side change…
        assert!(ignored.iter().all(|e| e.index == ChangeKind::Unmodified));
        // …and on an otherwise clean tree they are the ONLY entries.
        assert!(
            status
                .entries
                .iter()
                .all(|e| e.worktree == ChangeKind::Ignored),
            "only ignored entries on a clean tree: {:?}",
            status.entries
        );
    }

    #[cfg(unix)]
    #[test]
    fn typechange_reports_typechanged_kind() {
        let (_dir, repo) = init_repo("typechange");
        let root = repo.workdir().unwrap().to_path_buf();
        std::fs::write(root.join("target.txt"), "target\n").expect("write target");
        std::fs::write(root.join("link.txt"), "regular\n").expect("write regular");
        commit_all(&repo, "init");

        // Replace the regular file with a symlink: a typechange on the
        // worktree side, reported as its own kind (not `Modified`).
        std::fs::remove_file(root.join("link.txt")).expect("remove regular");
        std::os::unix::fs::symlink("target.txt", root.join("link.txt")).expect("symlink");

        let status = ENGINE.status(&repo, None).expect("status");
        let entry = status
            .entries
            .iter()
            .find(|e| e.path == "link.txt")
            .expect("typechange entry present");
        assert_eq!(entry.worktree, ChangeKind::Typechanged);
        assert_eq!(entry.index, ChangeKind::Unmodified);

        // Staging the symlink puts the typechange on the index side.
        {
            let mut index = repo.index().expect("index");
            index
                .add_path(Path::new("link.txt"))
                .expect("stage symlink");
            index.write().expect("write index");
        }
        let status = ENGINE.status(&repo, None).expect("status");
        let entry = status
            .entries
            .iter()
            .find(|e| e.path == "link.txt")
            .expect("staged typechange entry present");
        assert_eq!(entry.index, ChangeKind::Typechanged);
    }
}

// ---------------------------------------------------------------------------
// Task 1.1: `status_counts_impl` — per-file +/- counts per side.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod status_counts_tests {
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Repository, RepositoryInitOptions};

    use super::*;

    static ENGINE: Libgit2Engine = Libgit2Engine::new();

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!(
                "mygitui-status-counts-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let dir = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }

    fn init_repo(name: &str) -> (TempDir, Repository) {
        let dir = TempDir::new(name);
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(dir.path(), &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Counts Test")?;
                c.set_str("user.email", "counts@test.local")?;
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        (dir, repo)
    }

    fn write(repo: &Repository, path: &str, body: &[u8]) {
        let full = repo.workdir().unwrap().join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdirs");
        }
        std::fs::write(&full, body).expect("write file");
    }

    fn stage(repo: &Repository, path: &str) {
        let mut index = repo.index().expect("index");
        index.add_path(Path::new(path)).expect("stage path");
        index.write().expect("write index");
    }

    fn commit_all(repo: &Repository, message: &str) {
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add all");
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("find tree");
        let sig = repo.signature().expect("signature");
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
            .expect("commit");
    }

    fn by_path<'a>(counts: &'a [FileCounts], path: &str) -> &'a FileCounts {
        counts
            .iter()
            .find(|c| c.path == path)
            .unwrap_or_else(|| panic!("counts for {path} present in {counts:?}"))
    }

    #[test]
    fn counts_cover_staged_unstaged_binary_untracked_and_rename() {
        let (_dir, repo) = init_repo("sides");
        let root = repo.workdir().unwrap().to_path_buf();
        write(&repo, "a.txt", b"one\ntwo\nthree\n");
        write(&repo, "staged.txt", b"s1\ns2\n");
        write(&repo, "bin.dat", b"plain\n");
        write(&repo, "old_name.txt", b"l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n");
        commit_all(&repo, "init");

        // Unstaged: +1 -1 on a.txt; binary change on bin.dat.
        write(&repo, "a.txt", b"one\nTWO\nthree\nfour\n");
        write(&repo, "bin.dat", b"\0\x01\x02binary\n");
        // Staged: +1 -0 on staged.txt (then a further unstaged +0 -1).
        write(&repo, "staged.txt", b"s1\ns2\ns3\n");
        stage(&repo, "staged.txt");
        write(&repo, "staged.txt", b"s1\ns3\n");
        // Untracked: 2 added lines.
        write(&repo, "new.txt", b"n1\nn2\n");
        // Staged rename with one line tweaked (+1 -1, NOT a full copy).
        std::fs::rename(root.join("old_name.txt"), root.join("new_name.txt")).expect("rename file");
        write(
            &repo,
            "new_name.txt",
            b"l1\nl2\nl3\nl4\nl5\nl6\nCHANGED\nl8\n",
        );
        {
            let mut index = repo.index().expect("index");
            index
                .remove_path(Path::new("old_name.txt"))
                .expect("unindex old");
            index
                .add_path(Path::new("new_name.txt"))
                .expect("index new");
            index.write().expect("write index");
        }

        let counts = ENGINE
            .status_counts_impl(
                &repo,
                &[
                    "a.txt".into(),
                    "bin.dat".into(),
                    "staged.txt".into(),
                    "new.txt".into(),
                    "old_name.txt".into(),
                    "new_name.txt".into(),
                    "a.txt".into(), // duplicate must collapse
                ],
            )
            .expect("counts");

        // Request order preserved, deduped (a.txt once, first).
        let order: Vec<&str> = counts.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            order,
            [
                "a.txt",
                "bin.dat",
                "staged.txt",
                "new.txt",
                "old_name.txt",
                "new_name.txt"
            ]
        );

        let a = by_path(&counts, "a.txt");
        assert_eq!(a.index_additions, Some(0));
        assert_eq!(a.worktree_additions, Some(2), "TWO swap (1) + four (1)");
        assert_eq!(a.worktree_deletions, Some(1));

        let bin = by_path(&counts, "bin.dat");
        assert_eq!(bin.index_additions, Some(0));
        assert_eq!(bin.worktree_additions, None, "binary side is null");
        assert_eq!(bin.worktree_deletions, None);

        let staged = by_path(&counts, "staged.txt");
        assert_eq!(staged.index_additions, Some(1), "s3 staged");
        assert_eq!(staged.index_deletions, Some(0));
        assert_eq!(staged.worktree_additions, Some(0));
        assert_eq!(staged.worktree_deletions, Some(1), "s2 dropped unstaged");

        let untracked = by_path(&counts, "new.txt");
        assert_eq!(untracked.index_additions, Some(0));
        assert_eq!(untracked.worktree_additions, Some(2));
        assert_eq!(untracked.worktree_deletions, Some(0));

        let renamed = by_path(&counts, "new_name.txt");
        assert_eq!(
            renamed.index_additions,
            Some(1),
            "rename pairs, one line changed"
        );
        assert_eq!(renamed.index_deletions, Some(1));
        assert_eq!(renamed.worktree_additions, Some(0));

        // The old rename source was also requested: it comes back clean
        // (counts are keyed by the delta's new path).
        let old = by_path(&counts, "old_name.txt");
        assert_eq!(old.index_additions, Some(0));
        assert_eq!(old.worktree_additions, Some(0));
    }

    #[test]
    fn counts_reject_over_cap_and_return_clean_paths_as_zeros() {
        let (_dir, repo) = init_repo("cap");
        write(&repo, "clean.txt", b"x\n");
        commit_all(&repo, "init");

        let too_many: Vec<String> = (0..super::STATUS_COUNTS_MAX_PATHS + 1)
            .map(|i| format!("f{i}.txt"))
            .collect();
        let err = ENGINE
            .status_counts_impl(&repo, &too_many)
            .expect_err("over-cap request rejected");
        assert!(err.to_string().contains("500"), "got: {err}");

        let counts = ENGINE
            .status_counts_impl(&repo, &["clean.txt".into()])
            .expect("clean path counts");
        assert_eq!(counts.len(), 1);
        assert_eq!(counts[0].index_additions, Some(0));
        assert_eq!(counts[0].worktree_deletions, Some(0));

        assert_eq!(
            ENGINE.status_counts_impl(&repo, &[]).expect("empty"),
            Vec::<FileCounts>::new()
        );
    }

    /// Perf probe (task 1.1 measurement): counts for N changed files,
    /// one batched 200-path call at a time like the FE does. Ignored in
    /// normal runs; `cargo test -- --ignored status_counts_perf --nocapture`.
    #[test]
    #[ignore = "perf probe: generates a large dirty repo"]
    fn status_counts_perf_many_files() {
        let (_dir, repo) = init_repo("perf");
        let n = 2_000usize;
        for i in 0..n {
            write(&repo, &format!("f{i:05}.txt"), b"a\nb\nc\nd\ne\n");
        }
        commit_all(&repo, "init");
        for i in 0..n {
            write(&repo, &format!("f{i:05}.txt"), b"a\nB\nc\nd\ne\nf\n");
        }

        let paths: Vec<String> = (0..n).map(|i| format!("f{i:05}.txt")).collect();
        let started = std::time::Instant::now();
        let mut total = 0u32;
        for batch in paths.chunks(200) {
            let counts = ENGINE.status_counts_impl(&repo, batch).expect("counts");
            total += counts
                .iter()
                .map(|c| c.worktree_additions.unwrap_or(0) + c.worktree_deletions.unwrap_or(0))
                .sum::<u32>();
        }
        let elapsed = started.elapsed();
        eprintln!(
            "status_counts_perf: {n} modified files (10 batches of 200) in {elapsed:?} ({total} changed lines)"
        );
        assert_eq!(total, (n * 3) as u32, "+2 -1 per file");
        assert!(
            elapsed.as_secs() < 30,
            "counts stayed interactive-bounded: {elapsed:?}"
        );
    }
}
