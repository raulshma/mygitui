//! Contribution statistics — M7 lane I1.
//!
//! Two read-only rollups over the full commit graph, sharing one revwalk:
//!
//! - [`Libgit2Engine::commit_activity_impl`] buckets commits per local day
//!   ("YYYY-MM-DD") for the contribution heatmap; an optional `author`
//!   substring filters by author name OR email (case-insensitive).
//! - [`Libgit2Engine::contributor_stats_impl`] groups the same walk by
//!   author identity (exact name+email pair) into per-contributor counts
//!   and active ranges.
//!
//! Semantics shared by both:
//! - The walk covers every commit reachable from a branch, remote branch,
//!   tag, or HEAD. Internal namespaces (`refs/mygitui/*`, e.g. checkpoint
//!   snapshots) are deliberately NOT pushed — their synthetic commits must
//!   not count as user activity. The revwalk dedupes shared history, so a
//!   commit reachable from several refs counts once.
//! - Buckets use the COMMITTER timestamp plus its recorded UTC offset (the
//!   "local date" the commit was made in); identity/filtering uses the
//!   AUTHOR signature. This mirrors `git shortlog`/`git log --since`
//!   conventions closely enough for a heatmap while staying deterministic.
//! - The window is `[now - max_days, now]` against the committer time.
//! - The walk is capped at [`MAX_WALK_COMMITS`] commits (defensive bound
//!   for huge monorepos; the cap applies per call, before filtering).
//!
//! M2-lane convention: inherent `*_impl` methods on `Libgit2Engine`; the
//! IPC commands in `crate::ipc::log` call them directly.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use git2::{ErrorCode, Repository, Sort};
use serde::Serialize;
use ts_rs::TS;

use super::git_engine::EngineResult;
use super::libgit2::Libgit2Engine;

/// Hard cap on commits walked per stats call (contracts.md M7).
const MAX_WALK_COMMITS: usize = 100_000;

/// Seconds in a day.
const DAY_SECS: i64 = 86_400;

/// Days offset of the Unix epoch from the civil date 1970-01-01 (zero).
const EPOCH_SHIFT: i64 = 719_468;

/// Commits per local day (`commit_activity` reply; contracts.md M7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct DayCount {
    /// Committer local date, "YYYY-MM-DD".
    pub day: String,
    /// Commits bucketed on that day.
    pub count: u32,
}

/// One author identity aggregated over the window (`contributor_stats`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct Contributor {
    /// Author name (verbatim from the commit signature).
    pub name: String,
    /// Author email (verbatim from the commit signature).
    pub email: String,
    /// Commits by this identity inside the window.
    pub count: u32,
    /// First active day (committer local date, "YYYY-MM-DD").
    pub first_day: String,
    /// Last active day (committer local date, "YYYY-MM-DD").
    pub last_day: String,
}

impl Libgit2Engine {
    /// Commits per local day inside the window, day ascending; days with
    /// zero commits are omitted. `author` (when non-blank) is a
    /// case-insensitive substring matched against the author name OR email.
    pub(crate) fn commit_activity_impl(
        &self,
        repo: &Repository,
        max_days: u32,
        author: Option<&str>,
    ) -> EngineResult<Vec<DayCount>> {
        // Key by `i64` day number during the walk so we format each unique
        // "YYYY-MM-DD" string once instead of once per commit.
        let mut counts: HashMap<i64, u32> = HashMap::new();
        for_each_commit_in_window(repo, max_days, author, |commit| {
            *counts.entry(local_day_number(commit)).or_default() += 1;
        })?;
        let mut out: Vec<DayCount> = counts
            .into_iter()
            .map(|(day, count)| DayCount {
                day: day_string(day),
                count,
            })
            .collect();
        out.sort_by(|a, b| a.day.cmp(&b.day));
        Ok(out)
    }

