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

use crate::filekind::FileKind;

use super::failure::RecoveryPlan;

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
    /// What went wrong and how to recover (`engine::failure`), attached
    /// to failed git ops by the op-queue lanes. Additive (absent on older
    /// peers and on success paths): readers treat a missing value as "no
    /// plan".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub recovery: Option<RecoveryPlan>,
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
            recovery: None,
        }
    }

    /// Attaches structured context (builder style).
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Attaches a recovery plan (builder style).
    pub fn with_recovery(mut self, recovery: RecoveryPlan) -> Self {
        self.recovery = Some(recovery);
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
    /// The file's type changed (regular file ↔ symlink, file ↔ submodule
    /// gitlink): distinct from `Modified` so the UI can badge it `T`.
    Typechanged,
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

/// Per-file line counts for one status path (task 1.1), computed lazily by
/// `repo_status_counts` for an explicit path list — never folded into
/// `repo_status` itself (the cheap incremental status scan stays diff-free).
/// `index_*` is HEAD→index (the Staged side), `worktree_*` is index→workdir
/// (the Changes side, untracked files included as pure additions). A side
/// with no delta reports `0`; a binary delta on a side reports `null` for
/// both counts of that side (the FE renders "bin"). Renames are keyed by the
/// NEW path (the status row's path); callers asking about a rename should
/// pass `old_path` alongside it so rename pairing can see both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FileCounts {
    pub path: String,
    pub index_additions: Option<u32>,
    pub index_deletions: Option<u32>,
    pub worktree_additions: Option<u32>,
    pub worktree_deletions: Option<u32>,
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

/// Whitespace handling for a diff (task 1.9): supersedes the legacy
/// `ignore_whitespace: bool` on [`DiffQuery`]/[`StageRequest`] while staying
/// wire-compatible — when `whitespace` is present it wins; otherwise the
/// legacy flag maps `true` → [`WhitespaceMode::IgnoreAll`] (`git diff -w`)
/// and `false` → [`WhitespaceMode::All`]. Each mode maps 1:1 onto a libgit2
/// `DiffOptions` flag (local engine, see `engine::libgit2::diff_opts`) and a
/// git CLI flag (remote engine, see `remote::engine`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum WhitespaceMode {
    /// Show every change, whitespace included (the default).
    #[default]
    All,
    /// Ignore all whitespace (`git diff -w` / `--ignore-all-space`).
    IgnoreAll,
    /// Ignore whitespace changes at end of line
    /// (`--ignore-space-at-eol`); indentation changes still show.
    IgnoreAtEol,
    /// Ignore changes in the amount of whitespace
    /// (`--ignore-space-change`); leading-whitespace inserts still show.
    IgnoreSpaceChange,
    /// Ignore blank-line changes (`--ignore-blank-lines`).
    IgnoreBlankLines,
}

impl WhitespaceMode {
    /// Legacy `ignore_whitespace` bool → mode (`true` is `git diff -w`).
    pub fn from_legacy_ignore(flag: bool) -> Self {
        if flag {
            Self::IgnoreAll
        } else {
            Self::All
        }
    }

    /// Whether this is the legacy `-w` mode (`IgnoreAll`).
    pub fn is_ignore_all(self) -> bool {
        matches!(self, Self::IgnoreAll)
    }

    /// Apply to libgit2 `DiffOptions` (the local engine's flag per mode).
    pub fn apply_to(self, opts: &mut git2::DiffOptions) {
        match self {
            Self::All => {}
            Self::IgnoreAll => {
                opts.ignore_whitespace(true);
            }
            Self::IgnoreAtEol => {
                opts.ignore_whitespace_eol(true);
            }
            Self::IgnoreSpaceChange => {
                opts.ignore_whitespace_change(true);
            }
            Self::IgnoreBlankLines => {
                opts.ignore_blank_lines(true);
            }
        }
    }

    /// git CLI flag fragment for the remote engine (`""` for `All`).
    pub fn cli_flag(self) -> &'static str {
        match self {
            Self::All => "",
            Self::IgnoreAll => " --ignore-all-space",
            Self::IgnoreAtEol => " --ignore-space-at-eol",
            Self::IgnoreSpaceChange => " --ignore-space-change",
            Self::IgnoreBlankLines => " --ignore-blank-lines",
        }
    }
}

/// Resolved render-time diff options threaded through the engine trait
/// (internal, not serialized): the whitespace mode plus the requested hunk
/// context (task 1.8). `context_lines: None` = libgit2/git default (3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiffRenderOptions {
    pub whitespace: WhitespaceMode,
    pub context_lines: Option<u32>,
}

