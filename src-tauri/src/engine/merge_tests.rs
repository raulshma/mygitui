//! Lane D1 tests: merge, conflicts, cherry-pick, revert, reset.
//!
//! Everything runs against throwaway repositories under
//! `std::env::temp_dir()` (never fixtures/) — same pattern as net_tests.rs.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use git2::{IndexAddOption, Repository, RepositoryInitOptions, RepositoryState};

use super::git_engine::{EngineError, GitEngine, GitEngineM3};
use super::libgit2::Libgit2Engine;
use super::types::{
    CommitOptions, ConflictResolution, MergeFavor, MergeOptions, MergeOutcome, ResetKind,
};

static ENGINE: Libgit2Engine = Libgit2Engine::new();

// ---------------------------------------------------------------------------
// temp scaffolding
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("mygitui-merge-{}-{name}", std::process::id()));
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
        // Best-effort delayed cleanup: on Windows, repository handles can
        // outlive the drop that spawned the remover by a few milliseconds.
        let dir = self.0.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

fn init_repo(path: &Path) -> Repository {
    let mut opts = RepositoryInitOptions::new();
    opts.bare(false).initial_head("main");
    let repo = Repository::init_opts(path, &opts).expect("init temp repo");
    repo.config()
        .and_then(|mut c| {
            c.set_str("user.name", "Merge Test")?;
            c.set_str("user.email", "merge@test.local")?;
            // Deterministic workdir bytes: the machine-wide core.autocrlf
            // would otherwise rewrite checked-out files to CRLF.
            c.set_bool("core.autocrlf", false)
        })
        .expect("configure identity");
    repo
}

/// Repo + its temp dir (the dir is dropped last so the repo closes before
/// the directory goes away on Windows).
struct Fixture {
    repo: Repository,
    _dir: Option<TempDir>,
}

fn init_fixture(name: &str) -> Fixture {
    let dir = TempDir::new(name);
    let repo = init_repo(dir.path());
    Fixture {
        repo,
        _dir: Some(dir),
    }
}

fn write_file(repo: &Repository, path: &str, content: &str) {
    let file = repo.workdir().unwrap().join(path);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(file, content).expect("write file");
}

/// Write + stage + commit on the current branch; returns the new sha.
fn commit_file(repo: &Repository, path: &str, content: &str, message: &str) -> String {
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
    let oid = repo
        .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
        .expect("commit");
    oid.to_string()
}

/// `commit_file` with an explicit author (the committer stays configured).
fn commit_file_as(
    repo: &Repository,
    path: &str,
    content: &str,
    message: &str,
    name: &str,
    email: &str,
) -> String {
    write_file(repo, path, content);
    let mut index = repo.index().expect("index");
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .expect("add all");
    index.write().expect("write index");
    let tree_oid = index.write_tree().expect("write tree");
    let tree = repo.find_tree(tree_oid).expect("tree");
    let author = git2::Signature::now(name, email).expect("author signature");
    let committer = repo.signature().expect("committer signature");
    let parents: Vec<git2::Commit<'_>> = match repo.head() {
        Ok(head) => vec![head.peel_to_commit().expect("head commit")],
        Err(_) => Vec::new(),
    };
    let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
    let oid = repo
        .commit(
            Some("HEAD"),
            &author,
            &committer,
            message,
            &tree,
            &parent_refs,
        )
        .expect("commit");
    oid.to_string()
}

fn head_sha(repo: &Repository) -> String {
    repo.head()
        .expect("head")
        .peel_to_commit()
        .expect("head commit")
        .id()
        .to_string()
}

fn branch_sha(repo: &Repository, name: &str) -> String {
    repo.find_reference(&format!("refs/heads/{name}"))
        .expect("branch ref")
        .target()
        .expect("direct branch ref")
        .to_string()
}

fn workdir_bytes(repo: &Repository, path: &str) -> Vec<u8> {
    std::fs::read(repo.workdir().unwrap().join(path)).expect("read workdir file")
}

fn workdir_text(repo: &Repository, path: &str) -> String {
    String::from_utf8(workdir_bytes(repo, path)).expect("utf-8 workdir file")
}

fn staged_content(repo: &Repository, path: &str, stage: i32) -> Option<Vec<u8>> {
    let index = repo.index().expect("index");
    let entry = index.get_path(Path::new(path), stage)?;
    let blob = repo.find_blob(entry.id).expect("blob");
    Some(blob.content().to_vec())
}

fn assert_invalid(result: EngineError) {
    assert!(
        matches!(result.inner(), EngineError::Invalid(_)),
        "want Invalid, got {result:?}"
    );
}

/// Base: three files both sides will edit + one untouched file. `feature`
/// diverges (3 conflicting edits + one clean new file); HEAD is back on
/// `main` with its own edits to the same 3 files.
fn conflicted_fixture(name: &str) -> Fixture {
    let fx = init_fixture(name);
    commit_file(&fx.repo, "conflict1.txt", "base one\n", "base: conflict1");
    commit_file(&fx.repo, "conflict2.txt", "base two\n", "base: conflict2");
    commit_file(&fx.repo, "conflict3.txt", "base three\n", "base: conflict3");
    commit_file(&fx.repo, "keep.txt", "same\n", "base: keep");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    commit_file(
        &fx.repo,
        "conflict1.txt",
        "feature one\n",
        "feature: conflict1",
    );
    commit_file(
        &fx.repo,
        "conflict2.txt",
        "feature two\n",
        "feature: conflict2",
    );
    commit_file(
        &fx.repo,
        "conflict3.txt",
        "feature three\n",
        "feature: conflict3",
    );
    commit_file(
        &fx.repo,
        "feature_new.txt",
        "brand new\n",
        "feature: new file",
    );
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back to main");
    commit_file(&fx.repo, "conflict1.txt", "main one\n", "main: conflict1");
    commit_file(&fx.repo, "conflict2.txt", "main two\n", "main: conflict2");
    commit_file(&fx.repo, "conflict3.txt", "main three\n", "main: conflict3");
    fx
}

/// Merge `feature` into `main` in `conflicted_fixture`, expecting a conflict.
fn merge_feature_conflicted(repo: &Repository) -> super::types::MergeResult {
    let result = ENGINE
        .merge_branch(repo, "feature", &Default::default())
        .expect("merge branch");
    assert!(
        matches!(result.outcome, MergeOutcome::Conflicted),
        "want Conflicted, got {:?}",
        result.outcome
    );
    result
}

// ---------------------------------------------------------------------------
// merge_branch
// ---------------------------------------------------------------------------

#[test]
fn merge_fast_forward_moves_branch_and_workdir() {
    let fx = init_fixture("merge-ff");
    let base = commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "file.txt", "feature\n", "feature work");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");

    let result = ENGINE
        .merge_branch(&fx.repo, "feature", &Default::default())
        .expect("merge");

    assert!(matches!(result.outcome, MergeOutcome::FastForward));
    assert_eq!(result.new_head.as_deref(), Some(feature_tip.as_str()));
    assert_eq!(branch_sha(&fx.repo, "main"), feature_tip);
    assert_ne!(branch_sha(&fx.repo, "main"), base);
    assert_eq!(head_sha(&fx.repo), feature_tip);
    assert_eq!(workdir_text(&fx.repo, "file.txt"), "feature\n");
}

/// A cancelled merge refuses before touching refs/workdir (same guard
/// convention as the push/pull cancellation tests); clearing the token lets
/// the identical call through.
#[test]
fn cancelled_merge_refuses_before_touching_refs() {
    let fx = init_fixture("merge-cancel");
    commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "feature.txt", "feature\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    let main_tip = head_sha(&fx.repo);

    let cancel = AtomicBool::new(true);
    match ENGINE.merge_branch_ext(&fx.repo, "feature", &Default::default(), Some(&cancel)) {
        Err(EngineError::Cancelled) => {}
        other => panic!("expected EngineError::Cancelled, got {other:?}"),
    }
    // Nothing moved: refs, HEAD, workdir, and no merge state.
    assert_eq!(head_sha(&fx.repo), main_tip);
    assert_eq!(branch_sha(&fx.repo, "feature"), feature_tip);
    assert!(!fx.repo.workdir().unwrap().join("feature.txt").exists());
    assert_ne!(fx.repo.state(), RepositoryState::Merge);

    let result = ENGINE
        .merge_branch_ext(&fx.repo, "feature", &Default::default(), None)
        .expect("merge goes through once the token is clear");
    assert!(matches!(result.outcome, MergeOutcome::FastForward));
}

