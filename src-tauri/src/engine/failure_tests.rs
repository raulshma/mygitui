//! Tests for `engine::failure`: every failure class is triggered against a
//! throwaway repository (real libgit2 errors, no network) and the
//! diagnosis is asserted by KIND, never by message text — the texts are
//! libgit2's/git's to change; the classification is what the UI relies on.

use git2::{ErrorClass, ErrorCode, IndexAddOption, Repository, RepositoryInitOptions};

use super::super::git_engine::EngineError;
use super::{
    checkout_tree_tracked, classify, classify_text, diagnose, diagnose_text as diagnose_text_as,
    AbortableOp, FailureKind, OpSubject, PullStrategy, RecoveryAction, RecoveryPlan,
    RecoverySection, RecoveryStep, RetryOverrides, SCAN_LIMIT,
};
use crate::engine::types::{ConflictResolution, ErrCode, IpcErrorEnvelope};

/// [`diagnose_text_as`] with no subject (the remote-lane default).
fn diagnose_text(op: &'static str, message: &str) -> Option<RecoveryPlan> {
    diagnose_text_as(op, message, &OpSubject::default())
}

// ---------------------------------------------------------------------------
// temp scaffolding (self-contained per file, like net_tests.rs)
// ---------------------------------------------------------------------------

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("mygitui-failure-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn path(&self) -> &std::path::Path {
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

fn init_repo(path: &std::path::Path) -> Repository {
    let mut opts = RepositoryInitOptions::new();
    opts.initial_head("main");
    let repo = Repository::init_opts(path, &opts).expect("init temp repo");
    repo.config()
        .and_then(|mut c| {
            c.set_str("user.name", "Failure Test")?;
            c.set_str("user.email", "failure@test.local")
        })
        .expect("configure identity");
    repo
}

fn write_file(repo: &Repository, path: &str, content: &str) {
    let file = repo.workdir().unwrap().join(path);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(file, content).expect("write file");
}

/// Write + stage + commit on the current branch; returns the new sha.
fn commit_file(repo: &Repository, path: &str, content: &str, message: &str) -> git2::Oid {
    write_file(repo, path, content);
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
}

/// Fixture setup: bring the worktree to `tree` regardless of local state.
fn force_checkout(repo: &Repository, tree: &git2::Tree<'_>) {
    let mut cb = git2::build::CheckoutBuilder::new();
    cb.force();
    repo.checkout_tree(tree.as_object(), Some(&mut cb))
        .expect("force checkout");
}

/// The op under test: a safe checkout through the tracked helper (the
/// engine's checkout sites all use it).
fn safe_checkout(repo: &Repository, tree: &git2::Tree<'_>) -> Result<(), EngineError> {
    checkout_tree_tracked(repo, tree.as_object(), |cb| {
        cb.safe();
    })
}

fn no_subject() -> OpSubject {
    OpSubject::default()
}

/// Unwrap an expected git2 failure into an `EngineError` (the Ok types are
/// not `Debug`, so `expect_err` is unavailable).
fn git_err<T>(result: Result<T, git2::Error>, what: &str) -> EngineError {
    match result {
        Err(e) => EngineError::from(e),
        Ok(_) => panic!("expected {what} to fail"),
    }
}

fn plan_actions(plan: &RecoveryPlan) -> Vec<&RecoveryAction> {
    plan.actions.iter().map(|s| &s.action).collect()
}

fn diagnose_repo(op: &'static str, err: &EngineError, repo: &Repository) -> RecoveryPlan {
    diagnose(op, err, Some(repo), &no_subject()).expect("a plan")
}

// ---------------------------------------------------------------------------
// typed origins and the envelope
// ---------------------------------------------------------------------------

/// A typed origin is transparent on the wire and wins over text rules.
#[test]
fn typed_origin_is_transparent_and_wins() {
    let plain =
        EngineError::Invalid("pull was not a fast-forward: the branches have diverged".into());
    let tagged =
        EngineError::Invalid("pull was not a fast-forward: the branches have diverged".into())
            .diagnosed(FailureKind::PullDiverged);
    assert_eq!(
        tagged.to_string(),
        plain.to_string(),
        "display must not change"
    );
    assert_eq!(tagged.code(), ErrCode::Invalid, "code must not change");
    assert_eq!(tagged.failure_kind(), Some(FailureKind::PullDiverged));
    // Even when the text would read as something else.
    let tagged = EngineError::Invalid("conflict".into()).diagnosed(FailureKind::PushRejected);
    assert_eq!(classify(&tagged, "conflict"), FailureKind::PushRejected);
    assert_eq!(
        IpcErrorEnvelope::from(&tagged).code,
        ErrCode::Invalid,
        "envelope code comes from the inner error"
    );
}

#[test]
fn cancellations_are_not_diagnosed() {
    assert!(diagnose("push", &EngineError::Cancelled, None, &no_subject()).is_none());
}

#[test]
fn unknown_failures_offer_the_raw_output_only() {
    let plan = diagnose_text("commit", "git CLI failed: something odd happened").unwrap();
    assert_eq!(plan.kind, FailureKind::Unknown);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::OpenSection {
            section: RecoverySection::Output
        }]
    );
}

