//! The `GitEngine` trait: every git read/mutation the app can perform.
//!
//! CONTRACT: `Libgit2Engine` (git2-rs) is the primary implementation; `CliEngine`
//! shells out to system git for capability-table fallbacks (partial clone,
//! sparse-checkout edges, signed commits, exotic rebase states). UI-facing code
//! only ever talks to this trait.
//!
//! M1 scope: read operations. Mutations arrive in M2 and extend this trait —
//! additive only.

use git2::Repository;

use super::failure::FailureKind;
use super::types::{
    BlameLine, BlameQuery, BlobInfo, BranchInfo, CommitInfo, CommitOptions, DiffRenderOptions,
    DiffSide, ErrCode, FetchOptions, FileDiff, HookInfo, IpcErrorEnvelope, LogFilter, NetStats,
    PullOptions, PushOptions, RemoteBranchInfo, RemoteInfo, RepoStatus, SigningInfo, StageRequest,
    StageTarget, TagInfo, WhitespaceMode,
};

pub type EngineResult<T> = Result<T, EngineError>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("git error: {0}")]
    Git(#[from] git2::Error),
    #[error("invalid path or ref: {0}")]
    Invalid(String),
    #[error("operation not supported by this engine: {0}")]
    Unsupported(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// A git CLI failure string (`cli.rs` fetch/push/commit lanes,
    /// `maintenance.rs` runners): the sanitized CLI layers return raw
    /// stderr text; the IPC boundary wraps it via [`EngineError::cli`].
    #[error("git CLI failed: {0}")]
    Cli(String),
    /// A caller-aborted op (the shared `ops::CANCELLED_ERR` sentinel in
    /// envelope form). Produced by `netops::cancelled_err` and by
    /// [`EngineError::cli`] when a CLI lane reports the sentinel.
    #[error("operation cancelled")]
    Cancelled,
    /// An error whose origin already knows what went wrong
    /// ([`EngineError::diagnosed`]): the typed [`FailureKind`] plus any
    /// facts it could collect ride along with the unchanged inner error.
    /// Transparent on the wire — `Display` and [`EngineError::code`]
    /// delegate — so existing message texts and codes are untouched;
    /// `engine::failure` reads the kind instead of pattern-matching the
    /// message.
    #[error("{}", source)]
    Diagnosed {
        kind: FailureKind,
        /// Facts the origin had in hand (the paths a checkout refused to
        /// overwrite, …); shown by the diagnosis as-is.
        evidence: Vec<String>,
        #[source]
        source: Box<EngineError>,
    },
}

impl EngineError {
    /// Machine-readable error class for the IPC error envelope. The single
    /// variant→code mapping site — the IPC layer never matches variants to
    /// classify, it calls this via the envelope.
    pub fn code(&self) -> ErrCode {
        match self {
            Self::Git(_) => ErrCode::Engine,
            Self::Invalid(_) => ErrCode::Invalid,
            Self::Unsupported(_) => ErrCode::Unsupported,
            Self::Io(_) => ErrCode::Io,
            Self::Cli(_) => ErrCode::Cli,
            Self::Cancelled => ErrCode::Cancelled,
            Self::Diagnosed { source, .. } => source.code(),
        }
    }

    /// Tags the error with the failure its origin detected (typed,
    /// locale-proof — `engine::failure` prefers it over text rules).
    pub fn diagnosed(self, kind: FailureKind) -> Self {
        self.diagnosed_with(kind, Vec::new())
    }

    /// [`EngineError::diagnosed`] with facts the origin collected.
    pub fn diagnosed_with(self, kind: FailureKind, evidence: Vec<String>) -> Self {
        Self::Diagnosed {
            kind,
            evidence,
            source: Box::new(self),
        }
    }

    /// The typed failure kind when the origin supplied one.
    pub fn failure_kind(&self) -> Option<FailureKind> {
        match self {
            Self::Diagnosed { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// The facts the origin attached to a [`EngineError::diagnosed`] error.
    pub fn failure_evidence(&self) -> &[String] {
        match self {
            Self::Diagnosed { evidence, .. } => evidence,
            _ => &[],
        }
    }

    /// The underlying error with any [`EngineError::Diagnosed`] wrapper
    /// peeled off — for callers that need the concrete variant rather than
    /// the message/code (which already delegate).
    pub fn inner(&self) -> &EngineError {
        match self {
            Self::Diagnosed { source, .. } => source.inner(),
            other => other,
        }
    }

    /// Owned twin of [`EngineError::inner`]; drops the diagnosis (kind and
    /// evidence) and keeps the error the wire carries.
    pub fn into_inner(self) -> EngineError {
        match self {
            Self::Diagnosed { source, .. } => source.into_inner(),
            other => other,
        }
    }

    /// Wraps a raw git-CLI failure string (`cli.rs` / `maintenance.rs`
    /// lanes). The shared cancellation sentinel keeps its code — the CLI
    /// cancel checks return the bare word, everything else is a `Cli` error.
    pub fn cli(msg: String) -> Self {
        if msg == crate::ops::CANCELLED_ERR {
            Self::Cancelled
        } else {
            Self::Cli(msg)
        }
    }
}

impl From<&EngineError> for IpcErrorEnvelope {
    fn from(err: &EngineError) -> Self {
        IpcErrorEnvelope::new(err.code(), err.to_string())
    }
}

/// Read operations for one open repository.
///
/// All methods are synchronous: git2 is not async. IPC commands wrap them in
/// `tauri::async_runtime::spawn_blocking`.
pub trait GitEngine: Send + Sync {
    /// Working-copy status. `Some(paths)` limits the ENTRY scan to those
    /// pathspecs (same options as the full scan; head info is always
    /// computed) so callers can merge path-limited results into a cached
    /// full snapshot; `None` is the full rescan.
    fn status(&self, repo: &Repository, paths: Option<&[String]>) -> EngineResult<RepoStatus>;

    /// Diff two sides, optionally restricted to `paths` (prefix-matched).
    /// `ignore_ws` is `git diff -w` (all-whitespace differences skipped) —
    /// the legacy bool query; prefer [`GitEngine::diff_with_options`] for
    /// the full whitespace-mode/context surface (tasks 1.8/1.9).
    fn diff(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        ignore_ws: bool,
    ) -> EngineResult<Vec<FileDiff>>;

    /// [`GitEngine::diff`] with resolved render options (whitespace mode +
    /// hunk context). The default degrades to the legacy bool shape (only
    /// `IgnoreAll` survives); engines with a real options surface (libgit2)
    /// override it.
    fn diff_with_options(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        render: DiffRenderOptions,
    ) -> EngineResult<Vec<FileDiff>> {
        self.diff(
            repo,
            old,
            new,
            paths,
            render.whitespace == WhitespaceMode::IgnoreAll,
        )
    }

    /// Hand one `FileDiff` at a time to `on_file` while patches build.
    /// `on_file` returns `false` to stop early (client gone). The default
    /// materializes the whole diff first; engines that can build patches
    /// lazily override this so page 1 ships before the rest is built.
    fn diff_stream(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        ignore_ws: bool,
        on_file: &mut dyn FnMut(FileDiff) -> bool,
    ) -> EngineResult<()> {
        for file in self.diff(repo, old, new, paths, ignore_ws)? {
            if !on_file(file) {
                break;
            }
        }
        Ok(())
    }

    /// [`GitEngine::diff_stream`] with resolved render options. The default
    /// collects via [`GitEngine::diff_with_options`]; lazy engines override.
    fn diff_stream_with_options(
        &self,
        repo: &Repository,
        old: &DiffSide,
        new: &DiffSide,
        paths: Option<&[String]>,
        render: DiffRenderOptions,
        on_file: &mut dyn FnMut(FileDiff) -> bool,
    ) -> EngineResult<()> {
        for file in self.diff_with_options(repo, old, new, paths, render)? {
            if !on_file(file) {
                break;
            }
        }
        Ok(())
    }

    /// One page of history in topological/date order. `after` is the last sha
    /// of the previous page (None = first page). Returns the page plus a
    /// `next_cursor` (None when the walk is exhausted).
    fn log(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
    ) -> EngineResult<(Vec<CommitInfo>, Option<String>)>;

    /// Cancellation-aware [`GitEngine::log`]: `cancel` (when set) returning
    /// `true` aborts the page with [`EngineError::Cancelled`] — checked at
    /// entry and every few dozen examined commits, so a superseded stream
    /// (filter change, new consumer) stops a long pickaxe scan instead of
    /// running to completion. The default ignores the token (engines whose
    /// paging is one round-trip per page gain nothing); the libgit2 engine
    /// overrides it with in-loop checkpoints.
    fn log_with_cancel(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> EngineResult<(Vec<CommitInfo>, Option<String>)> {
        let _ = cancel;
        self.log(repo, filter, limit, after)
    }

    /// Cancellation-aware [`GitEngine::log`] keyed by stream consumer
    /// (task 2.6): `consumer` names the stream slot paging this walk (the
    /// IPC stream's consumer id, kind-prefixed by the caller), so engines
    /// with a resumable-order cache can keep a per-consumer resume cursor
    /// instead of one shared slot — interleaved streams over the same
    /// heads (main history + popout) then each resume in O(1) instead of
    /// degrading to a position scan whenever the other consumer paged in
    /// between. Empty = the `"default"` consumer. The default ignores the
    /// key (engines with no shared cursor state gain nothing); the
    /// libgit2 engine overrides it. Callers that already have a consumer
    /// identity (the log streams) should prefer this over
    /// [`GitEngine::log_with_cancel`].
    fn log_for_consumer(
        &self,
        repo: &Repository,
        filter: &LogFilter,
        limit: usize,
        after: Option<&str>,
        consumer: &str,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> EngineResult<(Vec<CommitInfo>, Option<String>)> {
        let _ = consumer;
        self.log_with_cancel(repo, filter, limit, after, cancel)
    }

    /// Full commit message of `sha` (on-demand: log pages carry only
    /// `summary`). `None` when `sha` does not resolve to a commit.
    fn commit_message(&self, _repo: &Repository, _sha: &str) -> EngineResult<Option<String>> {
        Err(EngineError::Unsupported("commit_message".into()))
    }

    /// Line-by-line origin of `path`. `query` carries the target commit-ish
    /// (`from`, `None` = HEAD/workdir) plus the optional oldest bound,
    /// whitespace/first-parent filters, and `.git-blame-ignore-revs` handling
    /// (see [`types::BlameQuery`]).
    fn blame(
        &self,
        repo: &Repository,
        path: &str,
        query: &BlameQuery,
    ) -> EngineResult<Vec<BlameLine>>;

    /// Raw bytes of one blob at `path` on diff `side` (image diffs):
    /// worktree reads the workdir file, index reads the staged blob, and
    /// head/commit sides resolve the side's tree. A missing path, a
    /// traversal/absolute path, or a blob above the shared `repo_read_file`
    /// IPC cap is an error — the caller renders a placeholder.
    fn blob(&self, _repo: &Repository, _side: &DiffSide, _path: &str) -> EngineResult<Vec<u8>> {
        Err(EngineError::Unsupported("blob".into()))
    }

    /// Kind, MIME and size of one blob on diff `side` (`repo_blob_info`,
    /// ADR 0020) from a bounded read: the Diff viewer classifies a file
    /// when it is expanded, never a whole page up front.
    fn blob_info(
        &self,
        _repo: &Repository,
        _side: &DiffSide,
        _path: &str,
    ) -> EngineResult<BlobInfo> {
        Err(EngineError::Unsupported("blob_info".into()))
    }

    /// At most `length` bytes of one blob starting at `offset`
    /// (`repo_read_range`): the bounded probe behind the hex fallback
    /// preview. A blob over the preview cap is an error, like [`Self::blob`].
    fn blob_range(
        &self,
        _repo: &Repository,
        _side: &DiffSide,
        _path: &str,
        _offset: u64,
        _length: usize,
    ) -> EngineResult<Vec<u8>> {
        Err(EngineError::Unsupported("blob_range".into()))
    }

    /// List local + remote branches and tags with their target shas
    /// (decorations model used by the log walker and branch panel).
    fn refs(&self, repo: &Repository) -> EngineResult<Vec<(String, String)>>;

    // ---------- M2: mutations (default = unsupported until engines land them) ----------

    fn stage(&self, _repo: &Repository, _req: &StageRequest) -> EngineResult<()> {
        Err(EngineError::Unsupported("stage".into()))
    }

    fn stage_all(&self, _repo: &Repository, _unstage: bool) -> EngineResult<()> {
        Err(EngineError::Unsupported("stage_all".into()))
    }

    /// Throw away local changes for paths/hunks (`git checkout --`).
    /// Callers snapshot a checkpoint first.
    fn discard(&self, _repo: &Repository, _targets: &[StageTarget]) -> EngineResult<()> {
        Err(EngineError::Unsupported("discard".into()))
    }

    /// [`GitEngine::discard`] with the render options (whitespace mode +
    /// hunk context) the displayed diff was built with, so fingerprinted
    /// hunk/line targets resolve against the same recomputed diff the user
    /// saw (task 1.9, the `diffcore` integrity rule). The default ignores
    /// the options; engines with hunk surgery override it.
    fn discard_with_options(
        &self,
        repo: &Repository,
        targets: &[StageTarget],
        _render: DiffRenderOptions,
    ) -> EngineResult<()> {
        self.discard(repo, targets)
    }

    fn commit(&self, _repo: &Repository, _opts: &CommitOptions) -> EngineResult<String> {
        Err(EngineError::Unsupported("commit".into()))
    }

    fn signing_info(&self, _repo: &Repository) -> EngineResult<SigningInfo> {
        Err(EngineError::Unsupported("signing_info".into()))
    }

    fn hooks(&self, _repo: &Repository) -> EngineResult<Vec<HookInfo>> {
        Err(EngineError::Unsupported("hooks".into()))
    }

    fn branches(&self, _repo: &Repository) -> EngineResult<Vec<BranchInfo>> {
        Err(EngineError::Unsupported("branches".into()))
    }

    fn branch_create(
        &self,
        _repo: &Repository,
        _name: &str,
        _from: Option<&str>,
        _checkout: bool,
        _progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("branch_create".into()))
    }

    fn branch_switch(
        &self,
        _repo: &Repository,
        _name: &str,
        _force: bool,
        _progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("branch_switch".into()))
    }

    /// Detach HEAD at `sha` (`git checkout --detach`); the workdir+index are
    /// forced to the commit's tree. Callers snapshot a checkpoint first.
    fn checkout_commit(
        &self,
        _repo: &Repository,
        _sha: &str,
        _progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("checkout_commit".into()))
    }

    /// Merged-into check used by delete guards and the cleanup wizard.
    fn branch_is_merged(&self, _repo: &Repository, _name: &str, _into: &str) -> EngineResult<bool> {
        Err(EngineError::Unsupported("branch_is_merged".into()))
    }

    /// Merge base of two commitishes — the three-dot compare's `A...B`
    /// anchor (`git merge-base a b`). `None` when the histories are
    /// unrelated. Criss-cross merges can have several bases; git reports
    /// all of them while the compare only needs one side to diff against,
    /// so the first is returned.
    fn merge_base(&self, _repo: &Repository, _a: &str, _b: &str) -> EngineResult<Option<String>> {
        Err(EngineError::Unsupported("merge_base".into()))
    }

    fn branch_delete(&self, _repo: &Repository, _name: &str, _force: bool) -> EngineResult<()> {
        Err(EngineError::Unsupported("branch_delete".into()))
    }

    fn branch_rename(&self, _repo: &Repository, _old: &str, _new: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("branch_rename".into()))
    }

    fn tag_create(
        &self,
        _repo: &Repository,
        _name: &str,
        _target: Option<&str>,
        _message: Option<&str>,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("tag_create".into()))
    }

    fn tag_delete(&self, _repo: &Repository, _name: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("tag_delete".into()))
    }

    /// Tags with metadata (annotated: tagger + message).
    fn tag_list(&self, _repo: &Repository) -> EngineResult<Vec<TagInfo>> {
        Err(EngineError::Unsupported("tag_list".into()))
    }

    /// Remote-tracking branches across all remotes.
    fn remote_branches(&self, _repo: &Repository) -> EngineResult<Vec<RemoteBranchInfo>> {
        Err(EngineError::Unsupported("remote_branches".into()))
    }

    /// Create + switch to a local branch tracking `<remote>/<name>`
    /// (`git switch <name>` from a remote branch). Returns the local name.
    fn branch_checkout_remote(
        &self,
        _repo: &Repository,
        _remote: &str,
        _name: &str,
        _new_local: Option<&str>,
        _progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<String> {
        Err(EngineError::Unsupported("branch_checkout_remote".into()))
    }

    fn remotes(&self, _repo: &Repository) -> EngineResult<Vec<RemoteInfo>> {
        Err(EngineError::Unsupported("remotes".into()))
    }

    fn remote_add(&self, _repo: &Repository, _name: &str, _url: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("remote_add".into()))
    }

    fn remote_remove(&self, _repo: &Repository, _name: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("remote_remove".into()))
    }

    fn remote_set_url(
        &self,
        _repo: &Repository,
        _name: &str,
        _url: &str,
        _push: bool,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("remote_set_url".into()))
    }

    /// Network ops report progress through the callback (already on a
    /// blocking thread; keep it cheap — throttle upstream).
    fn fetch(
        &self,
        _repo: &Repository,
        _opts: &FetchOptions,
        _progress: &mut dyn FnMut(FetchProgress),
    ) -> EngineResult<NetStats> {
        Err(EngineError::Unsupported("fetch".into()))
    }

    fn pull(
        &self,
        _repo: &Repository,
        _opts: &PullOptions,
        _progress: &mut dyn FnMut(FetchProgress),
    ) -> EngineResult<NetStats> {
        Err(EngineError::Unsupported("pull".into()))
    }

    fn push(
        &self,
        _repo: &Repository,
        _opts: &PushOptions,
        _progress: &mut dyn FnMut(PushProgress),
    ) -> EngineResult<NetStats> {
        Err(EngineError::Unsupported("push".into()))
    }
}