#[test]
fn merge_diverged_creates_two_parent_commit() {
    let fx = init_fixture("merge-diverged");
    let base = commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "feature.txt", "from feature\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    let main_tip = commit_file(&fx.repo, "main.txt", "from main\n", "main adds");

    let result = ENGINE
        .merge_branch(&fx.repo, "feature", &Default::default())
        .expect("merge");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let new_head = result.new_head.expect("merge commit sha");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.id().to_string(), new_head);
    assert_eq!(head.parent_count(), 2, "merge commit has two parents");
    assert_eq!(head.parent(0).expect("p0").id().to_string(), main_tip);
    assert_eq!(head.parent(1).expect("p1").id().to_string(), feature_tip);
    assert_eq!(head.parent(0).expect("p0").parent_count(), 1);
    assert_eq!(
        head.parent(0)
            .expect("p0")
            .parent(0)
            .expect("base")
            .id()
            .to_string(),
        base
    );
    assert_eq!(head.message().ok(), Some("Merge branch 'feature'"));
    // Both sides landed in the workdir, MERGE_HEAD consumed.
    assert_eq!(workdir_text(&fx.repo, "feature.txt"), "from feature\n");
    assert_eq!(workdir_text(&fx.repo, "main.txt"), "from main\n");
    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
}

#[test]
fn merge_no_ff_forces_merge_commit() {
    let fx = init_fixture("merge-no-ff");
    let main_before = commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "file.txt", "feature\n", "feature work");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                no_ff: true,
                ..Default::default()
            },
        )
        .expect("merge --no-ff");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 2, "no_ff forces a real merge commit");
    assert_eq!(head.parent(0).expect("p0").id().to_string(), main_before);
    assert_eq!(head.parent(1).expect("p1").id().to_string(), feature_tip);
    assert_eq!(workdir_text(&fx.repo, "file.txt"), "feature\n");
}

#[test]
fn merge_ff_only_succeeds_on_fast_forward() {
    let fx = init_fixture("merge-ff-only-ok");
    commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "file.txt", "feature\n", "feature work");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                ff_only: true,
                ..Default::default()
            },
        )
        .expect("merge --ff-only on a fast-forwardable branch");

    assert!(matches!(result.outcome, MergeOutcome::FastForward));
    assert_eq!(result.new_head.as_deref(), Some(feature_tip.as_str()));
    assert_eq!(head_sha(&fx.repo), feature_tip);
    assert_eq!(workdir_text(&fx.repo, "file.txt"), "feature\n");
}

/// `--ff-only` on diverged history fails from the pure analysis: no ref
/// moves, no workdir file lands, the index stays clean, no merge state.
#[test]
fn merge_ff_only_rejects_diverged_before_touching_anything() {
    let (fx, main_tip, feature_tip) = diverged_fixture("merge-ff-only-diverged");

    let err = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                ff_only: true,
                ..Default::default()
            },
        )
        .expect_err("ff-only merge of diverged branches must fail");

    assert!(
        matches!(err.inner(), EngineError::Invalid(msg) if msg.contains("not a fast-forward")),
        "want Invalid naming the fast-forward refusal, got {err:?}"
    );
    // Nothing moved or landed.
    assert_eq!(head_sha(&fx.repo), main_tip);
    assert_eq!(branch_sha(&fx.repo, "main"), main_tip);
    assert_eq!(branch_sha(&fx.repo, "feature"), feature_tip);
    assert!(
        !fx.repo.workdir().unwrap().join("feature.txt").exists(),
        "incoming file must not appear in the workdir"
    );
    assert_eq!(workdir_text(&fx.repo, "main.txt"), "from main\n");
    assert_eq!(workdir_text(&fx.repo, "base.txt"), "base\n");
    // Index untouched (clean status) and no merge state/files left behind.
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(
        status.entries.is_empty(),
        "index/workdir untouched: {status:?}"
    );
    assert!(!status.merging);
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert!(!fx.repo.path().join("MERGE_MSG").exists());
    assert!(!fx.repo.path().join("SQUASH_MSG").exists());
}

/// `git merge --ff-only` on an up-to-date branch succeeds as a no-op
/// ("Already up to date"), it does not error.
#[test]
fn merge_ff_only_up_to_date_is_noop() {
    let fx = init_fixture("merge-ff-only-up-to-date");
    let base = commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, false, &mut |_| {})
        .expect("branch feature at base");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                ff_only: true,
                ..Default::default()
            },
        )
        .expect("ff-only merge when already up to date");

    assert!(matches!(result.outcome, MergeOutcome::UpToDate));
    assert_eq!(result.new_head.as_deref(), Some(base.as_str()));
    assert_eq!(head_sha(&fx.repo), base, "HEAD did not move");
}

/// `--ff-only` wins over `--no-ff` when both are set: a fast-forward
/// creates no commit, so there is nothing to force.
#[test]
fn merge_ff_only_takes_precedence_over_no_ff() {
    let fx = init_fixture("merge-ff-only-beats-no-ff");
    commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "file.txt", "feature\n", "feature work");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                ff_only: true,
                no_ff: true,
                ..Default::default()
            },
        )
        .expect("ff-only + no-ff on a fast-forwardable branch");

    assert!(matches!(result.outcome, MergeOutcome::FastForward));
    assert_eq!(head_sha(&fx.repo), feature_tip);
}

/// The dialog's edited message becomes the merge commit message verbatim.
#[test]
fn merge_custom_message_is_used_for_merge_commit() {
    let (fx, main_tip, feature_tip) = diverged_fixture("merge-custom-message");
    let custom = "Merge feature into main\n\nEdited in the merge dialog.";

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                message: Some(custom.into()),
                ..Default::default()
            },
        )
        .expect("merge with custom message");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 2);
    assert_eq!(head.parent(0).expect("p0").id().to_string(), main_tip);
    assert_eq!(head.parent(1).expect("p1").id().to_string(), feature_tip);
    assert_eq!(head.message().ok(), Some(custom));
}

/// A blank edited message falls back to the generated default subject.
#[test]
fn merge_blank_message_falls_back_to_generated() {
    let (fx, _main_tip, _feature_tip) = diverged_fixture("merge-blank-message");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                message: Some("   \n  ".into()),
                ..Default::default()
            },
        )
        .expect("merge with blank message");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.message().ok(), Some("Merge branch 'feature'"));
}

/// On the deferred paths the edited message is recorded where the finishing
/// commit reads it: MERGE_MSG for `--no-commit`, SQUASH_MSG for `--squash`.
#[test]
fn merge_custom_message_seeds_deferred_commit_files() {
    let (fx, _main_tip, _feature_tip) = diverged_fixture("merge-message-no-commit");
    let custom = "Edited merge subject";

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                no_commit: true,
                message: Some(custom.into()),
                ..Default::default()
            },
        )
        .expect("no-commit merge with custom message");
    assert!(matches!(result.outcome, MergeOutcome::NoCommit));
    let merge_msg =
        std::fs::read_to_string(fx.repo.path().join("MERGE_MSG")).expect("MERGE_MSG written");
    assert_eq!(merge_msg, custom);

    let (fx, _main_tip, _feature_tip) = diverged_fixture("merge-message-squash");
    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                squash: true,
                message: Some(custom.into()),
                ..Default::default()
            },
        )
        .expect("squash merge with custom message");
    assert!(matches!(result.outcome, MergeOutcome::Squashed));
    let squash_msg =
        std::fs::read_to_string(fx.repo.path().join("SQUASH_MSG")).expect("SQUASH_MSG written");
    assert_eq!(squash_msg, custom);
}

