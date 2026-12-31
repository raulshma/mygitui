//! Failure diagnosis for git operations: the ONE place that turns a failed
//! op into a typed [`FailureKind`] plus a [`RecoveryPlan`] the UI can offer
//! on the spot (state-machines.md archetype 2 — type the wire, keep one
//! sentinel comparison site).
//!
//! Division of labour: the backend DIAGNOSES (it has the error object, the
//! git2 error class/code and the repository in hand), the frontend EXECUTES
//! (it owns prompts, confirmations, navigation and the original call to
//! replay). The plan rides on the error envelope
//! ([`IpcErrorEnvelope::recovery`]) so it reaches the UI through both
//! channels — the op's `op-progress` done event and the command's
//! rejection — without a new transport.
//!
//! Cost model (performance budget): diagnosis runs on the FAILURE PATH ONLY
//! and uses no network, no subprocess and no worktree scan. Text rules are
//! case-folded substring anchors over a bounded prefix of the message; the
//! repository facts are O(1) lookups (state, one ref, one `stat`) gathered
//! lazily, only for the kinds whose plan needs them.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use git2::build::CheckoutBuilder;
use git2::{
    BranchType, CheckoutNotificationType, ErrorClass, ErrorCode, Repository, RepositoryState,
};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::git_engine::EngineError;
use super::types::{ConflictResolution, IpcErrorEnvelope};

/// Longest message prefix the text rules look at. Git/libgit2 error text is
/// short; the bound keeps a pathological multi-thousand-line checkout
/// listing from being scanned (the file list is still extracted, capped).
const SCAN_LIMIT: usize = 8 * 1024;
/// Evidence entries kept in a plan (dirty-file lists, remote reasons…).
const EVIDENCE_CAP: usize = 20;

/// Single sentinel check for Git Credential Manager failing to access
/// Windows Credential Manager (`wincredman`) from a non-interactive SSH
/// session. Shared by failure diagnosis and remote error annotation so the
/// substring literals live in one place.
pub(crate) fn is_wincredman_ssh_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("wincredman") && lower.contains("unable to persist credentials")
}

/// Single sentinel check for OpenSSH refusing a git remote's host key:
/// either the key is unknown (no `known_hosts` entry, so a non-interactive
/// session cannot answer the first-contact prompt) or it changed since it
/// was pinned. Shared by failure diagnosis and remote error annotation so
/// the substring literals live in one place.
pub(crate) fn is_host_key_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
}

/// The changed-key half of [`is_host_key_error`]: the presented key differs
/// from the pinned one. Unlike the unknown case this is never auto-trusted
/// (the plan offers a terminal for out-of-band verification instead).
pub(crate) fn is_host_key_changed(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains("remote host identification has changed")
}

/// What went wrong, in terms the UI can act on. Coarse on purpose: the
/// kind picks the explanation and the candidate actions, the plan carries
/// the concrete parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    // ----- working tree / index state -----
    /// Tracked files have local changes the op would overwrite.
    DirtyWorktree,
    /// Untracked files sit where the op wants to write.
    UntrackedInWay,
    /// A `*.lock` file under the git dir blocked the op (`index.lock`, a
    /// ref lock, …).
    IndexLocked,
    /// A merge/rebase/cherry-pick/revert/bisect already owns the worktree.
    OperationInProgress,
    /// The index has unresolved (conflicted) entries.
    UnmergedPaths,
    /// No changes to act on (`nothing to commit`, `nothing to stash`).
    NothingToCommit,
    /// The commit message is empty.
    EmptyCommit,
    /// HEAD points at a branch with no commits yet.
    UnbornHead,
    /// HEAD is detached; the op needs a branch.
    DetachedHead,
    // ----- refs -----
    /// A branch/tag/ref of that name already exists.
    RefAlreadyExists,
    /// A ref/revision does not exist.
    RefNotFound,
    /// A name is not a valid ref.
    RefInvalidName,
    /// Branch deletion refused: the branch has unmerged commits.
    BranchNotMerged,
    /// The branch is checked out here or in another worktree.
    BranchCheckedOut,
    /// The current branch has no configured upstream.
    NoUpstream,
    /// The named remote is not configured (or there is none).
    NoRemote,
    // ----- divergence / conflicts -----
    /// Push refused: the remote moved (non-fast-forward).
    PushRejected,
    /// `--force-with-lease` refused: the tracking ref is stale.
    PushStaleLease,
    /// Pull refused: the branches diverged under a fast-forward-only pull.
    PullDiverged,
    /// Merge refused: not fast-forwardable under `--ff-only`.
    NotFastForward,
    /// The two histories share no merge base.
    UnrelatedHistories,
    /// The op stopped on merge conflicts (state left in progress).
    MergeConflict,
    // ----- remote / transport -----
    /// The server refused the push for policy reasons (hook, protected
    /// branch, …); `evidence` carries the server's reason.
    RemoteRejected,
    /// The remote already has that ref (tag/branch create over existing).
    RemoteRefExists,
    /// The server refused a file for its size.
    LargeFileRejected,
    /// Credentials missing, rejected, or unavailable.
    AuthFailed,
    /// Could not reach the remote (DNS, connect, reset, EOF).
    Network,
    /// TLS certificate verification failed.
    TlsVerifyFailed,
    /// SSH host key unknown/changed.
    HostKeyUntrusted,
    /// The remote URL points at something that is not a repository (or is
    /// not visible to these credentials).
    RemoteNotFound,
    // ----- commit creation -----
    /// `user.name` / `user.email` are not configured.
    IdentityMissing,
    /// Commit/tag signing failed (gpg/ssh, missing key, pinentry).
    SigningFailed,
    /// A local hook rejected the op.
    HookFailed,
    // ----- tooling / features -----
    /// A `.gitattributes` filter (git-lfs) is configured but not installed.
    LfsMissing,
    /// A submodule operation failed (not initialized, missing objects…).
    SubmoduleError,
    /// The clone is shallow and the op needs full history.
    ShallowClone,
    // ----- filesystem / environment -----
    PermissionDenied,
    DiskFull,
    PathTooLong,
    /// Clone/creation target directory already exists.
    DestinationExists,
    /// Objects are missing or the repository is damaged.
    RepositoryCorrupt,
    /// The path is not inside a git repository.
    NotARepository,
    /// No rule matched: explain generically, offer the raw output.
    Unknown,
}

/// Which in-progress operation an [`RecoveryAction::AbortOperation`] ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum AbortableOp {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Bisect,
}

impl AbortableOp {
    /// From the repository state (the authoritative post-failure fact).
    fn from_state(state: RepositoryState) -> Option<Self> {
        Some(match state {
            RepositoryState::Merge => Self::Merge,
            RepositoryState::Rebase
            | RepositoryState::RebaseInteractive
            | RepositoryState::RebaseMerge => Self::Rebase,
            RepositoryState::CherryPick | RepositoryState::CherryPickSequence => Self::CherryPick,
            RepositoryState::Revert | RepositoryState::RevertSequence => Self::Revert,
            _ => return None,
        })
    }

