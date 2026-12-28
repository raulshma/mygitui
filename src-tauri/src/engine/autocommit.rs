//! Automated-commit lane: merge / cherry-pick / revert / rebase /
//! pull-merge commits must run hooks and signing exactly like the manual
//! commit (`mutations.rs::commit_impl` + `cli::commit_via_cli`), instead of
//! silently bypassing them through a bare libgit2 `repo.commit`.
//!
//! [`commit_current_index`] is the single seam every automated site goes
//! through. At commit time each caller has already materialized its result
//! into the index (+ workdir), with HEAD still at the would-be first parent
//! (plus `MERGE_HEAD` / sequencer state where the operation has one), so
//! both lanes commit the same thing:
//!
//! * plain (no hooks, no signing — the existing behaviour): the caller's
//!   `plain` closure runs its libgit2 commit verbatim, parents/tree/author
//!   untouched;
//! * CLI (hooks runnable or `commit.gpgsign` on, per the shared
//!   `mutations::commit_cli_needed` detection): sanitized `git commit`
//!   runs in the workdir and produces the commit with hooks + signing.
//!   `git commit` itself supplies the parents from the in-progress state
//!   (MERGE_HEAD becomes the merge's second parent, HEAD is the single
//!   parent otherwise, `--amend` keeps HEAD's parents/author), consumes
//!   that state, and the returned HEAD sha is parsed back to an oid.
//!
//! Semantics kept across lanes: `--allow-empty` is forced on the CLI lane
//! because the plain lane always creates the commit (empty picks, merges
//! whose resolved tree equals HEAD's); the committer identity is git
//! config on both lanes (`repo.signature()` reads the same config). The
//! author is the one deliberate asymmetry: callers that preserve an
//! original author (cherry-pick, rebase pick/reword) pass it through and
//! the CLI lane forwards name/email/date via `--author`/`--date`
//! (`cli::build_commit_args`); `--amend` callers (rebase squash/fixup)
//! pass `None` so `git commit --amend` preserves HEAD's author natively.
//! A bare repository has no workdir to run git in, so the CLI lane fails
//! loudly there instead of committing unsigned/unhooked.
//!
//! Failure shape: a failing hook (or signing error) aborts the CLI commit
//! before any ref moves and surfaces as `EngineError::Cli` with git's own
//! output. The merged index + operation state stay in place, so the user
//! can fix the hook and finish the commit through the normal manual path
//! (merge/pull-merge) or rebase/replay recovery (`run_rebase` parks
//! `mid_merge` on commit failure so `rebase_continue` re-commits the
//! resolved index instead of re-applying over a dirty worktree).

use std::sync::atomic::AtomicBool;

use git2::{Oid, Repository, Signature};

use super::git_engine::{EngineError, EngineResult};
use super::types::{CommitOptions, GitSignature};

/// Commit whatever the caller staged into the index, routing through the
/// git CLI when hooks/signing would otherwise be skipped. `plain` runs
/// only on the libgit2 lane and must produce the commit exactly as the
/// call site did before this seam existed (it owns tree/parents/ref
/// moves). `cancel` is the op's cancellation token where the calling
/// lane has one (merge/pull/rebase-start); lanes without one pass `None`
/// (the CLI wait still honours a token the IPC layer may thread later).
pub(crate) fn commit_current_index(
    repo: &Repository,
    message: &str,
    author: Option<&Signature<'_>>,
    amend: bool,
    cancel: Option<&AtomicBool>,
    plain: impl FnOnce(&Repository) -> EngineResult<Oid>,
) -> EngineResult<Oid> {
    if !super::mutations::commit_cli_needed(repo) {
        return plain(repo);
    }
    let workdir = repo.workdir().ok_or_else(|| {
        EngineError::Invalid(
            "hooks/signing are active but the repository has no workdir to run \
             `git commit` in (bare repository)"
                .into(),
        )
    })?;
    let opts = CommitOptions {
        message: message.to_owned(),
        amend,
        no_verify: false,
        // The plain lane commits unconditionally (empty picks, no-op-tree
        // merges); `git commit` would refuse those without this flag.
        allow_empty: true,
        author: author.map(signature_to_model),
        signoff: false,
        paths: None,
        no_sign: None,
    };
    // Hook output on success has no sink on the engine lanes (the manual
    // path streams it in ipc/mutations.rs); failures still surface via
    // the CLI error text below.
    let sha = crate::cli::commit_via_cli(workdir, &opts, &mut |_| {}, cancel)
        .map_err(EngineError::cli)?;
    Oid::from_str(&sha).map_err(|e| {
        EngineError::Invalid(format!(
            "git CLI committed but HEAD sha `{sha}` is not a valid oid: {e}"
        ))
    })
}

fn signature_to_model(sig: &Signature<'_>) -> GitSignature {
    GitSignature {
        name: sig.name().unwrap_or_default().to_owned(),
        email: sig.email().unwrap_or_default().to_owned(),
        time: sig.when().seconds(),
        offset_minutes: sig.when().offset_minutes(),
    }
}