#[test]
fn merge_up_to_date_is_noop() {
    let fx = init_fixture("merge-up-to-date");
    let base = commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, false, &mut |_| {})
        .expect("branch feature at base");

    let result = ENGINE
        .merge_branch(&fx.repo, "feature", &Default::default())
        .expect("merge");

    assert!(matches!(result.outcome, MergeOutcome::UpToDate));
    assert_eq!(result.new_head.as_deref(), Some(base.as_str()));
    assert_eq!(head_sha(&fx.repo), base, "HEAD did not move");
}

#[test]
fn merge_conflict_reports_files_and_keeps_clean_paths() {
    let fx = conflicted_fixture("merge-conflict");
    let main_tip = head_sha(&fx.repo);

    let result = merge_feature_conflicted(&fx.repo);

    // Conflicted entries: one per both-sides-edited file, all 3 stages there.
    let mut paths: Vec<&str> = result.conflicts.iter().map(|c| c.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(paths, ["conflict1.txt", "conflict2.txt", "conflict3.txt"]);
    for file in &result.conflicts {
        assert_eq!(file.source, "merge");
        assert!(
            file.has_base && file.has_ours && file.has_theirs,
            "{file:?}"
        );
    }
    assert_eq!(result.new_head, None);

    // Merge state is live: MERGE_HEAD, libgit2 state, status flag, markers.
    assert!(fx.repo.path().join("MERGE_HEAD").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Merge);
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(status.merging);
    let marked = workdir_text(&fx.repo, "conflict1.txt");
    assert!(
        marked.contains("<<<<<<<"),
        "workdir has markers: {marked:?}"
    );

    // The clean side of the merge is untouched (workdir + HEAD content).
    assert_eq!(workdir_text(&fx.repo, "feature_new.txt"), "brand new\n");
    assert_eq!(workdir_text(&fx.repo, "keep.txt"), "same\n");
    assert_eq!(
        staged_content(&fx.repo, "keep.txt", 0).as_deref(),
        Some(b"same\n".as_slice())
    );
    assert_eq!(head_sha(&fx.repo), main_tip, "no commit while conflicted");
}

#[test]
fn merge_abort_restores_head_state() {
    let fx = conflicted_fixture("merge-abort");
    let main_tip = head_sha(&fx.repo);
    merge_feature_conflicted(&fx.repo);

    ENGINE.merge_abort(&fx.repo).expect("merge abort");

    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
    assert_eq!(head_sha(&fx.repo), main_tip);
    // Conflicted file restored to HEAD content, merge-added file removed.
    assert_eq!(workdir_text(&fx.repo, "conflict1.txt"), "main one\n");
    assert!(!fx.repo.workdir().unwrap().join("feature_new.txt").exists());
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(status.entries.is_empty(), "workdir clean after abort");
    assert!(!status.merging);
}

#[test]
fn merge_abort_without_merge_errors() {
    let fx = init_fixture("merge-abort-noop");
    commit_file(&fx.repo, "file.txt", "base\n", "base");

    let err = ENGINE.merge_abort(&fx.repo).expect_err("no merge running");
    assert_invalid(err);
}

// ---------------------------------------------------------------------------
// merge options (squash / no-commit / favor)
// ---------------------------------------------------------------------------

/// Diverged fixture: base, then `feature` adds feature.txt while `main` adds
/// main.txt. Returns (fixture, main_tip, feature_tip).
fn diverged_fixture(name: &str) -> (Fixture, String, String) {
    let fx = init_fixture(name);
    commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "feature.txt", "from feature\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    let main_tip = commit_file(&fx.repo, "main.txt", "from main\n", "main adds");
    (fx, main_tip, feature_tip)
}

#[test]
fn merge_squash_stages_result_without_commit_or_state() {
    let (fx, main_tip, _feature_tip) = diverged_fixture("merge-squash");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                squash: true,
                ..Default::default()
            },
        )
        .expect("squash merge");

    assert!(matches!(result.outcome, MergeOutcome::Squashed));
    // HEAD did not move; no merge state; SQUASH_MSG seeds the commit.
    assert_eq!(head_sha(&fx.repo), main_tip);
    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert!(fx.repo.path().join("SQUASH_MSG").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(!status.merging);
    // Both sides' content is in the workdir; the merge result is staged.
    assert_eq!(workdir_text(&fx.repo, "feature.txt"), "from feature\n");
    assert_eq!(workdir_text(&fx.repo, "main.txt"), "from main\n");
    assert_eq!(
        staged_content(&fx.repo, "feature.txt", 0).as_deref(),
        Some(b"from feature\n".as_slice())
    );

    // The user's next commit is a NORMAL 1-parent commit (squash semantics).
    ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "squash feature into main".into(),
                amend: false,
                no_verify: true,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("squash finishing commit");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 1, "squash commit has one parent");
    assert_eq!(head.parent(0).expect("p0").id().to_string(), main_tip);
}

#[test]
fn merge_squash_on_ffable_branch_stages_instead_of_moving() {
    let fx = init_fixture("merge-squash-ff");
    commit_file(&fx.repo, "file.txt", "base\n", "base");
    let main_tip = head_sha(&fx.repo);
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    commit_file(&fx.repo, "new.txt", "feature\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                squash: true,
                ..Default::default()
            },
        )
        .expect("squash ff");

    assert!(matches!(result.outcome, MergeOutcome::Squashed));
    assert_eq!(head_sha(&fx.repo), main_tip, "ref not fast-forwarded");
    assert_eq!(workdir_text(&fx.repo, "new.txt"), "feature\n");
    assert_eq!(
        staged_content(&fx.repo, "new.txt", 0).as_deref(),
        Some(b"feature\n".as_slice())
    );
}

#[test]
fn merge_squash_conflict_drops_merge_state_keeps_markers() {
    let fx = conflicted_fixture("merge-squash-conflict");
    let main_tip = head_sha(&fx.repo);

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                squash: true,
                ..Default::default()
            },
        )
        .expect("squash merge conflicts");

    assert!(matches!(result.outcome, MergeOutcome::Conflicted));
    // No MERGE_HEAD: the finishing commit must be a 1-parent commit.
    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert_eq!(head_sha(&fx.repo), main_tip);
    assert!(
        workdir_text(&fx.repo, "conflict1.txt").contains("<<<<<<<"),
        "markers stay for the editor"
    );

    // Resolve + commit: normal commit, not a merge commit.
    for path in ["conflict1.txt", "conflict2.txt", "conflict3.txt"] {
        ENGINE
            .conflict_resolve(&fx.repo, path, ConflictResolution::Ours, None)
            .unwrap_or_else(|e| panic!("resolve {path}: {e}"));
    }
    ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "squash: took ours".into(),
                amend: false,
                no_verify: true,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("finishing commit");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 1);
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(!status.merging && !status.sequencer && status.entries.is_empty());
}

#[test]
fn merge_no_commit_stages_and_awaits_merge_commit() {
    let (fx, main_tip, feature_tip) = diverged_fixture("merge-no-commit");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                no_commit: true,
                ..Default::default()
            },
        )
        .expect("no-commit merge");

    assert!(matches!(result.outcome, MergeOutcome::NoCommit));
    assert_eq!(head_sha(&fx.repo), main_tip, "no commit yet");
    // Merge state live for the finishing (2-parent) commit.
    assert!(fx.repo.path().join("MERGE_HEAD").exists());
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(status.merging);

    ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "Merge branch 'feature'".into(),
                amend: false,
                no_verify: true,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("finishing commit");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 2);
    assert_eq!(head.parent(0).expect("p0").id().to_string(), main_tip);
    assert_eq!(head.parent(1).expect("p1").id().to_string(), feature_tip);
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
}

#[test]
fn merge_favor_ours_auto_resolves_conflicts() {
    let fx = conflicted_fixture("merge-favor-ours");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                favor: MergeFavor::Ours,
                ..Default::default()
            },
        )
        .expect("favor-ours merge");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    // Conflicting hunks resolved to ours; clean feature additions land.
    assert_eq!(workdir_text(&fx.repo, "conflict1.txt"), "main one\n");
    assert_eq!(workdir_text(&fx.repo, "conflict2.txt"), "main two\n");
    assert_eq!(workdir_text(&fx.repo, "conflict3.txt"), "main three\n");
    assert_eq!(workdir_text(&fx.repo, "feature_new.txt"), "brand new\n");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 2);
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
}