#[test]
fn envelope_carries_the_plan_additively() {
    let bare = IpcErrorEnvelope::new(ErrCode::Engine, "boom");
    assert!(
        !bare.to_json().contains("recovery"),
        "no key without a plan"
    );
    let back: IpcErrorEnvelope = serde_json::from_str(&bare.to_json()).unwrap();
    assert_eq!(back.recovery, None);

    let plan = diagnose_text(
        "push",
        "remote: error: GH006: Protected branch update failed",
    )
    .unwrap();
    let with = plan.clone().attach_to(bare.clone());
    let json = with.to_json();
    let back: IpcErrorEnvelope = serde_json::from_str(&json).unwrap();
    assert_eq!(back.recovery.as_ref(), Some(&plan));
    assert_eq!(back.message, "boom");
    // An older reader's envelope (no `recovery` key) still parses.
    let legacy = r#"{"mygitui_error":1,"code":"engine","message":"x","detail":null}"#;
    assert!(serde_json::from_str::<IpcErrorEnvelope>(legacy)
        .unwrap()
        .recovery
        .is_none());
}

#[test]
fn git2_codes_classify_without_text() {
    let mk = |code, class| EngineError::Git(git2::Error::new(code, class, "…"));
    let cases = [
        (
            ErrorCode::UnbornBranch,
            ErrorClass::Reference,
            FailureKind::UnbornHead,
        ),
        (
            ErrorCode::Exists,
            ErrorClass::Reference,
            FailureKind::RefAlreadyExists,
        ),
        (
            ErrorCode::NotFound,
            ErrorClass::Reference,
            FailureKind::RefNotFound,
        ),
        (
            ErrorCode::NotFound,
            ErrorClass::Odb,
            FailureKind::RepositoryCorrupt,
        ),
        (ErrorCode::Auth, ErrorClass::Net, FailureKind::AuthFailed),
        (
            ErrorCode::Certificate,
            ErrorClass::Ssl,
            FailureKind::TlsVerifyFailed,
        ),
        (ErrorCode::Locked, ErrorClass::Os, FailureKind::IndexLocked),
        (
            ErrorCode::NotFastForward,
            ErrorClass::Merge,
            FailureKind::NotFastForward,
        ),
    ];
    for (code, class, expected) in cases {
        let err = mk(code, class);
        assert_eq!(classify(&err, ""), expected, "{code:?}/{class:?}");
    }
}

// ---------------------------------------------------------------------------
// real repository conditions
// ---------------------------------------------------------------------------

#[test]
fn unborn_head_is_recognized() {
    let dir = TempDir::new("unborn");
    let repo = init_repo(dir.path());
    let err = git_err(repo.head(), "unborn HEAD");
    let plan = diagnose_repo("checkout", &err, &repo);
    assert_eq!(plan.kind, FailureKind::UnbornHead);
    assert!(plan.actions.is_empty(), "no other branch to offer");
}

#[test]
fn existing_branch_is_recognized_with_checkout_shortcut() {
    let dir = TempDir::new("exists");
    let repo = init_repo(dir.path());
    let first = commit_file(&repo, "a.txt", "one", "initial");
    let commit = repo.find_commit(first).unwrap();
    repo.branch("feature", &commit, false).unwrap();
    let err = git_err(repo.branch("feature", &commit, false), "duplicate branch");
    let plan = diagnose_repo("branch", &err, &repo);
    assert_eq!(plan.kind, FailureKind::RefAlreadyExists);
    assert_eq!(plan.evidence, vec!["feature".to_owned()]);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::CheckoutBranch {
            name: "feature".into()
        }]
    );
}

#[test]
fn unborn_head_offers_the_main_branch_when_one_exists() {
    let dir = TempDir::new("unborn-other");
    let repo = init_repo(dir.path());
    commit_file(&repo, "a.txt", "one", "initial");
    // An unborn branch checked out in a repo that has commits on main.
    repo.set_head("refs/heads/fresh").unwrap();
    let err = git_err(repo.head(), "unborn HEAD");
    let plan = diagnose_repo("commit", &err, &repo);
    assert_eq!(plan.kind, FailureKind::UnbornHead);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::CheckoutBranch {
            name: "main".into()
        }]
    );
}