impl DiffRenderOptions {
    /// The legacy bool-shaped query (`ignore_ws` = `git diff -w` parity).
    pub fn from_legacy_ignore_ws(ignore_ws: bool) -> Self {
        Self {
            whitespace: WhitespaceMode::from_legacy_ignore(ignore_ws),
            context_lines: None,
        }
    }

    /// Apply both knobs to libgit2 `DiffOptions`.
    pub fn apply_to(self, opts: &mut git2::DiffOptions) {
        self.whitespace.apply_to(opts);
        if let Some(lines) = self.context_lines {
            opts.context_lines(lines);
        }
    }
}

/// Options for `repo_diff` / `repo_diff_stream` beyond the two sides. The FE
/// omits the field entirely for defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DiffQuery {
    /// Restrict the diff to these paths (prefix-matched); empty = all.
    #[serde(default)]
    pub paths: Vec<String>,
    /// DEPRECATED (task 1.9): legacy `git diff -w` parity flag, kept for
    /// wire compat. Superseded by `whitespace` — when `whitespace` is
    /// present it wins; otherwise `true` maps to `IgnoreAll` and `false`
    /// to `All`. New callers send `whitespace`.
    #[serde(default)]
    pub ignore_whitespace: bool,
    /// Whitespace mode (task 1.9). Additive optional: absent/`null` falls
    /// back to the legacy `ignore_whitespace` mapping above.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub whitespace: Option<WhitespaceMode>,
    /// Hunk context lines (task 1.8): `None` = the libgit2/git default (3);
    /// `Some(0)` = change lines only (`-U0`).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub context_lines: Option<u32>,
}

impl DiffQuery {
    /// The effective whitespace mode: explicit `whitespace` wins, else the
    /// legacy bool mapping.
    pub fn whitespace_mode(&self) -> WhitespaceMode {
        self.whitespace
            .unwrap_or_else(|| WhitespaceMode::from_legacy_ignore(self.ignore_whitespace))
    }

    /// The resolved engine-side render options for this query.
    pub fn render_options(&self) -> DiffRenderOptions {
        DiffRenderOptions {
            whitespace: self.whitespace_mode(),
            context_lines: self.context_lines,
        }
    }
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

/// A gitlink (submodule) change: the commit the superproject records on
/// each side of the diff, `None` where that side is not a gitlink.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SubmoduleChange {
    pub old_commit: Option<String>,
    pub new_commit: Option<String>,
}

/// Git mode bits of a symlink entry (its blob is the link text).
pub const LINK_MODE: u32 = 0o120000;
/// Git mode bits of a submodule (gitlink) entry: the oid names a commit.
pub const GITLINK_MODE: u32 = 0o160000;
/// The file-type mask of a git mode (`mode & REGULAR_FILE_MODE_MASK`).
pub const REGULAR_FILE_MODE_MASK: u32 = 0o170000;
/// The file-type bits of a regular-file git mode.
pub const REGULAR_FILE_MODE: u32 = 0o100000;

/// One file of a diff. The first seven fields predate ADR 0020; the rest
/// are the git **change kind** metadata the Diff viewer used to infer
/// from hunk shape. All are `#[serde(default)]` + `#[ts(optional =
/// nullable)]` so older payloads (and the test literals that mirror
/// them) stay valid: a missing `status` means "infer from `hunks`",
/// exactly what every host did before.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub binary: bool,
    /// Extension hint kept for callers that exclude images without
    /// classifying content; `repo_blob_info`'s kind is the truth.
    pub is_image: bool,
    pub additions: u32,
    pub deletions: u32,
    pub hunks: Vec<DiffHunk>,
    /// Git status letter (`added`, `deleted`, `modified`, `renamed`,
    /// `copied`, `typechanged`, `untracked`, …).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub status: Option<ChangeKind>,
    /// Raw git file modes (`0o100644` = `33188`); `None` where the side
    /// does not exist.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub old_mode: Option<u32>,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub new_mode: Option<u32>,
    /// Byte sizes of each side's content (`None` when unknown).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub old_size: Option<u64>,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub new_size: Option<u64>,
    /// Hex blob oids as git recorded them (zero for untracked files).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub old_oid: Option<String>,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub new_oid: Option<String>,
    /// Stored link text on each side when that side is a symlink.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub old_link_target: Option<String>,
    #[serde(default)]
    #[ts(optional = nullable)]
    pub link_target: Option<String>,
    /// Present when either side is a gitlink.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub submodule: Option<SubmoduleChange>,
}