#[test]
fn merge_favor_theirs_auto_resolves_conflicts() {
    let fx = conflicted_fixture("merge-favor-theirs");

    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                favor: MergeFavor::Theirs,
                ..Default::default()
            },
        )
        .expect("favor-theirs merge");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    assert_eq!(workdir_text(&fx.repo, "conflict1.txt"), "feature one\n");
    assert_eq!(workdir_text(&fx.repo, "keep.txt"), "same\n");
}

// ---------------------------------------------------------------------------
// conflict_resolve
// ---------------------------------------------------------------------------

#[test]
fn conflict_resolve_ours_theirs_and_custom() {
    let fx = conflicted_fixture("resolve-three");
    merge_feature_conflicted(&fx.repo);

    ENGINE
        .conflict_resolve(&fx.repo, "conflict1.txt", ConflictResolution::Ours, None)
        .expect("resolve ours");
    ENGINE
        .conflict_resolve(&fx.repo, "conflict2.txt", ConflictResolution::Theirs, None)
        .expect("resolve theirs");
    // Custom content (editor bytes) resolves + stages in one step.
    ENGINE
        .conflict_resolve(
            &fx.repo,
            "conflict3.txt",
            ConflictResolution::Both,
            Some(b"merged by hand\n".as_slice()),
        )
        .expect("resolve with custom content");

    // Workdir files carry the chosen bytes.
    assert_eq!(workdir_text(&fx.repo, "conflict1.txt"), "main one\n");
    assert_eq!(workdir_text(&fx.repo, "conflict2.txt"), "feature two\n");
    assert_eq!(workdir_text(&fx.repo, "conflict3.txt"), "merged by hand\n");
    // Resolutions are staged (index no longer conflicted, entry at stage 0).
    assert_eq!(
        staged_content(&fx.repo, "conflict1.txt", 0).as_deref(),
        Some(b"main one\n".as_slice())
    );
    assert_eq!(
        staged_content(&fx.repo, "conflict2.txt", 0).as_deref(),
        Some(b"feature two\n".as_slice())
    );
    assert_eq!(
        staged_content(&fx.repo, "conflict3.txt", 0).as_deref(),
        Some(b"merged by hand\n".as_slice())
    );
    assert!(
        ENGINE.conflicts(&fx.repo).expect("conflicts").is_empty(),
        "all conflicts resolved"
    );
    // Resolving does not finish the merge: still awaiting the merge commit.
    assert_eq!(fx.repo.state(), RepositoryState::Merge);
}

#[test]
fn conflict_resolve_both_keeps_conflicted_with_markers() {
    let fx = conflicted_fixture("resolve-both");
    merge_feature_conflicted(&fx.repo);

    ENGINE
        .conflict_resolve(&fx.repo, "conflict1.txt", ConflictResolution::Both, None)
        .expect("resolve both");

    // Standard 2-way markers with the path as label; ours (HEAD) on top.
    assert_eq!(
        workdir_text(&fx.repo, "conflict1.txt"),
        "<<<<<<< conflict1.txt\nmain one\n=======\nfeature one\n>>>>>>> conflict1.txt\n"
    );
    // Index stays conflicted so the FE editor can finish with Custom.
    let still = ENGINE.conflicts(&fx.repo).expect("conflicts");
    assert_eq!(still.len(), 3);
    assert!(still.iter().any(|c| c.path == "conflict1.txt"));
    assert!(
        staged_content(&fx.repo, "conflict1.txt", 0).is_none(),
        "no stage-0 entry while conflicted"
    );
}

#[test]
fn conflict_resolve_after_both_preview_resolves_with_content() {
    let fx = conflicted_fixture("resolve-then-custom");
    merge_feature_conflicted(&fx.repo);

    ENGINE
        .conflict_resolve(&fx.repo, "conflict1.txt", ConflictResolution::Both, None)
        .expect("marker preview");
    assert_eq!(
        ENGINE.conflicts(&fx.repo).expect("conflicts").len(),
        3,
        "preview keeps the index conflicted"
    );
    ENGINE
        .conflict_resolve(
            &fx.repo,
            "conflict1.txt",
            ConflictResolution::Both,
            Some(b"hand merged\n".as_slice()),
        )
        .expect("resolve with content");

    assert_eq!(workdir_text(&fx.repo, "conflict1.txt"), "hand merged\n");
    assert_eq!(
        staged_content(&fx.repo, "conflict1.txt", 0).as_deref(),
        Some(b"hand merged\n".as_slice())
    );
    assert_eq!(ENGINE.conflicts(&fx.repo).expect("conflicts").len(), 2);
}

// ---------------------------------------------------------------------------
// cherry_pick
// ---------------------------------------------------------------------------

#[test]
fn cherry_pick_preserves_message_and_author() {
    let fx = init_fixture("cherry-pick");
    commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x1 = commit_file_as(
        &fx.repo,
        "widget.txt",
        "widget v1\n",
        "feat: add widget\n\nbody line\n",
        "Cherry Author",
        "cherry@example.test",
    );
    let x2 = commit_file(&fx.repo, "widget.txt", "widget v2\n", "feat: widget v2");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    let main_tip = commit_file(&fx.repo, "mainline.txt", "main\n", "mainline work");

    let result = ENGINE
        .cherry_pick(&fx.repo, &[x1.clone(), x2])
        .expect("cherry-pick two commits");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    // Second pick is HEAD: message + single parent; first pick is its parent.
    assert_eq!(head.message().ok(), Some("feat: widget v2"));
    assert_eq!(head.parent_count(), 1);
    let first_pick = head.parent(0).expect("first pick");
    assert_eq!(
        first_pick.message().ok(),
        Some("feat: add widget\n\nbody line\n")
    );
    assert_eq!(first_pick.author().name().ok(), Some("Cherry Author"));
    assert_eq!(
        first_pick.author().email().ok(),
        Some("cherry@example.test")
    );
    assert_eq!(
        first_pick.committer().name().ok(),
        Some("Merge Test"),
        "committer is the local identity"
    );
    assert_eq!(
        first_pick.parent(0).expect("pick parent").id().to_string(),
        main_tip
    );
    assert_ne!(first_pick.id().to_string(), x1, "picks are new commits");
    assert_eq!(workdir_text(&fx.repo, "widget.txt"), "widget v2\n");
    assert_eq!(workdir_text(&fx.repo, "mainline.txt"), "main\n");
}

#[test]
fn cherry_pick_conflict_writes_sequencer_state() {
    let fx = init_fixture("cherry-pick-conflict");
    commit_file(&fx.repo, "shared.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x = commit_file(&fx.repo, "shared.txt", "feature\n", "feature edit");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "shared.txt", "main\n", "main edit");

    let result = ENGINE
        .cherry_pick(&fx.repo, std::slice::from_ref(&x))
        .expect("cherry-pick");

    assert!(matches!(result.outcome, MergeOutcome::Conflicted));
    assert_eq!(result.new_head, None);
    let conflicts = ENGINE.conflicts(&fx.repo).expect("conflicts");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "shared.txt");
    assert_eq!(conflicts[0].source, "cherry-pick");
    assert!(conflicts[0].has_base && conflicts[0].has_ours && conflicts[0].has_theirs);
    // The interrupted pick is recorded as sequencer state.
    let pick_head = std::fs::read_to_string(fx.repo.path().join("CHERRY_PICK_HEAD"))
        .expect("CHERRY_PICK_HEAD written");
    assert!(
        pick_head.trim_start().starts_with(&x),
        "CHERRY_PICK_HEAD names the failed commit: {pick_head:?}"
    );
    assert_eq!(fx.repo.state(), RepositoryState::CherryPick);
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(status.sequencer);
    // Workdir shows the 3-way markers.
    let marked = workdir_text(&fx.repo, "shared.txt");
    assert!(marked.contains("<<<<<<<"), "markers in workdir: {marked:?}");
}