    /// From the operation the failing op mentioned (our own minted "a merge
    /// is in progress" phrases and git's "MERGE_HEAD exists").
    fn from_text(text: &str) -> Option<Self> {
        if text.contains("rebase") {
            Some(Self::Rebase)
        } else if text.contains("cherry-pick") || text.contains("cherry_pick") {
            Some(Self::CherryPick)
        } else if text.contains("revert") {
            Some(Self::Revert)
        } else if text.contains("bisect") {
            Some(Self::Bisect)
        } else if text.contains("merg") {
            Some(Self::Merge)
        } else {
            None
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Bisect => "bisect",
        }
    }
}

/// How a recovery pull integrates the remote changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum PullStrategy {
    Rebase,
    Merge,
}

/// App area an [`RecoveryAction::OpenSection`] navigates to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum RecoverySection {
    /// The merge-conflict editor.
    Conflicts,
    /// The remotes panel (add/fix a remote).
    Remotes,
    /// The raw output of the failed op (hooks, CLI stderr).
    Output,
    /// A terminal in the repository.
    Terminal,
}

/// Argument overrides for [`RecoveryAction::RetryWith`]; every field is
/// omitted on the wire unless the plan changes it. Field names mirror the
/// IPC command arguments they override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RetryOverrides {
    /// `commit`: allow a commit with no changes (`allow_empty`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub allow_empty: Option<bool>,
    /// `merge_branch`: drop the fast-forward-only requirement (`opts.ff_only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ff_only: Option<bool>,
    /// `branch_switch` / `worktree_remove` / …: the generic `force` flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub force: Option<bool>,
}

/// One recovery step the UI can run. Externally tagged on the wire like the
/// other data-carrying enums (`{ "PullWith": { … } }`). The backend picks
/// the steps and marks the risky ones ([`RecoveryStep::destructive`]); the
/// frontend owns execution — prompts, confirmations and replaying the
/// original call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Re-run the op that failed.
    Retry,
    /// Re-run the op that failed with these argument overrides merged in.
    RetryWith { overrides: RetryOverrides },
    /// Stash local changes (optionally including untracked files), re-run
    /// the op, then restore the stash.
    RetryAfterStash { include_untracked: bool },
    /// Pull `branch` from `remote` with the given strategy.
    PullWith {
        remote: String,
        branch: String,
        strategy: PullStrategy,
    },
    /// Push `branch` with `--force-with-lease` (the lease is the last-known
    /// tracking sha, so a remote that moved again still refuses).
    PushWithLease {
        remote: String,
        branch: String,
        /// The expected remote sha (last-fetched tracking ref); `None` when
        /// no tracking ref exists yet.
        expected: Option<String>,
    },
    /// Push `branch` to `remote` and set it as upstream (`-u`).
    PushSetUpstream { remote: String, branch: String },
    /// Fetch `remote` (update tracking refs; review before retrying).
    Fetch { remote: String },
    /// Fetch `remote`, then re-run the op that failed.
    FetchAndRetry { remote: String },
    /// Record the SSH host key presented by `remote`'s SSH server in
    /// `known_hosts` on the machine running git (first use only), then
    /// re-run the op that failed. Offered only when the key is unknown —
    /// a changed key is never auto-trusted. Marked destructive: trusting
    /// a new host key needs the user's explicit confirmation.
    TrustSshHostAndRetry { remote: String },
    /// Delete the stale `*.lock` file (git-dir relative) and re-run the op.
    RemoveLock { path: String },
    /// Abort the in-progress operation.
    AbortOperation { op: AbortableOp },
    /// Open the merge-conflict editor for the in-progress operation.
    OpenConflicts,
    /// Resolve every conflicted path with one side.
    ResolveWith { resolution: ConflictResolution },
    /// Delete the branch despite unmerged commits (the branch trash keeps
    /// it recoverable).
    ForceDeleteBranch { name: String },
    /// Create a branch at HEAD (detached HEAD → named branch); `None` asks
    /// the user for the name.
    CreateBranch { name: Option<String> },
    /// Check out an existing branch.
    CheckoutBranch { name: String },
    /// Commit without signing for this retry.
    RetryUnsigned,
    /// Re-run without local hooks (`--no-verify`).
    RetryWithoutHooks,
    /// Set `user.name`/`user.email` for this repository; `None` prompts.
    SetIdentity {
        name: Option<String>,
        email: Option<String>,
    },
    /// Install git-lfs and track the listed paths.
    InstallLfs { paths: Vec<String> },
    /// Initialize/update submodules (`--init --recursive`).
    SubmoduleUpdate { path: Option<String> },
    /// Fetch the full history into a shallow clone.
    Unshallow { remote: String },
    /// Open the worktree at `path` (where the branch is checked out).
    OpenWorktree { path: String },
    /// Navigate to an app area.
    OpenSection { section: RecoverySection },
}

/// A recovery step plus its risk class. `destructive` steps must be
/// confirmed by the user before the UI runs them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RecoveryStep {
    pub action: RecoveryAction,
    /// True when the step can discard work (force push, abort, force
    /// delete, hook bypass, …) and needs an explicit confirmation.
    pub destructive: bool,
}

impl RecoveryStep {
    fn safe(action: RecoveryAction) -> Self {
        Self {
            action,
            destructive: false,
        }
    }

    fn destructive(action: RecoveryAction) -> Self {
        Self {
            action,
            destructive: true,
        }
    }
}

/// The diagnosis attached to a failure: what happened and what can be done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RecoveryPlan {
    pub kind: FailureKind,
    /// Facts worth showing (files that would be overwritten, the server's
    /// rejection reason, …); capped at [`EVIDENCE_CAP`].
    pub evidence: Vec<String>,
    /// Ordered by preference: the first safe step is the toast's primary
    /// action.
    pub actions: Vec<RecoveryStep>,
}

impl RecoveryPlan {
    /// Attach the plan to an envelope (builder style).
    pub fn attach_to(self, envelope: IpcErrorEnvelope) -> IpcErrorEnvelope {
        envelope.with_recovery(self)
    }
}

/// Network target captured by the operation. When unset the plan can
/// consult the current branch's upstream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpSubject {
    pub remote: Option<String>,
    /// Short branch (or tag) name.
    pub branch: Option<String>,
}

impl OpSubject {
    /// Subject of a net op on `remote`/`branch` (empty = current branch).
    pub fn net(remote: &str, branch: &str) -> Self {
        Self {
            remote: (!remote.is_empty()).then(|| remote.to_owned()),
            branch: (!branch.is_empty()).then(|| branch.to_owned()),
        }
    }
}

// ---------------------------------------------------------------------------
// Diagnosis entry points
// ---------------------------------------------------------------------------

/// Diagnose a failed op. `repo` is the repository handle when the lane has
/// one (local engine ops); remote/CLI lanes pass `None` and get a
/// text-only diagnosis. `None` for cancellations and for failures with
/// nothing to offer (`Unknown` with no actions).
pub fn diagnose(
    op: &'static str,
    err: &EngineError,
    repo: Option<&Repository>,
    subject: &OpSubject,
) -> Option<RecoveryPlan> {
    if matches!(err, EngineError::Cancelled) {
        return None;
    }
    let message = err.to_string();
    let text = folded(&message);
    let facts = Facts::new(op, &message, &text, err.failure_evidence(), repo, subject);
    offerable(build(classify(err, &text), &facts))
}

