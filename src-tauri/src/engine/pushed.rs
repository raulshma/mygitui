//! Pushed-commit containment reads ("is this commit on a remote?").
//!
//! Answers, per commit sha, which remotes can reach it through any
//! remote-tracking ref (`refs/remotes/<name>/*`) — the local equivalent of
//! `git branch -r --contains <sha>`, with no subprocess and no network.
//! Feeds the reset dialog's pushed-commit awareness (task: right-click
//! soft/hard reset with smart handling): commits that a remote holds are
//! never removed by a reset, only orphaned locally.
//!
//! Every row carries `unknown` so callers can tell a trustworthy "no
//! remote holds this" apart from an incomplete check — the UI must assume
//! "pushed" in the latter.

use std::collections::{BTreeMap, HashMap, HashSet};

use git2::{Oid, Repository};

use super::git_engine::{EngineError, EngineResult};
use super::types::RemoteContains;

/// Max commits visited in one remote's ancestry walk before it gives up
/// and flags the rows it did not reach `unknown`. Bounded so a pathological
/// (or corrupt) history can never hang the read lane; 100k covers any
/// real-world branch while capping worst-case work at O(cap).
const WALK_CAP: usize = 100_000;

/// Max shas per request: the dialog checks one reset range (201 max) plus
/// the target, but the cap keeps a misbehaving caller from fanning out into
/// hundreds of walks in one read-lane job.
pub(crate) const MAX_SHAS: usize = 64;

/// Resolve a commit-ish (sha, branch, tag, revspec) to its commit.
/// Same shape as the private helpers in branches.rs / merge.rs (each module
/// owns one — there is no shared copy to reach for).
fn resolve_commit<'r>(repo: &'r Repository, spec: &str) -> EngineResult<git2::Commit<'r>> {
    let obj = repo
        .revparse_single(spec)
        .map_err(|e| EngineError::Invalid(format!("cannot resolve `{spec}`: {e}")))?;
    obj.peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("`{spec}` is not a commit: {e}")))
}