#[test]
fn index_lock_is_recognized_with_a_gitdir_relative_removal() {
    let dir = TempDir::new("lock");
    let repo = init_repo(dir.path());
    commit_file(&repo, "a.txt", "one", "initial");
    std::fs::write(repo.path().join("index.lock"), b"").unwrap();
    write_file(&repo, "b.txt", "two");
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("b.txt")).unwrap();
    let err = git_err(index.write(), "locked index write");
    eprintln!("index lock error: {err:?}");
    let plan = diagnose_repo("stage", &err, &repo);
    assert_eq!(plan.kind, FailureKind::IndexLocked);
    assert_eq!(
        plan.evidence,
        vec!["index.lock".to_owned()],
        "standard lock located by stat"
    );
    assert_eq!(plan.actions.len(), 2);
    assert_eq!(
        plan.actions[0],
        RecoveryStep::destructive(RecoveryAction::RemoveLock {
            path: "index.lock".into()
        })
    );
    assert_eq!(plan.actions[1].action, RecoveryAction::Retry);
}

#[test]
fn dirty_checkout_is_recognized_with_the_file_list() {
    let dir = TempDir::new("dirty");
    let repo = init_repo(dir.path());
    let base = commit_file(&repo, "a.txt", "base", "base");
    let base_commit = repo.find_commit(base).unwrap();
    repo.branch("feature", &base_commit, false).unwrap();
    // feature changes a.txt; main's worktree then changes it too.
    repo.set_head("refs/heads/feature").unwrap();
    let feature = commit_file(&repo, "a.txt", "feature", "on feature");
    let feature_tree = repo.find_commit(feature).unwrap().tree().unwrap();
    repo.set_head("refs/heads/main").unwrap();
    force_checkout(&repo, &base_commit.tree().unwrap());
    write_file(&repo, "a.txt", "local edit");
    let err = safe_checkout(&repo, &feature_tree).expect_err("dirty checkout");
    eprintln!("dirty checkout error: {err:?}");
    let plan = diagnose_repo("checkout", &err, &repo);
    assert_eq!(plan.kind, FailureKind::DirtyWorktree);
    assert_eq!(plan.evidence, vec!["a.txt".to_owned()]);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::RetryAfterStash {
            include_untracked: true
        }]
    );
}

/// An untracked checkout (no notify tracking) still classifies by code —
/// the file list is simply missing.
#[test]
fn untracked_checkout_conflict_classifies_by_code() {
    let dir = TempDir::new("dirty-untracked");
    let repo = init_repo(dir.path());
    let err = EngineError::Git(git2::Error::new(
        ErrorCode::Conflict,
        ErrorClass::Checkout,
        "1 conflict prevents checkout",
    ));
    let plan = diagnose_repo("checkout", &err, &repo);
    assert_eq!(plan.kind, FailureKind::DirtyWorktree);
    assert!(plan.evidence.is_empty());
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::RetryAfterStash {
            include_untracked: true
        }]
    );
}

#[test]
fn untracked_in_the_way_is_recognized() {
    let dir = TempDir::new("untracked");
    let repo = init_repo(dir.path());
    let base = commit_file(&repo, "a.txt", "base", "base");
    let base_commit = repo.find_commit(base).unwrap();
    repo.branch("feature", &base_commit, false).unwrap();
    repo.set_head("refs/heads/feature").unwrap();
    let feature = commit_file(&repo, "new.txt", "feature", "adds new.txt");
    let feature_tree = repo.find_commit(feature).unwrap().tree().unwrap();
    repo.set_head("refs/heads/main").unwrap();
    force_checkout(&repo, &base_commit.tree().unwrap());
    write_file(&repo, "new.txt", "untracked local copy");
    let err = safe_checkout(&repo, &feature_tree).expect_err("untracked in the way");
    eprintln!("untracked checkout error: {err:?}");
    let plan = diagnose_repo("checkout", &err, &repo);
    // libgit2 reports an untracked file in the way as a checkout conflict
    // too; the tracked helper names it either way.
    assert_eq!(plan.kind, FailureKind::DirtyWorktree);
    assert_eq!(plan.evidence, vec!["new.txt".to_owned()]);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::RetryAfterStash {
            include_untracked: true
        }]
    );
}

#[test]
fn merge_in_progress_uses_the_repository_state() {
    let dir = TempDir::new("in-progress");
    let repo = init_repo(dir.path());
    let base = commit_file(&repo, "a.txt", "base", "base");
    let base_commit = repo.find_commit(base).unwrap();
    repo.branch("side", &base_commit, false).unwrap();
    commit_file(&repo, "a.txt", "main edit", "on main");
    repo.set_head("refs/heads/side").unwrap();
    let side = commit_file(&repo, "a.txt", "side edit", "on side");
    repo.set_head("refs/heads/main").unwrap();
    let main = repo.head().unwrap().peel_to_commit().unwrap();
    force_checkout(&repo, &main.tree().unwrap());
    // Conflicting merge left in progress.
    let theirs = repo.find_annotated_commit(side).unwrap();
    let mut opts = git2::MergeOptions::new();
    repo.merge(&[&theirs], Some(&mut opts), None).unwrap();
    assert_eq!(repo.state(), git2::RepositoryState::Merge);
    assert!(repo.index().unwrap().has_conflicts());

    let err = EngineError::Invalid("cannot run the sequencer while a merge is in progress".into());
    let plan = diagnose_repo("cherry-pick", &err, &repo);
    assert_eq!(plan.kind, FailureKind::OperationInProgress);
    assert_eq!(plan.evidence, vec!["a merge is in progress".to_owned()]);
    let kinds = plan_actions(&plan);
    assert_eq!(
        kinds[0],
        &RecoveryAction::AbortOperation {
            op: AbortableOp::Merge
        }
    );
    assert!(plan.actions[0].destructive, "abort needs confirmation");
    assert_eq!(kinds[1], &RecoveryAction::OpenConflicts);
    assert_eq!(kinds[2], &RecoveryAction::Retry);
}