#[test]
fn cherry_pick_sequence_stops_at_first_conflict() {
    let fx = init_fixture("cherry-pick-sequence");
    commit_file(&fx.repo, "a.txt", "a base\n", "base a");
    commit_file(&fx.repo, "b.txt", "b base\n", "base b");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x1 = commit_file(&fx.repo, "a.txt", "a feature\n", "feature: a");
    let x2 = commit_file(&fx.repo, "b.txt", "b feature\n", "feature: b");
    let x3 = commit_file(&fx.repo, "a.txt", "a feature 3\n", "feature: a again");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "b.txt", "b main\n", "main: b");

    // x1 applies cleanly, x2 conflicts with the main-side b.txt edit, x3
    // must never be applied.
    let result = ENGINE
        .cherry_pick(&fx.repo, &[x1, x2, x3])
        .expect("cherry-pick sequence");

    assert!(matches!(result.outcome, MergeOutcome::Conflicted));
    // Exactly one new commit: the pick of x1 (reported via new_head).
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(
        result.new_head.as_deref(),
        Some(head.id().to_string().as_str())
    );
    assert_eq!(head.message().ok(), Some("feature: a"));
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "a feature\n");
    // The conflicted pick left standard markers over the main-side content.
    let marked = workdir_text(&fx.repo, "b.txt");
    assert!(
        marked.starts_with("<<<<<<< HEAD\nb main\n"),
        "markers: {marked:?}"
    );
    let conflicts = ENGINE.conflicts(&fx.repo).expect("conflicts");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "b.txt");
}

// ---------------------------------------------------------------------------
// revert
// ---------------------------------------------------------------------------

#[test]
fn revert_restores_content_and_writes_message() {
    let fx = init_fixture("revert");
    commit_file(&fx.repo, "file.txt", "one\n", "first");
    let second = commit_file(&fx.repo, "file.txt", "two\n", "second");
    let before = head_sha(&fx.repo);

    let result = ENGINE
        .revert(&fx.repo, std::slice::from_ref(&second))
        .expect("revert");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(
        head.message().ok(),
        Some(format!("Revert \"second\"\n\nThis reverts commit {second}.\n").as_str())
    );
    assert_eq!(head.parent(0).expect("parent").id().to_string(), before);
    assert_eq!(workdir_text(&fx.repo, "file.txt"), "one\n");
}

#[test]
fn revert_conflict_writes_sequencer_state() {
    let fx = init_fixture("revert-conflict");
    commit_file(&fx.repo, "file.txt", "one\n", "first");
    let second = commit_file(&fx.repo, "file.txt", "two\n", "second");
    // Diverge HEAD past the reverted commit so the reverse patch cannot apply.
    commit_file(&fx.repo, "file.txt", "three\n", "third");

    let result = ENGINE
        .revert(&fx.repo, std::slice::from_ref(&second))
        .expect("revert attempt");

    assert!(matches!(result.outcome, MergeOutcome::Conflicted));
    let conflicts = ENGINE.conflicts(&fx.repo).expect("conflicts");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "file.txt");
    assert_eq!(conflicts[0].source, "revert");
    let revert_head =
        std::fs::read_to_string(fx.repo.path().join("REVERT_HEAD")).expect("REVERT_HEAD written");
    assert!(
        revert_head.trim().starts_with(&second),
        "REVERT_HEAD names the reverted commit: {revert_head:?}"
    );
    assert_eq!(fx.repo.state(), RepositoryState::Revert);
    let marked = workdir_text(&fx.repo, "file.txt");
    assert!(marked.contains("<<<<<<<"), "markers in workdir: {marked:?}");
}

// ---------------------------------------------------------------------------
// sequencer_abort
// ---------------------------------------------------------------------------

/// Conflict setup shared by the abort tests: main edits `shared.txt` after
/// branching, picking the feature commit conflicts.
fn pick_conflict_fixture(name: &str) -> (Fixture, String) {
    let fx = init_fixture(name);
    commit_file(&fx.repo, "shared.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x = commit_file(&fx.repo, "shared.txt", "feature\n", "feature edit");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "shared.txt", "main\n", "main edit");
    (fx, x)
}

fn assert_sequencer_cleared(fx: &Fixture) {
    assert!(!fx.repo.path().join("CHERRY_PICK_HEAD").exists());
    assert!(!fx.repo.path().join("REVERT_HEAD").exists());
    assert!(!fx.repo.path().join("MERGE_MSG").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
    assert!(
        ENGINE.conflicts(&fx.repo).expect("conflicts").is_empty(),
        "index must be conflict-free after abort"
    );
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(!status.sequencer, "sequencer flag must drop");
}

#[test]
fn cherry_pick_abort_restores_pre_pick_state() {
    let (fx, x) = pick_conflict_fixture("pick-abort");

    let result = ENGINE
        .cherry_pick(&fx.repo, std::slice::from_ref(&x))
        .expect("cherry-pick");
    assert!(matches!(result.outcome, MergeOutcome::Conflicted));
    assert!(
        workdir_text(&fx.repo, "shared.txt").contains("<<<<<<<"),
        "conflict markers expected before abort"
    );

    ENGINE.sequencer_abort(&fx.repo).expect("abort");

    assert_sequencer_cleared(&fx);
    // Workdir and index are back at HEAD ("main\n"); the pick left no commit.
    assert_eq!(workdir_text(&fx.repo, "shared.txt"), "main\n");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.message().ok(), Some("main edit"));
    let index = fx.repo.index().expect("index");
    assert!(!index.has_conflicts());
    let entry = index.get_path(Path::new("shared.txt"), 0).expect("staged");
    let blob = fx.repo.find_blob(entry.id).expect("blob");
    assert_eq!(String::from_utf8_lossy(blob.content()), "main\n");

    // Nothing left in progress: a second abort reports that.
    let err = ENGINE.sequencer_abort(&fx.repo).expect_err("second abort");
    assert!(
        matches!(err, EngineError::Invalid(ref m) if m.contains("no cherry-pick")),
        "unexpected error: {err:?}"
    );
}

#[test]
fn cherry_pick_abort_keeps_landed_picks_of_the_leg() {
    let fx = init_fixture("pick-abort-sequence");
    commit_file(&fx.repo, "a.txt", "a base\n", "base a");
    commit_file(&fx.repo, "b.txt", "b base\n", "base b");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x1 = commit_file(&fx.repo, "a.txt", "a feature\n", "feature: a");
    let x2 = commit_file(&fx.repo, "b.txt", "b feature\n", "feature: b");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "b.txt", "b main\n", "main: b");

    // x1 lands, x2 conflicts.
    let result = ENGINE
        .cherry_pick(&fx.repo, &[x1, x2])
        .expect("cherry-pick sequence");
    assert!(matches!(result.outcome, MergeOutcome::Conflicted));

    ENGINE.sequencer_abort(&fx.repo).expect("abort");

    assert_sequencer_cleared(&fx);
    // The leg's landed pick stays; the conflicted step is fully undone.
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.message().ok(), Some("feature: a"));
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "a feature\n");
    assert_eq!(workdir_text(&fx.repo, "b.txt"), "b main\n");
}

#[test]
fn revert_abort_restores_pre_revert_state() {
    let fx = init_fixture("revert-abort");
    commit_file(&fx.repo, "file.txt", "one\n", "first");
    let second = commit_file(&fx.repo, "file.txt", "two\n", "second");
    commit_file(&fx.repo, "file.txt", "three\n", "third");

    let result = ENGINE
        .revert(&fx.repo, std::slice::from_ref(&second))
        .expect("revert attempt");
    assert!(matches!(result.outcome, MergeOutcome::Conflicted));

    ENGINE.sequencer_abort(&fx.repo).expect("abort");

    assert_sequencer_cleared(&fx);
    assert_eq!(workdir_text(&fx.repo, "file.txt"), "three\n");
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.message().ok(), Some("third"));
}

