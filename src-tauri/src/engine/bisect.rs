//! Bisect (lane M10): binary search over history for the first bad commit.
//!
//! State lives at `<gitdir>/mygitui/bisect.json` (its presence = an active
//! bisect), mirroring the rebase engine's persistence model. The candidate
//! set is `revwalk(bad, hide good + skipped)`; each `bisect_mark` checks out
//! the midpoint of the remaining candidates (`git bisect` semantics for a
//! linear first-bad search — parents-only, not the full DAG median, which
//! matches git's default approximation closely and is deterministic).
//!
//! Pure candidate/midpoint logic is separated for unit testing.

use serde::{Deserialize, Serialize};

use git2::{Oid, Repository, Sort};

use super::branches::checkout_detached;
use super::git_engine::{EngineError, EngineResult};
use super::libgit2::Libgit2Engine;
use super::types::{BisectLogEntry, BisectState};

/// Persisted bisect state (schema in the module docs).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BisectFileState {
    /// Bad tip (search starts here).
    bad: String,
    /// Known-good commit (exclusive floor). Empty string = no good yet
    /// (candidates = whole history of `bad`).
    good: String,
    /// Skipped commit shas (excluded from candidates).
    skipped: Vec<String>,
    /// HEAD sha when the bisect started — the reset target.
    orig_head: String,
    /// Full branch ref HEAD pointed at when the bisect started.
    orig_branch: Option<String>,
    /// Mark history, oldest first. Old files (pre-M12) lack the field:
    /// `serde(default)` loads them with an empty log.
    #[serde(default)]
    log: Vec<BisectLogEntry>,
}

fn state_path(repo: &Repository) -> std::path::PathBuf {
    repo.path().join("mygitui").join("bisect.json")
}

/// Archive of the last finished bisect (written by `bisect_reset`), so the
/// UI can still show the mark history after the search is over.
fn archive_path(repo: &Repository) -> std::path::PathBuf {
    repo.path().join("mygitui").join("bisect-last.json")
}

fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `"good" | "bad" | "skip"` — the persisted/public mark spelling.
fn mark_name(mark: super::types::BisectMark) -> &'static str {
    match mark {
        super::types::BisectMark::Good => "good",
        super::types::BisectMark::Bad => "bad",
        super::types::BisectMark::Skip => "skip",
    }
}

fn load_state(repo: &Repository) -> EngineResult<Option<BisectFileState>> {
    let path = state_path(repo);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| EngineError::Invalid(format!("corrupt mygitui/bisect.json: {e}")))
}

fn save_state(repo: &Repository, st: &BisectFileState) -> EngineResult<()> {
    std::fs::create_dir_all(repo.path().join("mygitui"))?;
    let json = serde_json::to_string_pretty(st)
        .map_err(|e| EngineError::Invalid(format!("cannot serialize bisect state: {e}")))?;
    std::fs::write(state_path(repo), json)?;
    Ok(())
}

fn remove_state(repo: &Repository) {
    let _ = std::fs::remove_file(state_path(repo));
}

/// Candidate oids: first-parent walk from `bad`, stopping at `good` (and at
/// any skipped commit's boundary), oldest-first. Pure (operates on oids).
fn candidates_between(
    repo: &Repository,
    bad: Oid,
    good: Option<Oid>,
    skipped: &[String],
) -> EngineResult<Vec<Oid>> {
    let skip_oids: Vec<Oid> = skipped
        .iter()
        .filter_map(|s| Oid::from_str(s).ok())
        .collect();
    let mut walk = repo.revwalk()?;
    walk.set_sorting(Sort::REVERSE | Sort::TOPOLOGICAL)?;
    walk.push(bad)?;
    if let Some(good) = good {
        walk.hide(good)?;
    }
    for s in &skip_oids {
        walk.hide(*s)?;
    }
    Ok(walk.filter_map(Result::ok).collect())
}

/// Midpoint commit of the remaining candidates (git bisect's probe).
fn midpoint<'r>(repo: &'r Repository, candidates: &[Oid]) -> EngineResult<git2::Commit<'r>> {
    let mid = candidates
        .get(candidates.len() / 2)
        .ok_or_else(|| EngineError::Invalid("no candidates left to probe".into()))?;
    Ok(repo.find_commit(*mid)?)
}

