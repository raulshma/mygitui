//! Repo lifecycle (open/close) and working-copy status/refs reads.
//!
//! These are the per-tab baseline commands: `repo_open`/`repo_close` own the
//! [`crate::repo::RepoManager`] lifecycle (watcher + stream + pty teardown),
//! while `repo_status`/`repo_refs` are queued reads on the repo's read lane
//! (see the dispatch rule in [`super`]).

use std::path::Path;

use tauri::{Manager, State};

use crate::engine::types::{
    ChangeKind, DiffRenderOptions, DiffSide, FileCounts, RepoId, RepoInfo, RepoStatus, RepoSummary,
    RepoSummaryCommit,
};
use crate::repo::{default_engine, normalize_root, RepoManager};

use super::{engine_err, enqueue_read, enqueue_remote_read, finish_op, get_handle};

/// Open (or reuse) the repository at/above `path` and start its watcher.
/// Offloaded to the blocking pool so repository discovery and watcher startup
/// never block a Tokio async worker.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_open(path: String, app: tauri::AppHandle) -> Result<RepoInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RepoManager>();
        state.open(&app, Path::new(&path)).map_err(engine_err)
    })
    .await
    .map_err(|e| format!("repo_open task failed: {e}"))?
}

/// Close a repository: stop its watcher, cancel its streams, drop caches,
/// and kill the repo's terminal sessions (backend backstop — the FE
/// normally `pty_kill`s its terminal panels itself). Runs on `spawn_blocking`:
/// the watcher teardown joins the debounce OS thread, which can wait out an
/// in-flight emit — that must not occupy a Tokio async worker.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_close(repo_id: RepoId, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<RepoManager>();
        let registry = app.state::<crate::pty::PtyRegistry>();
        // The session root must be captured before the handle leaves the map.
        let root = state.get(&repo_id).map(|handle| handle.root.clone());
        state.close(&repo_id);
        if let Some(root) = root {
            crate::pty::kill_sessions_for_root(&registry, &root);
        }
    })
    .await
    .map_err(|e| format!("repo_close task failed: {e}"))?;
    Ok(())
}

/// Working-copy status. `paths` (repo-relative, from a watcher batch's
/// `paths`) gates an incremental refresh: only the touched pathspecs —
/// unioned with the paths the watcher still owes the cache — are rescanned
/// and merged into the cached full snapshot; absent paths (or any fallback
/// condition — stale or absent cache, git-dir paths, large touched set)
/// trigger a full rescan. Same `RepoStatus` shape and ordering either way;
/// remote repos always rescan fully (see `RepoHandle::status` for the exact
/// rules).
///
/// `include_ignored` (task 1.7, additive): `Some(false)` drops ignored-only
/// entries from the payload — the Status panel sends it from its persisted
/// show-ignored toggle so ignored-heavy trees don't pay for entries nobody
/// renders. Absent/`true` keeps them (the historical behavior). The local
/// scan still computes them (the cached snapshot is toggle-independent);
/// filtering happens here, on the way out.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_status(
    repo_id: RepoId,
    paths: Option<Vec<String>>,
    include_ignored: Option<bool>,
    state: State<'_, RepoManager>,
) -> Result<RepoStatus, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "status",
            move |git, _ws| git.status(include_ignored.unwrap_or(true)),
        ))
        .await;
    }
    let repo = handle.repo()?;
    let status_handle = handle.clone();
    let status = finish_op(enqueue_read(&handle, &repo, "status", move |_ctx, repo| {
        status_handle.status(repo, paths.as_deref())
    }))
    .await?;
    Ok(if include_ignored == Some(false) {
        without_ignored(status)
    } else {
        status
    })
}

/// Drops entries that carry no real change on either side (ignored-only
/// rows) — the `include_ignored: false` payload trim (task 1.7). Mirrors
/// the FE's shared `isChangeKind` (`$lib/changeKind`): `unmodified` and
/// `ignored` never count as changes.
fn without_ignored(mut status: RepoStatus) -> RepoStatus {
    fn is_change(kind: ChangeKind) -> bool {
        !matches!(kind, ChangeKind::Unmodified | ChangeKind::Ignored)
    }
    status
        .entries
        .retain(|entry| is_change(entry.index) || is_change(entry.worktree));
    status
}

