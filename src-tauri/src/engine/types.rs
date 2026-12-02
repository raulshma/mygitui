//! Core data model shared across the git engine, IPC boundary, and UI.
//!
//! CONTRACT (types single-sourcing): this file is the SOURCE for the IPC type
//! shapes. Every serializable type carries `derive(TS)` (ts-rs) and is
//! exported by the `export_bindings*` tests to `src/lib/ipc/gen/<RustTypeName>.ts`
//! (one file per type, named after the Rust type; the destination is the
//! `TS_RS_EXPORT_DIR` entry in `src-tauri/.cargo/config.toml`, resolved
//! relative to the crate root so the path is machine-independent).
//! `src/lib/ipc/types.ts` re-exports those generated files under the stable
//! FE names. Never hand-edit `gen/`: regenerate with `npm run gen:types`
//! (or `cargo test export_bindings`) and commit; CI fails on drift. FE-only
//! helper types (no Rust counterpart) live in `types.ts` below the
//! re-exports, marked `// FE-only:`.
//!
//! Field optionality note: `Option<T>` generates `T | null` (required
//! property), matching the wire format; the exceptions are annotated with
//! `#[ts(optional)]` / `#[ts(optional = nullable)]` where the FE omits the
//! field when constructing request payloads.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

// ---------- IPC error envelope (see docs/contracts.md, "Errors") ----------

/// Machine-readable error class of [`IpcErrorEnvelope`]. `EngineError`
/// variants map onto it via `EngineError::code` (single mapping site); the
/// remaining codes are produced outside the engine or reserved: `cancelled`
/// (op-cancel path), `forge` (pass-through detail), `timeout` / `not_found`
/// / `unknown` for future refinement of generic failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum ErrCode {
    Cancelled,
    /// git2/libgit2 failure (`EngineError::Git`).
    Engine,
    /// git CLI failure (`EngineError::Cli`).
    Cli,
    /// Bad input, path, or arguments (`EngineError::Invalid`).
    Invalid,
    NotFound,
    /// Operation not supported by this engine (`EngineError::Unsupported`).
    Unsupported,
    Timeout,
    /// Forge (`gh`) failure; `detail` carries the pass-through context.
    Forge,
    /// Filesystem error (`EngineError::Io`).
    Io,
    Unknown,
}

/// Structured error envelope for engine-originated IPC failures. Command
/// signatures stay `Result<T, String>`, so the envelope crosses the boundary
/// as a JSON STRING with the `mygitui_error` marker field; the FE detects
/// the marker and rebuilds a typed error, falling back to its text
/// heuristics for raw strings (misc commands keep those until migrated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct IpcErrorEnvelope {
    /// Envelope version marker (always 1); the FE's detection key.
    pub mygitui_error: u32,
    pub code: ErrCode,
    /// Human-readable message (raw git/CLI text included, so the FE's
    /// `describeGitError` heuristics keep enriching generic codes).
    pub message: String,
    /// Extra structured context when the source has one (forge pass-through
    /// today; `null` for engine mappings in this pass).
    pub detail: Option<String>,
}

impl IpcErrorEnvelope {
    /// Current envelope version (`IpcErrorEnvelope.mygitui_error`).
    pub const VERSION: u32 = 1;

    pub fn new(code: ErrCode, message: impl Into<String>) -> Self {
        Self {
            mygitui_error: Self::VERSION,
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// Attaches structured context (builder style).
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// The op-cancelled envelope: the queue's queued-skip path and the
    /// engine's cooperative cancellation (`netops::cancelled_err` →
    /// `EngineError::Cancelled`) both end up as this shape.
    pub fn cancelled() -> Self {
        Self::new(ErrCode::Cancelled, "operation cancelled")
    }

    /// Wire form: a single-line JSON object string (the transport carries
    /// errors as strings; `serde_json` cannot fail on this all-scalar shape,
    /// the fallback keeps the raw message text renderable regardless).
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"mygitui_error\":{},\"code\":\"unknown\"}}",
                Self::VERSION
            )
        })
    }
}

