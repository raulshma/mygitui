//! Branch and tag operations.
//!
//! Local branches plus pure-local remote-tracking reads (`remote_branches`,
//! no network): remote branch rows carry the local branch tracking them, and
//! `branch_checkout_remote` creates the tracking local branch on checkout.

use git2::build::CheckoutBuilder;
use git2::{BranchType, Repository};

use super::failure::FailureKind;
use super::git_engine::{CheckoutProgress, EngineError, EngineResult};
use super::libgit2::Libgit2Engine;
use super::types::{BranchInfo, GitSignature, RemoteBranchInfo, TagInfo};

/// Wire libgit2's checkout progress callback (one call per processed path)
/// into `builder`, forwarding `phase` + step counts to `progress`.
fn wire_checkout_progress<'cb>(
    builder: &mut CheckoutBuilder<'cb>,
    phase: &'static str,
    progress: &'cb mut dyn FnMut(CheckoutProgress),
) {
    builder.progress(move |_path, completed, total| {
        progress(CheckoutProgress {
            phase,
            completed,
            total,
        });
    });
}

/// Branch name of HEAD; also resolves unborn (symbolic-only) HEAD.
/// Twin of the private helper in libgit2.rs (that file is owned by C1).
pub(super) fn current_branch_name(repo: &Repository) -> Option<String> {
    if let Ok(head) = repo.head() {
        return head.shorthand().ok().map(str::to_owned);
    }
    let sym = repo
        .find_reference("HEAD")
        .ok()
        .and_then(|r| r.symbolic_target().ok().flatten().map(str::to_owned))?;
    sym.rsplit('/').next().map(str::to_owned)
}

/// Resolve a commit-ish (sha, branch, tag, revspec) to its commit.
fn resolve_commit<'r>(repo: &'r Repository, spec: &str) -> EngineResult<git2::Commit<'r>> {
    let obj = repo
        .revparse_single(spec)
        .map_err(|e| EngineError::Invalid(format!("cannot resolve `{spec}`: {e}")))?;
    obj.peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("`{spec}` is not a commit: {e}")))
}

/// Peel a local branch name to its tip commit; `Invalid` when missing/unborn.
fn local_branch_tip<'r>(repo: &'r Repository, name: &str) -> EngineResult<git2::Commit<'r>> {
    repo.find_branch(name, BranchType::Local)
        .map_err(|_| EngineError::Invalid(format!("branch `{name}` not found")))?
        .get()
        .peel_to_commit()
        .map_err(|_| EngineError::Invalid(format!("branch `{name}` is unborn")))
}

/// Friendlier error for branch/tag create/rename collisions (typed origin:
/// the classifier never sees the wording).
fn map_already_exists(name: &str) -> impl FnOnce(git2::Error) -> EngineError + '_ {
    move |e| match e.code() {
        git2::ErrorCode::Exists => EngineError::Invalid(format!("`{name}` already exists"))
            .diagnosed_with(FailureKind::RefAlreadyExists, vec![name.to_owned()]),
        _ => e.into(),
    }
}

/// Upstream name + ahead/behind + gone flag for one local branch.
///
/// `gone` = the upstream is configured (branch.<name>.remote/merge) but the
/// remote-tracking ref itself is gone, e.g. the branch was deleted on the
/// remote and pruned.
fn upstream_info(
    repo: &Repository,
    branch: &git2::Branch<'_>,
    local_oid: Option<git2::Oid>,
) -> EngineResult<(Option<String>, bool, u32, u32)> {
    match branch.upstream() {
        // Tracking ref exists: real ahead/behind numbers.
        Ok(up) => {
            let name = up.name().ok().flatten().map(str::to_owned);
            match (up.get().target(), local_oid) {
                (Some(up_oid), Some(local)) => {
                    let (ahead, behind) =
                        super::libgit2::graph_ahead_behind_cached(repo, local, up_oid)?;
                    Ok((name, false, ahead, behind))
                }
                _ => Ok((name, true, 0, 0)),
            }
        }
        // Tracking ref unreachable: distinguish "no upstream configured"
        // (config lookup also fails) from "configured but gone".
        Err(_) => {
            let Some(name) = branch.name().ok().flatten() else {
                return Ok((None, false, 0, 0));
            };
            match repo.branch_upstream_name(&format!("refs/heads/{name}")) {
                Ok(buf) if !buf.as_str().map(str::is_empty).unwrap_or(true) => {
                    let full = buf.as_str().map(str::to_owned).unwrap_or_default();
                    let short = full
                        .strip_prefix("refs/remotes/")
                        .unwrap_or(&full)
                        .to_owned();
                    Ok((Some(short), true, 0, 0))
                }
                _ => Ok((None, false, 0, 0)),
            }
        }
    }
}