/// Diagnose a raw failure string (remote-device lanes, daemon responses):
/// no git2 codes and no repository facts, text rules only. `subject` is the
/// op's remote/branch when the lane knows it.
pub fn diagnose_text(op: &'static str, message: &str, subject: &OpSubject) -> Option<RecoveryPlan> {
    let text = folded(message);
    let facts = Facts::new(op, message, &text, &[], None, subject);
    offerable(build(classify_text(&text), &facts))
}

fn offerable(plan: RecoveryPlan) -> Option<RecoveryPlan> {
    (plan.kind != FailureKind::Unknown || !plan.actions.is_empty()).then_some(plan)
}

/// The classification itself: typed origin → git2 error code/class → text
/// rules. Pure; safe to call on any lane.
pub fn classify(err: &EngineError, text: &str) -> FailureKind {
    if let Some(kind) = err.failure_kind() {
        return kind;
    }
    if let EngineError::Git(e) = err {
        if let Some(kind) = classify_git2(e.code(), e.class()) {
            return kind;
        }
    }
    classify_text(text)
}

/// For CLI lanes routed because a commit/push hook is active (git runs
/// hooks, libgit2 cannot): when a hook fails, git prints nothing but the
/// hook's own output — no "hook failed" line exists to anchor on. So with
/// a hook present, a failure that does not classify — or classifies only
/// through a loose anchor a hook's output could trip (`not found`,
/// `already exists`, `conflict`) — is the hook's. Every specific class
/// (identity, rejected push, auth, lock, …) is kept: a rejected push behind
/// a passing hook is still a rejected push.
pub fn hook_aware(hook_active: bool, err: EngineError) -> EngineError {
    if !hook_active || matches!(err, EngineError::Cancelled) || err.failure_kind().is_some() {
        return err;
    }
    let kind = classify(&err, &folded(&err.to_string()));
    let loose = matches!(
        kind,
        FailureKind::Unknown
            | FailureKind::RefNotFound
            | FailureKind::RefAlreadyExists
            | FailureKind::MergeConflict
            | FailureKind::RefInvalidName
            | FailureKind::RepositoryCorrupt
            | FailureKind::NotARepository
            | FailureKind::DestinationExists
            | FailureKind::SubmoduleError
            | FailureKind::ShallowClone
    );
    if loose {
        err.diagnosed(FailureKind::HookFailed)
    } else {
        err
    }
}

/// Unborn vs detached HEAD, for origins that only learn "no current
/// branch" (a pull/push on a repository without one): one ref read.
pub fn head_failure(repo: &Repository) -> FailureKind {
    match repo.head() {
        Err(e) if e.code() == ErrorCode::UnbornBranch => FailureKind::UnbornHead,
        _ => FailureKind::DetachedHead,
    }
}

/// Lower-cased, bounded view of a message for the anchor table.
fn folded(message: &str) -> String {
    let mut end = SCAN_LIMIT.min(message.len());
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_lowercase()
}

/// Locale-proof classification from libgit2's machine-readable code. Only
/// codes whose meaning is unambiguous map here; everything else falls to
/// the text rules. `GIT_ECONFLICT` is split by class: from `checkout` it is
/// a refused overwrite (libgit2 reports "N conflicts prevent checkout" and
/// names the files only through the notify callback — see
/// [`checkout_tree_tracked`]); from the merge machinery it is a real
/// conflict, left to the text rules.
fn classify_git2(code: ErrorCode, class: ErrorClass) -> Option<FailureKind> {
    use ErrorClass as K;
    use ErrorCode as C;
    Some(match (code, class) {
        (C::Locked, _) => FailureKind::IndexLocked,
        (C::Conflict, K::Checkout) => FailureKind::DirtyWorktree,
        (C::UnbornBranch, _) => FailureKind::UnbornHead,
        (C::Exists, K::Reference) => FailureKind::RefAlreadyExists,
        (C::NotFound, K::Reference) => FailureKind::RefNotFound,
        (C::NotFound, K::Odb) | (C::NotFound, K::Tree) | (C::NotFound, K::Object) => {
            FailureKind::RepositoryCorrupt
        }
        (C::NotFound, K::Net) | (C::NotFound, K::Http) => FailureKind::RemoteNotFound,
        (C::NotFastForward, _) => FailureKind::NotFastForward,
        (C::Uncommitted, _) => FailureKind::DirtyWorktree,
        (C::MergeConflict, _) => FailureKind::MergeConflict,
        (C::Unmerged, _) => FailureKind::UnmergedPaths,
        (C::Auth, _) => FailureKind::AuthFailed,
        (C::Certificate, _) => FailureKind::TlsVerifyFailed,
        (C::InvalidSpec, _) => FailureKind::RefInvalidName,
        (C::HashsumMismatch, _) => FailureKind::RepositoryCorrupt,
        _ => return None,
    })
}

