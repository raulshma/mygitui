//! Interactive rebase engine (lane D2): a custom sequencer built on
//! cherry-pick primitives.
//!
//! git2 cannot edit an upstream todo list, so the plan lives in a JSON state
//! file at `<gitdir>/mygitui/rebase.json` — the file's presence means a
//! rebase is active. Each step replays its commit's diff with a 3-way tree
//! merge (`Repository::merge_trees`, the primitive `git cherry-pick` itself
//! uses). `Repository::apply` was rejected deliberately: it fails hard on
//! conflict without materializing resolution state, while `merge_trees`
//! produces a conflicted index — exactly what D1's `conflicts` /
//! `conflict_resolve` consume.
//!
//! Steps run greedily: `rebase_start` applies steps until the plan is
//! exhausted, an `edit` pause, or a conflict. `rebase_continue` commits the
//! resolved index (after a conflict) or just unpauses (after `edit`), then
//! keeps running the loop. `rebase_skip` drops the paused step instead —
//! valid on a conflicted pick (rolls the mid-merge state back to HEAD) or a
//! failed `exec` — and records nothing for it. `rebase_abort` force-restores
//! `orig_head`.
//!
//! State file schema (superset of the public `RebaseState`):
//! `{ plan, current, paused_for_edit, mid_merge, rewritten, onto, orig_head, orig_branch }`
//! - `mid_merge`: the current step's merge already sits in the index (and
//!   workdir, with markers when conflicted) — `rebase_continue` commits that
//!   index with the step's semantics instead of re-applying the step.
//! - `orig_branch`: full ref name (`refs/heads/...`) HEAD was attached to at
//!   start; `None` when detached. With `onto` the replay runs detached, so
//!   completion moves this ref to the final rewritten head and reattaches;
//!   abort restores it.
//! - `rewritten`: `(old sha, new sha)` pairs in plan order. `squash`/`fixup`
//!   fold into the previous commit, so they update the previous entry's new
//!   sha and record no entry of their own; `drop` records nothing.
//!
//! WIRING NOTE: `Libgit2Engine` may carry only one `impl GitEngineM3`
//! (Rust coherence) and lane D1 owns its placeholder today, so the four
//! rebase entry points land here as inherent `*_impl` methods — the same
//! pattern as M2 (`mutations.rs` + the forwarding impl in `libgit2.rs`).
//! Integration forwards `GitEngineM3::rebase_*` to these.

use serde::{Deserialize, Serialize};

use std::io::Read;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use git2::build::CheckoutBuilder;
use git2::{Commit, MergeOptions, Oid, Repository, StatusOptions};

use super::failure::FailureKind;
use super::git_engine::{EngineError, EngineResult};
use super::libgit2::Libgit2Engine;
use super::netops::cancelled_err;
use super::types::{RebaseState, RebaseStep};

/// Actions accepted in `RebaseStep::action`. `exec` runs `new_message` as
/// a shell command in the repo workdir (`git rebase -i`'s exec lines).
const ACTIONS: [&str; 7] = ["pick", "squash", "fixup", "drop", "edit", "reword", "exec"];

/// Hard deadline for one `exec` step's shell command. Generous on purpose —
/// an `exec` may legitimately run a build — but a hung command must not
/// wedge the mutation lane forever; op-cancel (polled every
/// [`EXEC_POLL_INTERVAL`]) is the primary abort path, this is the backstop.
const EXEC_TIMEOUT: Duration = Duration::from_secs(600);

/// Per-stream (stdout/stderr) cap on captured `exec` diagnostics kept for the
/// failure message; reader threads keep draining past the cap so a chatty
/// command never blocks on a full pipe, and the true byte total is noted.
const EXEC_OUTPUT_CAP_BYTES: usize = 64 * 1024;

/// Poll tick for the `exec` child wait: `op_cancel` feels instant, and the
/// timeout overshoot stays negligible next to shelling out at all.
const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Grace for the pipe-reader threads after the child exits or is killed:
/// the child's own pipes close at exit, but a grandchild may inherit them
/// and never EOF — past the grace the thread is detached (same shape as
/// `cli.rs`'s kill drain) instead of wedging the lane.
const EXEC_READER_GRACE: Duration = Duration::from_secs(2);

/// Persisted sequencer state (schema in the module docs).
#[derive(Debug, Serialize, Deserialize)]
struct RebaseFileState {
    plan: Vec<RebaseStep>,
    current: usize,
    paused_for_edit: bool,
    /// Current step's merge result sits in the index awaiting resolution /
    /// commit instead of a fresh apply.
    mid_merge: bool,
    /// The current step is a failed `exec`: `rebase_continue` re-runs it.
    #[serde(default)]
    paused_for_exec: bool,
    /// Diagnostics of the failed exec step (surface to the FE).
    #[serde(default)]
    exec_error: Option<String>,
    /// Committed rewrites so far: (original sha, rewritten sha).
    rewritten: Vec<(String, String)>,
    /// Resolved base commit sha when `onto` was given (informational).
    onto: Option<String>,
    /// HEAD sha when the rebase started — the abort target.
    orig_head: String,
    /// Full branch ref HEAD pointed at when the rebase started.
    orig_branch: Option<String>,
}

// ---------------------------------------------------------------------------
// state file
// ---------------------------------------------------------------------------

fn state_path(repo: &Repository) -> std::path::PathBuf {
    repo.path().join("mygitui").join("rebase.json")
}

fn load_state(repo: &Repository) -> EngineResult<Option<RebaseFileState>> {
    let path = state_path(repo);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| EngineError::Invalid(format!("corrupt mygitui/rebase.json: {e}")))
}

fn save_state(repo: &Repository, st: &RebaseFileState) -> EngineResult<()> {
    std::fs::create_dir_all(repo.path().join("mygitui"))?;
    let json = serde_json::to_string_pretty(st)
        .map_err(|e| EngineError::Invalid(format!("cannot serialize rebase state: {e}")))?;
    std::fs::write(state_path(repo), json)?;
    Ok(())
}

fn remove_state(repo: &Repository) {
    let _ = std::fs::remove_file(state_path(repo));
}