/// Update the working directory + index to `commit`'s tree, then point HEAD
/// at the branch ref (`git switch` semantics: workdir first, HEAD last).
/// `force` discards conflicting local modifications instead of refusing.
/// Workdir progress flows through `progress` (phase `"checkout"`).
fn checkout_branch_target(
    repo: &Repository,
    refname: &str,
    commit: &git2::Commit<'_>,
    force: bool,
    progress: &mut dyn FnMut(CheckoutProgress),
) -> EngineResult<()> {
    // Tracked checkout: a refused overwrite arrives typed, with the files.
    super::failure::checkout_tree_tracked(repo, commit.tree()?.as_object(), |cb| {
        if force {
            cb.force();
        } else {
            cb.safe();
        }
        wire_checkout_progress(cb, "checkout", progress);
    })?;
    repo.set_head(refname)?;
    Ok(())
}

/// Force the workdir+index to `commit`'s tree and detach HEAD at it
/// (`git checkout --detach`; shared with the bisect engine's probe moves
/// and the history panel's "checkout commit" action). Workdir progress
/// flows through `progress` (phase `"checkout"`; bisect passes a no-op).
pub(crate) fn checkout_detached(
    repo: &Repository,
    commit: &git2::Commit<'_>,
    progress: &mut dyn FnMut(CheckoutProgress),
) -> EngineResult<()> {
    super::failure::checkout_tree_tracked(repo, commit.as_object(), |checkout| {
        checkout.force();
        wire_checkout_progress(checkout, "checkout", progress);
    })?;
    repo.set_head_detached(commit.id())?;
    Ok(())
}