/// The ordered anchor table. FIRST MATCH WINS, so specific phrases precede
/// generic ones (`(already exists)` on a push before a plain `already
/// exists`; auth's `permission denied (publickey` before the filesystem
/// `permission denied`). Needles are lower case — they run against the
/// [`folded`] message. Git's and libgit2's texts are English regardless of
/// locale; git-CLI stderr under a localized `LANG` falls through to
/// `Unknown` (no plan, no harm). The minted phrases of this crate
/// (`netops.rs`, `merge.rs`, `branches.rs`, …) are typed at their origin
/// via `EngineError::diagnosed`; they appear here only when a twin text
/// comes from git itself.
static RULES: &[(&str, FailureKind)] = &[
    // ----- tooling (before the transport rules: a missing lfs filter
    // surfaces as "the remote end hung up unexpectedly") -----
    ("git-lfs", FailureKind::LfsMissing),
    ("filter-process", FailureKind::LfsMissing),
    ("external filter", FailureKind::LfsMissing),
    ("smudge filter", FailureKind::LfsMissing),
    ("lfs filter", FailureKind::LfsMissing),
    // ----- working tree / index state -----
    (
        "untracked working tree files would be overwritten",
        FailureKind::UntrackedInWay,
    ),
    (
        "untracked files would be overwritten",
        FailureKind::UntrackedInWay,
    ),
    ("would be overwritten by", FailureKind::DirtyWorktree),
    (
        "please commit your changes or stash them",
        FailureKind::DirtyWorktree,
    ),
    ("you have unstaged changes", FailureKind::DirtyWorktree),
    ("cannot pull with rebase", FailureKind::DirtyWorktree),
    ("has local changes", FailureKind::DirtyWorktree),
    // ----- locks (after the ref-exists phrase: libgit2's exists error
    // carries the same "cannot lock ref" preamble) -----
    ("reference already exists", FailureKind::RefAlreadyExists),
    ("index.lock", FailureKind::IndexLocked),
    ("head.lock", FailureKind::IndexLocked),
    ("config.lock", FailureKind::IndexLocked),
    ("failed to lock", FailureKind::IndexLocked),
    ("cannot lock ref", FailureKind::IndexLocked),
    ("another git process", FailureKind::IndexLocked),
    ("file exists", FailureKind::DestinationExists),
    // ----- unborn / detached (before "nothing to …": an unborn branch
    // has nothing to push) -----
    ("detached or unborn", FailureKind::DetachedHead),
    ("detached head", FailureKind::DetachedHead),
    ("head is detached", FailureKind::DetachedHead),
    ("no current branch", FailureKind::DetachedHead),
    ("unborn", FailureKind::UnbornHead),
    ("does not have any commits yet", FailureKind::UnbornHead),
    ("no commits yet", FailureKind::UnbornHead),
    // ----- divergence / conflicts (before the generic "in progress") -----
    ("unmerged files", FailureKind::UnmergedPaths),
    ("unmerged paths", FailureKind::UnmergedPaths),
    ("resolve your current index", FailureKind::UnmergedPaths),
    ("not uptodate", FailureKind::UnmergedPaths),
    ("needs merge", FailureKind::UnmergedPaths),
    ("stale info", FailureKind::PushStaleLease),
    ("stale tracking info", FailureKind::PushStaleLease),
    ("non-fast-forward", FailureKind::PushRejected),
    ("non fast-forward", FailureKind::PushRejected),
    ("fetch first", FailureKind::PushRejected),
    (
        "remote contains work that you do not have locally",
        FailureKind::PushRejected,
    ),
    ("updates were rejected", FailureKind::PushRejected),
    (
        "tip of your current branch is behind",
        FailureKind::PushRejected,
    ),
    ("divergent branches", FailureKind::PullDiverged),
    ("not possible to fast-forward", FailureKind::NotFastForward),
    ("not a fast-forward", FailureKind::NotFastForward),
    ("unrelated histories", FailureKind::UnrelatedHistories),
    ("conflict", FailureKind::MergeConflict),
    ("merge_head exists", FailureKind::OperationInProgress),
    ("cherry_pick_head exists", FailureKind::OperationInProgress),
    ("revert_head exists", FailureKind::OperationInProgress),
    ("in progress", FailureKind::OperationInProgress),
    // ----- nothing / empty -----
    ("empty commit message", FailureKind::EmptyCommit),
    ("commit message is empty", FailureKind::EmptyCommit),
    ("nothing to commit", FailureKind::NothingToCommit),
    ("nothing to stash", FailureKind::NothingToCommit),
    ("nothing to push", FailureKind::NothingToCommit),
    ("no local tags to push", FailureKind::NothingToCommit),
    // ----- remote refusals (before the ref-exists / not-found rules) -----
    ("file size limit", FailureKind::LargeFileRejected),
    ("exceeds github's", FailureKind::LargeFileRejected),
    ("gh001", FailureKind::LargeFileRejected),
    ("hook declined", FailureKind::RemoteRejected),
    ("protected branch", FailureKind::RemoteRejected),
    ("pre-receive", FailureKind::RemoteRejected),
    ("update hook", FailureKind::RemoteRejected),
    ("remote rejected", FailureKind::RemoteRejected),
    ("remote: error", FailureKind::RemoteRejected),
    ("remote: fatal", FailureKind::RemoteRejected),
    ("denied by", FailureKind::RemoteRejected),
    ("branch protection", FailureKind::RemoteRejected),
    ("rule violation", FailureKind::RemoteRejected),
    ("gh00", FailureKind::RemoteRejected),
    ("(already exists)", FailureKind::RemoteRefExists),
    ("already exists on the remote", FailureKind::RemoteRefExists),
    // ----- auth / transport -----
    (
        "host key verification failed",
        FailureKind::HostKeyUntrusted,
    ),
    (
        "remote host identification has changed",
        FailureKind::HostKeyUntrusted,
    ),
    ("host key for", FailureKind::HostKeyUntrusted),
    ("ssl certificate problem", FailureKind::TlsVerifyFailed),
    (
        "server certificate verification failed",
        FailureKind::TlsVerifyFailed,
    ),
    ("certificate verify failed", FailureKind::TlsVerifyFailed),
    (
        "certificate verification failed",
        FailureKind::TlsVerifyFailed,
    ),
    ("self signed certificate", FailureKind::TlsVerifyFailed),
    ("self-signed certificate", FailureKind::TlsVerifyFailed),
    (
        "unable to get local issuer certificate",
        FailureKind::TlsVerifyFailed,
    ),
    ("authentication failed", FailureKind::AuthFailed),
    ("could not read username", FailureKind::AuthFailed),
    ("could not read password", FailureKind::AuthFailed),
    ("terminal prompts disabled", FailureKind::AuthFailed),
    ("unable to persist credentials", FailureKind::AuthFailed),
    (
        "cannot prompt because user interactivity has been disabled",
        FailureKind::AuthFailed,
    ),
    ("invalid credentials", FailureKind::AuthFailed),
    ("access denied", FailureKind::AuthFailed),
    ("permission denied (publickey", FailureKind::AuthFailed),
    ("permission denied (keyboard", FailureKind::AuthFailed),
    ("no credential source", FailureKind::AuthFailed),
    ("ssh passphrase", FailureKind::AuthFailed),
    ("no default ssh key", FailureKind::AuthFailed),
    ("too many authentication failures", FailureKind::AuthFailed),
    ("invalid username or password", FailureKind::AuthFailed),
    ("returned error: 401", FailureKind::AuthFailed),
    ("returned error: 403", FailureKind::AuthFailed),
    ("repository not found", FailureKind::RemoteNotFound),
    ("repository 'http", FailureKind::RemoteNotFound),
    ("repository 'git@", FailureKind::RemoteNotFound),
    ("repository 'ssh", FailureKind::RemoteNotFound),
    (
        "does not appear to be a git repository",
        FailureKind::RemoteNotFound,
    ),
    ("returned error: 404", FailureKind::RemoteNotFound),
    ("could not resolve host", FailureKind::Network),
    ("name or service not known", FailureKind::Network),
    ("temporary failure in name resolution", FailureKind::Network),
    ("connection refused", FailureKind::Network),
    ("connection timed out", FailureKind::Network),
    ("failed to connect", FailureKind::Network),
    ("connection was reset", FailureKind::Network),
    ("network is unreachable", FailureKind::Network),
    ("early eof", FailureKind::Network),
    ("hung up unexpectedly", FailureKind::Network),
    ("unexpected disconnect", FailureKind::Network),
    ("operation timed out", FailureKind::Network),
    ("could not resolve proxy", FailureKind::Network),
    ("transfer closed", FailureKind::Network),
    ("rpc failed", FailureKind::Network),
    ("unable to access", FailureKind::Network),
    ("returned error: 5", FailureKind::Network),
    // ----- identity / signing / hooks -----
    ("identity not configured", FailureKind::IdentityMissing),
    ("please tell me who you are", FailureKind::IdentityMissing),
    ("unable to auto-detect email", FailureKind::IdentityMissing),
    ("no email was given", FailureKind::IdentityMissing),
    ("author identity unknown", FailureKind::IdentityMissing),
    ("empty ident", FailureKind::IdentityMissing),
    ("no tagger identity", FailureKind::IdentityMissing),
    ("invalid author identity", FailureKind::IdentityMissing),
    ("gpg failed to sign", FailureKind::SigningFailed),
    ("failed to sign", FailureKind::SigningFailed),
    ("signing failed", FailureKind::SigningFailed),
    ("secret key", FailureKind::SigningFailed),
    ("pinentry", FailureKind::SigningFailed),
    ("load key", FailureKind::SigningFailed),
    ("error: gpg", FailureKind::SigningFailed),
    ("fatal: gpg", FailureKind::SigningFailed),
    ("husky", FailureKind::HookFailed),
    ("hook failed", FailureKind::HookFailed),
    ("pre-commit", FailureKind::HookFailed),
    ("commit-msg", FailureKind::HookFailed),
    ("prepare-commit-msg", FailureKind::HookFailed),
    // ----- tooling / features -----
    ("submodule", FailureKind::SubmoduleError),
    ("shallow", FailureKind::ShallowClone),
    // ----- filesystem / environment -----
    ("no space left on device", FailureKind::DiskFull),
    ("disk quota exceeded", FailureKind::DiskFull),
    ("file name too long", FailureKind::PathTooLong),
    ("filename too long", FailureKind::PathTooLong),
    ("operation not permitted", FailureKind::PermissionDenied),
    ("permission denied", FailureKind::PermissionDenied),
    ("access is denied", FailureKind::PermissionDenied),
    ("read-only file system", FailureKind::PermissionDenied),
    (
        "already exists and is not an empty directory",
        FailureKind::DestinationExists,
    ),
    ("destination path", FailureKind::DestinationExists),
    ("bad object", FailureKind::RepositoryCorrupt),
    ("corrupt", FailureKind::RepositoryCorrupt),
    ("hash mismatch", FailureKind::RepositoryCorrupt),
    ("invalid object", FailureKind::RepositoryCorrupt),
    ("unable to parse object", FailureKind::RepositoryCorrupt),
    ("loose object", FailureKind::RepositoryCorrupt),
    ("not a git repository", FailureKind::NotARepository),
    // ----- refs -----
    ("is not a valid branch name", FailureKind::RefInvalidName),
    ("is not a valid tag name", FailureKind::RefInvalidName),
    ("invalid reference name", FailureKind::RefInvalidName),
    ("invalid refspec", FailureKind::RefInvalidName),
    ("not a valid reference", FailureKind::RefInvalidName),
    ("not fully merged", FailureKind::BranchNotMerged),
    ("already checked out", FailureKind::BranchCheckedOut),
    ("used by worktree", FailureKind::BranchCheckedOut),
    ("checked out at", FailureKind::BranchCheckedOut),
    (
        "cannot delete the current branch",
        FailureKind::BranchCheckedOut,
    ),
    ("cannot delete branch", FailureKind::BranchCheckedOut),
    ("no upstream", FailureKind::NoUpstream),
    ("no tracking information", FailureKind::NoUpstream),
    ("no configured push destination", FailureKind::NoUpstream),
    ("remote `", FailureKind::NoRemote),
    ("no such remote", FailureKind::NoRemote),
    ("no remote repository specified", FailureKind::NoRemote),
    ("already exists", FailureKind::RefAlreadyExists),
    ("unknown revision", FailureKind::RefNotFound),
    ("bad revision", FailureKind::RefNotFound),
    ("is not a commit", FailureKind::RefNotFound),
    ("did not match any", FailureKind::RefNotFound),
    ("not found", FailureKind::RefNotFound),
];