    /// Per-author rollups inside the window, count descending (ties broken
    /// by name, then email, for deterministic output). Identity is the
    /// exact `(name, email)` pair — no case folding, no mailmap.
    pub(crate) fn contributor_stats_impl(
        &self,
        repo: &Repository,
        max_days: u32,
    ) -> EngineResult<Vec<Contributor>> {
        struct Rollup {
            count: u32,
            first: i64,
            last: i64,
        }
        // Two-level map keyed by borrowed `&str` on lookup (`name -> email ->
        // Rollup`) so repeat commits by an already-seen author perform zero
        // String allocations.
        let mut rollups: HashMap<String, HashMap<String, Rollup>> = HashMap::new();
        for_each_commit_in_window(repo, max_days, None, |commit| {
            let author = commit.author();
            let name = author.name().unwrap_or_default();
            let email = author.email().unwrap_or_default();
            let day = local_day_number(commit);
            if let Some(by_email) = rollups.get_mut(name) {
                if let Some(entry) = by_email.get_mut(email) {
                    entry.count += 1;
                    entry.first = entry.first.min(day);
                    entry.last = entry.last.max(day);
                    return;
                }
                by_email.insert(
                    email.to_owned(),
                    Rollup {
                        count: 1,
                        first: day,
                        last: day,
                    },
                );
                return;
            }
            let mut by_email = HashMap::new();
            by_email.insert(
                email.to_owned(),
                Rollup {
                    count: 1,
                    first: day,
                    last: day,
                },
            );
            rollups.insert(name.to_owned(), by_email);
        })?;
        let mut out: Vec<Contributor> = Vec::new();
        for (name, by_email) in rollups {
            let mut iter = by_email.into_iter();
            if let Some((first_email, first_r)) = iter.next() {
                for (email, r) in iter {
                    out.push(Contributor {
                        name: name.clone(),
                        email,
                        count: r.count,
                        first_day: day_string(r.first),
                        last_day: day_string(r.last),
                    });
                }
                out.push(Contributor {
                    name,
                    email: first_email,
                    count: first_r.count,
                    first_day: day_string(first_r.first),
                    last_day: day_string(first_r.last),
                });
            }
        }
        out.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.email.cmp(&b.email))
        });
        Ok(out)
    }
}