fn active_state(st: &RebaseFileState) -> RebaseState {
    RebaseState {
        active: true,
        plan: st.plan.clone(),
        current: st.current,
        paused_for_edit: st.paused_for_edit,
        paused_for_conflict: st.mid_merge,
        paused_for_exec: st.paused_for_exec,
        exec_error: st.exec_error.clone(),
        rewritten: st.rewritten.clone(),
    }
}

// ---------------------------------------------------------------------------
// entry points (inherent impls; see the WIRING NOTE in the module docs)
// ---------------------------------------------------------------------------

// Rust only allows a single `impl GitEngineM3 for Libgit2Engine` (currently
// owned by merge.rs), so the rebase entry points land here as inherent
// `*_impl` methods — the same pattern as M2 (`mutations.rs` + the forwarding
// impl in `libgit2.rs`). Integration forwards `GitEngineM3::rebase_*` to
// these; the op queue wires the cancellation-aware `_ext` variants directly.
impl Libgit2Engine {
    pub(crate) fn rebase_start_impl(
        &self,
        repo: &Repository,
        plan: &[RebaseStep],
        onto: Option<&str>,
    ) -> EngineResult<RebaseState> {
        self.rebase_start_ext(repo, plan, onto, None)
    }

    /// Cancellation-aware start: `cancel` is polled up-front, before the
    /// mutating detach+checkout phase, and once per step in the sequencer
    /// loop. A cancel mid-loop leaves the persisted sequencer state live
    /// (position saved before each step), exactly like an interrupted real
    /// rebase — the FE continues or aborts it. `pull --rebase` shares this
    /// path with the pull op's token.
    pub(crate) fn rebase_start_ext(
        &self,
        repo: &Repository,
        plan: &[RebaseStep],
        onto: Option<&str>,
        cancel: Option<&AtomicBool>,
    ) -> EngineResult<RebaseState> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(cancelled_err());
        }
        if load_state(repo)?.is_some() {
            return Err(EngineError::Invalid(
                "a rebase is already in progress; continue or abort it first".into(),
            )
            .diagnosed(FailureKind::OperationInProgress));
        }
        ensure_clean_worktree(repo)?;
        let orig_head_commit =
            head_commit(repo).map_err(|e| EngineError::Invalid(format!("cannot rebase: {e}")))?;
        let orig_head = orig_head_commit.id().to_string();

        // Plan validation (RELAXED chain rules: any shas in any order, but
        // each must exist and actions must be usable where they stand).
        if plan.is_empty() {
            return Err(EngineError::Invalid("rebase plan is empty".into()));
        }
        for (i, step) in plan.iter().enumerate() {
            if !ACTIONS.contains(&step.action.as_str()) {
                return Err(EngineError::Invalid(format!(
                    "step {i}: unknown action `{}` (expected one of {})",
                    step.action,
                    ACTIONS.join("|")
                )));
            }
            if matches!(step.action.as_str(), "squash" | "fixup") && i == 0 {
                return Err(EngineError::Invalid(format!(
                    "step {i}: `{}` folds into a previous commit, which does not exist",
                    step.action
                )));
            }
            if step.action == "reword"
                && step
                    .new_message
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .is_empty()
            {
                return Err(EngineError::Invalid(format!(
                    "step {i}: `reword` requires a non-empty new_message"
                )));
            }
            if step.action == "exec"
                && step
                    .new_message
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .is_empty()
            {
                return Err(EngineError::Invalid(format!(
                    "step {i}: `exec` requires the command in new_message"
                )));
            }
            if step.action != "exec" {
                resolve_commitish(repo, &step.sha)?;
            }
        }

        let onto_sha = match onto {
            Some(spec) => Some(resolve_commitish(repo, spec)?.id().to_string()),
            None => None,
        };
        // Replay base: `onto` when given, else the parent of the first planned
        // commit (the no-op base for a plan covering the whole chain). The
        // branch is rebuilt from there, dropping whatever the plan omits.
        let base_commit = match &onto_sha {
            Some(sha) => repo.find_commit(Oid::from_str(sha)?)?,
            None => {
                let first = plan
                    .iter()
                    .find(|step| step.action != "exec")
                    .ok_or_else(|| {
                        EngineError::Invalid(
                            "plan contains only `exec` steps: provide `onto`".into(),
                        )
                    })?;
                let first = resolve_commitish(repo, &first.sha)?;
                match first.parent(0) {
                    Ok(parent) => parent,
                    Err(_) => {
                        return Err(EngineError::Invalid(
                            "plan starts at a root commit: provide `onto`".into(),
                        ))
                    }
                }
            }
        };
        // Full branch ref name before any detach; None = detached HEAD.
        let orig_branch = repo
            .find_reference("HEAD")
            .ok()
            .and_then(|head| head.symbolic_target().ok().flatten().map(str::to_owned));

        let mut st = RebaseFileState {
            plan: plan.to_vec(),
            current: 0,
            paused_for_edit: false,
            mid_merge: false,
            paused_for_exec: false,
            exec_error: None,
            rewritten: Vec::new(),
            onto: onto_sha.clone(),
            orig_head,
            orig_branch,
        };
        save_state(repo, &st)?;

        // Last clean bail-out point: the detach + checkout below mutate HEAD
        // and the workdir (recoverable via `rebase_abort` once the state file
        // exists, but refused here while nothing has moved).
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(cancelled_err());
        }
        // Replay detached from the base; the branch ref moves to the rewritten
        // head on completion (finish_rebase) and abort restores it.
        if base_commit.id().to_string() != st.orig_head {
            repo.set_head_detached(base_commit.id())?;
            hard_checkout(repo, &base_commit)?;
        }

        run_rebase(repo, &mut st, cancel, true)
    }

    pub(crate) fn rebase_state_impl(&self, repo: &Repository) -> EngineResult<RebaseState> {
        Ok(match load_state(repo)? {
            Some(st) => active_state(&st),
            None => RebaseState {
                active: false,
                plan: Vec::new(),
                current: 0,
                paused_for_edit: false,
                paused_for_conflict: false,
                paused_for_exec: false,
                exec_error: None,
                rewritten: Vec::new(),
            },
        })
    }

    pub(crate) fn rebase_continue_impl(&self, repo: &Repository) -> EngineResult<RebaseState> {
        self.rebase_continue_ext(repo, None)
    }

    /// Cancellation-aware continue: `cancel` is the op's token (the ipc
    /// handler runs this on the fresh-handle mutation lane like
    /// `rebase_start`). Polled up-front — before the `edit` pause advances
    /// the persisted position — and once per step (plus inside `exec`) in
    /// the sequencer loop, so a cancel mid-continue leaves the persisted
    /// state exactly where it paused: resumable via continue, skippable
    /// via skip (for a conflict/`exec` pause), or abortable.
    pub(crate) fn rebase_continue_ext(
        &self,
        repo: &Repository,
        cancel: Option<&AtomicBool>,
    ) -> EngineResult<RebaseState> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(cancelled_err());
        }
        let mut st = load_state(repo)?.ok_or_else(|| {
            EngineError::Invalid("no rebase in progress (mygitui/rebase.json missing)".into())
        })?;
        let mut worktree_verified = false;
        if st.paused_for_edit {
            // `edit` pause done: the next pick force-checkouts over the
            // worktree, so uncommitted edits would be silently discarded.
            // Refuse BEFORE advancing the persisted position (a failed
            // continue must leave the pause exactly where it was).
            ensure_clean_worktree(repo)?;
            worktree_verified = true;
            // Any user amend/commit made during the pause stays as-is.
            st.paused_for_edit = false;
            st.current += 1;
        }
        // A paused `exec` intentionally does NOT advance: continue re-runs it
        // (the user is expected to fix whatever failed first).
        run_rebase(repo, &mut st, cancel, worktree_verified)
    }

    /// `git rebase --skip`: drop the paused step entirely. Valid only while
    /// paused on a conflicted pick (`mid_merge`) or a failed `exec`
    /// (`paused_for_exec`); an `edit` pause and an idle loop reject the call
    /// without moving anything. The step records nothing in `rewritten`
    /// (same bookkeeping as a `drop` step); the in-flight pick's merged
    /// index/workdir state is force-rolled back to HEAD — the rewritten
    /// sequence so far — so the loop resumes from a clean tree.
    pub(crate) fn rebase_skip_impl(&self, repo: &Repository) -> EngineResult<RebaseState> {
        self.rebase_skip_ext(repo, None)
    }

    /// Cancellation-aware skip: same plumbing as [`Self::rebase_continue_ext`]
    /// — the token is checked up-front (before the conflict rollback or the
    /// persisted advance) and per step in the loop, so a cancelled skip
    /// leaves the pause untouched and the skip can simply be retried.
    pub(crate) fn rebase_skip_ext(
        &self,
        repo: &Repository,
        cancel: Option<&AtomicBool>,
    ) -> EngineResult<RebaseState> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(cancelled_err());
        }
        let mut st = load_state(repo)?.ok_or_else(|| {
            EngineError::Invalid("no rebase in progress (mygitui/rebase.json missing)".into())
        })?;
        if st.paused_for_edit {
            return Err(EngineError::Invalid(
                "skip is only valid on a conflicted pick or a failed exec; this pause is an `edit`"
                    .into(),
            ));
        }
        let worktree_verified = if st.mid_merge {
            // The step's merge already sits in the index (and workdir, with
            // markers when conflicted) — discard it: workdir+index back to
            // HEAD, which is exactly the rewritten sequence so far.
            st.mid_merge = false;
            let head = head_commit(repo)?;
            hard_checkout(repo, &head)?;
            true
        } else if st.paused_for_exec {
            // Skipping an exec advances past it; nothing was recorded.
            st.paused_for_exec = false;
            st.exec_error = None;
            false
        } else {
            return Err(EngineError::Invalid(
                "skip is only valid while paused on a conflicted pick or a failed exec".into(),
            ));
        };
        st.current += 1;
        save_state(repo, &st)?;
        run_rebase(repo, &mut st, cancel, worktree_verified)
    }

    pub(crate) fn rebase_abort_impl(&self, repo: &Repository) -> EngineResult<()> {
        let st = load_state(repo)?.ok_or_else(|| {
            EngineError::Invalid("no rebase in progress (mygitui/rebase.json missing)".into())
        })?;
        let orig = repo.find_commit(Oid::from_str(&st.orig_head)?)?;
        if let Some(branch) = st.orig_branch.as_deref() {
            repo.reference(branch, orig.id(), true, "rebase: abort")?;
            repo.set_head(branch)?;
        } else {
            repo.set_head_detached(orig.id())?;
        }
        hard_checkout(repo, &orig)?;
        remove_state(repo);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// sequencer loop
// ---------------------------------------------------------------------------

/// The sequencer loop. `cancel` is polled once per step (between phases;
/// same cadence as fetch's between-phase checks) and inside `exec` steps;
/// `None` only from the token-less `*_impl` twins (trait forwarding).
fn run_rebase(
    repo: &Repository,
    st: &mut RebaseFileState,
    cancel: Option<&AtomicBool>,
    mut worktree_verified: bool,
) -> EngineResult<RebaseState> {
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            // Position is already persisted: the rebase stays resumable
            // (continue/abort from the rebase view).
            return Err(cancelled_err());
        }
        if st.current >= st.plan.len() {
            return finish_rebase(repo, st);
        }
        // Persist the position before mutating anything: a crash mid-apply
        // leaves the state pointing at the step that was being applied.
        save_state(repo, st)?;
        let step = st.plan[st.current].clone();

        // Resume after a conflict pause: the index holds the step's merged
        // content (user-resolved or still conflicted).
        let mut resume = false;
        if st.mid_merge {
            if repo.index()?.has_conflicts() {
                // Still blocked; the FE resolves via conflicts/conflict_resolve.
                return Ok(active_state(st));
            }
            st.mid_merge = false;
            resume = true;
        }
        // Resume after an exec pause: the step re-runs (git semantics — the
        // user fixed whatever failed, then continued).
        if st.paused_for_exec {
            st.paused_for_exec = false;
            save_state(repo, st)?;
        }

        if step.action == "drop" {
            st.current += 1;
            continue;
        }

        if step.action == "exec" {
            let command = step.new_message.as_deref().unwrap_or_default();
            // An exec command runs arbitrary shell code in the workdir and
            // may leave tracked files dirty; re-check before the next pick.
            worktree_verified = false;
            match run_exec(repo, command, cancel) {
                Ok(()) => {
                    st.current += 1;
                    continue;
                }
                Err(ExecFailure::Cancelled) => {
                    // Park on the exec step (so continue re-runs it and skip
                    // can drop it) but surface the cancel as the op error:
                    // the persisted state stays resumable either way.
                    st.paused_for_exec = true;
                    st.exec_error = Some(format!("exec `{command}` cancelled"));
                    save_state(repo, st)?;
                    return Err(cancelled_err());
                }
                Err(ExecFailure::Failed(err)) | Err(ExecFailure::TimedOut(err)) => {
                    st.paused_for_exec = true;
                    st.exec_error = Some(err);
                    save_state(repo, st)?;
                    return Ok(active_state(st));
                }
            }
        }

        let commit = resolve_commitish(repo, &step.sha)?;
        if !resume {
            // A fresh step force-checkouts the merged tree, so any staged or
            // unstaged edit left behind by an `edit`/`exec` pause would be
            // silently discarded. Git refuses to continue in that state too;
            // untracked files stay allowed. Consecutive internal steps leave
            // workdir/index/HEAD aligned, so skip rescanning once verified.
            if !worktree_verified {
                ensure_clean_worktree(repo)?;
                worktree_verified = true;
            }
            if apply_step(repo, &commit)? {
                // Fresh apply hit a conflict: park here until the FE resolves.
                st.mid_merge = true;
                save_state(repo, st)?;
                return Ok(active_state(st));
            }
        }

        if let Err(err) = commit_step(repo, &commit, &step, st, cancel) {
            // The step's commit failed (a gating pre-commit hook or a
            // signing error on the CLI lane in autocommit.rs, or any
            // commit error): HEAD did not move but the merged index is
            // intact. Park `mid_merge` so `rebase_continue` re-commits
            // that index instead of re-applying the step over a dirty
            // worktree (which `ensure_clean_worktree` would refuse).
            st.mid_merge = true;
            save_state(repo, st)?;
            return Err(err);
        }

        if step.action == "edit" {
            // Pause after the step's pick landed; the user amends the worktree
            // with other ops, then calls rebase_continue.
            st.paused_for_edit = true;
            save_state(repo, st)?;
            return Ok(active_state(st));
        }
        st.current += 1;
    }
}