#[test]
fn state_fallback_reports_an_in_progress_op_even_for_opaque_errors() {
    let dir = TempDir::new("state-fallback");
    let repo = init_repo(dir.path());
    let base = commit_file(&repo, "a.txt", "base", "base");
    let base_commit = repo.find_commit(base).unwrap();
    repo.branch("side", &base_commit, false).unwrap();
    commit_file(&repo, "a.txt", "main edit", "on main");
    repo.set_head("refs/heads/side").unwrap();
    let side = commit_file(&repo, "a.txt", "side edit", "on side");
    repo.set_head("refs/heads/main").unwrap();
    let main = repo.head().unwrap().peel_to_commit().unwrap();
    force_checkout(&repo, &main.tree().unwrap());
    let theirs = repo.find_annotated_commit(side).unwrap();
    repo.merge(&[&theirs], Some(&mut git2::MergeOptions::new()), None)
        .unwrap();
    // Committing in the middle of a conflicted merge: libgit2 refuses
    // because the index has unmerged entries.
    let err = {
        let mut index = repo.index().unwrap();
        git_err(index.write_tree(), "unmerged index write_tree")
    };
    eprintln!("commit during merge error: {err:?}");
    let plan = diagnose_repo("commit", &err, &repo);
    assert!(
        matches!(
            plan.kind,
            FailureKind::UnmergedPaths | FailureKind::OperationInProgress
        ),
        "got {:?}",
        plan.kind
    );
    assert!(
        plan.actions
            .iter()
            .any(|s| s.action == RecoveryAction::OpenConflicts),
        "conflict editor offered"
    );
}

#[test]
fn upstream_facts_feed_push_recovery() {
    let dir = TempDir::new("upstream");
    let repo = init_repo(dir.path());
    let sha = commit_file(&repo, "a.txt", "one", "initial");
    let mut config = repo.config().unwrap();
    config.set_str("branch.main.remote", "origin").unwrap();
    config
        .set_str("branch.main.merge", "refs/heads/main")
        .unwrap();
    // A tracking ref at a different sha than local HEAD: the lease value.
    let other = commit_file(&repo, "a.txt", "two", "second");
    repo.reference("refs/remotes/origin/main", sha, true, "fixture")
        .unwrap();
    let _ = other;

    let err =
        EngineError::Invalid("git push failed: ! [rejected] main -> main (fetch first)".into());
    let plan = diagnose_repo("push", &err, &repo);
    assert_eq!(plan.kind, FailureKind::PushRejected);
    assert_eq!(
        plan.evidence,
        vec!["! [rejected] main -> main (fetch first)".to_owned()]
    );
    let actions = plan_actions(&plan);
    assert_eq!(
        actions[0],
        &RecoveryAction::PullWith {
            remote: "origin".into(),
            branch: "main".into(),
            strategy: PullStrategy::Rebase
        }
    );
    assert_eq!(
        actions[1],
        &RecoveryAction::PullWith {
            remote: "origin".into(),
            branch: "main".into(),
            strategy: PullStrategy::Merge
        }
    );
    assert_eq!(
        actions[2],
        &RecoveryAction::PushWithLease {
            remote: "origin".into(),
            branch: "main".into(),
            expected: Some(sha.to_string())
        }
    );
    assert!(plan.actions[2].destructive, "lease push needs confirmation");
    assert_eq!(
        actions[3],
        &RecoveryAction::Fetch {
            remote: "origin".into()
        }
    );
}

#[test]
fn subject_beats_upstream_and_remote_lanes_work_without_facts() {
    let err = EngineError::Invalid("push of `refs/heads/x` rejected: non-fast-forward".into());
    let subject = OpSubject::net("upstream", "x");
    let plan = diagnose("push", &err, None, &subject).unwrap();
    let actions = plan_actions(&plan);
    assert_eq!(
        actions[0],
        &RecoveryAction::PullWith {
            remote: "upstream".into(),
            branch: "x".into(),
            strategy: PullStrategy::Rebase
        }
    );
    assert_eq!(
        actions[2],
        &RecoveryAction::PushWithLease {
            remote: "upstream".into(),
            branch: "x".into(),
            expected: None
        }
    );
    assert_eq!(plan.evidence, vec!["non-fast-forward".to_owned()]);
}