/// Per-file line counts for exactly `paths` (task 1.1): the lazy companion
/// to `repo_status` — status stays diff-free, and the Status panel asks for
/// counts only for the paths it renders (batched, keyed by status
/// generation FE-side). Locally this is two pathspec-restricted diffs in
/// the libgit2 engine (`status_counts_impl`, capped at 500 paths/call);
/// remotely it composes the existing numstat diffs (HEAD→index and
/// index→workdir) over the same path list. Read lane, like `repo_status`.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_status_counts(
    repo_id: RepoId,
    paths: Vec<String>,
    state: State<'_, RepoManager>,
) -> Result<Vec<FileCounts>, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "status",
            move |git, _ws| remote_status_counts(git, &paths),
        ))
        .await;
    }
    let engine = crate::engine::libgit2::Libgit2Engine::new();
    let repo = handle.repo()?;
    finish_op(enqueue_read(&handle, &repo, "status", move |_ctx, repo| {
        engine.status_counts_impl(repo, &paths)
    }))
    .await
}

/// Remote counts (task 1.1): merge the two numstat diffs the remote engine
/// already knows how to run. Binary files carry `null` counts (their
/// `FileDiff.additions`/`deletions` are 0-by-convention there); every
/// requested path comes back, zeros when clean — mirroring the local
/// engine's contract. Paths come back in request order; a rename pairs
/// under its NEW path exactly like the local side.
fn remote_status_counts(
    git: &crate::remote::engine::RemoteGitEngine,
    paths: &[String],
) -> Result<Vec<FileCounts>, String> {
    use std::collections::HashMap;

    // Same cap as the local engine (500) so one call stays one pair of
    // SSH diffs, not an unbounded numstat sweep.
    let mut requested: Vec<String> = Vec::new();
    for path in paths {
        let path = path.trim_end_matches(['/', '\\']);
        if !path.is_empty() && !requested.iter().any(|seen| seen == path) {
            requested.push(path.to_string());
        }
    }
    if requested.len() > crate::engine::libgit2::STATUS_COUNTS_MAX_PATHS {
        return Err(format!(
            "repo_status_counts accepts at most {} paths (got {}); batch the request",
            crate::engine::libgit2::STATUS_COUNTS_MAX_PATHS,
            requested.len()
        ));
    }
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let render = DiffRenderOptions::default();
    let staged = git.diff(&DiffSide::Head, &DiffSide::Index, Some(&requested), render)?;
    let worktree = git.diff(
        &DiffSide::Index,
        &DiffSide::Worktree,
        Some(&requested),
        render,
    )?;
    #[derive(Default)]
    struct SideCounts {
        index: Option<(u32, u32)>,
        worktree: Option<(u32, u32)>,
    }
    let mut by_path: HashMap<String, SideCounts> = HashMap::new();
    for file in &staged {
        let entry = by_path.entry(file.path.clone()).or_default();
        entry.index = (!file.binary).then_some((file.additions, file.deletions));
    }
    // Binary sides are tracked apart (`None` above also means "no delta"):
    // `side()` below nulls a side iff its path is in the binary set.
    let staged_binary: std::collections::HashSet<&str> = staged
        .iter()
        .filter(|f| f.binary)
        .map(|f| f.path.as_str())
        .collect();
    let worktree_binary: std::collections::HashSet<&str> = worktree
        .iter()
        .filter(|f| f.binary)
        .map(|f| f.path.as_str())
        .collect();
    for file in &worktree {
        let entry = by_path.entry(file.path.clone()).or_default();
        entry.worktree = (!file.binary).then_some((file.additions, file.deletions));
    }
    Ok(requested
        .into_iter()
        .map(|path| {
            let acc = by_path.get(&path);
            let side = |pair: Option<(u32, u32)>, binary: bool| {
                if binary {
                    (None, None)
                } else {
                    match pair {
                        Some((a, d)) => (Some(a), Some(d)),
                        None => (Some(0), Some(0)),
                    }
                }
            };
            let (index_additions, index_deletions) = side(
                acc.and_then(|a| a.index),
                staged_binary.contains(path.as_str()),
            );
            let (worktree_additions, worktree_deletions) = side(
                acc.and_then(|a| a.worktree),
                worktree_binary.contains(path.as_str()),
            );
            FileCounts {
                path,
                index_additions,
                index_deletions,
                worktree_additions,
                worktree_deletions,
            }
        })
        .collect())
}