/// Why an `exec` step stopped: a plain command failure (or timeout — the
/// step parks on the exec pause exactly like a failure, so the user can
/// fix-and-continue or skip), versus an op cancellation (surfaced as the
/// op's `EngineError::Cancelled` instead of a parked state).
#[derive(Debug)]
enum ExecFailure {
    Failed(String),
    TimedOut(String),
    Cancelled,
}

/// Runs an `exec` step's command in the repo workdir with the production
/// bounds ([`EXEC_TIMEOUT`] / [`EXEC_OUTPUT_CAP_BYTES`]).
fn run_exec(
    repo: &Repository,
    command: &str,
    cancel: Option<&AtomicBool>,
) -> Result<(), ExecFailure> {
    run_exec_bounded(repo, command, cancel, EXEC_TIMEOUT, EXEC_OUTPUT_CAP_BYTES)
}

/// Runs an `exec` step's command in the repo workdir. `sh -c` on Unix,
/// `cmd /c` on Windows (git's exec lines are shell commands by contract).
///
/// Bounded wait (the `cli.rs`/`forge.rs` shape, sized for exec): reader
/// threads drain both pipes into per-stream capped buffers (past the cap
/// they keep draining and counting, so the child never blocks on a full
/// pipe); the calling thread polls `try_wait` every
/// [`EXEC_POLL_INTERVAL`], checking the cancel token and the `timeout`
/// deadline between ticks. On cancel/timeout the child is killed and
/// reaped, the readers get a bounded grace to deliver what they captured
/// (a grandchild holding the pipes past the grace detaches its reader —
/// it must not wedge the lane). Returns the captured diagnostics on
/// failure.
fn run_exec_bounded(
    repo: &Repository,
    command: &str,
    cancel: Option<&AtomicBool>,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<(), ExecFailure> {
    if command.trim().is_empty() {
        return Err(ExecFailure::Failed("exec command is empty".into()));
    }
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(ExecFailure::Cancelled);
    }
    let workdir = repo
        .workdir()
        .ok_or_else(|| ExecFailure::Failed("bare repository has no workdir".to_owned()))?;
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = crate::process::command("cmd");
        cmd.arg("/c").arg(command);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = crate::process::command("sh");
        cmd.arg("-c").arg(command);
        cmd
    };
    cmd.current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Same rules as every other spawn (cli.rs): GIT_* + allowlist, nothing
    // else inherited.
    crate::cli::apply_sanitized_env(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| ExecFailure::Failed(format!("failed to spawn exec command: {err}")))?;
    let (stdout_rx, stderr_rx) = match (child.stdout.take(), child.stderr.take()) {
        (Some(stdout), Some(stderr)) => (
            spawn_capped_reader(stdout, max_output_bytes),
            spawn_capped_reader(stderr, max_output_bytes),
        ),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ExecFailure::Failed(
                "failed to capture exec output".to_string(),
            ));
        }
    };

    enum Kill {
        Done(std::process::ExitStatus),
        Cancelled,
        TimedOut,
        WaitFailed(String),
    }
    let started = Instant::now();
    let outcome = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            break Kill::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Kill::Done(status),
            Ok(None) if started.elapsed() >= timeout => break Kill::TimedOut,
            Ok(None) => std::thread::sleep(EXEC_POLL_INTERVAL),
            Err(err) => break Kill::WaitFailed(err.to_string()),
        }
    };

    if let Kill::Done(status) = &outcome {
        let (stdout, stdout_total) = recv_capped(&stdout_rx);
        let (stderr, stderr_total) = recv_capped(&stderr_rx);
        if status.success() {
            return Ok(());
        }
        let detail = exec_detail(&stdout, stdout_total, &stderr, stderr_total);
        return Err(ExecFailure::Failed(format!(
            "exec `{command}` failed (exit {}): {detail}",
            status.code().unwrap_or(-1)
        )));
    }
    let _ = child.kill();
    let _ = child.wait();
    // Bounded collection of captured-so-far output for the diagnostics;
    // past the grace the reader threads detach (their sends then fail
    // quietly into the dropped receivers).
    let (stdout, stdout_total) = recv_capped(&stdout_rx);
    let (stderr, stderr_total) = recv_capped(&stderr_rx);
    let detail = exec_detail(&stdout, stdout_total, &stderr, stderr_total);
    match outcome {
        Kill::Cancelled => Err(ExecFailure::Cancelled),
        Kill::TimedOut => Err(ExecFailure::TimedOut(format!(
            "exec `{command}` timed out after {timeout:?}: {detail}"
        ))),
        Kill::WaitFailed(err) => Err(ExecFailure::Failed(format!(
            "failed to wait for exec command: {err}"
        ))),
        Kill::Done(_) => unreachable!("exit observed above"),
    }
}