/// Stable identifier for an open repo (one per app tab).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepoId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Unmodified,
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    Untracked,
    Conflicted,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StatusEntry {
    pub path: String,
    /// Previous path for renames.
    pub old_path: Option<String>,
    /// Staged (index vs HEAD) change kind; `Unmodified` when nothing staged.
    pub index: ChangeKind,
    /// Worktree (worktree vs index) change kind; `Unmodified` when clean.
    pub worktree: ChangeKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepoStatus {
    /// Current branch name; `None` when detached.
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub ahead: u32,
    pub behind: u32,
    /// True while MERGE_HEAD exists.
    pub merging: bool,
    /// True while a rebase is in progress (any phase).
    pub rebasing: bool,
    /// True while a cherry-pick or revert is in progress.
    pub sequencer: bool,
    /// True while a bisect search is in progress (`BISECT_LOG` exists).
    /// Additive: reported independently of the sequencer flags, so the UI
    /// never shows "clean" mid-search.
    pub bisecting: bool,
    pub entries: Vec<StatusEntry>,
}

/// HEAD's last commit for `repo_summary` (Overview rows): sha, first
/// message line, commit time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepoSummaryCommit {
    pub sha: String,
    /// First line of the commit message.
    pub summary: String,
    /// Commit time, Unix seconds (committer time, like `git log`).
    pub timestamp: i64,
}

/// One repository's Overview summary (`repo_summary`): a read-only,
/// transient scan for repos that have no open tab — no session, no
/// watcher. Entries reuse the full [`StatusEntry`] shape so the FE's
/// row model runs one code path for open (live) and closed (summary)
/// repositories alike.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepoSummary {
    /// Absolute workdir root the summary was computed for.
    pub root: String,
    /// Directory name (row title).
    pub name: String,
    /// Current branch name; `None` when detached.
    pub branch: Option<String>,
    pub detached: bool,
    pub ahead: u32,
    pub behind: u32,
    /// Entries whose index side is conflicted.
    pub conflicts: u32,
    /// Entries with a staged (index vs HEAD) change.
    pub staged: u32,
    /// Entries with an unstaged tracked change (worktree vs index,
    /// excluding untracked + conflicted-only rows).
    pub unstaged: u32,
    pub untracked: u32,
    pub entries: Vec<StatusEntry>,
    /// HEAD's last commit; `None` on an unborn repository.
    pub last_commit: Option<RepoSummaryCommit>,
    pub remote_url: Option<String>,
    pub has_remote: bool,
}

/// One side of a diff comparison.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    /// Working directory.
    Worktree,
    /// The index (staged content).
    Index,
    /// HEAD commit.
    Head,
    /// Any commit-ish string (sha, branch, tag, ref).
    Commit(String),
}