#[test]
fn commit_after_resolved_pick_clears_sequencer_state() {
    let (fx, x) = pick_conflict_fixture("pick-resolve-commit");

    let result = ENGINE
        .cherry_pick(&fx.repo, std::slice::from_ref(&x))
        .expect("cherry-pick");
    assert!(matches!(result.outcome, MergeOutcome::Conflicted));

    // Resolve with edited content (the FE editor path), which stages the
    // path, then commit like the resolve flow does.
    ENGINE
        .conflict_resolve(
            &fx.repo,
            "shared.txt",
            ConflictResolution::Ours,
            Some(b"merged\n" as &[u8]),
        )
        .expect("resolve");
    ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "main edit (resolved pick)".into(),
                amend: false,
                no_verify: true,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("commit");

    assert_sequencer_cleared(&fx);
}

#[test]
fn commit_after_resolved_merge_takes_merge_head_parent_and_clears_state() {
    let fx = conflicted_fixture("merge-resolve-commit");
    let main_tip = head_sha(&fx.repo);
    let feature_tip = branch_sha(&fx.repo, "feature");
    let result = merge_feature_conflicted(&fx.repo);

    // Resolve every conflict (ours/theirs/custom mix), then commit through
    // the normal path — the merge-finishing commit.
    let resolutions = [
        ("conflict1.txt", ConflictResolution::Ours, None),
        ("conflict2.txt", ConflictResolution::Theirs, None),
        (
            "conflict3.txt",
            ConflictResolution::Both,
            Some(b"merged by hand\n".as_slice()),
        ),
    ];
    for (path, res, custom) in resolutions {
        ENGINE
            .conflict_resolve(&fx.repo, path, res, custom)
            .unwrap_or_else(|e| panic!("resolve {path}: {e}"));
    }
    let conflicts = result.conflicts;
    assert_eq!(conflicts.len(), 3);
    ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "Merge branch 'feature' (resolved in mygitui)".into(),
                amend: false,
                no_verify: true,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("merge-finishing commit");

    // Two parents: ours first, MERGE_HEAD second.
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 2, "finishing commit is a merge commit");
    assert_eq!(head.parent(0).expect("p0").id().to_string(), main_tip);
    assert_eq!(head.parent(1).expect("p1").id().to_string(), feature_tip);
    assert_eq!(
        head.message().ok(),
        Some("Merge branch 'feature' (resolved in mygitui)")
    );
    // Merge state fully consumed.
    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert!(!fx.repo.path().join("MERGE_MSG").exists());
    assert!(!fx.repo.path().join("MERGE_MODE").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(!status.merging, "RepoStatus::merging must drop");
    assert!(status.entries.is_empty(), "clean tree after finishing");
    // Resolved bytes landed.
    assert_eq!(workdir_text(&fx.repo, "conflict1.txt"), "main one\n");
    assert_eq!(workdir_text(&fx.repo, "conflict2.txt"), "feature two\n");
    assert_eq!(workdir_text(&fx.repo, "conflict3.txt"), "merged by hand\n");
}

#[test]
fn merge_finishing_commit_allowed_when_resolved_tree_matches_head() {
    // Theirs is a strict subset of ours: resolving everything to ours leaves
    // a tree identical to HEAD's — the merge commit is still meaningful.
    let fx = init_fixture("merge-empty-tree");
    commit_file(&fx.repo, "file.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    commit_file(&fx.repo, "sub.txt", "sub\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "sub.txt", "main\n", "main adds same file");
    let result = ENGINE
        .merge_branch(
            &fx.repo,
            "feature",
            &MergeOptions {
                no_ff: true,
                ..Default::default()
            },
        )
        .expect("no-ff merge");
    assert!(matches!(result.outcome, MergeOutcome::Conflicted));

    ENGINE
        .conflict_resolve(&fx.repo, "sub.txt", ConflictResolution::Ours, None)
        .expect("resolve ours");
    // Tree now equals HEAD's tree; allow_empty is false — must still commit.
    ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "merge: took ours".into(),
                amend: false,
                no_verify: true,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("commit despite matching tree");

    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(head.parent_count(), 2);
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(!status.merging);
}

#[test]
fn amend_during_merge_is_rejected() {
    let fx = conflicted_fixture("merge-amend-reject");
    merge_feature_conflicted(&fx.repo);

    let err = ENGINE
        .commit_impl(
            &fx.repo,
            &CommitOptions {
                message: "attempt amend".into(),
                amend: true,
                no_verify: true,
                allow_empty: true,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect_err("amend during merge");
    assert_invalid(err);
}

// ---------------------------------------------------------------------------
// reset
// ---------------------------------------------------------------------------

/// base -> second (a.txt) -> third (adds b.txt); returns the base sha.
fn reset_fixture(name: &str) -> (Fixture, String) {
    let fx = init_fixture(name);
    let base = commit_file(&fx.repo, "a.txt", "base\n", "base");
    commit_file(&fx.repo, "a.txt", "two\n", "second");
    commit_file(&fx.repo, "b.txt", "three\n", "third");
    (fx, base)
}

#[test]
fn reset_soft_moves_ref_only() {
    let (fx, base) = reset_fixture("reset-soft");

    ENGINE
        .reset(&fx.repo, ResetKind::Soft, &base, &mut |_| {})
        .expect("soft reset");

    assert_eq!(head_sha(&fx.repo), base);
    // Index keeps everything staged (as vs the new HEAD), workdir untouched.
    assert_eq!(
        staged_content(&fx.repo, "a.txt", 0).as_deref(),
        Some(b"two\n".as_slice())
    );
    assert_eq!(
        staged_content(&fx.repo, "b.txt", 0).as_deref(),
        Some(b"three\n".as_slice())
    );
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "two\n");
    assert_eq!(workdir_text(&fx.repo, "b.txt"), "three\n");
}

#[test]
fn reset_mixed_resets_index_keeps_workdir() {
    let (fx, base) = reset_fixture("reset-mixed");

    ENGINE
        .reset(&fx.repo, ResetKind::Mixed, &base, &mut |_| {})
        .expect("mixed reset");

    assert_eq!(head_sha(&fx.repo), base);
    // Index back to the base tree; workdir files still hold later content.
    assert_eq!(
        staged_content(&fx.repo, "a.txt", 0).as_deref(),
        Some(b"base\n".as_slice())
    );
    assert!(
        staged_content(&fx.repo, "b.txt", 0).is_none(),
        "b.txt left the index"
    );
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "two\n");
    assert_eq!(workdir_text(&fx.repo, "b.txt"), "three\n");
}

#[test]
fn reset_hard_checks_out_target_tree() {
    let (fx, base) = reset_fixture("reset-hard");

    ENGINE
        .reset(&fx.repo, ResetKind::Hard, &base, &mut |_| {})
        .expect("hard reset");

    assert_eq!(head_sha(&fx.repo), base);
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "base\n");
    assert!(
        !fx.repo.workdir().unwrap().join("b.txt").exists(),
        "b.txt removed from workdir and index"
    );
    assert_eq!(
        staged_content(&fx.repo, "a.txt", 0).as_deref(),
        Some(b"base\n".as_slice())
    );
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(status.entries.is_empty(), "fully clean after hard reset");
}

#[test]
fn reset_hard_on_unborn_head_seeds_branch() {
    let dir = TempDir::new("reset-unborn");
    let repo = init_repo(dir.path());
    // A commit on an orphan branch; `main` (HEAD) stays unborn.
    write_file(&repo, "seed.txt", "seed\n");
    let mut index = repo.index().expect("index");
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .expect("add all");
    index.write().expect("write index");
    let tree_oid = index.write_tree().expect("tree");
    let tree = repo.find_tree(tree_oid).expect("tree");
    let sig = repo.signature().expect("signature");
    let seed = repo
        .commit(
            Some("refs/heads/other"),
            &sig,
            &sig,
            "seed commit",
            &tree,
            &[],
        )
        .expect("orphan commit");

    ENGINE
        .reset(&repo, ResetKind::Hard, &seed.to_string(), &mut |_| {})
        .expect("hard reset onto unborn HEAD");

    assert_eq!(head_sha(&repo), seed.to_string());
    assert_eq!(branch_sha(&repo, "main"), seed.to_string());
    assert_eq!(workdir_text(&repo, "seed.txt"), "seed\n");
}