/// Drain one child pipe on its own thread, keeping at most `cap` bytes and
/// counting the true total (draining continues past the cap so the child
/// never blocks). Sends `(kept, total)` at EOF.
fn spawn_capped_reader<R: Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> std::sync::mpsc::Receiver<(Vec<u8>, usize)> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        let mut total = 0usize;
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if kept.len() < cap {
                        let take = (cap - kept.len()).min(n);
                        kept.extend_from_slice(&buf[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send((kept, total));
    });
    rx
}

/// Bounded receive for a capped-reader result ([`EXEC_READER_GRACE`]):
/// a reader wedged on a grandchild-held pipe yields nothing instead of
/// hanging the lane.
fn recv_capped(rx: &std::sync::mpsc::Receiver<(Vec<u8>, usize)>) -> (Vec<u8>, usize) {
    rx.recv_timeout(EXEC_READER_GRACE).unwrap_or_default()
}

/// Join capped stdout/stderr into the failure detail (stdout first, like
/// the unbounded version), noting any truncation past the kept prefix.
fn exec_detail(stdout: &[u8], stdout_total: usize, stderr: &[u8], stderr_total: usize) -> String {
    fn stream_text(kept: &[u8], total: usize) -> String {
        let mut text = String::from_utf8_lossy(kept).trim().to_string();
        if total > kept.len() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!(
                "[output truncated: first {} of {total} bytes kept]",
                kept.len()
            ));
        }
        text
    }
    let stdout_text = stream_text(stdout, stdout_total);
    let stderr_text = stream_text(stderr, stderr_total);
    if stderr_text.is_empty() {
        stdout_text
    } else if stdout_text.is_empty() {
        stderr_text
    } else {
        format!("{stdout_text}\n{stderr_text}")
    }
}