fn to_public_with_remaining(
    repo: &Repository,
    st: &BisectFileState,
    remaining: usize,
) -> BisectState {
    // The mark log travels with the state; the (inactive) caller-facing
    // struct carries it so the banner can show progress so far.
    BisectState {
        active: true,
        bad: st.bad.clone(),
        good: if st.good.is_empty() {
            None
        } else {
            Some(st.good.clone())
        },
        current: repo
            .head()
            .ok()
            .and_then(|h| h.target())
            .map(|o| o.to_string()),
        remaining,
        skipped: st.skipped.clone(),
        orig_head: st.orig_head.clone(),
        orig_branch: st.orig_branch.clone(),
        log: st.log.clone(),
    }
}

fn to_public(repo: &Repository, st: &BisectFileState) -> EngineResult<BisectState> {
    let bad = Oid::from_str(&st.bad)
        .map_err(|e| EngineError::Invalid(format!("corrupt bisect bad tip: {e}")))?;
    let good = if st.good.is_empty() {
        None
    } else {
        Some(
            Oid::from_str(&st.good)
                .map_err(|e| EngineError::Invalid(format!("corrupt bisect good commit: {e}")))?,
        )
    };
    // Untested probes: the walk from bad minus the (already known-bad) tip
    // itself. 0 ⇒ `bad` is the first bad commit.
    let remaining = probe_candidates(repo, bad, good, &st.skipped)?.len();
    Ok(to_public_with_remaining(repo, st, remaining))
}

/// Probe selection: midpoint of the walk MINUS the bad tip (the known-bad
/// commit is never re-probed). Empty slice = the search is over.
fn probe_candidates(
    repo: &Repository,
    bad: Oid,
    good: Option<Oid>,
    skipped: &[String],
) -> EngineResult<Vec<Oid>> {
    Ok(candidates_between(repo, bad, good, skipped)?
        .into_iter()
        .filter(|oid| *oid != bad)
        .collect())
}

impl Libgit2Engine {
    pub(crate) fn bisect_start_impl(
        &self,
        repo: &Repository,
        bad: Option<&str>,
        good: Option<&str>,
    ) -> EngineResult<BisectState> {
        if load_state(repo)?.is_some() {
            return Err(EngineError::Invalid(
                "a bisect is already in progress; reset it first".into(),
            ));
        }
        let bad_commit = match bad {
            Some(spec) => resolve_commit(repo, spec)?,
            None => head_commit(repo)?,
        };
        let good_commit = match good {
            Some(spec) => Some(resolve_commit(repo, spec)?),
            None => None,
        };
        if let (Some(good), bad) = (&good_commit, bad_commit.id()) {
            if good.id() == bad {
                return Err(EngineError::Invalid(
                    "good and bad are the same commit".into(),
                ));
            }
        }

        // Record the starting good/bad the user gave us (explicit arguments
        // only; an implicit bad = HEAD is not a "mark").
        let now = unix_secs();
        let mut log = Vec::new();
        if bad.is_some() {
            log.push(BisectLogEntry {
                mark: "bad".into(),
                sha: bad_commit.id().to_string(),
                at: now,
            });
        }
        if let Some(good) = &good_commit {
            log.push(BisectLogEntry {
                mark: "good".into(),
                sha: good.id().to_string(),
                at: now,
            });
        }

        let st = BisectFileState {
            bad: bad_commit.id().to_string(),
            good: good_commit
                .as_ref()
                .map(|c| c.id().to_string())
                .unwrap_or_default(),
            skipped: Vec::new(),
            orig_head: head_commit(repo)?.id().to_string(),
            orig_branch: repo
                .find_reference("HEAD")
                .ok()
                .and_then(|head| head.symbolic_target().ok().flatten().map(str::to_owned)),
            log,
        };
        save_state(repo, &st)?;

        // Probe the midpoint right away (no candidates without a good bound
        // → probe the bad tip itself). Reuse `candidates.len()` so we don't
        // run the full revwalk a second time inside `to_public`.
        let candidates = probe_candidates(repo, bad_commit.id(), good_commit.map(|c| c.id()), &[])?;
        let remaining = candidates.len();
        let probe = if candidates.is_empty() {
            bad_commit
        } else {
            midpoint(repo, &candidates)?
        };
        checkout_detached(repo, &probe, &mut |_| {})?;
        Ok(to_public_with_remaining(repo, &st, remaining))
    }