/// Text classification against the anchor table (expects a [`folded`]
/// message; `Unknown` when nothing matches).
pub fn classify_text(text: &str) -> FailureKind {
    RULES
        .iter()
        .find(|(needle, _)| text.contains(needle))
        .map(|(_, kind)| *kind)
        .unwrap_or(FailureKind::Unknown)
}

// ---------------------------------------------------------------------------
// Evidence extraction (bounded, allocation-light)
// ---------------------------------------------------------------------------

/// Tab-indented lines of a message: git's and libgit2's file listings
/// ("…would be overwritten by checkout:\n\tfile\n…").
fn indented_list(message: &str) -> Vec<String> {
    capped(
        message
            .lines()
            .filter_map(|line| line.strip_prefix('\t'))
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    )
}

/// Lines the remote sent (`remote: …`), minus progress chatter: the
/// server's actual reason for a refusal.
fn remote_lines(message: &str) -> Vec<String> {
    capped(
        message
            .lines()
            .filter_map(|line| line.trim().strip_prefix("remote:"))
            .map(str::trim)
            .filter(|line| {
                let lower = line.to_lowercase();
                !line.is_empty()
                    && !lower.contains("counting objects")
                    && !lower.contains("compressing objects")
                    && !lower.contains("writing objects")
                    && !lower.contains("total ")
                    && !lower.contains("receiving objects")
                    && !lower.contains("resolving deltas")
                    && !lower.contains("enumerating objects")
            }),
    )
}

/// The server's reason from our own libgit2 push wrap
/// ("push of `refs/heads/x` rejected: <reason>") or git's `! [rejected]`
/// rows, trimmed to the row itself.
fn rejection_reason(message: &str) -> Vec<String> {
    if let Some((_, reason)) = message.split_once(" rejected: ") {
        let reason = clean(reason.lines().next().unwrap_or("").trim());
        if !reason.is_empty() {
            return vec![reason];
        }
    }
    capped(
        message
            .lines()
            .filter(|line| line.contains("[rejected]") || line.contains("[remote rejected]"))
            .filter_map(|line| {
                let start = line.find("! ").or_else(|| line.find("[rejected]"))?;
                Some(line[start..].trim())
            }),
    )
}

/// `CONFLICT (…): …` lines.
fn conflict_lines(message: &str) -> Vec<String> {
    capped(
        message
            .lines()
            .filter(|line| line.contains("CONFLICT ("))
            .map(str::trim),
    )
}

/// Paths in GitHub's oversized-file refusal ("File <path> is <n> MB; …"),
/// matched case-insensitively.
fn large_file_paths(message: &str) -> Vec<String> {
    // These strings become Git arguments. Preserve byte offsets for Unicode
    // paths and never append the display-only truncation suffix.
    message
        .lines()
        .filter_map(|line| {
            let lower = line.to_ascii_lowercase();
            let start = lower.find("file ")? + 5;
            let end = start + lower[start..].find(" is ")?;
            let path = line[start..end].trim();
            (!path.is_empty()).then(|| path.to_owned())
        })
        .take(EVIDENCE_CAP)
        .collect()
}

/// Drops `git2::Error`'s Display trailer ("; class=…; code=…").
fn clean(text: &str) -> String {
    match text.find("; class=") {
        Some(cut) => text[..cut].trim().to_owned(),
        None => text.to_owned(),
    }
}