/// libgit2 fetch/clone transfer progress.
#[derive(Debug, Clone, Copy, Default)]
pub struct FetchProgress {
    pub bytes: u64,
    pub objects_total: u32,
    pub objects_received: u32,
    pub done: bool,
}

/// Checkout/reset workdir progress (libgit2's checkout progress callback,
/// one call per processed path). The IPC layer forwards it to the op's
/// throttled `op-progress` surface with `phase` as the message and
/// completed/total as the percentage.
#[derive(Debug, Clone, Copy)]
pub struct CheckoutProgress {
    /// Which surface is updating the workdir: `"checkout"` (branch switch /
    /// detach) or `"reset"` (hard reset).
    pub phase: &'static str,
    /// Paths processed so far.
    pub completed: usize,
    /// Total paths libgit2 expects to process.
    pub total: usize,
}

/// Push-specific progress (per-ref).
#[derive(Debug, Clone, Default)]
pub struct PushProgress {
    pub current: u32,
    pub total: u32,
    pub bytes: u64,
    pub message: String,
}

// ---------- M3: power + safety (default Unsupported until lanes land) ----------

use super::types::{
    BisectMark, BisectState, CheckpointInfo, ConflictFile, ConflictResolution, MergeOptions,
    MergeResult, PreviewInfo, RebaseState, RebaseStep, ReflogEntry, ResetKind, StashInfo,
    WorktreeInfo,
};