// ---------------------------------------------------------------------------
// text rules (git CLI stderr, remote lanes, daemon strings)
// ---------------------------------------------------------------------------

fn text_kind(message: &str) -> FailureKind {
    diagnose_text("push", message).unwrap().kind
}

#[test]
fn git_stderr_classes() {
    let cases = [
        (
            "fatal: unable to access 'https://github.com/x/y/': Could not resolve host: github.com",
            FailureKind::Network,
        ),
        (
            "fatal: unable to access 'https://x/': The requested URL returned error: 503",
            FailureKind::Network,
        ),
        (
            "fatal: Authentication failed for 'https://github.com/x/y/'",
            FailureKind::AuthFailed,
        ),
        (
            "git fetch failed: remote: HTTP Basic: Access denied\nfatal: Authentication failed for 'https://x/'",
            FailureKind::AuthFailed,
        ),
        (
            "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.",
            FailureKind::AuthFailed,
        ),
        (
            "fatal: Unable to persist credentials with the 'wincredman' credential store.",
            FailureKind::AuthFailed,
        ),
        (
            "fatal: Cannot prompt because user interactivity has been disabled.",
            FailureKind::AuthFailed,
        ),
        (
            "fatal: branch 'feature/wincredman' not found",
            FailureKind::RefNotFound,
        ),
        (
            "fatal: 'https://x/y/': unable to access ... : server certificate verification failed. CAfile: /etc/ssl/certs/ca-certificates.crt CRLfile: none",
            FailureKind::TlsVerifyFailed,
        ),
        (
            "Host key verification failed.\nfatal: Could not read from remote repository.",
            FailureKind::HostKeyUntrusted,
        ),
        (
            "fatal: repository 'https://github.com/x/y/' not found",
            FailureKind::RemoteNotFound,
        ),
        (
            "fatal: unable to access 'https://x/y/': The requested URL returned error: 404",
            FailureKind::RemoteNotFound,
        ),
        (
            "error: external filter 'git-lfs filter-process' failed\nfatal: the remote end hung up unexpectedly",
            FailureKind::LfsMissing,
        ),
        (
            "To ../r.git\n ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs to '../r.git'",
            FailureKind::PushRejected,
        ),
        (
            "To ../r.git\n ! [rejected]        main -> main (fetch first)\nerror: failed to push some refs",
            FailureKind::PushRejected,
        ),
        (
            "To ../r.git\n ! [rejected]        main -> main (stale info)\nerror: failed to push some refs",
            FailureKind::PushStaleLease,
        ),
        (
            "To ../r.git\n ! [rejected]        v1 -> v1 (already exists)\nerror: failed to push some refs",
            FailureKind::RemoteRefExists,
        ),
        (
            "push of `refs/heads/main` rejected: hook declined",
            FailureKind::RemoteRejected,
        ),
        (
            "push of `refs/heads/main` rejected: non-fast-forward",
            FailureKind::PushRejected,
        ),
        (
            "remote: error: GH006: Protected branch update failed for refs/heads/main.",
            FailureKind::RemoteRejected,
        ),
        (
            "remote: error: File big.bin is 150.00 MB; this exceeds GitHub's file size limit of 100.00 MB",
            FailureKind::LargeFileRejected,
        ),
        (
            "fatal: Not possible to fast-forward, aborting.",
            FailureKind::NotFastForward,
        ),
        (
            "fatal: Need to specify how to reconcile divergent branches.",
            FailureKind::PullDiverged,
        ),
        (
            "fatal: refusing to merge unrelated histories",
            FailureKind::UnrelatedHistories,
        ),
        (
            "error: Your local changes to the following files would be overwritten by checkout:\n\ta.txt\nPlease commit your changes or stash them before you switch branches.\nAborting",
            FailureKind::DirtyWorktree,
        ),
        (
            "error: The following untracked working tree files would be overwritten by checkout:\n\tnew.txt\nPlease move or remove them before you switch branches.\nAborting",
            FailureKind::UntrackedInWay,
        ),
        (
            "error: you need to resolve your current index first\nM\ta.txt",
            FailureKind::UnmergedPaths,
        ),
        (
            "error: Merging is not possible because you have unmerged files.\nhint: Fix them up in the work tree, and then use 'git add/rm <file>'",
            FailureKind::UnmergedPaths,
        ),
        (
            "Auto-merging a.txt\nCONFLICT (content): Merge conflict in a.txt\nAutomatic merge failed; fix conflicts and then commit the result.",
            FailureKind::MergeConflict,
        ),
        (
            "error: Committing is not possible because you have unmerged files.\nhint: Fix them up in the work tree",
            FailureKind::UnmergedPaths,
        ),
        (
            "fatal: You have not concluded your merge (MERGE_HEAD exists).\nPlease, commit your changes before you merge.",
            FailureKind::OperationInProgress,
        ),
        (
            "error: could not lock index: .git/index.lock: File exists.\n\nAnother git process seems to be running in this repository",
            FailureKind::IndexLocked,
        ),
        (
            "fatal: Unable to create '/x/y/.git/index.lock': File exists.\n\nAnother git process seems to be running",
            FailureKind::IndexLocked,
        ),
        (
            "fatal: cannot lock ref 'refs/heads/main': Unable to create '/x/y/.git/refs/heads/main.lock': File exists",
            FailureKind::IndexLocked,
        ),
        (
            "error: Needed a single revision\nfatal: branch 'x' not found.",
            FailureKind::RefNotFound,
        ),
        (
            "fatal: a branch named 'x' already exists",
            FailureKind::RefAlreadyExists,
        ),
        (
            "fatal: 'x' is not a valid branch name",
            FailureKind::RefInvalidName,
        ),
        (
            "error: The branch 'x' is not fully merged.\nIf you are sure you want to delete it, run 'git branch -D x'.",
            FailureKind::BranchNotMerged,
        ),
        (
            "fatal: 'x' is already checked out at '/w/x'",
            FailureKind::BranchCheckedOut,
        ),
        (
            "fatal: cannot delete branch 'x' used by worktree at '/w/x'",
            FailureKind::BranchCheckedOut,
        ),
        (
            "fatal: The current branch x has no upstream branch.\nTo push the current branch and set the remote as upstream, use\n\n    git push --set-upstream origin x",
            FailureKind::NoUpstream,
        ),
        (
            "fatal: there is no tracking information for the current branch",
            FailureKind::NoUpstream,
        ),
        (
            "Author identity unknown\n\n*** Please tell me who you are.\n\nRun\n\n  git config --global user.email",
            FailureKind::IdentityMissing,
        ),
        (
            "fatal: unable to auto-detect email address (got 'r@h.(none)')",
            FailureKind::IdentityMissing,
        ),
        (
            "error: gpg failed to sign the data\nfatal: failed to write commit object",
            FailureKind::SigningFailed,
        ),
        (
            "error: Could not commit with signing enabled: ... gpg: signing failed: No pinentry",
            FailureKind::SigningFailed,
        ),
        (
            ".git/hooks/pre-commit: line 2: flake8: command not found\nhusky - pre-commit script failed (code 127)",
            FailureKind::HookFailed,
        ),
        (
            "fatal: destination path 'x' already exists and is not an empty directory.",
            FailureKind::DestinationExists,
        ),
        (
            "fatal: could not create work tree dir 'x': File exists",
            FailureKind::DestinationExists,
        ),
        (
            "fatal: write error: No space left on device",
            FailureKind::DiskFull,
        ),
        (
            "fatal: could not create 'x': Filename too long",
            FailureKind::PathTooLong,
        ),
        (
            "fatal: could not create work tree dir 'x': Permission denied",
            FailureKind::PermissionDenied,
        ),
        (
            "fatal: not a git repository (or any of the parent directories): .git",
            FailureKind::NotARepository,
        ),
        (
            "fatal: bad object refs/heads/x",
            FailureKind::RepositoryCorrupt,
        ),
        ("error: No such remote: 'x'", FailureKind::NoRemote),
        (
            "fatal: submodule 'deps/x': unable to find current revision in submodule path",
            FailureKind::SubmoduleError,
        ),
        (
            "fatal: attempt to write to sha1 file ... shallow",
            FailureKind::ShallowClone,
        ),
        (
            "error: pathspec 'zzz' did not match any file(s) known to git",
            FailureKind::RefNotFound,
        ),
    ];
    for (message, expected) in cases {
        assert_eq!(text_kind(message), expected, "message: {message:?}");
    }
}