/// The first `` `name` `` (our minted phrases) or `'name'` (libgit2's),
/// with a `refs/heads/` prefix stripped.
fn named(message: &str) -> Option<String> {
    let quoted = |open: char, close: char| -> Option<String> {
        let start = message.find(open)? + 1;
        let end = message[start..].find(close)?;
        Some(message[start..start + end].to_owned())
    };
    let name = quoted('`', '`')
        .or_else(|| quoted('\'', '\''))
        .or_else(|| quoted('"', '"'))?;
    let name = name
        .strip_prefix("refs/heads/")
        .map(str::to_owned)
        .unwrap_or(name);
    (!name.is_empty() && !name.contains([' ', '\n'])).then_some(name)
}

/// The token ending in `suffix` (a quoted `…/index.lock` path).
fn token_ending_with<'a>(message: &'a str, suffix: &str) -> Option<&'a str> {
    let end = message.find(suffix)? + suffix.len();
    let start = message[..end]
        .rfind(['\'', '"', ' ', '\n', '\t'])
        .map(|i| i + 1)
        .unwrap_or(0);
    Some(&message[start..end])
}

/// The path quoted right after `marker` ("… checked out at '<path>'").
fn quoted_after<'a>(message: &'a str, marker: &str) -> Option<&'a str> {
    let (_, rest) = message.split_once(marker)?;
    let rest = rest.trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let path = &rest[1..];
    let end = path.find(quote)?;
    Some(&path[..end])
}