// ---------------------------------------------------------------------------
// reset --keep / --merge (CLI-backed; skipped without a git binary)
// ---------------------------------------------------------------------------

/// keep/merge delegate to the git CLI; skip cleanly when it is missing.
fn git_cli_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// base(a.txt, u.txt) -> second(a.txt); returns the base sha.
fn reset_km_fixture(name: &str) -> (Fixture, String) {
    let fx = init_fixture(name);
    commit_file(&fx.repo, "a.txt", "base\n", "base");
    commit_file(&fx.repo, "u.txt", "u\n", "base: unrelated");
    commit_file(&fx.repo, "a.txt", "two\n", "second");
    let base = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit")
        .parent(0)
        .expect("parent")
        .id()
        .to_string();
    (fx, base)
}

#[test]
fn reset_keep_updates_changed_files_preserves_unrelated() {
    if !git_cli_available() {
        return;
    }
    let (fx, base) = reset_km_fixture("reset-keep-keep");
    // Dirty an unrelated tracked file.
    write_file(&fx.repo, "u.txt", "u-local\n");

    ENGINE
        .reset(&fx.repo, ResetKind::Keep, &base, &mut |_| {})
        .expect("keep reset");

    assert_eq!(head_sha(&fx.repo), base);
    // a.txt changed between HEAD and base → updated in the workdir; the
    // unrelated dirty file keeps its local content.
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "base\n");
    assert_eq!(workdir_text(&fx.repo, "u.txt"), "u-local\n");
    let status = ENGINE.status(&fx.repo, None).expect("status");
    assert!(
        status.entries.iter().any(|e| e.path == "u.txt"),
        "u.txt still shows as modified"
    );
}

#[test]
fn reset_keep_refuses_conflicting_dirty_file() {
    if !git_cli_available() {
        return;
    }
    let (fx, base) = reset_km_fixture("reset-keep-refuse");
    // Dirty the file the reset would need to rewrite.
    write_file(&fx.repo, "a.txt", "local\n");

    let err = ENGINE
        .reset(&fx.repo, ResetKind::Keep, &base, &mut |_| {})
        .expect_err("keep reset must refuse");
    assert_invalid(err);

    // Nothing moved: HEAD and the dirty content are untouched.
    assert_ne!(head_sha(&fx.repo), base);
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "local\n");
}

#[test]
fn reset_merge_updates_changed_files_keeps_unrelated() {
    if !git_cli_available() {
        return;
    }
    let (fx, base) = reset_km_fixture("reset-merge-keep");
    write_file(&fx.repo, "u.txt", "u-local\n");

    ENGINE
        .reset(&fx.repo, ResetKind::Merge, &base, &mut |_| {})
        .expect("merge reset");

    assert_eq!(head_sha(&fx.repo), base);
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "base\n");
    assert_eq!(workdir_text(&fx.repo, "u.txt"), "u-local\n");
    // Index := base tree, so the surviving local edit is unstaged.
    assert_eq!(
        staged_content(&fx.repo, "u.txt", 0).as_deref(),
        Some(b"u\n".as_slice())
    );
}

#[test]
fn reset_merge_refuses_conflicting_dirty_file() {
    if !git_cli_available() {
        return;
    }
    let (fx, base) = reset_km_fixture("reset-merge-refuse");
    write_file(&fx.repo, "a.txt", "local\n");

    let err = ENGINE
        .reset(&fx.repo, ResetKind::Merge, &base, &mut |_| {})
        .expect_err("merge reset must refuse");
    assert_invalid(err);

    assert_ne!(head_sha(&fx.repo), base);
    assert_eq!(workdir_text(&fx.repo, "a.txt"), "local\n");
}

/// `git merge`'s default subject uses the remote-tracking wording when the
/// merged ref resolves under `refs/remotes/`.
#[test]
fn merge_remote_tracking_branch_message() {
    let fx = init_fixture("merge-remote-msg");
    commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "feature.txt", "f\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "main.txt", "m\n", "main adds");
    // Simulate a fetched tracking ref pointing at the feature tip.
    let oid = git2::Oid::from_str(&feature_tip).expect("oid");
    fx.repo
        .reference("refs/remotes/origin/main", oid, true, "test: fetch")
        .expect("tracking ref");

    let result = ENGINE
        .merge_branch(&fx.repo, "origin/main", &Default::default())
        .expect("merge tracking ref");

    assert!(matches!(result.outcome, MergeOutcome::Merged));
    let head = fx
        .repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("commit");
    assert_eq!(
        head.message().ok(),
        Some("Merge remote-tracking branch 'origin/main'")
    );
}

// ---------------------------------------------------------------------------
// merge_base (three-dot compare anchor, phase 5 item 50)
// ---------------------------------------------------------------------------

#[test]
fn merge_base_returns_the_divergence_point() {
    let fx = init_fixture("merge-base");
    let base = commit_file(&fx.repo, "base.txt", "b\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let feature_tip = commit_file(&fx.repo, "feature.txt", "f\n", "feature adds");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    let main_tip = commit_file(&fx.repo, "main.txt", "m\n", "main adds");

    // Both directions, by branch name or sha: the base is the point the
    // histories diverged at.
    assert_eq!(
        ENGINE
            .merge_base(&fx.repo, "main", "feature")
            .expect("base"),
        Some(base.clone())
    );
    assert_eq!(
        ENGINE
            .merge_base(&fx.repo, &feature_tip, "main")
            .expect("base"),
        Some(base.clone())
    );
    // A commit merges with any descendant at itself.
    assert_eq!(
        ENGINE.merge_base(&fx.repo, &base, "feature").expect("base"),
        Some(base.clone())
    );
    let _ = main_tip;
}

#[test]
fn merge_base_of_unrelated_histories_is_none() {
    let fx = init_fixture("merge-base-orphan");
    commit_file(&fx.repo, "main.txt", "m\n", "main root");

    // An orphan root commit on its own ref (HEAD stays on main).
    write_file(&fx.repo, "orphan.txt", "o\n");
    let mut index = fx.repo.index().expect("index");
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .expect("add all");
    index.write().expect("write index");
    let tree_oid = index.write_tree().expect("tree");
    let tree = fx.repo.find_tree(tree_oid).expect("tree");
    let sig = fx.repo.signature().expect("signature");
    fx.repo
        .commit(
            Some("refs/heads/orphan"),
            &sig,
            &sig,
            "orphan root",
            &tree,
            &[],
        )
        .expect("orphan commit");

    // No shared history: None, not an error.
    assert_eq!(
        ENGINE
            .merge_base(&fx.repo, "main", "orphan")
            .expect("no error"),
        None
    );
    // An unresolvable side is an error, not None.
    assert_invalid(ENGINE.merge_base(&fx.repo, "main", "nope").unwrap_err());
}

// ---------------------------------------------------------------------------
// hooks + signing for automated commits (task 0.5, engine/autocommit.rs)
// ---------------------------------------------------------------------------

/// Install an executable `pre-commit` hook from `script` (shell body after
/// the shebang); returns the hook path so tests can remove it again. Hooks
/// run with the workdir as cwd, so the marker lands at `<workdir>/hook-ran.txt`.
fn write_pre_commit_hook(repo: &Repository, script: &str) -> PathBuf {
    let hooks = repo.commondir().join("hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir hooks");
    let hook = hooks.join("pre-commit");
    std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).expect("write hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
            .expect("chmod hook");
    }
    hook
}

fn hook_marker(repo: &Repository) -> PathBuf {
    repo.workdir().unwrap().join("hook-ran.txt")
}

const FAILING_HOOK: &str =
    "echo ran >> hook-ran.txt\necho pre-commit blocked the automated commit >&2\nexit 1";
const PASSING_HOOK: &str = "echo ran >> hook-ran.txt\nexit 0";

fn assert_cli_blocked(err: EngineError) {
    match err {
        EngineError::Cli(msg) => {
            assert!(msg.contains("blocked the automated commit"), "got: {msg}")
        }
        other => panic!("expected EngineError::Cli, got {other:?}"),
    }
}