    pub(crate) fn bisect_state_impl(&self, repo: &Repository) -> EngineResult<BisectState> {
        match load_state(repo)? {
            Some(st) => to_public(repo, &st),
            None => Ok(BisectState {
                active: false,
                bad: String::new(),
                good: None,
                current: None,
                remaining: 0,
                skipped: Vec::new(),
                orig_head: String::new(),
                orig_branch: None,
                log: Vec::new(),
            }),
        }
    }

    /// Marks the checked-out probe `good` / `bad` / `skip` and checks out
    /// the next candidate. `first_bad` is returned when exactly one
    /// candidate remains (the caller toasts it; the bisect stays active
    /// until `bisect_reset` so the user can inspect).
    pub(crate) fn bisect_mark_impl(
        &self,
        repo: &Repository,
        mark: super::types::BisectMark,
    ) -> EngineResult<BisectState> {
        let mut st = load_state(repo)?.ok_or_else(|| {
            EngineError::Invalid("no bisect in progress (mygitui/bisect.json missing)".into())
        })?;
        let current = head_commit(repo)?;

        match mark {
            super::types::BisectMark::Good => st.good = current.id().to_string(),
            super::types::BisectMark::Bad => {
                st.bad = current.id().to_string();
            }
            super::types::BisectMark::Skip => {
                if !st.skipped.contains(&current.id().to_string()) {
                    st.skipped.push(current.id().to_string());
                }
            }
        }
        st.log.push(BisectLogEntry {
            mark: mark_name(mark).to_string(),
            sha: current.id().to_string(),
            at: unix_secs(),
        });
        save_state(repo, &st)?;

        // Next probe: midpoint of what is left.
        let bad = Oid::from_str(&st.bad)
            .map_err(|e| EngineError::Invalid(format!("corrupt bisect bad tip: {e}")))?;
        let good = if st.good.is_empty() {
            None
        } else {
            Some(
                Oid::from_str(&st.good)
                    .map_err(|e| EngineError::Invalid(format!("corrupt bisect good: {e}")))?,
            )
        };
        let candidates = probe_candidates(repo, bad, good, &st.skipped)?;
        let remaining = candidates.len();
        if candidates.is_empty() {
            return Ok(to_public_with_remaining(repo, &st, 0)); // done — `bad` is the first bad commit
        }
        let probe = midpoint(repo, &candidates)?;
        if probe.id() != current.id() {
            checkout_detached(repo, &probe, &mut |_| {})?;
        }
        Ok(to_public_with_remaining(repo, &st, remaining))
    }

    pub(crate) fn bisect_reset_impl(&self, repo: &Repository) -> EngineResult<()> {
        let st = load_state(repo)?.ok_or_else(|| {
            EngineError::Invalid("no bisect in progress (mygitui/bisect.json missing)".into())
        })?;
        let orig = repo.find_commit(
            Oid::from_str(&st.orig_head)
                .map_err(|e| EngineError::Invalid(format!("corrupt bisect orig_head: {e}")))?,
        )?;
        // Restore worktree+index directly from `orig` and update HEAD once
        // instead of writing `.git/HEAD` three times through `checkout_detached`.
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        repo.checkout_tree(orig.as_object(), Some(&mut checkout))?;
        if let Some(branch) = st.orig_branch.as_deref() {
            repo.set_head(branch)?;
        } else {
            repo.set_head_detached(orig.id())?;
        }
        remove_state(repo);
        // Archive the finished run (state + final log) so `bisect_log` can
        // still answer after the reset; best-effort — a failed archive write
        // must not fail the reset itself (the mygitui/ dir already exists,
        // the state file lived there).
        if let Ok(json) = serde_json::to_string_pretty(&st) {
            let _ = std::fs::write(archive_path(repo), json);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// M12: mark history (`bisect_log`)
// ---------------------------------------------------------------------------

impl Libgit2Engine {
    /// Mark history of the live bisect; once no live state remains, the
    /// archive written by `bisect_reset` (`mygitui/bisect-last.json`).
    /// Empty when this repo never ran a bisect (or predates the log field).
    ///
    /// WIRING NOTE (M2-lane convention): the crate's single
    /// `impl GitEngineM12 for Libgit2Engine` lives in trash.rs (Rust
    /// coherence); its `bisect_log` forwards here.
    pub(crate) fn bisect_log_impl(&self, repo: &Repository) -> EngineResult<Vec<BisectLogEntry>> {
        if let Some(st) = load_state(repo)? {
            return Ok(st.log);
        }
        let path = archive_path(repo);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = std::fs::read_to_string(&path)?;
        let st: BisectFileState = serde_json::from_str(&text)
            .map_err(|e| EngineError::Invalid(format!("corrupt mygitui/bisect-last.json: {e}")))?;
        Ok(st.log)
    }
}

fn resolve_commit<'r>(repo: &'r Repository, spec: &str) -> EngineResult<git2::Commit<'r>> {
    let obj = repo
        .revparse_single(spec)
        .map_err(|e| EngineError::Invalid(format!("cannot resolve `{spec}`: {e}")))?;
    obj.peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("`{spec}` is not a commit: {e}")))
}