/// `GIT_ECONFLICT` splits by class: a checkout refused to overwrite local
/// changes; the same code from the merge machinery falls to the text.
#[test]
fn git2_conflict_code_splits_by_class() {
    let mk = |class, msg: &str| EngineError::Git(git2::Error::new(ErrorCode::Conflict, class, msg));
    let checkout = mk(ErrorClass::Checkout, "1 conflict prevents checkout");
    assert_eq!(
        diagnose("checkout", &checkout, None, &no_subject())
            .unwrap()
            .kind,
        FailureKind::DirtyWorktree
    );
    let merge = mk(ErrorClass::Merge, "merge failed");
    assert_eq!(
        diagnose("merge", &merge, None, &no_subject()).unwrap().kind,
        FailureKind::MergeConflict
    );
}

#[test]
fn hook_failure_offers_hook_bypass_only_for_commit_and_push() {
    let commit = diagnose_text(
        "commit",
        "git commit failed: .git/hooks/pre-commit: line 2: lint: command not found",
    )
    .unwrap();
    assert_eq!(commit.kind, FailureKind::HookFailed);
    let actions = plan_actions(&commit);
    assert_eq!(actions[0], &RecoveryAction::RetryWithoutHooks);
    assert!(commit.actions[0].destructive);
    assert_eq!(
        actions[1],
        &RecoveryAction::OpenSection {
            section: RecoverySection::Output
        }
    );
    assert_eq!(actions[2], &RecoveryAction::Retry);

    let tag = diagnose_text("branch", "git tag -s failed: pre-commit weirdness").unwrap();
    assert_eq!(tag.kind, FailureKind::HookFailed);
    assert!(!plan_actions(&tag).contains(&&RecoveryAction::RetryWithoutHooks));
}