/// Kind, MIME and size of one diff side's content (`repo_blob_info`):
/// the bounded companion to [`FileDiff`]'s change metadata. A diff page
/// never classifies content up front; the Diff viewer asks for this when
/// a file is expanded, so the cost scales with what the user opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct BlobInfo {
    /// Total size in bytes (the whole content, not what was examined).
    pub size: u64,
    pub kind: FileKind,
    pub mime: String,
    /// Stored link text when `kind` is `symlink`.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub link_target: Option<String>,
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

/// One row of `repo_remote_contains`: which remotes can reach `sha` through
/// any of their remote-tracking refs — `git branch -r --contains <sha>`
/// semantics (see `engine/pushed.rs`). Drives the reset dialog's
/// "already pushed" awareness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RemoteContains {
    pub sha: String,
    /// Remote names (e.g. "origin") with at least one remote-tracking ref
    /// whose tip can reach the commit. Empty when none do — or when the
    /// check was incomplete, which `unknown` reports.
    pub remotes: Vec<String>,
    /// True whenever the check could NOT be completed for this sha (walk
    /// cap hit, object missing, lane command failed): consumers must then
    /// take the cautious "assume pushed" path instead of trusting the
    /// (possibly empty) `remotes` list.
    pub unknown: bool,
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
    /// Pickaxe `-S`: only commits whose patch changes the occurrence COUNT
    /// of this string (git semantics, task 1.14): occurrences in `+` lines
    /// vs `-` lines differ. A pure move of a line containing the string
    /// does not match. (M10; cost is one tree-diff per candidate commit.)
    #[serde(default)]
    #[ts(optional = nullable)]
    pub pickaxe: Option<String>,
    /// Pickaxe `-G`: only commits whose patch has a `+`/`-` line matching
    /// this regex (per line, task 1.14 — not over the concatenated patch
    /// buffer, so `^`/`$` bind to line edges).
    /// (M12; same per-commit tree-diff cost.)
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
    // --- History filter parity, batch 1 (task 1.13) -----------------------
    // All fields below are additive and `Option`-shaped with
    // `#[serde(default)]`, following the `paths`/`pickaxe_regex` precedent:
    // payloads that omit them deserialize to `None` = the pre-1.13
    // behaviour (no filtering), and `#[ts(optional = nullable)]` keeps the
    // generated TS properties optional so existing FE `LogFilter` literals
    // keep compiling untouched. (ts-rs only allows `#[ts(optional)]` on
    // `Option` fields — `IsOption` is unimplemented for `bool`/enums — so
    // the plan's `bool`/`Vec` sketches become `Option<bool>` /
    // `Option<Vec<String>>`; `None` and the explicit default value behave
    // identically in both engines.)
    /// `--first-parent`: follow only the first-parent chain from each walk
    /// root (side-branch commits reachable only through a merge's second
    /// (or later) parent are excluded). This changes the reachable SET, so
    /// the local engine folds it into the topological-order cache key and
    /// prunes parent edges while building the DAG — it is not a cheap
    /// post-cache predicate.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub first_parent: Option<bool>,
    /// Merge-commit filter (`--merges` / `--no-merges`): a per-commit
    /// predicate on the parent count, applied after the walk.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub merge_mode: Option<MergeMode>,
    /// `^ref` exclusions (`git log ..^ref`-style roots): commits reachable
    /// from any of these refs are hidden from the walk (revwalk `hide`).
    /// Like `first_parent` this changes the reachable set, so it is part
    /// of the topo-order cache key. The FE range input (`A..B` /
    /// `A...B`) is converted into `refs` roots + entries here.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub exclude_refs: Option<Vec<String>>,
    /// `--invert-grep`: keep commits whose message does NOT match
    /// `text`/`regex` (a no-op when no text filter is set).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub invert_grep: Option<bool>,
    /// `--committer`: case-insensitive substring matched against the
    /// committer's `Name <email>` (mirrors the `author` filter, which git
    /// also matches case-insensitively).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub committer: Option<String>,
    /// Date-filter clock: when true, `after_unix`/`before_unix` compare
    /// against the AUTHOR time instead of the committer time (the default,
    /// matching git's `--since`/`--until` and the pre-1.13 behaviour).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub author_date: Option<bool>,
    /// `-i` for the `regex` text search: compile the pattern
    /// case-insensitively. Only affects regex mode — the substring search
    /// is already case-insensitive.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub regex_case_insensitive: Option<bool>,
}