/// Additional trait items live in an extension impl to keep M2 diff small.
pub trait GitEngineM3: Send + Sync {
    fn merge_branch(
        &self,
        _repo: &Repository,
        _ref_name: &str,
        _opts: &MergeOptions,
    ) -> EngineResult<MergeResult> {
        Err(EngineError::Unsupported("merge_branch".into()))
    }

    fn merge_abort(&self, _repo: &Repository) -> EngineResult<()> {
        Err(EngineError::Unsupported("merge_abort".into()))
    }

    fn conflicts(&self, _repo: &Repository) -> EngineResult<Vec<ConflictFile>> {
        Err(EngineError::Unsupported("conflicts".into()))
    }

    fn conflict_resolve(
        &self,
        _repo: &Repository,
        _path: &str,
        _res: ConflictResolution,
        _custom_content: Option<&[u8]>,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("conflict_resolve".into()))
    }

    fn cherry_pick(&self, _repo: &Repository, _shas: &[String]) -> EngineResult<MergeResult> {
        Err(EngineError::Unsupported("cherry_pick".into()))
    }

    fn revert(&self, _repo: &Repository, _shas: &[String]) -> EngineResult<MergeResult> {
        Err(EngineError::Unsupported("revert".into()))
    }

    /// Abort an interrupted cherry-pick/revert (`git cherry-pick --abort`).
    fn sequencer_abort(&self, _repo: &Repository) -> EngineResult<()> {
        Err(EngineError::Unsupported("sequencer_abort".into()))
    }

    fn reset(
        &self,
        _repo: &Repository,
        _kind: ResetKind,
        _to: &str,
        _progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("reset".into()))
    }

    fn rebase_start(
        &self,
        _repo: &Repository,
        _plan: &[RebaseStep],
        _onto: Option<&str>,
    ) -> EngineResult<RebaseState> {
        Err(EngineError::Unsupported("rebase_start".into()))
    }

    fn rebase_state(&self, _repo: &Repository) -> EngineResult<RebaseState> {
        Err(EngineError::Unsupported("rebase_state".into()))
    }

    fn rebase_continue(&self, _repo: &Repository) -> EngineResult<RebaseState> {
        Err(EngineError::Unsupported("rebase_continue".into()))
    }

    /// Skip the paused rebase step entirely (`git rebase --skip`): valid only
    /// while paused on a conflicted pick (`paused_for_conflict`) or a failed
    /// `exec` (`paused_for_exec`). The step records nothing in `rewritten`;
    /// the conflicted step's index/workdir merge state is rolled back to HEAD
    /// (the rewritten sequence so far) before the loop advances.
    fn rebase_skip(&self, _repo: &Repository) -> EngineResult<RebaseState> {
        Err(EngineError::Unsupported("rebase_skip".into()))
    }

    fn rebase_abort(&self, _repo: &Repository) -> EngineResult<()> {
        Err(EngineError::Unsupported("rebase_abort".into()))
    }

    fn stash_list(&self, _repo: &Repository) -> EngineResult<Vec<StashInfo>> {
        Err(EngineError::Unsupported("stash_list".into()))
    }

    /// Stash the worktree+index. `paths` limits the stash to those pathspecs
    /// (`git stash push -- <paths>`, `None`/empty = everything, like
    /// `stash_save2`).
    fn stash_push(
        &self,
        _repo: &Repository,
        _message: Option<&str>,
        _keep_index: bool,
        _include_untracked: bool,
        _paths: Option<&[String]>,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("stash_push".into()))
    }

    /// Show what `stash@{index}` carries: the file diffs between its base
    /// (first parent) and the stash commit (`git stash show`).
    fn stash_show(&self, _repo: &Repository, _index: u32) -> EngineResult<Vec<FileDiff>> {
        Err(EngineError::Unsupported("stash_show".into()))
    }

    fn stash_apply(
        &self,
        _repo: &Repository,
        _index: u32,
        _pop: bool,
        _restore_index: bool,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("stash_apply".into()))
    }

    /// Rename the stash entry at `index` (rewrites the message in place).
    /// git has no native rename: the stash commit is re-created with the new
    /// message and `refs/stash` moves onto it. Limitation: only `stash@{0}`
    /// (the newest entry) can be renamed — non-top renames would require a
    /// full reflog/stack rebuild and are rejected with a clear error.
    fn stash_rename(&self, _repo: &Repository, _index: u32, _message: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("stash_rename".into()))
    }

    fn stash_drop(&self, _repo: &Repository, _index: u32) -> EngineResult<()> {
        Err(EngineError::Unsupported("stash_drop".into()))
    }

    /// Store an existing commit as a new stash entry (`git stash store`) —
    /// used by Checkout alignment to land relayed stash commits.
    fn stash_store(&self, _repo: &Repository, _sha: &str, _message: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("stash_store".into()))
    }

    fn stash_branch(&self, _repo: &Repository, _name: &str, _index: u32) -> EngineResult<()> {
        Err(EngineError::Unsupported("stash_branch".into()))
    }

    fn worktrees(&self, _repo: &Repository) -> EngineResult<Vec<WorktreeInfo>> {
        Err(EngineError::Unsupported("worktrees".into()))
    }

    fn worktree_add(
        &self,
        _repo: &Repository,
        _path: &str,
        _branch: Option<&str>,
        _new_branch: Option<&str>,
        _from_remote: Option<&str>,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("worktree_add".into()))
    }

    fn worktree_remove(&self, _repo: &Repository, _name: &str, _force: bool) -> EngineResult<()> {
        Err(EngineError::Unsupported("worktree_remove".into()))
    }

    fn reflog(&self, _repo: &Repository, _name: Option<&str>) -> EngineResult<Vec<ReflogEntry>> {
        Err(EngineError::Unsupported("reflog".into()))
    }

    fn checkpoint_create(&self, _repo: &Repository, _reason: &str) -> EngineResult<CheckpointInfo> {
        Err(EngineError::Unsupported("checkpoint_create".into()))
    }

    /// Scoped checkpoint: snapshot only `paths` (the workdir state of those
    /// paths overlaid on the current index). The snapshot records its scope
    /// so `checkpoint_restore` touches only those paths. Used by discard /
    /// clean, whose blast radius is exactly their validated targets.
    fn checkpoint_create_scoped(
        &self,
        _repo: &Repository,
        _reason: &str,
        _paths: &[String],
    ) -> EngineResult<CheckpointInfo> {
        Err(EngineError::Unsupported("checkpoint_create_scoped".into()))
    }

    fn checkpoints(&self, _repo: &Repository) -> EngineResult<Vec<CheckpointInfo>> {
        Err(EngineError::Unsupported("checkpoints".into()))
    }

    fn checkpoint_restore(&self, _repo: &Repository, _id: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("checkpoint_restore".into()))
    }

    fn checkpoint_gc(&self, _repo: &Repository, _older_than_days: u32) -> EngineResult<u32> {
        Err(EngineError::Unsupported("checkpoint_gc".into()))
    }

    /// Pure preview of what a dangerous op would do (lane D4): `kind` is one
    /// of "reset_hard" / "clean" / "checkout_force" / "branch_delete",
    /// `params` carries the kind's arguments. Computed without touching the
    /// workdir, index, or any ref.
    fn ops_preview(
        &self,
        _repo: &Repository,
        _kind: &str,
        _params: &serde_json::Value,
    ) -> EngineResult<PreviewInfo> {
        Err(EngineError::Unsupported("ops_preview".into()))
    }

    // ---------- M10: bisect / describe / autosquash ----------

    fn bisect_start(
        &self,
        _repo: &Repository,
        _bad: Option<&str>,
        _good: Option<&str>,
    ) -> EngineResult<BisectState> {
        Err(EngineError::Unsupported("bisect_start".into()))
    }

    fn bisect_state(&self, _repo: &Repository) -> EngineResult<BisectState> {
        Err(EngineError::Unsupported("bisect_state".into()))
    }

    fn bisect_mark(&self, _repo: &Repository, _mark: BisectMark) -> EngineResult<BisectState> {
        Err(EngineError::Unsupported("bisect_mark".into()))
    }

    fn bisect_reset(&self, _repo: &Repository) -> EngineResult<()> {
        Err(EngineError::Unsupported("bisect_reset".into()))
    }

    /// `git describe --tags` for a commit-ish (falls back to the short sha).
    fn describe(&self, _repo: &Repository, _spec: &str) -> EngineResult<String> {
        Err(EngineError::Unsupported("describe".into()))
    }

    /// Builds a rebase plan from `fixup!` / `squash!` commits in
    /// `base..HEAD` (`git rebase --autosquash` semantics, expressed in our
    /// plan format for `rebase_start`).
    fn autosquash_plan(&self, _repo: &Repository, _base: &str) -> EngineResult<Vec<RebaseStep>> {
        Err(EngineError::Unsupported("autosquash_plan".into()))
    }
}