#[test]
fn lfs_paths_keep_unicode_and_exclude_display_annotations() {
    let message = "remote: File İ.bin is 123 MB\n".repeat(25);
    let paths = super::large_file_paths(&message);
    assert_eq!(paths.len(), super::EVIDENCE_CAP);
    assert!(paths.iter().all(|path| path == "İ.bin"));
}

#[test]
fn large_file_rejection_extracts_the_paths() {
    let plan = diagnose_text(
        "push",
        "remote:\nremote: error: File big.bin is 150.00 MB; this exceeds GitHub's file size limit of 100.00 MB\nremote: error: File data/huge.bin is 1.00 GB; this exceeds GitHub's file size limit of 100.00 MB\nremote: Counting objects: 100% (10/10)\nTo ../r.git\n ! [remote rejected] main -> main (pre-receive hook declined)",
    )
    .unwrap();
    assert_eq!(plan.kind, FailureKind::LargeFileRejected);
    assert_eq!(
        plan.evidence.len(),
        2,
        "progress chatter dropped: {:?}",
        plan.evidence
    );
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::InstallLfs {
            paths: vec!["big.bin".into(), "data/huge.bin".into()]
        }]
    );
}

#[test]
fn nothing_to_commit_offers_allow_empty_only_for_commits() {
    let commit =
        diagnose_text("commit", "nothing to commit (use allow_empty to override)").unwrap();
    assert_eq!(commit.kind, FailureKind::NothingToCommit);
    assert_eq!(
        plan_actions(&commit),
        vec![&RecoveryAction::RetryWith {
            overrides: RetryOverrides {
                allow_empty: Some(true),
                ..RetryOverrides::default()
            }
        }]
    );
    let stash = diagnose_text("stash", "nothing to stash").unwrap();
    assert!(stash.actions.is_empty());
}

#[test]
fn not_fast_forward_depends_on_the_op() {
    let merge = diagnose_text(
        "merge",
        "not a fast-forward: cannot merge `refs/heads/x` with --ff-only because HEAD has diverged from it",
    )
    .unwrap();
    assert_eq!(merge.kind, FailureKind::NotFastForward);
    assert_eq!(merge.evidence, vec!["x".to_owned()]);
    assert_eq!(
        plan_actions(&merge),
        vec![&RecoveryAction::RetryWith {
            overrides: RetryOverrides {
                ff_only: Some(false),
                ..RetryOverrides::default()
            }
        }]
    );
    // A fast-forward-only pull that diverged reads the same but is a pull.
    let pull = diagnose(
        "pull",
        &EngineError::Invalid("fatal: Not possible to fast-forward, aborting.".into()),
        None,
        &OpSubject::net("origin", "main"),
    )
    .unwrap();
    assert_eq!(
        plan_actions(&pull)[0],
        &RecoveryAction::PullWith {
            remote: "origin".into(),
            branch: "main".into(),
            strategy: PullStrategy::Rebase
        }
    );
}

#[test]
fn stale_lease_fetches_without_automatically_overwriting_remote_work() {
    let subject = OpSubject::net("origin", "main");
    let err =
        EngineError::Invalid("force-with-lease refused: stale tracking info: fetch first".into());
    let plan = diagnose("push", &err, None, &subject).unwrap();
    assert_eq!(plan.kind, FailureKind::PushStaleLease);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::Fetch {
            remote: "origin".into()
        }]
    );
    // Without a known remote the user just retries after fetching by hand.
    let plan = diagnose("push", &err, None, &no_subject()).unwrap();
    assert_eq!(plan_actions(&plan), vec![&RecoveryAction::Retry]);
}

#[test]
fn unknown_host_key_offers_trust_and_retry_for_the_subject_remote() {
    let subject = OpSubject::net("origin", "");
    let plan = diagnose_text_as(
        "fetch",
        "Host key verification failed.\nfatal: Could not read from remote repository.",
        &subject,
    )
    .unwrap();
    assert_eq!(plan.kind, FailureKind::HostKeyUntrusted);
    assert_eq!(
        plan_actions(&plan),
        vec![
            &RecoveryAction::TrustSshHostAndRetry {
                remote: "origin".into()
            },
            &RecoveryAction::Retry,
        ]
    );
    // Trusting a first-use key is a security decision: destructive, so the
    // dialog confirms it before anything is written to known_hosts.
    assert!(plan.actions[0].destructive);
    // Without a known remote there is nothing to resolve a host from.
    let plan = diagnose_text(
        "fetch",
        "Host key verification failed.\nfatal: Could not read from remote repository.",
    )
    .unwrap();
    assert_eq!(plan_actions(&plan), vec![&RecoveryAction::Retry]);
}