fn finish_rebase(repo: &Repository, st: &mut RebaseFileState) -> EngineResult<RebaseState> {
    let final_head = head_commit(repo)?;
    if let Some(branch) = st.orig_branch.as_deref() {
        // Detached replay (onto given): land the branch on the rewritten head
        // and reattach. Attached replay already sits here; this is a no-op.
        repo.reference(branch, final_head.id(), true, "rebase: finish")?;
        repo.set_head(branch)?;
    }
    remove_state(repo);
    Ok(RebaseState {
        active: false,
        plan: st.plan.clone(),
        current: st.current,
        paused_for_edit: false,
        paused_for_conflict: false,
        paused_for_exec: false,
        exec_error: None,
        rewritten: st.rewritten.clone(),
    })
}

/// Replay `commit`'s diff (parent tree → commit tree) onto the current HEAD
/// with a 3-way merge. Returns whether the merge is conflicted. Either way
/// the workdir and the repo's persistent index already hold the merge result
/// (`merge_trees` yields an in-memory index only — it cannot be written — so
/// it is mirrored into the on-disk index, conflict stages included).
fn apply_step(repo: &Repository, commit: &Commit<'_>) -> EngineResult<bool> {
    let head = head_commit(repo)?;
    let our_tree = head.tree()?;
    let their_tree = commit.tree()?;
    let base_tree = match commit.parent(0) {
        Ok(parent) => parent.tree()?,
        Err(_) => empty_tree(repo)?,
    };
    let opts = MergeOptions::new();
    let mut merged = repo.merge_trees(&base_tree, &our_tree, &their_tree, Some(&opts))?;
    let conflicted = merged.has_conflicts();

    let mut checkout = CheckoutBuilder::new();
    if conflicted {
        // Write the conflicted file with standard markers; the stage entries
        // land in the persistent index below for D1's conflicts()/resolve.
        checkout.allow_conflicts(true).update_index(false);
    } else {
        // Full materialization: between steps the worktree always matches
        // HEAD, so force is a deterministic sync to the merged tree. Files
        // the merge adds need recreate_missing under checkout_index.
        checkout.force().recreate_missing(true);
    }
    repo.checkout_index(Some(&mut merged), Some(&mut checkout))?;

    // Mirror the merged index into the persistent one so `rebase_continue`
    // can commit the exact merge result (plus user resolutions). On a clean
    // merge, load the tree in one C-level bulk call instead of O(N log N)
    // per-entry `disk.add` insertions; retain `merged.iter()` on conflicts so
    // stages 1/2/3 stay intact.
    let mut disk = repo.index()?;
    if conflicted {
        disk.clear()?;
        for entry in merged.iter() {
            disk.add(&entry)?;
        }
    } else {
        let tree_oid = merged.write_tree_to(repo)?;
        let tree = repo.find_tree(tree_oid)?;
        disk.read_tree(&tree)?;
    }
    disk.write()?;
    Ok(conflicted)
}