/// Options for `repo_diff` / `repo_diff_stream` beyond the two sides. The FE
/// omits the field entirely for defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DiffQuery {
    /// Restrict the diff to these paths (prefix-matched); empty = all.
    #[serde(default)]
    pub paths: Vec<String>,
    /// `git diff -w` parity: skip all-whitespace differences.
    #[serde(default)]
    pub ignore_whitespace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DiffLine {
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    /// '+', '-', ' ' (context), or '=' for hunk metadata lines.
    pub origin: char,
    pub text: String,
    /// Word-level highlight ranges (byte start, byte end) within `text`,
    /// filled by the imara-diff word pass; may be empty.
    pub highlights: Vec<(u32, u32)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DiffHunk {
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub binary: bool,
    pub is_image: bool,
    pub additions: u32,
    pub deletions: u32,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct GitSignature {
    pub name: String,
    pub email: String,
    /// Unix seconds.
    pub time: i64,
    /// Timezone offset in minutes east of UTC.
    pub offset_minutes: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommitInfo {
    pub sha: String,
    pub parents: Vec<String>,
    pub author: GitSignature,
    pub committer: GitSignature,
    /// First line of the message. Full bodies are NOT carried on log pages
    /// (they dominate the page payload); fetch on demand via the
    /// `repo_commit_message` command.
    pub summary: String,
    /// Ref decorations (branches/tags/HEAD) pointing at this commit.
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct LogFilter {
    /// All `Option` fields below are `#[ts(optional = nullable)]`: serde
    /// deserializes a missing `Option` field as `None`, so the FE may omit
    /// them (several call sites construct minimal filters), and the
    /// generated TS type keeps them optional properties.
    #[ts(optional = nullable)]
    pub text: Option<String>,
    /// When set, `text` is treated as a regex.
    pub regex: bool,
    #[ts(optional = nullable)]
    pub author: Option<String>,
    #[ts(optional = nullable)]
    pub path: Option<String>,
    /// Multi-pathspec log filter (`git log -- <p1> <p2> ...`): commits
    /// touching ANY of the listed paths. When non-empty it SUPERSEDES
    /// `path` (which stays for the single-path default and is how `follow`
    /// keeps working — see below); `None`/empty = not in effect. Expressed
    /// as `Option` with `#[serde(default)]` + `#[ts(optional = nullable)]`
    /// so the FE may omit the field entirely: ts-rs cannot mark
    /// non-`Option` fields optional in the generated TS, and a required
    /// property would break every existing `LogFilter` literal (same
    /// treatment as the M10 pickaxe fields).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub paths: Option<Vec<String>>,
    #[ts(optional = nullable)]
    pub after_unix: Option<i64>,
    #[ts(optional = nullable)]
    pub before_unix: Option<i64>,
    /// Restrict the walk to these commit-ish roots; empty = all refs + HEAD.
    pub refs: Vec<String>,
    /// Follow renames for the path filter (single-path walks only). With
    /// MULTIPLE paths in effect (`paths` holding 2+, or `paths` non-empty
    /// alongside `path`) `follow` is IGNORED: rename following tracks one
    /// path through its rename history — a multi-path walk has no single
    /// name to shift, and git's own `--follow` is single-path-only too.
    pub follow: bool,
    /// Pickaxe `-S`: only commits whose patch adds or removes this string.
    /// (M10; cost is one tree-diff per candidate commit.)
    #[serde(default)]
    #[ts(optional = nullable)]
    pub pickaxe: Option<String>,
    /// Pickaxe `-G`: only commits whose patch text matches this regex.
    /// (M12; same per-commit tree-diff cost, regex matched over the patch.)
    /// The FE omits the field entirely when unset, so the generated TS type
    /// keeps it an optional property.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub pickaxe_regex: Option<String>,
    /// Hard cap on how many matching commits the WHOLE stream returns: the
    /// page stops at the cap WITHOUT a cursor (so the stream ends there and a
    /// resumed page yields nothing), and the engine walks lazily up to the
    /// cap instead of materialising the full topological order of the head
    /// set. `limit: 1` with `refs: [sha]` is therefore a single-commit lookup
    /// that reads one commit rather than revwalking its whole ancestry (the
    /// parent-commit probes in BlameView / EditorEmptyOverview). `None` or
    /// `0` = uncapped, the default for every paginated log.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub limit: Option<usize>,
}

/// Options for `repo_blame` beyond the path. Every field is `#[serde(default)]`
/// so the FE may omit any of them (a missing `Option` deserializes to `None`,
/// a missing flag to `false`), and older FE payloads that carry only `from`
/// keep working.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BlameQuery {
    /// Commit-ish to blame at; `None` = HEAD (or the workdir file when HEAD
    /// is unborn). Same meaning as the legacy standalone `from` argument.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub from: Option<String>,
    /// Oldest commit bound (`git blame <oldest>..<from>`): lines already
    /// present at `oldest` are attributed to it as the boundary commit.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub oldest: Option<String>,
    /// `-w` parity: attribute through commits that only change whitespace.
    #[serde(default)]
    pub ignore_whitespace: bool,
    /// `--first-parent` parity: follow only the first-parent chain.
    #[serde(default)]
    pub first_parent: bool,
    /// Honor `.git-blame-ignore-revs` at the workdir root: lines whose
    /// content was introduced by a listed commit re-attribute to whichever
    /// earlier commit introduced that content (see `engine::libgit2::blame`).
    #[serde(default)]
    pub ignore_revs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BlameLine {
    pub line_no: u32,
    pub sha: String,
    pub signature: GitSignature,
    /// Final (latest) commit that touched this line.
    pub final_sha: String,
    pub final_signature: GitSignature,
    pub text: String,
    /// True when the line's content was introduced by a commit listed in
    /// `.git-blame-ignore-revs` and the engine could not re-attribute it
    /// (the ignored commit added the line): the FE renders "ignored
    /// commit" styling instead of blaming the listed sha.
    #[serde(default)]
    pub ignored: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepoInfo {
    pub repo_id: RepoId,
    /// Absolute workdir path (POSIX path on the device for remote repos).
    pub root: String,
    /// Directory name (tab title).
    pub name: String,
    /// True when the repo is bare (no workdir).
    pub bare: bool,
    pub git_dir: String,
    /// Device id when this is a remote (SSH) project; None for local repos.
    #[serde(default)]
    pub device_id: Option<String>,
}

// ---------- M2: mutation model ----------

/// Which lines of a hunk to (un)stage: inclusive ranges over the NEW-side
/// line numbers (matching what the diff viewer displays).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum StageTarget {
    /// Whole file by path.
    File(String),
    /// One hunk (hunk index within the file's current diff, worktree vs index).
    Hunk { path: String, hunk: u32 },
    /// Selected lines within one hunk.
    Lines {
        path: String,
        hunk: u32,
        ranges: Vec<LineRange>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StageRequest {
    pub targets: Vec<StageTarget>,
    /// true = remove from index (restore from HEAD), false = add to index.
    pub unstage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommitOptions {
    pub message: String,
    pub amend: bool,
    pub no_verify: bool,
    pub allow_empty: bool,
    /// Override author (name/email); committer stays the configured identity.
    pub author: Option<GitSignature>,
    /// Append a `Signed-off-by:` trailer for the configured committer
    /// identity (`git commit -s`). Additive: absent on the wire = false.
    #[serde(default)]
    pub signoff: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SigningInfo {
    pub active: bool,
    /// "openpgp" | "ssh" | "x509" (git config gpg.format).
    pub format: String,
    pub key_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HookInfo {
    /// "pre-commit", "commit-msg", "pre-push", ...
    pub kind: String,
    pub present: bool,
    pub executable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FetchOptions {
    pub remote: String,
    pub prune: bool,
    /// Fetch only these refs; empty = all.
    pub refs: Vec<String>,
    /// Fetch depth. Deepening an existing shallow clone works through the
    /// current libgit2 fetch lane over network transports
    /// (`git_fetch_options.depth` negotiates the new shallow boundary
    /// against the remote, same as `git fetch --depth=<n>`); `None` =
    /// unlimited. libgit2 limitation, documented on the lane: the LOCAL
    /// transport (plain paths / `file://`) refuses shallow negotiation
    /// outright ("shallow fetch is not supported by the local transport") —
    /// local remotes deepen through the CLI lane instead, which carries the
    /// same `--depth=<n>` flag.
    pub depth: Option<u32>,
    /// `--unshallow`: fetch the FULL history back into a shallow clone.
    /// libgit2 cannot unshallow (no way to clear the shallow boundary), so
    /// this routes through the git CLI like atomic push: `fetch_impl` asks
    /// for it via `EngineError::Unsupported` and the IPC `fetch` command
    /// maps that to `cli::fetch_via_cli`. `Option` + `#[serde(default)]` +
    /// `#[ts(optional = nullable)]` so the FE may omit the field (ts-rs
    /// cannot make a plain `bool` optional in the generated TS); missing/
    /// null/false all mean "no unshallow".
    #[serde(default)]
    #[ts(optional = nullable)]
    pub unshallow: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PullOptions {
    pub remote: String,
    /// Branch to pull; empty = upstream of current branch.
    pub branch: String,
    /// Fail instead of creating a merge when not fast-forward.
    pub ff_only: bool,
    /// Pull with rebase (git pull --rebase semantics).
    pub rebase: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PushOptions {
    pub remote: String,
    /// Branch to push; empty = current. Ignored when `refs` is non-empty.
    pub branch: String,
    /// Force (plain `+` refspec).
    pub force: bool,
    /// Force only if the remote still matches the last-fetched tracking ref
    /// (`--force-with-lease`, approximated client-side: the tracking ref is
    /// the lease value — see netops.rs).
    pub force_with_lease: bool,
    /// Set upstream while pushing (-u).
    pub set_upstream: bool,
    /// Explicit refs to push (`refs/heads/x`, `refs/tags/y`, or bare branch
    /// names); empty = `branch`.
    pub refs: Vec<String>,
    /// Push every local tag (`--tags`).
    pub tags: bool,
    /// Delete the remote refs named in `refs` instead of updating them.
    pub delete: bool,
    /// Push all refs as one atomic transaction (`--atomic`): the remote
    /// accepts the whole update or rejects every ref. git2-rs does not
    /// expose libgit2's `GIT_PUSH_ATOMIC` flag, so atomic pushes route
    /// through the git CLI (see `engine::netops::push_impl_ext`).
    #[serde(default)]
    pub atomic: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct NetStats {
    pub received_bytes: u64,
    pub objects: u32,
    pub updated_refs: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BranchInfo {
    pub name: String,
    pub sha: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub gone: bool,
    pub is_head: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteInfo {
    pub name: String,
    pub url: String,
    pub push_url: Option<String>,
}

/// One tag with its metadata (annotated tags carry tagger + message).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TagInfo {
    pub name: String,
    /// The tag ref's direct target (tag object for annotated, commit for
    /// lightweight).
    pub sha: String,
    /// The peeled commit the tag points at.
    pub target: String,
    pub annotated: bool,
    pub tagger: Option<GitSignature>,
    pub message: Option<String>,
}

/// One remote-tracking branch (`refs/remotes/<remote>/<name>`).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteBranchInfo {
    pub remote: String,
    /// Short name after `<remote>/`.
    pub name: String,
    pub sha: String,
    /// Local branch whose upstream is this remote branch, when any.
    pub tracked_by: Option<String>,
}

/// Configured external merge tools (read from git config).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MergetoolInfo {
    /// `merge.tool` — the CLI-preferred tool.
    pub tool: Option<String>,
    /// `merge.guitool` — the GUI-preferred tool.
    pub gui_tool: Option<String>,
    /// `mergetool.<tool>.path` for the resolved tool, when configured.
    #[serde(default)]
    pub path: Option<String>,
    /// `mergetool.<tool>.cmd` for the resolved tool, when configured.
    #[serde(default)]
    pub cmd: Option<String>,
}

/// Result of one `git mergetool` run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MergetoolResult {
    pub success: bool,
    /// Combined trimmed stdout+stderr (diagnostics for the FE dialog).
    pub output: String,
}

// ---------- M10: bisect / describe ----------

/// `bisect_mark` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum BisectMark {
    Good,
    Bad,
    Skip,
}

/// Live bisect state (`active: false` = no bisect in progress).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BisectState {
    pub active: bool,
    /// Current bad tip (first-bad candidate while active; the answer when
    /// `remaining == 0`).
    pub bad: String,
    /// Known-good commit (None = no good marked yet).
    pub good: Option<String>,
    /// Commit HEAD is detached on for probing.
    pub current: Option<String>,
    /// Candidates still under test (0 = `bad` is the first bad commit).
    pub remaining: usize,
    pub skipped: Vec<String>,
    /// HEAD when the bisect started (reset target).
    pub orig_head: String,
    pub orig_branch: Option<String>,
    /// Mark history, oldest first (M12: `bisect_log` / shown in the banner).
    #[serde(default)]
    pub log: Vec<BisectLogEntry>,
}

/// One recorded mark in the bisect history (M12).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BisectLogEntry {
    /// "good" | "bad" | "skip".
    pub mark: String,
    pub sha: String,
    /// Unix seconds when the mark was recorded.
    pub at: i64,
}

// ---------- M11: repo health / maintenance ----------

/// Health snapshot for one repository (fs-only reads; no CLI).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepoHealth {
    /// Size of the `.git` directory.
    pub git_size_bytes: u64,
    /// Size of the worktree (tracked + untracked files).
    pub worktree_size_bytes: u64,
    pub loose_objects: u64,
    /// `git count-objects -v` pack size in KiB when freshly measured;
    /// null until the first `count_objects` op runs.
    pub packed_objects: Option<u64>,
    pub pack_files: u64,
    /// `objects/info/commit-graph` present (revwalk acceleration).
    pub has_commit_graph: bool,
    pub commit_graph_bytes: u64,
    pub packed_refs: bool,
    /// Last `gc.log` modification (unix seconds), when any.
    pub last_gc: Option<i64>,
    /// Dangling object count from `git fsck` (M12; null until first run —
    /// fsck walks every object, so it is only computed on demand).
    #[serde(default)]
    pub fsck_dangling: Option<u64>,
    /// Sample of dangling object shas (cap 10) from the same run.
    #[serde(default)]
    pub fsck_samples: Vec<String>,
}

/// Sparse-checkout state (`git sparse-checkout list`, cone mode flag).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SparseInfo {
    pub enabled: bool,
    pub cone: bool,
    pub patterns: Vec<String>,
}

/// `git lfs` availability + what the repo tracks through it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct LfsStatus {
    /// `git lfs version` succeeded.
    pub installed: bool,
    /// Detail line from `git lfs version` (or the failure reason).
    pub version: Option<String>,
    /// `filter=lfs` patterns declared in tracked `.gitattributes` files.
    pub tracked_patterns: Vec<String>,
}

/// One git-lfs file lock (`git lfs locks`, Phase 5). Parsed from
/// `git lfs locks --json`; the plain-text fallback fills the same shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct LfsLock {
    /// The lock id assigned by the LFS server.
    pub id: String,
    /// Path relative to the repo root.
    pub path: String,
    /// Owner display name ("" when the server reports none).
    pub owner: String,
}

// ---------- Phase 5: git notes ----------

/// One git note attached to a commit (`git notes`, Phase 5). `ref` is the
/// full notes ref the note lives under (`refs/notes/commits` by default);
/// a commit can carry one note per notes ref.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct NoteInfo {
    // Renamed on the wire: `ref` is a Rust keyword (written `r#ref` here)
    // and ts-rs mirrors the serde rename into the generated TS type.
    #[serde(rename = "ref")]
    pub r#ref: String,
    /// The note body (multi-line, verbatim).
    pub text: String,
}

// ---------- M12: signature verification / branch trash ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum SignatureKind {
    Gpg,
    Ssh,
}

/// Verification status of one commit's signature (M12). Signed commits are
/// verified through the git CLI so gpg/ssh-agent behave exactly like the
/// terminal (`verify-commit` honors `gpg.ssh.allowedSignersFile`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommitSignature {
    /// False = the commit object carries no signature at all.
    pub signed: bool,
    pub kind: Option<SignatureKind>,
    /// Some(true) = valid; Some(false) = bad signature; None = signed but
    /// not verifiable here (missing key / no allowed_signers for SSH).
    pub valid: Option<bool>,
    /// Trimmed tool output (why it failed / who signed), for tooltips.
    pub detail: String,
}

/// One deleted branch preserved under `refs/mygitui/trash/*` (M12).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BranchTrashEntry {
    /// Trash id: `<sanitized-branch-name>-<unix-millis>`.
    pub id: String,
    /// Original branch name.
    pub name: String,
    /// Commit the branch pointed at when deleted.
    pub sha: String,
    /// Unix seconds when it was deleted.
    pub deleted_at: i64,
}