// ---------- M12: signature verify / branch trash / worktree prune ----------

use super::stats::{Contributor, DayCount};
use super::types::{BisectLogEntry, BranchTrashEntry, CommitSignature, SubmoduleInfo};

/// M12 extension trait. Impls live in the owning modules (`signing.rs`,
/// `trash.rs`, `stash.rs`) so lanes never share an impl block.
pub trait GitEngineM12: Send + Sync {
    /// Verification status of a commit's signature via the git CLI
    /// (`verify-commit`), so gpg/ssh-agent match terminal behavior.
    fn commit_signature(&self, _repo: &Repository, _sha: &str) -> EngineResult<CommitSignature> {
        Err(EngineError::Unsupported("commit_signature".into()))
    }

    /// Branches preserved under `refs/mygitui/trash/*`, newest first.
    fn branch_trash_list(&self, _repo: &Repository) -> EngineResult<Vec<BranchTrashEntry>> {
        Err(EngineError::Unsupported("branch_trash_list".into()))
    }

    /// Restore a trashed branch (optionally under a new name). Returns the
    /// branch name. Refuses when the name already exists unless renamed.
    fn branch_trash_restore(
        &self,
        _repo: &Repository,
        _id: &str,
        _new_name: Option<&str>,
    ) -> EngineResult<String> {
        Err(EngineError::Unsupported("branch_trash_restore".into()))
    }