/// Local + remote branches and tags: `(ref name, target sha)` pairs.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_refs(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<Vec<(String, String)>, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "refs",
            move |git, _ws| git.refs(),
        ))
        .await;
    }
    let engine = handle.engine();
    let repo = handle.repo()?;
    finish_op(enqueue_read(&handle, &repo, "refs", move |_ctx, repo| {
        engine.refs(repo)
    }))
    .await
}

// -- Overview (repo_summary) -------------------------------------------------
//
// The Overview scans repos that have NO open tab, so these reads must not
// create sessions or watchers. `repo_summary` opens the repository
// transiently (git2), computes one status + the HEAD commit, and drops the
// handle again. The FE caps concurrency itself; each call is independent.

/// Shared body of `repo_summary` (sync, git2 — callers run it off the main
/// thread). Reuses the engine's `status` (the same code path `repo_status`
/// serves open repos with), then folds the entry kinds into the row counts.
/// `pub(crate)` so the Host daemon's `repo_summary` op serves this exact
/// payload (spec 02.5: op payloads identical to the Tauri command) instead
/// of a divergent envelope.
pub(crate) fn summarize(path: &Path) -> Result<RepoSummary, String> {
    let repo = git2::Repository::discover(path).map_err(|e| e.to_string())?;
    if repo.is_bare() {
        return Err(format!(
            "bare repositories are not supported: {}",
            repo.path().display()
        ));
    }
    let workdir = repo
        .workdir()
        .ok_or_else(|| "repository has no workdir".to_string())?;
    // Trim one trailing separator (same rule as `repo::normalize_root`).
    let root = normalize_root(workdir.to_path_buf());
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());

    let status = default_engine()
        .status(&repo, None)
        .map_err(|e| e.to_string())?;
    // The engine status carries ignored entries (kind `Ignored`) for the
    // Status panel's opt-in Ignored group; the Overview never shows them, so
    // drop them here — both the counts and the entry list follow this set.
    let entries: Vec<crate::engine::types::StatusEntry> = status
        .entries
        .into_iter()
        .filter(|entry| {
            !(entry.index == crate::engine::types::ChangeKind::Unmodified
                && entry.worktree == crate::engine::types::ChangeKind::Ignored)
        })
        .collect();
    let mut conflicts = 0u32;
    let mut staged = 0u32;
    let mut unstaged = 0u32;
    let mut untracked = 0u32;
    for entry in &entries {
        if entry.index == crate::engine::types::ChangeKind::Conflicted {
            conflicts += 1;
            continue;
        }
        if entry.index != crate::engine::types::ChangeKind::Unmodified {
            staged += 1;
        }
        if entry.worktree == crate::engine::types::ChangeKind::Untracked {
            untracked += 1;
        } else if entry.worktree != crate::engine::types::ChangeKind::Unmodified {
            unstaged += 1;
        }
    }

    // `status` already resolved `repo.head()` into `status.head` (`None` when
    // unborn), so reuse that OID instead of resolving `HEAD` again.
    let last_commit = status
        .head
        .as_deref()
        .and_then(|sha| git2::Oid::from_str(sha).ok().map(|oid| (sha, oid)))
        .and_then(|(sha, oid)| {
            let commit = repo.find_commit(oid).ok()?;
            Some(RepoSummaryCommit {
                sha: sha.to_owned(),
                summary: commit
                    .summary()
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                    .to_owned(),
                timestamp: commit.time().seconds(),
            })
        });

    let remote_opt = repo.find_remote("origin").ok().or_else(|| {
        repo.remotes().ok().and_then(|names| {
            for name in names.iter().flatten().flatten() {
                if let Ok(r) = repo.find_remote(name) {
                    return Some(r);
                }
            }
            None
        })
    });
    let remote_url = remote_opt
        .as_ref()
        .and_then(|r| r.url().ok().map(str::to_owned));
    let has_remote = remote_url.is_some();

    Ok(RepoSummary {
        root: root.to_string_lossy().into_owned(),
        name,
        branch: status.branch,
        detached: status.detached,
        ahead: status.ahead,
        behind: status.behind,
        conflicts,
        staged,
        unstaged,
        untracked,
        entries,
        last_commit,
        remote_url,
        has_remote,
    })
}