/// Merge-commit predicate for [`LogFilter::merge_mode`] (task 1.13): one
/// enum instead of the `merges_only`/`no_merges` bool pair the plan sketched,
/// so the two modes can never be set simultaneously. `All` is the default
/// and preserves the pre-1.13 behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum MergeMode {
    /// Every commit passes (the default).
    #[default]
    All,
    /// Only merge commits (two or more parents; `git log --merges`).
    Merges,
    /// Only non-merge commits (`git log --no-merges`).
    NoMerges,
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
    ///
    /// `fingerprint` is the render-time identity of that hunk (see
    /// `diffcore::hunk_fingerprint` for the canonical spec shared with the
    /// FE): the backend recomputes it from the freshly-built diff and
    /// REJECTS the target on mismatch instead of blindly trusting the
    /// positional index against a possibly-stale rendered diff. Additive
    /// optional: absent/`null` keeps the legacy index-only behavior for
    /// callers that cannot supply one.
    Hunk {
        path: String,
        hunk: u32,
        #[serde(default)]
        #[ts(optional = nullable)]
        fingerprint: Option<String>,
    },
    /// Selected lines within one hunk. `fingerprint` has the same meaning
    /// (and optionality) as on [`StageTarget::Hunk`].
    Lines {
        path: String,
        hunk: u32,
        ranges: Vec<LineRange>,
        #[serde(default)]
        #[ts(optional = nullable)]
        fingerprint: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StageRequest {
    pub targets: Vec<StageTarget>,
    /// true = remove from index (restore from HEAD), false = add to index.
    pub unstage: bool,
    /// Additive (task 0.14): extra targets applied in the OPPOSITE direction
    /// to `unstage` in the same call/op-queue slot, after `targets` (with
    /// `unstage: false` these are unstage targets — the name's intended use;
    /// mirror the primary direction for the reverse). One mixed
    /// stage+unstage selection is therefore a single request whose failure
    /// can report exactly how many targets landed. Absent on the wire =
    /// empty (backwards compatible). Expressed as `Option<Vec<…>>` with
    /// `#[serde(default)]` + `#[ts(optional = nullable)]` (the `LogFilter`
    /// pattern): ts-rs cannot mark a non-`Option` field optional, and a
    /// required TS property would break every existing `StageRequest`
    /// literal.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub also_unstage: Option<Vec<StageTarget>>,
    /// Additive (task 1.9): the whitespace mode the RENDERED diff was built
    /// with, so `diffcore` recomputes the source diff with the same options
    /// and hunk indices/fingerprints line up (a fingerprinted target staged
    /// against a ws-filtered render would otherwise always mismatch).
    /// Absent/`null` = `All` (the historical behavior for every caller that
    /// renders without a ws mode).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub whitespace: Option<WhitespaceMode>,
    /// Additive (task 1.8): the hunk context the rendered diff was built
    /// with, for the same fingerprint/index integrity as `whitespace`
    /// (expanded context merges hunks and shifts `old_start`). Absent/`null`
    /// = the default context (3).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub context_lines: Option<u32>,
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
    /// Task 1.2 ("commit checked"): repo-relative paths pre-staged
    /// (workdir → index) inside this same commit op, before the commit
    /// itself runs — GitHub Desktop semantics for committing a selection
    /// that includes unstaged files. Absent/`null`/empty = commit the
    /// index as-is (the historical behavior). The pre-stage happens BEFORE
    /// the hooks/signing CLI routing decision, so the CLI lane commits the
    /// just-staged index with hooks and signing really running.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub paths: Option<Vec<String>>,
    /// Commit without signing for this call (`git commit --no-gpg-sign`):
    /// overrides `commit.gpgsign` for one retry. Additive: absent/null/
    /// false = normal signing behaviour. `Option` for the same ts-rs reason
    /// as `FetchOptions::unshallow`.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub no_sign: Option<bool>,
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
    /// Pin a recovery push to the tracking OID shown at confirmation.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub lease_expected: Option<String>,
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
    /// Skip pre-push hooks for this push (`git push --no-verify`): the
    /// recovery retry after a hook failure. Additive: absent/null/false =
    /// hooks run (routed through the CLI when a runnable hook exists).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub no_verify: Option<bool>,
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
    /// Fail unless the merge can fast-forward (`--ff-only`); checked from the
    /// pure merge analysis before anything in the worktree/index is touched.
    #[serde(default)]
    pub ff_only: bool,
    /// Caller-supplied merge commit message (the merge dialog's editable
    /// field); `None`/blank falls back to the generated default message.
    #[serde(default)]
    pub message: Option<String>,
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
    /// First parent of the stash commit: the base the stash was taken on,
    /// i.e. the old side of `stash show` (the new side is `sha`). Lets the
    /// Diff viewer load either side's content (ADR 0020). `None` on a
    /// payload from a peer that predates it.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub base_sha: Option<String>,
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