    /// `git worktree prune` — drop stale administrative files. Returns the
    /// number of pruned worktrees reported by git.
    fn worktree_prune(&self, _repo: &Repository) -> EngineResult<u32> {
        Err(EngineError::Unsupported("worktree_prune".into()))
    }

    /// `git worktree lock [--reason <r>] <path|name>` (Phase 5): mark a
    /// linked worktree as locked so prune/never-remove workflows skip it.
    /// The lock state (and reason) is what `worktrees` reports back.
    fn worktree_lock(
        &self,
        _repo: &Repository,
        _path: &str,
        _reason: Option<&str>,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("worktree_lock".into()))
    }

    /// `git worktree unlock <path|name>` (Phase 5).
    fn worktree_unlock(&self, _repo: &Repository, _path: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("worktree_unlock".into()))
    }

    /// Recorded mark history for a live bisect (empty when none).
    fn bisect_log(&self, _repo: &Repository) -> EngineResult<Vec<BisectLogEntry>> {
        Err(EngineError::Unsupported("bisect_log".into()))
    }

    // ---------- Earlier-milestone lane forwarding (M4 submodules, M7 stats) ----------
    //
    // These predate the M12 trait but had no trait method: their IPC handlers
    // instantiated `Libgit2Engine` and called the inherent `*_impl` twins
    // directly. Rust coherence allows one `impl GitEngineM12 for
    // Libgit2Engine` (trash.rs), which is the crate's cross-lane forwarding
    // point, so the one-line forwarding for the owning modules (`submodules.rs`,
    // `stats.rs`) lives there — same pattern as `worktree_prune` → `stash.rs`.

    /// List every submodule with checked-out vs recorded state. (M4)
    fn submodules(&self, _repo: &Repository) -> EngineResult<Vec<SubmoduleInfo>> {
        Err(EngineError::Unsupported("submodules".into()))
    }

    /// `git submodule update [--init] [--recursive]` for one submodule. (M4)
    fn submodule_update(
        &self,
        _repo: &Repository,
        _path: &str,
        _init: bool,
        _recursive: bool,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("submodule_update".into()))
    }

    /// Check out `sha` inside the submodule at `path` (detached), WITHOUT
    /// moving the superproject gitlink — Checkout alignment's
    /// submodule-source-HEADs facet. (M4)
    fn submodule_checkout(&self, _repo: &Repository, _path: &str, _sha: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("submodule_checkout".into()))
    }

    /// `git submodule sync [path]`: rewrite submodule URLs from
    /// `.gitmodules` into the repository config. (M4)
    fn submodule_sync(&self, _repo: &Repository, _path: Option<&str>) -> EngineResult<()> {
        Err(EngineError::Unsupported("submodule_sync".into()))
    }

    /// `git submodule add [--name <name>] <url> <path>` via the git CLI
    /// (Phase 5): stages the gitlink + `.gitmodules` entry and clones the
    /// submodule into the workdir.
    fn submodule_add(
        &self,
        _repo: &Repository,
        _url: &str,
        _path: &str,
        _name: Option<&str>,
    ) -> EngineResult<()> {
        Err(EngineError::Unsupported("submodule_add".into()))
    }

    /// `git submodule deinit -f <path>` via the git CLI (Phase 5): unregister
    /// the submodule and empty its workdir. The index keeps the gitlink and
    /// `.gitmodules` stays (CLI semantics) — re-init later with
    /// `submodule_update(init = true)`.
    fn submodule_deinit(&self, _repo: &Repository, _path: &str) -> EngineResult<()> {
        Err(EngineError::Unsupported("submodule_deinit".into()))
    }

    /// Commits per local day inside the window, day ascending. (M7)
    fn commit_activity(
        &self,
        _repo: &Repository,
        _max_days: u32,
        _author: Option<&str>,
    ) -> EngineResult<Vec<DayCount>> {
        Err(EngineError::Unsupported("commit_activity".into()))
    }

    /// Per-author rollups inside the window, count descending. (M7)
    fn contributor_stats(
        &self,
        _repo: &Repository,
        _max_days: u32,
    ) -> EngineResult<Vec<Contributor>> {
        Err(EngineError::Unsupported("contributor_stats".into()))
    }
}