/// Per sha, the remotes whose remote-tracking tips can reach it
/// (`git branch -r --contains <sha>`: the commit is an ancestor-or-equal of
/// one of the remote's tips).
///
/// Algorithm (bounded, exact when no cap fires): per remote, one iterative
/// walk down that remote's tips' shared ancestry, marking queried shas as
/// they are met — the walk stops early once every queried sha was found.
/// The direction matters: containment runs FROM the tip, because a commit
/// is "on the remote" only when it sits UNDER a tip. (Walking the queried
/// sha's own ancestors would only ever meet tips ABOVE the sha — commits
/// the remote does NOT have — the exact opposite.) A walk that exhausts
/// proves the unfound shas are truly not on that remote (`unknown` stays
/// false); at [`WALK_CAP`] visited commits, or on a missing/shallow object,
/// the unfound shas flip `unknown` instead — an honest "did not finish"
/// rather than a misleading empty list.
pub(crate) fn remote_contains(
    repo: &Repository,
    shas: &[String],
) -> EngineResult<Vec<RemoteContains>> {
    if shas.len() > MAX_SHAS {
        return Err(EngineError::Invalid(format!(
            "at most {MAX_SHAS} shas per remote-contains request (got {})",
            shas.len()
        )));
    }

    let mut out: Vec<RemoteContains> = Vec::with_capacity(shas.len());
    // Resolved shas → the row indexes sharing them (a repeated sha in the
    // request answers identically for each occurrence).
    let mut row_by_oid: HashMap<Oid, Vec<usize>> = HashMap::new();
    for (row, sha) in shas.iter().enumerate() {
        match resolve_commit(repo, sha) {
            Ok(commit) => {
                row_by_oid.entry(commit.id()).or_default().push(row);
                out.push(RemoteContains {
                    sha: sha.clone(),
                    remotes: Vec::new(),
                    unknown: false,
                });
            }
            // Unresolvable sha: the check did not run for this row.
            Err(_) => out.push(RemoteContains {
                sha: sha.clone(),
                remotes: Vec::new(),
                unknown: true,
            }),
        }
    }

    // Remote-tracking tips grouped per remote. Branch names arrive as
    // "origin/main"; the symbolic `refs/remotes/<name>/HEAD` carries no
    // direct target and drops out on the `target()` arm.
    let mut tips: BTreeMap<String, Vec<Oid>> = BTreeMap::new();
    for branch in repo.branches(Some(git2::BranchType::Remote))? {
        let (branch, _) = branch?;
        let name = branch.name()?.unwrap_or_default();
        let Some((remote, _)) = name.split_once('/') else {
            continue;
        };
        if let Some(oid) = branch.get().target() {
            tips.entry(remote.to_string()).or_default().push(oid);
        }
    }

    for (remote, tips) in &tips {
        // One ancestry walk over ALL tips of this remote, stopping early
        // once every queried sha has been met.
        let mut remaining: HashSet<Oid> = row_by_oid.keys().copied().collect();
        let mut visited: HashSet<Oid> = HashSet::new();
        let mut stack: Vec<Oid> = Vec::new();
        for tip in tips {
            if visited.insert(*tip) {
                stack.push(*tip);
            }
        }
        let mut complete = true;
        while let Some(oid) = stack.pop() {
            if let Some(rows) = row_by_oid.get(&oid) {
                for &row in rows {
                    out[row].remotes.push(remote.clone());
                }
                remaining.remove(&oid);
                if remaining.is_empty() {
                    break;
                }
            }
            if visited.len() >= WALK_CAP {
                complete = false;
                break;
            }
            let Ok(commit) = repo.find_commit(oid) else {
                // Shallow/missing object under the tip: can't prove
                // non-containment past this point.
                complete = false;
                break;
            };
            // First parent first: push in reverse so parent 0 pops next.
            for parent in commit.parent_ids().rev() {
                if visited.insert(parent) {
                    stack.push(parent);
                }
            }
        }
        if !complete {
            // This remote's check stopped early: for every sha it did NOT
            // reach, its absence from `remotes` is unproven.
            for oid in &remaining {
                if let Some(rows) = row_by_oid.get(oid) {
                    for &row in rows {
                        out[row].unknown = true;
                    }
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tests (temp repos, same pattern as merge_tests.rs — no network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use git2::{IndexAddOption, Repository, RepositoryInitOptions};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("mygitui-pushed-{}-{name}", std::process::id()));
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

    /// Repo + its temp dir (the dir drops last so the repo closes first).
    struct Fixture {
        repo: Repository,
        _dir: Option<TempDir>,
    }

    fn init_repo(path: &Path) -> Repository {
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(path, &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Pushed Test")?;
                c.set_str("user.email", "pushed@test.local")?;
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        repo
    }

    fn init_fixture(name: &str) -> Fixture {
        let dir = TempDir::new(name);
        let repo = init_repo(dir.path());
        Fixture {
            repo,
            _dir: Some(dir),
        }
    }

    fn commit_file(repo: &Repository, path: &str, content: &str, message: &str) -> String {
        let file = repo.workdir().unwrap().join(path);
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
        let oid = repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit");
        oid.to_string()
    }

    /// Simulate a push of `sha` to `<remote>/<branch>` by writing the
    /// remote-tracking ref directly — no network, same state a real fetch
    /// would leave.
    fn set_remote_tip(repo: &Repository, remote: &str, branch: &str, sha: &str) {
        let oid = Oid::from_str(sha).expect("oid");
        repo.reference(
            &format!("refs/remotes/{remote}/{branch}"),
            oid,
            true,
            "pushed (test)",
        )
        .expect("write remote-tracking ref");
    }

    /// Point the checked-out branch back at `sha` (ref move only; the tests
    /// read commits, never the worktree) so a following `commit_file` builds
    /// a SIBLING line — the only shape where a commit is genuinely NOT
    /// reachable from a remote tip (any descendant of a pushed commit is).
    fn rewind_branch(repo: &Repository, branch: &str, sha: &str) {
        let oid = Oid::from_str(sha).expect("oid");
        repo.reference(&format!("refs/heads/{branch}"), oid, true, "rewind (test)")
            .expect("rewind branch");
    }

    #[test]
    fn commit_on_origin_reports_origin() {
        let fx = init_fixture("on-origin");
        let base = commit_file(&fx.repo, "a.txt", "1", "base");
        let pushed = commit_file(&fx.repo, "a.txt", "2", "pushed");
        set_remote_tip(&fx.repo, "origin", "main", &pushed);
        // Rewind and commit a sibling: NOT reachable from origin's tip.
        rewind_branch(&fx.repo, "main", &base);
        let local = commit_file(&fx.repo, "a.txt", "3", "local only");

        let rows = remote_contains(&fx.repo, &[pushed.clone(), local.clone(), base.clone()])
            .expect("rows");
        assert_eq!(rows.len(), 3);
        // The tip itself and its ancestors are contained; the sibling is not.
        assert_eq!(
            rows[0],
            RemoteContains {
                sha: pushed,
                remotes: vec!["origin".into()],
                unknown: false,
            }
        );
        assert_eq!(
            rows[1],
            RemoteContains {
                sha: local,
                remotes: vec![],
                unknown: false,
            }
        );
        assert_eq!(rows[2].remotes, vec!["origin"]);
        assert!(!rows[2].unknown);
    }

    #[test]
    fn local_only_commit_reports_nothing_unknown_false() {
        let fx = init_fixture("local-only");
        let base = commit_file(&fx.repo, "a.txt", "1", "base");
        let pushed = commit_file(&fx.repo, "a.txt", "2", "pushed");
        set_remote_tip(&fx.repo, "origin", "main", &pushed);
        rewind_branch(&fx.repo, "main", &base);
        let local = commit_file(&fx.repo, "a.txt", "3", "local only");

        let rows = remote_contains(&fx.repo, &[local]).expect("rows");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].remotes.is_empty());
        assert!(!rows[0].unknown);
    }

    #[test]
    fn repo_without_remotes_reports_nothing_unknown_false() {
        let fx = init_fixture("no-remotes");
        let sha = commit_file(&fx.repo, "a.txt", "1", "base");

        let rows = remote_contains(&fx.repo, &[sha]).expect("rows");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].remotes.is_empty());
        assert!(!rows[0].unknown);
    }

    #[test]
    fn two_remotes_only_one_contains() {
        let fx = init_fixture("two-remotes");
        let base = commit_file(&fx.repo, "a.txt", "1", "base");
        let on_a = commit_file(&fx.repo, "a.txt", "2", "line a");
        // Rewind and build a sibling line: each remote tip sees only its
        // own line, so each commit is contained by exactly one remote.
        rewind_branch(&fx.repo, "main", &base);
        let on_b = commit_file(&fx.repo, "a.txt", "3", "line b");
        set_remote_tip(&fx.repo, "origin", "main", &on_a);
        set_remote_tip(&fx.repo, "fork", "main", &on_b);

        let rows = remote_contains(&fx.repo, &[on_a.clone(), on_b.clone()]).expect("rows");
        assert_eq!(rows[0].remotes, vec!["origin"]);
        assert!(!rows[0].unknown);
        assert_eq!(rows[1].remotes, vec!["fork"]);
        assert!(!rows[1].unknown);
    }

    #[test]
    fn too_many_shas_rejected() {
        let fx = init_fixture("cap");
        let shas: Vec<String> = (0..=MAX_SHAS).map(|i| format!("{:040x}", i)).collect();
        assert_eq!(shas.len(), MAX_SHAS + 1);
        let err = remote_contains(&fx.repo, &shas).expect_err("reject >64");
        match err {
            EngineError::Invalid(msg) => assert!(msg.contains("64"), "{msg}"),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn unknown_sha_reports_unknown() {
        let fx = init_fixture("unknown-sha");
        let rows = remote_contains(&fx.repo, &["deadbeef".to_string()]).expect("rows");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].remotes.is_empty());
        assert!(rows[0].unknown);
    }
}