/// Commit the merged/resolved index with the step's semantics and record the
/// rewrite. HEAD (and its branch, when attached) moves to the new commit.
/// `cancel` threads to the CLI commit lane (autocommit.rs) so a hung hook
/// is killed by op-cancel like the manual commit's.
fn commit_step(
    repo: &Repository,
    orig: &Commit<'_>,
    step: &RebaseStep,
    st: &mut RebaseFileState,
    cancel: Option<&AtomicBool>,
) -> EngineResult<()> {
    let committer = repo.signature().map_err(|e| {
        EngineError::Invalid(format!(
            "committer identity not configured (set user.name / user.email): {e}"
        ))
        .diagnosed(FailureKind::IdentityMissing)
    })?;
    let mut index = repo.index()?;
    let tree_oid = index.write_tree()?;
    let tree = repo.find_tree(tree_oid)?;
    let head = head_commit(repo)?;

    match step.action.as_str() {
        "squash" | "fixup" => {
            let message = if step.action == "squash" {
                format!(
                    "{}\n\n{}",
                    head.message().unwrap_or_default().trim_end(),
                    orig.message().unwrap_or_default().trim()
                )
            } else {
                head.message().unwrap_or_default().to_owned()
            };
            // Amend HEAD: same parents and author, new tree/message.
            let parents: Vec<Commit<'_>> = head.parents().collect();
            let parent_refs: Vec<&Commit<'_>> = parents.iter().collect();
            // Hooks/signing lane (autocommit.rs): `--amend` is the CLI
            // spelling of this fold — git keeps HEAD's parents and author
            // (hence no author override) and moves the HEAD ref itself,
            // matching the plain lane's write-then-move-ref dance below.
            let oid = super::autocommit::commit_current_index(
                repo,
                &message,
                None,
                true,
                cancel,
                |repo| {
                    let oid = repo.commit(
                        None,
                        &head.author(),
                        &committer,
                        &message,
                        &tree,
                        &parent_refs,
                    )?;
                    let ref_name = repo
                        .find_reference("HEAD")?
                        .symbolic_target()
                        .ok()
                        .flatten()
                        .unwrap_or("HEAD")
                        .to_owned();
                    repo.reference(&ref_name, oid, true, "rebase: fold commit (squash/fixup)")?;
                    Ok(oid)
                },
            )?;
            // The folded commit replaces the previous step's rewrite target.
            let entry = st.rewritten.last_mut().ok_or_else(|| {
                EngineError::Invalid(format!(
                    "`{}` requires a previously rewritten commit",
                    step.action
                ))
            })?;
            entry.1 = oid.to_string();
        }
        "pick" | "edit" | "reword" => {
            let message = if step.action == "reword" {
                step.new_message.clone().unwrap_or_default()
            } else {
                orig.message().unwrap_or_default().to_owned()
            };
            let parents = [&head];
            // Hooks/signing lane (autocommit.rs): the merged/resolved
            // index is already in place and HEAD sits at the replay base
            // (detached or attached), so `git commit` creates the same
            // single-parent replay commit with hooks/signing; the
            // original author rides `--author`/`--date`.
            let oid = super::autocommit::commit_current_index(
                repo,
                &message,
                Some(&orig.author()),
                false,
                cancel,
                |repo| {
                    Ok(repo.commit(
                        Some("HEAD"),
                        &orig.author(),
                        &committer,
                        &message,
                        &tree,
                        &parents,
                    )?)
                },
            )?;
            st.rewritten.push((step.sha.clone(), oid.to_string()));
        }
        other => {
            return Err(EngineError::Invalid(format!(
                "unknown rebase action `{other}`"
            )))
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Rebase guard: no index/worktree changes; untracked files are fine. The
/// dirty paths ride along as evidence (the scan already has them).
fn ensure_clean_worktree(repo: &Repository) -> EngineResult<()> {
    let mut opts = StatusOptions::new();
    // Untracked files are allowed, so omit untracked scanning entirely instead
    // of walking untracked directory trees only to discard WT_NEW entries.
    opts.exclude_submodules(true);
    let statuses = repo.statuses(Some(&mut opts))?;
    let dirty: Vec<String> = statuses
        .iter()
        .filter(|entry| entry.status() != git2::Status::WT_NEW)
        .filter_map(|entry| entry.path().map(str::to_owned).ok())
        .collect();
    if !dirty.is_empty() {
        return Err(EngineError::Invalid(
            "rebase requires a clean working tree; stash first".into(),
        )
        .diagnosed_with(FailureKind::DirtyWorktree, dirty));
    }
    Ok(())
}

/// Resolve a commit-ish (sha, short sha, ref) to a commit.
fn resolve_commitish<'r>(repo: &'r Repository, spec: &str) -> EngineResult<Commit<'r>> {
    let obj = repo
        .revparse_single(spec)
        .map_err(|e| EngineError::Invalid(format!("cannot resolve `{spec}`: {e}")))?;
    obj.peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("`{spec}` is not a commit: {e}")))
}

fn head_commit(repo: &Repository) -> EngineResult<Commit<'_>> {
    Ok(repo.head()?.peel_to_commit()?)
}

/// The shared empty tree, used as merge base when replaying a root commit.
fn empty_tree(repo: &Repository) -> EngineResult<git2::Tree<'_>> {
    let oid = repo.treebuilder(None)?.write()?;
    Ok(repo.find_tree(oid)?)
}