/// Runs `visit` for every commit reachable from a branch, remote branch,
/// tag, or HEAD (deduped by the revwalk), inside the `[now - max_days,
/// now]` committer-time window and matching the optional author substring.
/// The walk aborts at [`MAX_WALK_COMMITS`] commits.
fn for_each_commit_in_window(
    repo: &Repository,
    max_days: u32,
    author: Option<&str>,
    mut visit: impl FnMut(&git2::Commit<'_>),
) -> EngineResult<()> {
    let now = now_secs();
    let cutoff = now - i64::from(max_days) * DAY_SECS;
    // Case-insensitive substring over name or email; blank needle = no filter.
    let needle = author
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let mut walk = repo.revwalk()?;
    walk.set_sorting(Sort::TIME)?;
    // An unborn HEAD simply contributes nothing (an empty repo yields empty
    // stats); libgit2 reports it with a generic error code, so probe the
    // ref instead of pattern-matching the push error.
    if repo.head().is_ok() {
        walk.push_head()?;
    }
    // Explicit namespace pushes: internal `refs/mygitui/*` snapshots (and
    // any other exotic ref) must not count as user activity.
    for glob in ["refs/heads/*", "refs/remotes/*", "refs/tags/*"] {
        if let Err(err) = walk.push_glob(glob) {
            if err.code() != ErrorCode::NotFound {
                return Err(err.into());
            }
        }
    }

    let mut seen = 0usize;
    for oid in walk {
        seen += 1;
        if seen > MAX_WALK_COMMITS {
            break;
        }
        let Ok(oid) = oid else {
            continue; // unreachable/corrupt ref entry — skip, keep walking
        };
        let Ok(commit) = repo.find_commit(oid) else {
            continue; // shallow/grafted gap — skip
        };
        if commit.time().seconds() < cutoff {
            // Time-sorted walk: everything after this is older than the
            // window. `continue` (not `break`) stays correct even when
            // libgit2 interleaves equal timestamps across refs.
            continue;
        }
        if let Some(needle) = &needle {
            let author = commit.author();
            let name = author.name().unwrap_or_default().to_lowercase();
            let email = author.email().unwrap_or_default().to_lowercase();
            if !name.contains(needle) && !email.contains(needle) {
                continue;
            }
        }
        visit(&commit);
    }
    Ok(())
}

/// Committer local day as days-since-epoch (committer time + UTC offset).
fn local_day_number(commit: &git2::Commit<'_>) -> i64 {
    let time = commit.time();
    (time.seconds() + i64::from(time.offset_minutes()) * 60).div_euclid(DAY_SECS)
}

/// Formats days-since-epoch as a civil ISO date (Howard Hinnant's
/// `civil_from_days`; no chrono dependency). `pub(crate)` so the stats
/// tests derive expected buckets with the exact same math.
pub(crate) fn day_string(days_since_epoch: i64) -> String {
    let z = days_since_epoch + EPOCH_SHIFT;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whole seconds since the Unix epoch (UTC).
fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{day_string, now_secs, Libgit2Engine, DAY_SECS};

    #[test]
    fn day_string_formats_iso_dates() {
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(1), "1970-01-02");
        assert_eq!(day_string(31), "1970-02-01");
        assert_eq!(day_string(365), "1971-01-01");
        // 2024-01-01 (a leap year start) and 2025-01-01 after 366 days.
        assert_eq!(day_string(19_723), "2024-01-01");
        assert_eq!(day_string(19_723 + 366), "2025-01-01");
        assert_eq!(day_string(-1), "1969-12-31");
    }

    #[test]
    fn stats_group_by_day_and_two_level_author_identity() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-stats-opt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        let tree_id = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();

        let now = now_secs();
        let today = now - 60;
        let yesterday = now - DAY_SECS - 60;
        let add = |name: &str, email: &str, ts: i64, msg: &str, parent: Option<git2::Oid>| {
            let sig = git2::Signature::new(name, email, &git2::Time::new(ts, 0)).unwrap();
            let parents: Vec<git2::Commit> = parent
                .map(|o| repo.find_commit(o).unwrap())
                .into_iter()
                .collect();
            let refs: Vec<&git2::Commit> = parents.iter().collect();
            repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &refs)
                .unwrap()
        };

        // Same name with two distinct emails must stay distinct entries, while
        // repeated (name, email) commits aggregate count and first/last day.
        let c1 = add("Alice", "alice@one.test", yesterday, "c1", None);
        let c2 = add("Alice", "alice@one.test", today, "c2", Some(c1));
        let c3 = add("Alice", "alice@two.test", today, "c3", Some(c2));
        let _c4 = add("Bob", "bob@one.test", today, "c4", Some(c3));

        let engine = Libgit2Engine::new();
        let activity = engine.commit_activity_impl(&repo, 7, None).unwrap();
        assert_eq!(activity.len(), 2);
        assert_eq!(activity[0].day, day_string(yesterday.div_euclid(DAY_SECS)));
        assert_eq!(activity[0].count, 1);
        assert_eq!(activity[1].day, day_string(today.div_euclid(DAY_SECS)));
        assert_eq!(activity[1].count, 3);

        let contribs = engine.contributor_stats_impl(&repo, 7).unwrap();
        assert_eq!(contribs.len(), 3);
        // Count descending, tie-broken by name then email.
        assert_eq!(contribs[0].name, "Alice");
        assert_eq!(contribs[0].email, "alice@one.test");
        assert_eq!(contribs[0].count, 2);
        assert_eq!(
            contribs[0].first_day,
            day_string(yesterday.div_euclid(DAY_SECS))
        );
        assert_eq!(contribs[0].last_day, day_string(today.div_euclid(DAY_SECS)));

        assert_eq!(contribs[1].name, "Alice");
        assert_eq!(contribs[1].email, "alice@two.test");
        assert_eq!(contribs[1].count, 1);

        assert_eq!(contribs[2].name, "Bob");
        assert_eq!(contribs[2].email, "bob@one.test");
        assert_eq!(contribs[2].count, 1);

        drop(tree);
        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