/// Read-only Overview summary of the repository at/above `path`: opens the
/// repository transiently (NO session, NO watcher) and returns one snapshot.
/// Off the main thread: git2 is synchronous and a big worktree scan is slow.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_summary(path: String) -> Result<RepoSummary, String> {
    tauri::async_runtime::spawn_blocking(move || summarize(Path::new(&path)))
        .await
        .map_err(|e| format!("repo_summary task failed: {e}"))?
}

#[cfg(test)]
mod summary_tests {
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::engine::types::ChangeKind;

    use super::{normalize_root, summarize};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-summary-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn commit_all(repo: &git2::Repository, message: &str) {
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree_oid = index.write_tree().unwrap();
        index.write().unwrap();
        let sig = git2::Signature::now("t", "t@example.test").unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let parents: Vec<git2::Commit> = repo
            .head()
            .ok()
            .and_then(|head| head.target())
            .and_then(|oid| repo.find_commit(oid).ok())
            .into_iter()
            .collect();
        let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .unwrap();
    }

    #[test]
    fn clean_repo_reports_branch_counts_and_last_commit() {
        let dir = temp_dir("clean");
        let repo = git2::Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        commit_all(&repo, "init commit");

        let summary = summarize(&dir).expect("summary");
        assert_eq!(summary.name, dir.file_name().unwrap().to_string_lossy());
        let expected_root = normalize_root(repo.workdir().unwrap().to_path_buf());
        assert_eq!(summary.root, expected_root.to_string_lossy());
        assert_eq!(summary.branch.as_deref(), Some("master"));
        assert!(!summary.detached);
        assert_eq!((summary.ahead, summary.behind), (0, 0));
        assert_eq!(
            (
                summary.conflicts,
                summary.staged,
                summary.unstaged,
                summary.untracked
            ),
            (0, 0, 0, 0)
        );
        assert!(summary.entries.is_empty());
        let last = summary.last_commit.expect("last commit");
        assert_eq!(last.summary, "init commit");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(
            (last.timestamp - now).abs() < 120,
            "{} vs {now}",
            last.timestamp
        );
        assert_eq!(last.sha.len(), 40);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_repo_counts_kinds_and_lists_entries() {
        let dir = temp_dir("dirty");
        let repo = git2::Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "two\n").unwrap();
        commit_all(&repo, "init");

        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap(); // unstaged
        std::fs::write(dir.join("c.txt"), "new\n").unwrap(); // untracked
        {
            // Stage a third file (staged addition).
            let mut index = repo.index().unwrap();
            std::fs::write(dir.join("d.txt"), "staged\n").unwrap();
            index.add_path(Path::new("d.txt")).unwrap();
            index.write().unwrap();
        }

        let summary = summarize(&dir).expect("summary");
        assert_eq!(summary.staged, 1, "d.txt staged addition");
        assert_eq!(summary.unstaged, 1, "a.txt unstaged modification");
        assert_eq!(summary.untracked, 1, "c.txt untracked");
        assert_eq!(summary.conflicts, 0);
        assert_eq!(summary.entries.len(), 3);
        // Entries reuse the full StatusEntry shape (path-sorted).
        assert_eq!(summary.entries[0].path, "a.txt");
        assert_eq!(summary.entries[0].worktree, ChangeKind::Modified);
        assert_eq!(summary.entries[1].path, "c.txt");
        assert_eq!(summary.entries[1].worktree, ChangeKind::Untracked);
        assert_eq!(summary.entries[2].path, "d.txt");
        assert_eq!(summary.entries[2].index, ChangeKind::Added);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detached_head_reports_no_branch() {
        let dir = temp_dir("detached");
        let repo = git2::Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        commit_all(&repo, "first");
        let head = repo.head().unwrap().target().unwrap();
        repo.set_head_detached(head).unwrap();

        let summary = summarize(&dir).expect("summary");
        assert!(summary.detached);
        assert_eq!(summary.branch, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unborn_repo_has_no_last_commit() {
        let dir = temp_dir("unborn");
        git2::Repository::init(&dir).unwrap();
        let summary = summarize(&dir).expect("summary");
        assert_eq!(summary.branch.as_deref(), Some("master"));
        assert_eq!(summary.last_commit, None);
        assert_eq!(summary.entries.len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_repo_path_is_rejected() {
        let dir = temp_dir("empty");
        let err = summarize(&dir).expect_err("non-repo must be rejected");
        assert!(!err.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_repo_is_rejected() {
        let dir = temp_dir("bare");
        git2::Repository::init_opts(&dir, git2::RepositoryInitOptions::new().bare(true)).unwrap();
        let err = summarize(&dir).expect_err("bare must be rejected");
        assert!(err.contains("bare"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_path_is_rejected() {
        let dir = temp_dir("gone");
        let missing = dir.join("deleted");
        let err = summarize(&missing).expect_err("missing path must be rejected");
        assert!(!err.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicts_count_from_a_conflicted_merge() {
        let dir = temp_dir("conflict");
        let repo = git2::Repository::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        commit_all(&repo, "base");

        // branch "side" edits a.txt; master edits the same lines; the merge
        // then leaves a genuinely conflicted index (stages 1/2/3).
        repo.branch(
            "side",
            &repo
                .find_commit(repo.head().unwrap().target().unwrap())
                .unwrap(),
            false,
        )
        .unwrap();
        repo.set_head("refs/heads/side").unwrap();
        std::fs::write(dir.join("a.txt"), "side edit\n").unwrap();
        commit_all(&repo, "side change");
        repo.set_head("refs/heads/master").unwrap();
        std::fs::write(dir.join("a.txt"), "main edit\n").unwrap();
        commit_all(&repo, "main change");

        let side = repo
            .find_branch("side", git2::BranchType::Local)
            .unwrap()
            .get()
            .target()
            .unwrap();
        let annotated = repo.find_annotated_commit(side).expect("annotated commit");
        repo.merge(&[&annotated], None, None).expect("merge");

        let summary = summarize(&dir).expect("summary");
        assert_eq!(summary.conflicts, 1);
        assert_eq!(summary.entries.len(), 1);
        assert_eq!(summary.entries[0].index, ChangeKind::Conflicted);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_with_remote_reports_remote_url_and_has_remote() {
        let dir = temp_dir("with-remote");
        let repo = git2::Repository::init(&dir).unwrap();
        repo.remote("origin", "https://github.com/example/repo.git")
            .unwrap();
        let summary = summarize(&dir).expect("summary");
        assert!(summary.has_remote);
        assert_eq!(
            summary.remote_url.as_deref(),
            Some("https://github.com/example/repo.git")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_ignored_drops_only_ignored_only_entries() {
        use super::without_ignored;
        use crate::engine::types::{RepoStatus, StatusEntry};
        let entry = |path: &str, index: ChangeKind, worktree: ChangeKind| StatusEntry {
            path: path.to_string(),
            old_path: None,
            index,
            worktree,
        };
        let status = RepoStatus {
            branch: Some("main".into()),
            head: None,
            detached: false,
            ahead: 0,
            behind: 0,
            merging: false,
            rebasing: false,
            sequencer: false,
            bisecting: false,
            entries: vec![
                entry("node_modules", ChangeKind::Unmodified, ChangeKind::Ignored),
                entry("src/a.txt", ChangeKind::Unmodified, ChangeKind::Modified),
                entry("src/b.txt", ChangeKind::Added, ChangeKind::Unmodified),
                entry("build.log", ChangeKind::Ignored, ChangeKind::Ignored),
            ],
        };
        let trimmed = without_ignored(status);
        let paths: Vec<&str> = trimmed.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["src/a.txt", "src/b.txt"]);
    }
}