impl Libgit2Engine {
    pub(crate) fn branches_impl(&self, repo: &Repository) -> EngineResult<Vec<BranchInfo>> {
        let mut out = Vec::new();
        for entry in repo.branches(Some(BranchType::Local))? {
            let (branch, _) = entry?;
            let Some(name) = branch.name().ok().flatten().map(str::to_owned) else {
                continue; // non-UTF-8 branch name; log decorations still show it
            };
            let oid = branch.get().target();
            let (upstream, gone, ahead, behind) = upstream_info(repo, &branch, oid)?;
            out.push(BranchInfo {
                sha: oid.map(|o| o.to_string()).unwrap_or_default(),
                is_head: branch.is_head(),
                name,
                upstream,
                ahead,
                behind,
                gone,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub(crate) fn branch_create_impl(
        &self,
        repo: &Repository,
        name: &str,
        from: Option<&str>,
        checkout: bool,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        let commit = match from {
            Some(spec) => resolve_commit(repo, spec)?,
            None => repo
                .head()
                .map_err(|_| {
                    EngineError::Invalid("cannot branch from an unborn HEAD".into())
                        .diagnosed(FailureKind::UnbornHead)
                })?
                .peel_to_commit()?,
        };
        let branch = repo
            .branch(name, &commit, false)
            .map_err(map_already_exists(name))?;
        if checkout {
            let refname = branch.get().name().unwrap_or_default().to_owned();
            checkout_branch_target(repo, &refname, &commit, false, progress)?;
        }
        Ok(())
    }

    pub(crate) fn branch_switch_impl(
        &self,
        repo: &Repository,
        name: &str,
        force: bool,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        let branch = repo.find_branch(name, BranchType::Local).map_err(|_| {
            EngineError::Invalid(format!("branch `{name}` not found"))
                .diagnosed(FailureKind::RefNotFound)
        })?;
        // Unborn targets carry no commit to check out.
        let commit = branch.get().peel_to_commit().map_err(|_| {
            EngineError::Invalid(format!(
                "branch `{name}` is unborn and cannot be checked out"
            ))
            .diagnosed(FailureKind::UnbornHead)
        })?;
        let refname = branch.get().name().unwrap_or_default().to_owned();
        checkout_branch_target(repo, &refname, &commit, force, progress)?;
        Ok(())
    }

    /// `git checkout --detach <sha>`: point HEAD at the commit itself.
    /// Callers snapshot a checkpoint first (the worktree is forced).
    pub(crate) fn commit_checkout_impl(
        &self,
        repo: &Repository,
        sha: &str,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<()> {
        let commit = resolve_commit(repo, sha)?;
        checkout_detached(repo, &commit, progress)?;
        Ok(())
    }

    pub(crate) fn branch_is_merged_impl(
        &self,
        repo: &Repository,
        name: &str,
        into: &str,
    ) -> EngineResult<bool> {
        let tip = local_branch_tip(repo, name)?;
        let base = resolve_commit(repo, into)?;
        match repo.merge_base(tip.id(), base.id()) {
            // Merged iff the branch tip is an ancestor of `into`.
            Ok(merge_base) => Ok(merge_base == tip.id()),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Merge base of two commitishes for the three-dot compare
    /// (`A...B` diffs merge-base(A,B) → B). Unrelated histories have no
    /// base: `Ok(None)`, not an error. `repo.merge_base` picks one base
    /// when a criss-cross history has several — git's `merge-base --all`
    /// would list them all, but the compare only anchors on one.
    pub(crate) fn merge_base_impl(
        &self,
        repo: &Repository,
        a: &str,
        b: &str,
    ) -> EngineResult<Option<String>> {
        let left = resolve_commit(repo, a)?;
        let right = resolve_commit(repo, b)?;
        match repo.merge_base(left.id(), right.id()) {
            Ok(base) => Ok(Some(base.to_string())),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn branch_delete_impl(
        &self,
        repo: &Repository,
        name: &str,
        force: bool,
    ) -> EngineResult<()> {
        let mut branch = repo.find_branch(name, BranchType::Local).map_err(|_| {
            EngineError::Invalid(format!("branch `{name}` not found"))
                .diagnosed(FailureKind::RefNotFound)
        })?;
        if branch.is_head() {
            return Err(EngineError::Invalid(format!(
                "cannot delete the current branch `{name}`; switch away first"
            ))
            .diagnosed(FailureKind::BranchCheckedOut));
        }
        // Git itself has no delete protection — the merged check is our guard
        // (`git branch -d` semantics); force bypasses it (`-D`).
        if !force && !self.branch_is_merged_impl(repo, name, "HEAD")? {
            return Err(EngineError::Invalid(format!(
                "branch `{name}` is not fully merged into HEAD; delete with force to bypass"
            ))
            .diagnosed(FailureKind::BranchNotMerged));
        }
        // SAFETY NET (M12): park the tip under a hidden trash ref
        // (`refs/mygitui/trash/<id>`) BEFORE the branch ref goes away, so a
        // mistaken delete stays recoverable from the Health panel. A failed
        // trash write aborts the delete (deleting while unrecoverable is
        // worse than not deleting).
        if let Some(oid) = branch.get().target() {
            super::trash::trash_create(repo, name, &oid.to_string())?;
        }
        branch.delete()?;
        Ok(())
    }

    pub(crate) fn branch_rename_impl(
        &self,
        repo: &Repository,
        old: &str,
        new: &str,
    ) -> EngineResult<()> {
        let mut branch = repo
            .find_branch(old, BranchType::Local)
            .map_err(|_| EngineError::Invalid(format!("branch `{old}` not found")))?;
        let was_head = branch.is_head();
        branch.rename(new, false).map_err(map_already_exists(new))?;
        if was_head {
            repo.set_head(&format!("refs/heads/{new}"))?;
        }
        Ok(())
    }

    pub(crate) fn tag_create_impl(
        &self,
        repo: &Repository,
        name: &str,
        target: Option<&str>,
        message: Option<&str>,
    ) -> EngineResult<()> {
        let target_obj = match target {
            Some(spec) => repo
                .revparse_single(spec)
                .map_err(|e| EngineError::Invalid(format!("cannot resolve `{spec}`: {e}")))?,
            None => repo
                .head()
                .map_err(|_| {
                    EngineError::Invalid("cannot tag an unborn HEAD".into())
                        .diagnosed(FailureKind::UnbornHead)
                })?
                .peel_to_commit()?
                .as_object()
                .clone(),
        };
        match message.map(str::trim).filter(|m| !m.is_empty()) {
            Some(msg) => {
                let tagger = repo.signature().map_err(|e| {
                    EngineError::Invalid(format!("no tagger identity configured: {e}"))
                        .diagnosed(FailureKind::IdentityMissing)
                })?;
                repo.tag(name, &target_obj, &tagger, msg, false)
                    .map_err(map_already_exists(name))?;
            }
            None => {
                repo.tag_lightweight(name, &target_obj, false)
                    .map_err(map_already_exists(name))?;
            }
        }
        Ok(())
    }

    pub(crate) fn tag_delete_impl(&self, repo: &Repository, name: &str) -> EngineResult<()> {
        repo.tag_delete(name).map_err(|e| match e.code() {
            git2::ErrorCode::NotFound => EngineError::Invalid(format!("tag `{name}` not found")),
            _ => e.into(),
        })
    }

    pub(crate) fn tags_impl(&self, repo: &Repository) -> EngineResult<Vec<TagInfo>> {
        let mut out = Vec::new();
        for entry in repo.references_glob("refs/tags/*")? {
            let reference = entry?;
            let Ok(full) = reference.name().map(str::to_owned) else {
                continue;
            };
            let name = full.strip_prefix("refs/tags/").unwrap_or(&full).to_owned();
            let Some(oid) = reference.target() else {
                continue; // symbolic tag chain; skip (git rare)
            };
            // Single ODB lookup per tag: inspect the object kind directly
            // instead of peeling to Tag, peeling to Commit, and calling
            // find_tag separately.
            let obj = repo.find_object(oid, None)?;
            let (annotated, target, tagger, message) = match obj.kind() {
                Some(git2::ObjectType::Tag) => {
                    let tag = obj.into_tag().expect("kind checked as Tag");
                    let target_oid = if tag.target_type() == Some(git2::ObjectType::Commit) {
                        tag.target_id()
                    } else {
                        tag.as_object().peel_to_commit()?.id()
                    };
                    let tagger = tag.tagger().map(|sig| GitSignature {
                        name: sig.name().unwrap_or_default().to_owned(),
                        email: sig.email().unwrap_or_default().to_owned(),
                        time: sig.when().seconds(),
                        offset_minutes: sig.when().offset_minutes(),
                    });
                    let message = tag
                        .message()
                        .ok()
                        .flatten()
                        .map(|m| m.trim_end().to_owned());
                    (true, target_oid.to_string(), tagger, message)
                }
                Some(git2::ObjectType::Commit) => (false, oid.to_string(), None, None),
                _ => {
                    // Non-commit lightweight tag (e.g. pointing at a tree/blob):
                    // preserve the peel_to_commit error path.
                    let target = obj.peel_to_commit()?.id().to_string();
                    (false, target, None, None)
                }
            };
            out.push(TagInfo {
                name,
                sha: oid.to_string(),
                target,
                annotated,
                tagger,
                message,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub(crate) fn remote_branches_impl(
        &self,
        repo: &Repository,
    ) -> EngineResult<Vec<RemoteBranchInfo>> {
        // Reverse map: remote-tracking name -> local branch tracking it.
        let mut tracked_by: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for entry in repo.branches(Some(BranchType::Local))? {
            let (branch, _) = entry?;
            let Some(local) = branch.name().ok().flatten().map(str::to_owned) else {
                continue;
            };
            if let Ok(up) = branch.upstream() {
                if let Ok(full) = up.get().name().map(str::to_owned) {
                    tracked_by.insert(full, local);
                }
            }
        }
        let mut out = Vec::new();
        for entry in repo.branches(Some(BranchType::Remote))? {
            let (branch, _) = entry?;
            // Remote branch names include the remote prefix; skip HEAD refs.
            let Some(short) = branch.name().ok().flatten().map(str::to_owned) else {
                continue;
            };
            if short.ends_with("/HEAD") {
                continue;
            }
            let (remote, name) = short.split_once('/').unwrap_or((&short, ""));
            let sha = branch
                .get()
                .target()
                .map(|o| o.to_string())
                .unwrap_or_default();
            // Remote branch names are shorthands ("origin/main"); the map
            // from the local scan is keyed by the full ref.
            let full = format!("refs/remotes/{short}");
            out.push(RemoteBranchInfo {
                remote: remote.to_owned(),
                name: name.to_owned(),
                sha,
                tracked_by: tracked_by.get(&full).cloned(),
            });
        }
        out.sort_by(|a, b| (&a.remote, &a.name).cmp(&(&b.remote, &b.name)));
        Ok(out)
    }

    /// `git switch <name>` from a remote branch: create the local branch at
    /// the tracking tip with upstream configured, then check it out.
    pub(crate) fn branch_checkout_remote_impl(
        &self,
        repo: &Repository,
        remote: &str,
        name: &str,
        new_local: Option<&str>,
        progress: &mut dyn FnMut(CheckoutProgress),
    ) -> EngineResult<String> {
        let local_name = new_local.unwrap_or(name);
        create_branch_at_tracking(repo, remote, name, local_name)?;
        let tracking = repo
            .find_reference(&format!("refs/remotes/{remote}/{name}"))?
            .peel_to_commit()?;
        let refname = format!("refs/heads/{local_name}");
        checkout_branch_target(repo, &refname, &tracking, false, progress)?;
        Ok(local_name.to_owned())
    }
}

/// Create the local branch at the remote-tracking tip with upstream
/// configured — NO checkout. Shared by `branch_checkout_remote` (which then
/// checks the branch out in the current worktree) and `worktree_add`'s
/// `from_remote` lane (which puts the worktree on it instead). Returns the
/// local branch name.
pub(crate) fn create_branch_at_tracking(
    repo: &Repository,
    remote: &str,
    name: &str,
    local_name: &str,
) -> EngineResult<String> {
    let tracking_ref = format!("refs/remotes/{remote}/{name}");
    let tracking = repo
        .find_reference(&tracking_ref)
        .map_err(|_| EngineError::Invalid(format!("remote branch `{remote}/{name}` not found")))?;
    let commit = tracking.peel_to_commit()?;
    if repo.find_branch(local_name, BranchType::Local).is_ok() {
        return Err(EngineError::Invalid(format!(
            "branch `{local_name}` already exists; switch to it or pick another name"
        )));
    }
    let mut branch = repo.branch(local_name, &commit, false)?;
    branch.set_upstream(Some(&format!("{remote}/{name}")))?;
    Ok(local_name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_repo(tag: &str) -> (PathBuf, Repository) {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-branches-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let repo = Repository::init(&dir).expect("init repo");
        (dir, repo)
    }

    #[test]
    fn tags_impl_handles_lightweight_annotated_and_nested_tags() {
        let (dir, repo) = temp_repo("tags-kinds");
        let sig = git2::Signature::now("Tester", "tester@example.com").unwrap();
        let tree_oid = repo.treebuilder(None).unwrap().write().unwrap();
        let commit_oid = {
            let tree = repo.find_tree(tree_oid).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap()
        };
        let (ann_oid, nested_oid) = {
            let commit_obj = repo.find_object(commit_oid, None).unwrap();
            // Lightweight tag pointing directly at the commit.
            repo.tag_lightweight("v0.1-light", &commit_obj, false)
                .unwrap();
            // Annotated tag pointing at the commit.
            let ann_oid = repo
                .tag("v0.2-ann", &commit_obj, &sig, "release 0.2\n\n", false)
                .unwrap();
            // Nested annotated tag pointing at the annotated tag object.
            let ann_obj = repo.find_object(ann_oid, None).unwrap();
            let nested_oid = repo
                .tag("v0.3-nested", &ann_obj, &sig, "nested tag\n", false)
                .unwrap();
            (ann_oid, nested_oid)
        };

        let engine = Libgit2Engine::new();
        let tags = engine.tags_impl(&repo).unwrap();
        assert_eq!(tags.len(), 3);

        assert_eq!(tags[0].name, "v0.1-light");
        assert!(!tags[0].annotated);
        assert_eq!(tags[0].sha, commit_oid.to_string());
        assert_eq!(tags[0].target, commit_oid.to_string());
        assert!(tags[0].tagger.is_none());
        assert!(tags[0].message.is_none());

        assert_eq!(tags[1].name, "v0.2-ann");
        assert!(tags[1].annotated);
        assert_eq!(tags[1].sha, ann_oid.to_string());
        assert_eq!(tags[1].target, commit_oid.to_string());
        assert_eq!(
            tags[1].tagger.as_ref().map(|t| t.name.as_str()),
            Some("Tester")
        );
        assert_eq!(tags[1].message.as_deref(), Some("release 0.2"));

        assert_eq!(tags[2].name, "v0.3-nested");
        assert!(tags[2].annotated);
        assert_eq!(tags[2].sha, nested_oid.to_string());
        assert_eq!(tags[2].target, commit_oid.to_string());
        assert_eq!(tags[2].message.as_deref(), Some("nested tag"));

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