/// A failing `pre-commit` hook must block the automated merge commit (the
/// libgit2 lane used to commit straight through it): no merge commit, HEAD
/// unmoved, merge state still live so the user can finish by hand once the
/// hook is fixed/removed.
#[test]
fn merge_commit_blocked_by_failing_pre_commit_hook() {
    let (fx, main_tip, feature_tip) = diverged_fixture("merge-hook-blocks");
    let hook = write_pre_commit_hook(&fx.repo, FAILING_HOOK);

    let err = ENGINE
        .merge_branch(&fx.repo, "feature", &Default::default())
        .expect_err("failing hook must block the merge commit");
    assert_cli_blocked(err);

    // The hook really ran, HEAD never moved, and the merge is recoverable.
    assert!(hook_marker(&fx.repo).exists(), "pre-commit hook ran");
    assert_eq!(head_sha(&fx.repo), main_tip, "no merge commit landed");
    assert!(
        fx.repo.path().join("MERGE_HEAD").exists(),
        "merge still live"
    );

    // Remove the hook: the normal manual finishing commit completes the
    // merge with both parents.
    std::fs::remove_file(&hook).expect("remove hook");
    let sha = ENGINE
        .commit(
            &fx.repo,
            &CommitOptions {
                message: "Merge branch 'feature'".into(),
                amend: false,
                no_verify: false,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("manual finishing commit");
    let head = fx
        .repo
        .find_commit(git2::Oid::from_str(&sha).unwrap())
        .unwrap();
    assert_eq!(head.parent_count(), 2, "finishing commit is the merge");
    assert_eq!(head.parent(1).expect("p1").id().to_string(), feature_tip);
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
}

/// `commit.gpgsign=true` must sign the automated merge commit. Uses a real
/// throwaway SSH key (same fixture pattern as signing.rs's tests, so it
/// runs offline); probe-and-skips where `ssh-keygen` is unavailable.
#[test]
fn merge_commit_signed_when_gpgsign_configured() {
    if !ssh_keygen_available() {
        eprintln!("skipping merge_commit_signed_when_gpgsign_configured: ssh-keygen unavailable");
        return;
    }
    let (fx, main_tip, feature_tip) = diverged_fixture("merge-signed");
    setup_ssh_signing(&fx.repo);

    let result = ENGINE
        .merge_branch(&fx.repo, "feature", &Default::default())
        .expect("signed merge");
    assert!(matches!(result.outcome, MergeOutcome::Merged));

    let head = fx.repo.head().unwrap().peel_to_commit().unwrap();
    assert_eq!(head.parent_count(), 2, "merge commit has both parents");
    assert_eq!(head.parent(0).unwrap().id().to_string(), main_tip);
    assert_eq!(head.parent(1).unwrap().id().to_string(), feature_tip);
    let (sig, _signed_data) = fx
        .repo
        .extract_signature(&head.id(), None)
        .expect("merge commit carries a signature");
    assert!(
        String::from_utf8_lossy(&sig).contains("SSH SIGNATURE"),
        "signature is an SSH signature"
    );
    assert!(!fx.repo.path().join("MERGE_HEAD").exists());
    assert_eq!(fx.repo.state(), RepositoryState::Clean);
}

fn ssh_keygen_available() -> bool {
    std::process::Command::new("ssh-keygen")
        .arg("-h")
        .output()
        .map(|o| o.status.success() || !o.stdout.is_empty() || !o.stderr.is_empty())
        .unwrap_or(false)
}

/// Throwaway SSH signing fixture (mirrors signing.rs): key pair under the
/// untracked `keys/` dir + `gpg.format=ssh` / `commit.gpgsign=true` config.
fn setup_ssh_signing(repo: &Repository) {
    let dir = repo.workdir().unwrap().join("keys");
    std::fs::create_dir_all(&dir).expect("mkdir keys");
    let key = dir.join("signing-key.merge-signed-key");
    let pub_key = dir.join("signing-key.merge-signed-key.pub");
    let mut cmd = std::process::Command::new("ssh-keygen");
    cmd.arg("-q")
        .arg("-t")
        .arg("ed25519")
        .arg("-N")
        .arg("")
        .arg("-C")
        .arg("merge@test.local")
        .arg("-f")
        .arg(&key);
    crate::cli::apply_sanitized_env(&mut cmd);
    let out = cmd.output().expect("run ssh-keygen");
    assert!(out.status.success(), "ssh-keygen failed: {:?}", out.stderr);

    let mut cfg = repo.config().expect("config");
    cfg.set_str("gpg.format", "ssh").unwrap();
    // user.signingkey names the PUBLIC key (git finds the private half).
    cfg.set_str("user.signingkey", pub_key.to_string_lossy().as_ref())
        .unwrap();
    cfg.set_bool("commit.gpgsign", true).unwrap();
}

/// A failing hook blocks an automated cherry-pick the same way: the pick's
/// changes stay applied-but-uncommitted and HEAD does not move.
#[test]
fn cherry_pick_blocked_by_failing_pre_commit_hook() {
    let fx = init_fixture("cherry-pick-hook-blocks");
    commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x1 = commit_file(&fx.repo, "widget.txt", "widget v1\n", "feat: add widget");
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    let main_tip = commit_file(&fx.repo, "mainline.txt", "main\n", "mainline work");

    let hook = write_pre_commit_hook(&fx.repo, FAILING_HOOK);
    let err = ENGINE
        .cherry_pick(&fx.repo, std::slice::from_ref(&x1))
        .expect_err("failing hook must block the pick's commit");
    assert_cli_blocked(err);
    assert!(hook_marker(&fx.repo).exists(), "pre-commit hook ran");
    assert_eq!(head_sha(&fx.repo), main_tip, "pick did not commit");

    // Recovery through the manual commit: the applied pick lands and the
    // sequencer state is cleared.
    std::fs::remove_file(&hook).expect("remove hook");
    ENGINE
        .commit(
            &fx.repo,
            &CommitOptions {
                message: "feat: add widget".into(),
                amend: false,
                no_verify: false,
                allow_empty: false,
                author: None,
                signoff: false,
                paths: None,
                no_sign: None,
            },
        )
        .expect("manual recovery commit");
    assert_eq!(workdir_text(&fx.repo, "widget.txt"), "widget v1\n");
    assert!(!fx.repo.path().join("CHERRY_PICK_HEAD").exists());
}

/// With a passing hook the cherry-pick still goes through the CLI lane and
/// keeps the original author (name/email) while the committer is the
/// configured identity.
#[test]
fn cherry_pick_preserves_author_through_cli_hook_lane() {
    let fx = init_fixture("cherry-pick-hook-author");
    commit_file(&fx.repo, "base.txt", "base\n", "base");
    ENGINE
        .branch_create(&fx.repo, "feature", None, true, &mut |_| {})
        .expect("branch feature");
    let x1 = commit_file_as(
        &fx.repo,
        "widget.txt",
        "widget v1\n",
        "feat: add widget\n\nbody line\n",
        "Cherry Author",
        "cherry@example.test",
    );
    ENGINE
        .branch_switch(&fx.repo, "main", false, &mut |_| {})
        .expect("switch back");
    commit_file(&fx.repo, "mainline.txt", "main\n", "mainline work");

    write_pre_commit_hook(&fx.repo, PASSING_HOOK);
    let result = ENGINE
        .cherry_pick(&fx.repo, std::slice::from_ref(&x1))
        .expect("cherry-pick through the hook lane");
    assert!(matches!(result.outcome, MergeOutcome::Merged));
    assert!(hook_marker(&fx.repo).exists(), "pre-commit hook ran");

    let head = fx.repo.head().unwrap().peel_to_commit().unwrap();
    assert_eq!(head.author().name().ok(), Some("Cherry Author"));
    assert_eq!(head.author().email().ok(), Some("cherry@example.test"));
    assert_eq!(head.committer().name().ok(), Some("Merge Test"));
    assert!(
        head.message()
            .unwrap_or_default()
            .starts_with("feat: add widget"),
        "message preserved: {:?}",
        head.message()
    );
    assert_eq!(head.parent_count(), 1);
}