fn capped<I: Iterator<Item = S>, S: AsRef<str>>(items: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut extra = 0usize;
    for item in items {
        if out.len() == EVIDENCE_CAP {
            extra += 1;
        } else {
            out.push(item.as_ref().to_owned());
        }
    }
    if extra > 0 {
        if let Some(last) = out.last_mut() {
            *last = format!("{last} … (+{extra} more)");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Plan building
// ---------------------------------------------------------------------------

/// Everything the plan builder may look at. Each repository fact is a
/// lazy, O(1)-ish lookup performed only for the kinds that need it.
struct Facts<'a> {
    op: &'static str,
    message: &'a str,
    text: &'a str,
    /// Facts the error's origin attached (`EngineError::diagnosed_with`).
    origin: &'a [String],
    repo: Option<&'a Repository>,
    subject: &'a OpSubject,
}

impl<'a> Facts<'a> {
    fn new(
        op: &'static str,
        message: &'a str,
        text: &'a str,
        origin: &'a [String],
        repo: Option<&'a Repository>,
        subject: &'a OpSubject,
    ) -> Self {
        Self {
            op,
            message,
            text,
            origin,
            repo,
            subject,
        }
    }

    /// Evidence for the plan: what the origin collected, else `fallback`.
    fn evidence(&self, fallback: Vec<String>) -> Vec<String> {
        if self.origin.is_empty() {
            fallback
        } else {
            capped(self.origin.iter().map(String::as_str))
        }
    }

    /// `(remote, branch)` the op targets: the subject the op closure set,
    /// else the upstream configured for the HEAD branch (two config
    /// lookups, no I/O).
    fn target(&self) -> (Option<String>, Option<String>) {
        let upstream = self
            .subject
            .remote
            .as_ref()
            .zip(self.subject.branch.as_ref())
            .is_none()
            .then(|| upstream_of_head(self.repo))
            .flatten();
        let remote = self
            .subject
            .remote
            .clone()
            .or_else(|| upstream.as_ref().map(|(r, _)| r.clone()));
        let branch = self
            .subject
            .branch
            .clone()
            .or_else(|| upstream.map(|(_, b)| b));
        (remote, branch)
    }

    /// Remote for fetch-style actions: the subject's, else the upstream's,
    /// else the first configured remote.
    fn remote(&self) -> Option<String> {
        self.target()
            .0
            .or_else(|| first_remote(self.repo))
            .filter(|r| !r.is_empty())
    }

    /// Last-fetched sha of `remote/branch` (one ref read) — the lease value
    /// for a `--force-with-lease` push.
    fn tracking_sha(&self, remote: &str, branch: &str) -> Option<String> {
        self.repo?
            .find_reference(&format!("refs/remotes/{remote}/{branch}"))
            .ok()?
            .target()
            .map(|oid| oid.to_string())
    }

    /// The in-progress operation, from the repository state when it says
    /// anything, else from the message.
    fn in_progress(&self) -> Option<AbortableOp> {
        self.repo
            .map(Repository::state)
            .and_then(AbortableOp::from_state)
            .or_else(|| AbortableOp::from_text(self.text))
    }

    /// A git-dir-relative lock path for an absolute `*.lock` path from the
    /// message (the removal command only accepts paths under the git dir).
    fn lock_relative(&self, absolute: &str) -> Option<String> {
        let relative = Path::new(absolute).strip_prefix(self.repo?.path()).ok()?;
        let text = relative.to_str()?;
        (!text.is_empty() && !text.starts_with("..")).then(|| text.to_owned())
    }

    /// The lock file that most plausibly blocked the op when the message
    /// names none (libgit2's index error only says "the index is locked"):
    /// the first of the standard lock files that exists — three `stat`s.
    fn standard_lock(&self) -> Option<&'static str> {
        let git_dir = self.repo?.path();
        ["index.lock", "HEAD.lock", "config.lock"]
            .into_iter()
            .find(|name| git_dir.join(name).is_file())
    }

    /// Another local branch to check out (prefers `main`/`master`).
    fn other_branch(&self) -> Option<String> {
        let repo = self.repo?;
        let current = repo
            .head()
            .ok()
            .and_then(|h| h.shorthand().ok().map(str::to_owned));
        let mut fallback = None;
        for branch in repo.branches(Some(BranchType::Local)).ok()?.flatten() {
            let name = branch.0.name().ok()??.to_owned();
            if Some(&name) == current.as_ref() {
                continue;
            }
            if matches!(name.as_str(), "main" | "master") {
                return Some(name);
            }
            fallback.get_or_insert(name);
        }
        fallback
    }
}

/// `(remote, branch)` configured as the upstream of the HEAD branch.
fn upstream_of_head(repo: Option<&Repository>) -> Option<(String, String)> {
    let repo = repo?;
    let name = repo.head().ok()?.shorthand().ok()?.to_owned();
    let config = repo.config().ok()?;
    let remote = config.get_string(&format!("branch.{name}.remote")).ok()?;
    let merge = config.get_string(&format!("branch.{name}.merge")).ok()?;
    let branch = merge
        .strip_prefix("refs/heads/")
        .unwrap_or(&merge)
        .to_owned();
    Some((remote, branch))
}

fn first_remote(repo: Option<&Repository>) -> Option<String> {
    repo?
        .remotes()
        .ok()?
        .iter()
        .flatten()
        .flatten()
        .next()
        .map(str::to_owned)
}

fn build(kind: FailureKind, facts: &Facts<'_>) -> RecoveryPlan {
    use RecoveryAction as A;
    use RecoverySection as S;
    let mut plan = RecoveryPlan {
        kind,
        evidence: Vec::new(),
        actions: Vec::new(),
    };
    let safe = RecoveryStep::safe;
    let destructive = RecoveryStep::destructive;
    let overrides = |patch: RetryOverrides| A::RetryWith { overrides: patch };
    let message = facts.message;
    let op = facts.op;
    // Most failures need no refs or config at all.
    let (remote, branch) = match kind {
        FailureKind::DetachedHead
        | FailureKind::NoUpstream
        | FailureKind::PushRejected
        | FailureKind::PullDiverged
        | FailureKind::NotFastForward => facts.target(),
        FailureKind::PushStaleLease
        | FailureKind::RemoteRefExists
        | FailureKind::ShallowClone
        | FailureKind::HostKeyUntrusted
        | FailureKind::RepositoryCorrupt => (facts.remote(), None),
        _ => (None, None),
    };
    let both = remote.clone().zip(branch.clone());

    match kind {
        // Overwritten-or-in-the-way files: stash (untracked included — a
        // stash that picks up untracked files is harmless and covers both
        // shapes), re-run, restore. A `worktree` op is the exception: the
        // dirty files belong to the LINKED worktree being removed, not to
        // this repository's, so stashing here would not help — only the
        // forced removal applies (destructive: it discards those files).
        FailureKind::DirtyWorktree | FailureKind::UntrackedInWay => {
            plan.evidence = facts.evidence(indented_list(message));
            if op == "worktree" {
                plan.actions.push(destructive(overrides(RetryOverrides {
                    force: Some(true),
                    ..RetryOverrides::default()
                })));
            } else {
                plan.actions.push(safe(A::RetryAfterStash {
                    include_untracked: true,
                }));
            }
        }
        FailureKind::IndexLocked => {
            let lock = token_ending_with(message, ".lock")
                .map(str::to_owned)
                .or_else(|| facts.standard_lock().map(str::to_owned));
            if let Some(lock) = lock {
                let relative = facts.lock_relative(&lock).unwrap_or(lock.clone());
                plan.evidence.push(relative.clone());
                plan.actions
                    .push(destructive(A::RemoveLock { path: relative }));
            }
            plan.actions.push(safe(A::Retry));
        }
        FailureKind::OperationInProgress => {
            let Some(current) = facts.in_progress() else {
                plan.actions.push(safe(A::OpenConflicts));
                plan.actions.push(safe(A::Retry));
                return plan;
            };
            plan.evidence
                .push(format!("a {} is in progress", current.label()));
            plan.actions
                .push(destructive(A::AbortOperation { op: current }));
            if current != AbortableOp::Bisect {
                plan.actions.push(safe(A::OpenConflicts));
            }
            plan.actions.push(safe(A::Retry));
        }
        FailureKind::UnmergedPaths => {
            plan.actions.push(safe(A::OpenConflicts));
            if let Some(op) = facts.in_progress() {
                plan.actions.push(destructive(A::AbortOperation { op }));
            }
            plan.actions.push(destructive(A::ResolveWith {
                resolution: ConflictResolution::Ours,
            }));
            plan.actions.push(destructive(A::ResolveWith {
                resolution: ConflictResolution::Theirs,
            }));
        }
        FailureKind::NothingToCommit => {
            if op == "commit" {
                plan.actions.push(safe(overrides(RetryOverrides {
                    allow_empty: Some(true),
                    ..RetryOverrides::default()
                })));
            }
        }
        FailureKind::UnbornHead => {
            if let Some(name) = facts.other_branch() {
                plan.actions.push(safe(A::CheckoutBranch { name }));
            }
        }
        FailureKind::DetachedHead => {
            if let Some(name) = branch {
                plan.actions.push(safe(A::CheckoutBranch { name }));
            }
            plan.actions.push(safe(A::CreateBranch { name: None }));
        }
        FailureKind::RefAlreadyExists => {
            if let Some(name) = named(message) {
                plan.evidence.push(name.clone());
                if matches!(op, "branch" | "worktree" | "checkout") {
                    plan.actions.push(safe(A::CheckoutBranch { name }));
                }
            }
        }
        FailureKind::RefNotFound => {
            if matches!(op, "pull" | "push" | "fetch") {
                if let Some(remote) = facts.remote() {
                    plan.actions.push(safe(A::Fetch { remote }));
                }
            }
        }
        FailureKind::BranchNotMerged => {
            if let Some(name) = named(message) {
                plan.evidence.push(name.clone());
                plan.actions
                    .push(safe(A::CheckoutBranch { name: name.clone() }));
                plan.actions
                    .push(destructive(A::ForceDeleteBranch { name }));
            }
        }
        FailureKind::BranchCheckedOut => {
            if let Some(path) = quoted_after(message, " at ") {
                plan.actions.push(safe(A::OpenWorktree {
                    path: path.to_owned(),
                }));
            }
        }
        FailureKind::NoUpstream => {
            let branch = branch.or_else(|| {
                let head = facts.repo?.head().ok()?;
                if !head.is_branch() {
                    return None;
                }
                head.shorthand().ok().map(str::to_owned)
            });
            if let Some((remote, branch)) = remote.or_else(|| first_remote(facts.repo)).zip(branch)
            {
                plan.actions.push(safe(A::PushSetUpstream {
                    remote: remote.clone(),
                    branch,
                }));
                plan.actions.push(safe(A::Fetch { remote }));
            }
        }
        FailureKind::NoRemote => plan.actions.push(safe(A::OpenSection {
            section: S::Remotes,
        })),
        FailureKind::PushRejected => {
            plan.evidence = rejection_reason(message);
            if let Some((remote, branch)) = both {
                let expected = facts.tracking_sha(&remote, &branch);
                plan.actions.push(safe(A::PullWith {
                    remote: remote.clone(),
                    branch: branch.clone(),
                    strategy: PullStrategy::Rebase,
                }));
                plan.actions.push(safe(A::PullWith {
                    remote: remote.clone(),
                    branch: branch.clone(),
                    strategy: PullStrategy::Merge,
                }));
                plan.actions.push(destructive(A::PushWithLease {
                    remote,
                    branch,
                    expected,
                }));
            }
            if let Some(remote) = remote {
                plan.actions.push(safe(A::Fetch { remote }));
            }
        }
        FailureKind::PushStaleLease => plan.actions.push(match remote {
            Some(remote) => safe(A::Fetch { remote }),
            None => safe(A::Retry),
        }),
        // A fast-forward-only pull that diverged is a pull; the same
        // analysis on `merge_branch` is a merge.
        FailureKind::PullDiverged | FailureKind::NotFastForward if op == "pull" => {
            if let Some((remote, branch)) = both {
                plan.actions.push(safe(A::PullWith {
                    remote: remote.clone(),
                    branch: branch.clone(),
                    strategy: PullStrategy::Rebase,
                }));
                plan.actions.push(safe(A::PullWith {
                    remote,
                    branch,
                    strategy: PullStrategy::Merge,
                }));
            }
        }
        FailureKind::PullDiverged => {}
        FailureKind::NotFastForward => {
            if let Some(name) = named(message) {
                plan.evidence.push(name);
            }
            if op == "merge" {
                plan.actions.push(safe(overrides(RetryOverrides {
                    ff_only: Some(false),
                    ..RetryOverrides::default()
                })));
            }
        }
        FailureKind::MergeConflict => {
            plan.evidence = conflict_lines(message);
            plan.actions.push(safe(A::OpenConflicts));
            if let Some(current) = facts.in_progress() {
                plan.actions
                    .push(destructive(A::AbortOperation { op: current }));
            }
        }
        FailureKind::RemoteRejected => {
            plan.evidence = remote_lines(message);
            plan.actions
                .push(safe(A::OpenSection { section: S::Output }));
        }
        FailureKind::RemoteRefExists => {
            plan.evidence = remote_lines(message);
            if let Some(remote) = remote {
                plan.actions.push(safe(A::Fetch { remote }));
            }
        }
        FailureKind::LargeFileRejected => {
            plan.evidence = remote_lines(message);
            plan.actions.push(safe(A::InstallLfs {
                paths: large_file_paths(message),
            }));
        }
        // Unknown host key: a non-interactive session cannot answer ssh's
        // first-contact prompt, so offer to record the presented key
        // (TOFU, confirmed like a destructive step) and retry. A changed
        // key is different in kind — it may be a rebuilt host or a MITM —
        // so it is never auto-trusted: verify it in a terminal first.
        FailureKind::HostKeyUntrusted => {
            if is_host_key_changed(message) {
                plan.evidence.push(
                    "the remote presented a different SSH host key than the pinned one".to_owned(),
                );
                plan.actions.push(safe(A::OpenSection {
                    section: S::Terminal,
                }));
            } else if let Some(remote) = remote.clone() {
                plan.evidence
                    .push(format!("SSH host key for `{remote}` is not in known_hosts"));
                plan.actions
                    .push(destructive(A::TrustSshHostAndRetry { remote }));
            }
            plan.actions.push(safe(A::Retry));
        }
        FailureKind::AuthFailed
        | FailureKind::Network
        | FailureKind::TlsVerifyFailed
        | FailureKind::PermissionDenied => plan.actions.push(safe(A::Retry)),
        FailureKind::IdentityMissing => plan.actions.push(safe(A::SetIdentity {
            name: None,
            email: None,
        })),
        FailureKind::SigningFailed => {
            if matches!(op, "commit" | "branch") {
                plan.actions.push(safe(A::RetryUnsigned));
            }
            plan.actions
                .push(safe(A::OpenSection { section: S::Output }));
        }
        FailureKind::HookFailed => {
            if matches!(op, "commit" | "push") {
                plan.actions.push(destructive(A::RetryWithoutHooks));
            }
            plan.actions
                .push(safe(A::OpenSection { section: S::Output }));
            plan.actions.push(safe(A::Retry));
        }
        FailureKind::LfsMissing => plan.actions.push(safe(A::InstallLfs { paths: Vec::new() })),
        FailureKind::SubmoduleError => plan.actions.push(safe(A::SubmoduleUpdate { path: None })),
        FailureKind::ShallowClone => {
            if let Some(remote) = remote {
                plan.actions.push(safe(A::Unshallow { remote }));
            }
        }
        FailureKind::RepositoryCorrupt => {
            if let Some(remote) = remote {
                plan.actions.push(safe(A::FetchAndRetry { remote }));
            }
            plan.actions.push(safe(A::OpenSection {
                section: S::Terminal,
            }));
        }
        FailureKind::Unknown => {
            // The op's raw output (hook output, CLI stderr) is the best
            // next step when nothing else is known; the UI hides the step
            // when the op streamed no log lines.
            plan.actions
                .push(safe(A::OpenSection { section: S::Output }));
        }
        FailureKind::EmptyCommit
        | FailureKind::RefInvalidName
        | FailureKind::UnrelatedHistories
        | FailureKind::RemoteNotFound
        | FailureKind::DiskFull
        | FailureKind::PathTooLong
        | FailureKind::DestinationExists
        | FailureKind::NotARepository => {}
    }
    plan
}

// ---------------------------------------------------------------------------
// Tracked checkout (evidence for refused overwrites)
// ---------------------------------------------------------------------------

/// Collects the paths libgit2 refuses to overwrite during one checkout,
/// merge or rebase step, through the `CheckoutBuilder`'s notify callback.
/// libgit2's own error only says "N conflicts prevent checkout" and reports
/// the files through that callback, so sites arm a `Refused` on their
/// builder and hand it the error. Informational: the callback observes the
/// same conflicts libgit2 detects anyway and never cancels, so what the
/// checkout does is unchanged. Allocated per step (one `Rc`, nothing more
/// on the success path); the callback owns a handle, not a borrow, so the
/// builder's own lifetime stays free for its progress callback.
#[derive(Clone, Default)]
pub struct Refused(Rc<RefCell<Vec<String>>>);

impl Refused {
    /// Arm `builder` to record every conflicted path into `self`. Must be
    /// called before the checkout runs; `notify_on(CONFLICT)` is required
    /// or libgit2 never invokes the callback.
    pub fn arm(&self, builder: &mut CheckoutBuilder<'_>) {
        let paths = Rc::clone(&self.0);
        builder.notify_on(CheckoutNotificationType::CONFLICT);
        builder.notify(move |notification, path, _, _, _| {
            if notification.is_conflict() {
                if let Some(path) = path.filter(|_| paths.borrow().len() < EVIDENCE_CAP) {
                    paths.borrow_mut().push(path.to_string_lossy().into_owned());
                }
            }
            // Never abort: the checkout fails on its own terms.
            true
        });
    }

    /// `err`, typed as a dirty-worktree refusal carrying the paths when
    /// libgit2 refused to overwrite local changes; anything else passes
    /// through untouched.
    pub fn refused(&self, err: git2::Error) -> EngineError {
        checkout_refused(err, self.0.borrow().clone())
    }
}

/// Checks out `target` with `configure` applied to the options, tracking
/// the paths libgit2 refuses to overwrite ([`Refused`]). Engine checkout
/// sites go through this so the diagnosis can name the files.
pub fn checkout_tree_tracked<'a>(
    repo: &Repository,
    target: &git2::Object<'_>,
    configure: impl FnOnce(&mut CheckoutBuilder<'a>),
) -> Result<(), EngineError> {
    let refused = Refused::default();
    let mut builder = CheckoutBuilder::new();
    refused.arm(&mut builder);
    configure(&mut builder);
    repo.checkout_tree(target, Some(&mut builder))
        .map_err(|e| refused.refused(e))
}

/// A failed checkout with its refused paths when libgit2 refused to
/// overwrite local changes; anything else passes through untouched.
fn checkout_refused(err: git2::Error, paths: Vec<String>) -> EngineError {
    let refused = matches!(
        classify_git2(err.code(), err.class()),
        Some(FailureKind::DirtyWorktree)
    );
    let inner = EngineError::from(err);
    if !refused {
        return inner;
    }
    inner.diagnosed_with(
        FailureKind::DirtyWorktree,
        capped(paths.iter().map(String::as_str)),
    )
}

#[cfg(test)]
#[path = "failure_tests.rs"]
mod tests;