fn head_commit(repo: &Repository) -> EngineResult<git2::Commit<'_>> {
    repo.head()
        .map_err(|_| EngineError::Invalid("HEAD is unborn".into()))?
        .peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("HEAD is not a commit: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::BisectMark;

    fn linear_repo(tag: &str, count: usize) -> (std::path::PathBuf, Repository, Vec<String>) {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-bisect-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::init(&dir).unwrap();
        let sig = git2::Signature::now("t", "t@example.test").unwrap();
        let mut shas = Vec::with_capacity(count);
        let mut parent: Option<Oid> = None;
        for i in 0..count {
            std::fs::write(dir.join("n.txt"), format!("{i}\n")).unwrap();
            let mut idx = repo.index().unwrap();
            idx.add_path(std::path::Path::new("n.txt")).unwrap();
            idx.write().unwrap();
            let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
            let parents: Vec<git2::Commit> = parent
                .map(|o| repo.find_commit(o).unwrap())
                .into_iter()
                .collect();
            let refs: Vec<&git2::Commit> = parents.iter().collect();
            let oid = repo
                .commit(Some("HEAD"), &sig, &sig, &format!("c{i}"), &tree, &refs)
                .unwrap();
            parent = Some(oid);
            shas.push(oid.to_string());
        }
        (dir, repo, shas)
    }

    #[test]
    fn start_and_mark_remaining_matches_to_public_and_reset_restores_branch() {
        let (dir, repo, shas) = linear_repo("branch", 6);
        let engine = Libgit2Engine::new();

        let started = engine
            .bisect_start_impl(&repo, Some(&shas[5]), Some(&shas[0]))
            .unwrap();
        let queried = engine.bisect_state_impl(&repo).unwrap();
        assert_eq!(started.remaining, queried.remaining);
        assert_eq!(started.current, queried.current);
        assert_eq!(started.bad, queried.bad);
        assert_eq!(started.good, queried.good);

        let after_mark = engine.bisect_mark_impl(&repo, BisectMark::Good).unwrap();
        let queried_after = engine.bisect_state_impl(&repo).unwrap();
        assert_eq!(after_mark.remaining, queried_after.remaining);
        assert_eq!(after_mark.current, queried_after.current);

        engine.bisect_reset_impl(&repo).unwrap();
        assert!(!repo.head_detached().unwrap(), "re-attached to branch");
        assert_eq!(repo.head().unwrap().target().unwrap().to_string(), shas[5]);
        assert_eq!(
            std::fs::read_to_string(dir.join("n.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "5\n"
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_restores_detached_orig_head() {
        let (dir, repo, shas) = linear_repo("detached", 4);
        let orig_oid = Oid::from_str(&shas[3]).unwrap();
        repo.set_head_detached(orig_oid).unwrap();

        let engine = Libgit2Engine::new();
        engine
            .bisect_start_impl(&repo, Some(&shas[3]), Some(&shas[0]))
            .unwrap();
        engine.bisect_reset_impl(&repo).unwrap();

        assert!(repo.head_detached().unwrap(), "remains detached");
        assert_eq!(repo.head().unwrap().target().unwrap().to_string(), shas[3]);
        assert_eq!(
            std::fs::read_to_string(dir.join("n.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "3\n"
        );

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