#[cfg(test)]
mod error_code_tests {
    use super::*;

    /// Each `EngineError` variant maps to its `ErrCode` (the single mapping
    /// site `engine_err` rides on); the envelope carries the variant's
    /// `Display` text as the message so the FE heuristics keep matching.
    #[test]
    fn every_variant_maps_to_a_code() {
        let cases: Vec<(EngineError, ErrCode)> = vec![
            (
                EngineError::Git(git2::Error::new(
                    git2::ErrorCode::NotFound,
                    git2::ErrorClass::Reference,
                    "refname does not exist",
                )),
                ErrCode::Engine,
            ),
            (EngineError::Invalid("bad path".into()), ErrCode::Invalid),
            (
                EngineError::Unsupported("blob".into()),
                ErrCode::Unsupported,
            ),
            (
                EngineError::Io(std::io::Error::other("disk full")),
                ErrCode::Io,
            ),
            (EngineError::Cli("remote rejected".into()), ErrCode::Cli),
            (EngineError::Cancelled, ErrCode::Cancelled),
        ];
        for (err, code) in cases {
            assert_eq!(err.code(), code, "{err:?}");
            let env = IpcErrorEnvelope::from(&err);
            assert_eq!(env.code, code);
            assert_eq!(env.message, err.to_string());
            assert_eq!(env.mygitui_error, IpcErrorEnvelope::VERSION);
            assert_eq!(env.detail, None, "{err:?}");
        }
    }

    /// `EngineError::cli` routes the shared cancellation sentinel to the
    /// cancelled code; CLI stderr keeps the `cli` code.
    #[test]
    fn cli_constructor_keeps_the_cancelled_sentinel() {
        assert_eq!(
            EngineError::cli(crate::ops::CANCELLED_ERR.to_owned()).code(),
            ErrCode::Cancelled
        );
        assert!(matches!(
            EngineError::cli("remote rejected".into()),
            EngineError::Cli(_)
        ));
    }

    /// The cancelled envelope wire form: code `cancelled`, human message.
    #[test]
    fn cancelled_error_produces_the_cancelled_envelope() {
        let json = IpcErrorEnvelope::from(&EngineError::Cancelled).to_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed["code"], "cancelled");
        assert_eq!(parsed["mygitui_error"], serde_json::json!(1));
        assert_eq!(parsed["message"], "operation cancelled");
    }
}