/// Force the workdir+index to `commit`'s tree without touching any refs
/// (reset --hard minus the ref move).
fn hard_checkout(repo: &Repository, commit: &Commit<'_>) -> EngineResult<()> {
    let mut checkout = CheckoutBuilder::new();
    checkout.force();
    repo.checkout_tree(commit.as_object(), Some(&mut checkout))?;
    // Normalize the index from the tree: clears any conflict stages checkout
    // may have left behind.
    let tree = commit.tree()?;
    let mut index = repo.index()?;
    index.read_tree(&tree)?;
    index.write()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// M10: autosquash planning + describe
// ---------------------------------------------------------------------------

impl Libgit2Engine {
    /// `git rebase --autosquash` planning: the `fixup!`/`squash!` commits in
    /// `base..HEAD` (oldest first) are reordered to sit right after their
    /// target commit (matched by subject prefix), with `fixup!` → `fixup`
    /// and `squash!` → `squash` actions; every other commit becomes `pick`.
    /// The plan feeds `rebase_start` unchanged.
    pub(crate) fn autosquash_plan_impl(
        &self,
        repo: &Repository,
        base: &str,
    ) -> EngineResult<Vec<RebaseStep>> {
        let base_commit = resolve_commitish(repo, base)?;
        let mut walk = repo.revwalk()?;
        walk.push(repo.head()?.peel_to_commit()?.id())?;
        walk.hide(base_commit.id())?;
        walk.set_sorting(git2::Sort::REVERSE | git2::Sort::TOPOLOGICAL)?;

        struct Entry {
            sha: String,
            subject: String,
            action: String,
            new_message: Option<String>,
        }
        let mut entries: Vec<Entry> = Vec::new();
        for oid in walk.filter_map(Result::ok) {
            let commit = repo.find_commit(oid)?;
            let message = commit.message().unwrap_or_default();
            let subject = message.lines().next().unwrap_or_default().trim();
            let (action, new_message) = if let Some(target) = subject.strip_prefix("fixup! ") {
                ("fixup".to_owned(), Some(target.to_owned()))
            } else if let Some(target) = subject.strip_prefix("squash! ") {
                ("squash".to_owned(), Some(target.to_owned()))
            } else {
                ("pick".to_owned(), None)
            };
            entries.push(Entry {
                sha: oid.to_string(),
                subject: subject.to_owned(),
                action,
                new_message,
            });
        }

        // Reorder: move each fixup/squash right after the first commit whose
        // subject matches its target (fallback: keep position — the run will
        // surface it as a fold onto whatever precedes it, like git's
        // unmatched-autosquash behavior of leaving it in place).
        let mut plan: Vec<Entry> = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.action == "pick" {
                plan.push(entry);
                continue;
            }
            // Find the target among the already-placed picks.
            let target = entry.new_message.as_deref().unwrap_or_default();
            let position = plan
                .iter()
                .position(|placed| placed.action == "pick" && placed.subject == target)
                .map(|index| {
                    // After the target's own fold chain (fixups already moved).
                    let mut last = index;
                    while plan.get(last + 1).is_some_and(|next| next.action != "pick") {
                        last += 1;
                    }
                    last + 1
                });
            match position {
                Some(at) => plan.insert(at, entry),
                None => plan.push(entry),
            }
        }

        Ok(plan
            .into_iter()
            .map(|entry| RebaseStep {
                sha: entry.sha,
                action: entry.action,
                new_message: entry.new_message,
            })
            .collect())
    }

    /// `git describe --tags` for a commit-ish (annotated tags preferred by
    /// libgit2's default options); errors fall back to the short sha.
    pub(crate) fn describe_impl(&self, repo: &Repository, spec: &str) -> EngineResult<String> {
        let commit = resolve_commitish(repo, spec)?;
        let mut opts = git2::DescribeOptions::new();
        opts.describe_tags();
        let described = commit.as_object().describe(&opts);
        match described {
            Ok(describe) => Ok(describe.format(None)?),
            Err(_) => Ok(commit.id().to_string()[..7].to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_repo(tag: &str) -> (PathBuf, Repository) {
        let dir =
            std::env::temp_dir().join(format!("mygitui-rebase-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let repo = Repository::init(&dir).expect("init repo");
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Tester").unwrap();
        cfg.set_str("user.email", "tester@example.com").unwrap();
        (dir, repo)
    }

    fn commit_file(repo: &Repository, path: &str, body: &str, msg: &str) -> Oid {
        let full = repo.workdir().unwrap().join(path);
        if let Some(p) = full.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&full, body).unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_path(Path::new(path)).unwrap();
        idx.write().unwrap();
        let tree_oid = idx.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<&Commit<'_>> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &parents)
            .unwrap()
    }

    #[test]
    fn ensure_clean_worktree_allows_untracked_dirs_and_rejects_dirty_tracked() {
        let (dir, repo) = temp_repo("clean-check");
        commit_file(&repo, "a.txt", "one\n", "init");

        // Nested untracked files/dirs must still be permitted.
        std::fs::create_dir_all(dir.join("untracked/sub")).unwrap();
        std::fs::write(dir.join("untracked/sub/u.txt"), "hi").unwrap();
        ensure_clean_worktree(&repo).expect("untracked files are allowed");

        // Dirty tracked file must be rejected with the exact error string.
        std::fs::write(dir.join("a.txt"), "dirty\n").unwrap();
        let err = ensure_clean_worktree(&repo).expect_err("dirty tracked file rejected");
        assert!(
            matches!(err.inner(), EngineError::Invalid(m) if m == "rebase requires a clean working tree; stash first"),
            "unexpected error: {err:?}"
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebase_rechecks_worktree_after_exec_step_dirties_tracked_file() {
        let (dir, repo) = temp_repo("exec-dirty");
        let base = commit_file(&repo, "a.txt", "base\n", "base");
        let c1 = commit_file(&repo, "b.txt", "b1\n", "add b");
        let c2 = commit_file(&repo, "c.txt", "c1\n", "add c");

        let engine = Libgit2Engine::new();
        let plan = vec![
            RebaseStep {
                sha: c1.to_string(),
                action: "pick".into(),
                new_message: None,
            },
            RebaseStep {
                sha: String::new(),
                action: "exec".into(),
                new_message: Some("echo dirty >> a.txt".into()),
            },
            RebaseStep {
                sha: c2.to_string(),
                action: "pick".into(),
                new_message: None,
            },
        ];
        let err = engine
            .rebase_start_impl(&repo, &plan, Some(&base.to_string()))
            .expect_err("exec dirtied a.txt so the next pick must refuse");
        assert!(
            matches!(err.inner(), EngineError::Invalid(m) if m == "rebase requires a clean working tree; stash first"),
            "unexpected error: {err:?}"
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_step_handles_clean_tree_load_and_preserves_conflict_stages() {
        let (dir, repo) = temp_repo("apply-step");
        let base = commit_file(&repo, "shared.txt", "base\n", "base");
        let clean_c = commit_file(&repo, "extra.txt", "extra\n", "clean extra");
        let ours_c = commit_file(&repo, "shared.txt", "ours\n", "ours edit");

        // Create a conflicting commit directly on top of `base`.
        {
            let base_commit = repo.find_commit(base).unwrap();
            repo.set_head_detached(base).unwrap();
            hard_checkout(&repo, &base_commit).unwrap();
        }
        let theirs_c = commit_file(&repo, "shared.txt", "theirs\n", "theirs edit");

        // Clean apply on top of `theirs_c` (`theirs_c` was branched from `base`
        // so it lacks `extra.txt`; picking `clean_c` adds `extra.txt` cleanly
        // via `disk.read_tree(&tree)`).
        {
            let clean_commit = repo.find_commit(clean_c).unwrap();
            let conflicted = apply_step(&repo, &clean_commit).unwrap();
            assert!(!conflicted);
            let idx = repo.index().unwrap();
            assert!(!idx.has_conflicts());
            assert!(idx.get_path(Path::new("extra.txt"), 0).is_some());
        }

        // Conflicted apply: replay `theirs_c` onto `ours_c` -> must preserve
        // conflict stages 1/2/3 in the persistent index.
        {
            let ours_commit = repo.find_commit(ours_c).unwrap();
            repo.set_head_detached(ours_c).unwrap();
            hard_checkout(&repo, &ours_commit).unwrap();
            let theirs_commit = repo.find_commit(theirs_c).unwrap();
            let conflicted = apply_step(&repo, &theirs_commit).unwrap();
            assert!(conflicted);
            let idx = repo.index().unwrap();
            assert!(idx.has_conflicts());
            assert!(idx.get_path(Path::new("shared.txt"), 1).is_some());
            assert!(idx.get_path(Path::new("shared.txt"), 2).is_some());
            assert!(idx.get_path(Path::new("shared.txt"), 3).is_some());
        }

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autosquash_plan_reorders_fixups_and_squashes_preserving_order() {
        let (dir, repo) = temp_repo("autosquash");
        let base = commit_file(&repo, "f.txt", "0\n", "base");
        let c1 = commit_file(&repo, "f.txt", "1\n", "feat: alpha");
        let c2 = commit_file(&repo, "g.txt", "2\n", "feat: beta");
        let f1 = commit_file(&repo, "f.txt", "3\n", "fixup! feat: alpha");
        let s1 = commit_file(&repo, "f.txt", "4\n", "squash! feat: alpha");
        let unmatched = commit_file(&repo, "g.txt", "5\n", "fixup! nonexistent");

        let engine = Libgit2Engine::new();
        let plan = engine
            .autosquash_plan_impl(&repo, &base.to_string())
            .unwrap();
        let summary: Vec<(&str, &str)> = plan
            .iter()
            .map(|s| (s.sha.as_str(), s.action.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (c1.to_string().as_str(), "pick"),
                (f1.to_string().as_str(), "fixup"),
                (s1.to_string().as_str(), "squash"),
                (c2.to_string().as_str(), "pick"),
                (unmatched.to_string().as_str(), "fixup"),
            ]
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hung `exec` command is killed at the injected deadline instead of
    /// wedging the lane: the bounded runner reports `TimedOut` promptly
    /// (the 30 s sleep outlives a 200 ms budget by two orders of magnitude;
    /// the reader grace for the grandchild-held pipes adds ~2 s).
    #[cfg(not(windows))]
    #[test]
    fn exec_timeout_kills_hung_command_promptly() {
        let (dir, repo) = temp_repo("exec-timeout");
        let started = Instant::now();
        let err = run_exec_bounded(
            &repo,
            "sleep 30",
            None,
            Duration::from_millis(200),
            EXEC_OUTPUT_CAP_BYTES,
        )
        .expect_err("hung exec must time out");
        assert!(
            matches!(&err, ExecFailure::TimedOut(msg) if msg.contains("timed out")),
            "unexpected: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timeout must not wait out the 30 s command (took {:?})",
            started.elapsed()
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pre-set cancel token refuses the spawn; a token flipped mid-run
    /// kills the child through the poll loop — both surface `Cancelled`
    /// (the sequencer parks the step and returns the cancelled op error).
    #[cfg(not(windows))]
    #[test]
    fn exec_cancel_kills_command_promptly() {
        let (dir, repo) = temp_repo("exec-cancel");

        let preset = AtomicBool::new(true);
        match run_exec_bounded(
            &repo,
            "sleep 30",
            Some(&preset),
            Duration::from_secs(30),
            EXEC_OUTPUT_CAP_BYTES,
        ) {
            Err(ExecFailure::Cancelled) => {}
            other => panic!("expected Cancelled for pre-set token, got {other:?}"),
        }

        let token = std::sync::Arc::new(AtomicBool::new(false));
        let flip = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flip.store(true, Ordering::Release);
        });
        let started = Instant::now();
        match run_exec_bounded(
            &repo,
            "sleep 30",
            Some(&token),
            Duration::from_secs(30),
            EXEC_OUTPUT_CAP_BYTES,
        ) {
            Err(ExecFailure::Cancelled) => {}
            other => panic!("expected Cancelled for flipped token, got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "cancel must not wait out the 30 s command (took {:?})",
            started.elapsed()
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Captured diagnostics are capped per stream: a command emitting far
    /// more than the cap fails with a bounded message that notes the
    /// truncation (and the readers keep draining so the child cannot
    /// block on a full pipe).
    #[cfg(not(windows))]
    #[test]
    fn exec_output_is_capped_with_truncation_note() {
        let (dir, repo) = temp_repo("exec-cap");
        let err = run_exec_bounded(
            &repo,
            "head -c 100000 /dev/zero | tr '\\0' 'x'; exit 1",
            None,
            Duration::from_secs(10),
            1024,
        )
        .expect_err("failing exec");
        match &err {
            ExecFailure::Failed(msg) => {
                assert!(msg.contains("truncated"), "got: {msg}");
                assert!(
                    msg.len() < 4096,
                    "diagnostics stay bounded ({} bytes): {msg:.200}…",
                    msg.len()
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