#[test]
fn changed_host_key_is_never_auto_trusted() {
    let subject = OpSubject::net("origin", "");
    let plan = diagnose_text_as(
        "fetch",
        "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
         @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
         @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
         Host key verification failed.\nfatal: Could not read from remote repository.",
        &subject,
    )
    .unwrap();
    assert_eq!(plan.kind, FailureKind::HostKeyUntrusted);
    assert_eq!(
        plan_actions(&plan),
        vec![
            &RecoveryAction::OpenSection {
                section: RecoverySection::Terminal,
            },
            &RecoveryAction::Retry,
        ]
    );
    assert!(plan.actions.iter().all(|s| !s.destructive));
}

#[test]
fn unmerged_paths_offers_conflict_tools() {
    let plan = diagnose_text(
        "merge",
        "error: Merging is not possible because you have unmerged files.",
    )
    .unwrap();
    assert_eq!(plan.kind, FailureKind::UnmergedPaths);
    let actions = plan_actions(&plan);
    assert_eq!(actions[0], &RecoveryAction::OpenConflicts);
    assert_eq!(
        actions[2],
        &RecoveryAction::ResolveWith {
            resolution: ConflictResolution::Ours
        }
    );
    assert!(plan.actions[1..].iter().all(|s| s.destructive));
}

#[test]
fn detached_head_offers_to_create_a_branch() {
    let err =
        EngineError::Invalid("cannot push: no current branch (detached or unborn HEAD)".into());
    let plan = diagnose("push", &err, None, &no_subject()).unwrap();
    assert_eq!(plan.kind, FailureKind::DetachedHead);
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::CreateBranch { name: None }]
    );
}

#[test]
fn evidence_is_capped() {
    let mut message = String::from("the following files would be overwritten by checkout:\n");
    for i in 0..30 {
        message.push('\t');
        message.push_str(&format!("dir/file{i}.txt\n"));
    }
    let plan = diagnose_text("checkout", &message).unwrap();
    assert_eq!(plan.evidence.len(), 20);
    assert_eq!(plan.evidence[19], "dir/file19.txt … (+10 more)");
}

#[test]
fn folding_respects_char_boundaries_and_rules_are_lowercase() {
    // Multibyte text straddling the scan limit must not panic.
    let long = "é".repeat(SCAN_LIMIT + 3);
    let plan = diagnose_text("push", &long);
    assert_eq!(plan.unwrap().kind, FailureKind::Unknown);
    // Case never matters.
    assert_eq!(
        text_kind("FATAL: AUTHENTICATION FAILED"),
        FailureKind::AuthFailed
    );
    assert_eq!(classify_text("x"), FailureKind::Unknown);
}

#[test]
fn worktree_dirty_removal_offers_a_confirmed_force() {
    let plan = diagnose_text(
        "worktree",
        "invalid path or ref: worktree `x` has local changes; commit or stash them, or remove it with force",
    )
    .unwrap();
    assert_eq!(plan.kind, FailureKind::DirtyWorktree);
    let actions = plan_actions(&plan);
    // The dirty files live in the linked worktree, not this repo: stashing
    // here would not help, so only the (confirmed) forced removal applies.
    assert_eq!(
        actions,
        vec![&RecoveryAction::RetryWith {
            overrides: RetryOverrides {
                force: Some(true),
                ..RetryOverrides::default()
            }
        }]
    );
    assert!(plan.actions[0].destructive);
}

#[test]
fn branch_not_merged_offers_inspect_then_force_delete() {
    let plan = diagnose_text(
        "branch",
        "invalid path or ref: branch `feature` is not fully merged into HEAD; delete with force to bypass",
    )
    .unwrap();
    assert_eq!(plan.kind, FailureKind::BranchNotMerged);
    assert_eq!(plan.evidence, vec!["feature".to_owned()]);
    let actions = plan_actions(&plan);
    assert_eq!(
        actions[0],
        &RecoveryAction::CheckoutBranch {
            name: "feature".into()
        }
    );
    assert_eq!(
        actions[1],
        &RecoveryAction::ForceDeleteBranch {
            name: "feature".into()
        }
    );
    assert!(!plan.actions[0].destructive && plan.actions[1].destructive);
}

#[test]
fn already_checked_out_offers_the_other_worktree() {
    let plan = diagnose_text("checkout", "fatal: 'x' is already checked out at '/w/x'").unwrap();
    assert_eq!(
        plan_actions(&plan),
        vec![&RecoveryAction::OpenWorktree {
            path: "/w/x".into()
        }]
    );
}