// ---------- M3: power + safety model ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    Ours,
    Theirs,
    Both,
}

/// One conflicted path, with blob availability for the 3-way editor.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ConflictFile {
    pub path: String,
    /// Base ("stage 1") content, when a merge base exists.
    pub has_base: bool,
    pub has_ours: bool,
    pub has_theirs: bool,
    /// Which sequencer is active: merge / cherry-pick / revert / rebase.
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum MergeOutcome {
    FastForward,
    Merged,
    Conflicted,
    UpToDate,
    /// `--squash`: the merge result is staged (SQUASH_MSG written), no merge
    /// state, no commit — the user's next commit is a normal 1-parent commit.
    Squashed,
    /// `--no-commit`: the merge went cleanly but stops before committing;
    /// MERGE_HEAD stays live so the finishing commit is a merge commit.
    NoCommit,
}

/// How conflicting hunks auto-resolve during a merge (`-X ours` / `-X theirs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum MergeFavor {
    #[default]
    None,
    Ours,
    Theirs,
}

/// Options for `merge_branch` (mirrors the `git merge` flags mygitui exposes).
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MergeOptions {
    /// Force a merge commit even when a fast-forward is possible (`--no-ff`).
    pub no_ff: bool,
    /// Stage the merge result without committing or merge state (`--squash`).
    pub squash: bool,
    /// Perform the merge but stop before creating the commit (`--no-commit`).
    pub no_commit: bool,
    /// Auto-resolve conflicting hunks in favor of one side (`-X ours/theirs`).
    pub favor: MergeFavor,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MergeResult {
    pub outcome: MergeOutcome,
    pub conflicts: Vec<ConflictFile>,
    pub new_head: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum ResetKind {
    Soft,
    Mixed,
    Hard,
    /// `git reset --keep` (CLI): move HEAD and update files that changed
    /// between HEAD and the target, refusing to clobber uncommitted changes
    /// to those files.
    Keep,
    /// `git reset --merge` (CLI): like mixed, plus update files changed
    /// between HEAD and the target; unrelated local edits survive, a
    /// conflicting dirty file aborts with no changes.
    Merge,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RebaseStep {
    /// Commit sha being rewritten.
    pub sha: String,
    pub action: String,
    pub new_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RebaseState {
    pub active: bool,
    pub plan: Vec<RebaseStep>,
    pub current: usize,
    /// When set: paused for `edit` — user amends the worktree, then continues.
    pub paused_for_edit: bool,
    /// When set: paused on a conflicted step — the index holds unmerged
    /// entries; the user resolves them (status panel), then continues —
    /// or drops the step entirely via `rebase_skip`.
    #[serde(default)]
    pub paused_for_conflict: bool,
    /// When set: paused for a failed `exec` — user fixes, then continues
    /// (the step re-runs), or advances past it via `rebase_skip` (the exec
    /// records nothing). Diagnostics in `exec_error`. (M10)
    #[serde(default)]
    pub paused_for_exec: bool,
    #[serde(default)]
    pub exec_error: Option<String>,
    /// Commit-sha mapping applied so far (old → new).
    pub rewritten: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StashInfo {
    pub index: u32,
    pub sha: String,
    pub message: String,
    pub author: GitSignature,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct WorktreeInfo {
    pub path: String,
    pub name: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub locked: bool,
    pub prunable: Option<String>,
    /// True for the main worktree itself, not a linked one (M12).
    #[serde(default)]
    pub is_main: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ReflogEntry {
    pub old_sha: String,
    pub new_sha: String,
    pub signature: GitSignature,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CheckpointInfo {
    pub id: String,
    pub reason: String,
    /// Hidden ref holding the snapshot commit.
    pub ref_name: String,
    pub created_at: i64,
    pub branch: Option<String>,
    /// Working tree was captured too (stash-style 2nd parent).
    pub has_worktree_state: bool,
}

// ---------- M3: dangerous-op previews (lane D4) ----------

/// One path a dangerous op would change.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PreviewFile {
    pub path: String,
    /// "modified" | "added" | "deleted" (ops that list commits use the
    /// commit summary here instead).
    pub change: String,
}

/// Pure preview of what a dangerous operation would do — computed without
/// touching the workdir, index, or any ref.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PreviewInfo {
    /// The previewed op kind ("reset_hard", "clean", "checkout_force",
    /// "branch_delete").
    pub kind: String,
    /// One-line human summary.
    pub summary: String,
    pub files: Vec<PreviewFile>,
}

// ---------- M4: housekeeping ----------

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SubmoduleInfo {
    pub path: String,
    pub name: String,
    pub url: String,
    /// Checked-out commit in the worktree (None when not initialized).
    pub head_sha: Option<String>,
    /// Commit the superproject records.
    pub recorded_sha: String,
    pub initialized: bool,
    /// "new commits", "modified content", "untracked content", "" = clean.
    pub status: String,
}

#[cfg(test)]
mod error_envelope_tests {
    use super::*;

    /// The wire form is a single-line JSON object with the version marker;
    /// `ErrCode` serializes snake_case (the FE's typed discriminator).
    #[test]
    fn envelope_serializes_marker_and_snake_case_code() {
        let json = IpcErrorEnvelope::new(ErrCode::Engine, "git error: boom").to_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed["mygitui_error"], serde_json::json!(1));
        assert_eq!(parsed["code"], "engine");
        assert_eq!(parsed["message"], "git error: boom");
        assert_eq!(parsed["detail"], serde_json::Value::Null);
    }

    /// Every ErrCode value round-trips through the wire form (one assert per
    /// code so a serde rename typo fails the exact variant, not a neighbor).
    #[test]
    fn every_err_code_serializes_snake_case() {
        let codes = [
            (ErrCode::Cancelled, "cancelled"),
            (ErrCode::Engine, "engine"),
            (ErrCode::Cli, "cli"),
            (ErrCode::Invalid, "invalid"),
            (ErrCode::NotFound, "not_found"),
            (ErrCode::Unsupported, "unsupported"),
            (ErrCode::Timeout, "timeout"),
            (ErrCode::Forge, "forge"),
            (ErrCode::Io, "io"),
            (ErrCode::Unknown, "unknown"),
        ];
        for (code, wire) in codes {
            let json = IpcErrorEnvelope::new(code, "m").to_json();
            assert_eq!(
                json,
                format!(
                    "{{\"mygitui_error\":1,\"code\":\"{wire}\",\"message\":\"m\",\"detail\":null}}"
                ),
                "{wire}"
            );
        }
    }

    /// `detail` carries structured context (forge pass-through shape).
    #[test]
    fn envelope_round_trips_detail() {
        let env = IpcErrorEnvelope::new(ErrCode::Forge, "already exists")
            .with_detail("https://example.com/pr/7");
        assert_eq!(env.detail.as_deref(), Some("https://example.com/pr/7"));
        let parsed: IpcErrorEnvelope = serde_json::from_str(&env.to_json()).expect("round trip");
        assert_eq!(parsed, env);
    }

    /// The cancelled envelope carries code `cancelled` — the single shape
    /// the op-queue classifier (`OpOutcome::for_error`) and the FE's
    /// `isCancellationError` both accept as structured cancellation.
    #[test]
    fn cancelled_envelope_carries_cancelled_code() {
        let env = IpcErrorEnvelope::cancelled();
        assert_eq!(env.code, ErrCode::Cancelled);
        let parsed: IpcErrorEnvelope = serde_json::from_str(&env.to_json()).expect("valid json");
        assert_eq!(parsed.code, ErrCode::Cancelled);
        assert_eq!(parsed.mygitui_error, IpcErrorEnvelope::VERSION);
    }
}
