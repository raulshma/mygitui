//! Remote repo change polling: the remote twin of the local FS watcher.
//!
//! There is no inotify over SSH, so each remote repo runs a poll thread
//! that snapshots `git status --porcelain` + HEAD on a timer (default 5s,
//! per-device configurable) and, on change, bumps the repo generation and
//! emits `repo-changed` — the exact pipeline the local watcher feeds, so
//! every panel refreshes identically. `--no-optional-locks` (in
//! `engine::git_command`) keeps the poll from ever writing the device's
//! index.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tauri::Emitter;

use crate::engine::types::RepoId;
use crate::remote::engine::RemoteGitEngine;
use crate::watcher::{self, RepoChangedEvent};

/// Global pause flag: the FE flips it on `visibilitychange` (spec: polling
/// is "paused when tab hidden"). Paused pollers skip the probe execs but
/// keep their threads (and the last fingerprint) so resume is instant.
static POLL_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Pause/resume every remote repo poller (see [`POLL_PAUSED`]).
pub fn set_paused(paused: bool) {
    POLL_PAUSED.store(paused, Ordering::SeqCst);
}

/// Consecutive poll failures before the loop runs the ops' ensure/re-dial
/// path on the pooled session. Every exec already re-dials transparently,
/// but after repeated failures an explicit `ensure_connected` guarantees
/// the session heals (or reports Disconnected) instead of quietly failing
/// forever — the dial emits the same connecting/connected/disconnected
/// `device-status` transitions a user-triggered op would, so recovery is
/// visible without anything new on the wire.
const POLL_HEAL_AFTER_FAILURES: u32 = 3;

/// Failure backoff ceiling: an unreachable device's poller sleeps
/// `interval * 2^failures` (capped here) instead of hammering a dead
/// SSH exec + re-dial every `interval` forever. Success resets to the
/// plain cadence, so a healed device is noticed within one interval
/// of its return. 60 s matches the forge lanes' degraded cadence.
const POLL_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Sleep for one poll tick: `base` doubled per consecutive failure,
/// capped at [`POLL_BACKOFF_MAX`] (and never below `base`).
fn poll_sleep(base: Duration, consecutive_failures: u32) -> Duration {
    if consecutive_failures == 0 {
        return base;
    }
    let factor = 2u32.saturating_pow(consecutive_failures.min(10));
    (base * factor).min(POLL_BACKOFF_MAX).max(base)
}

/// Path-list ceiling, mirroring the local watcher's
/// [`crate::watcher`] batch cap: beyond this the event still fires, the
/// remaining paths are just not enumerated.
const MAX_POLL_PATHS: usize = 2000;

/// One poll tick's outcome, computed by [`poll_event`] — kept pure so the
/// fingerprint→event semantics are unit-testable without a device session.
#[derive(Debug, PartialEq, Eq)]
pub struct PollEvent {
    pub head_moved: bool,
    pub full: bool,
    pub paths: Vec<String>,
}

/// Compare this tick's fingerprint against the previous one.
///
/// Flag semantics mirror the local watcher (`watcher.rs`): `head_moved`
/// means HEAD changed, `full` means "resync blind" — which the poller only
/// asserts on its baseline tick. Worktree churn is NOT a `full` resync:
/// `full` feeds `isSignificant`, which restarts the history log stream and
/// reloads the refs caches, so stamping every file save `full: true` made
/// busy remote workdirs kill and restart the log walk every poll — the
/// eternal "Streaming…" spinner. The churned paths are parsed from the two
/// porcelain snapshots so targeted consumers (StatusPanel's submodule
/// reload) still see what changed.
/// Extract `# branch.head <name>` from `git status --porcelain=v2 --branch`
/// output so switching between two branches that point to the same commit
/// SHA still counts as `head_moved`.
fn porcelain_branch_head(status: &str) -> Option<&str> {
    for line in status.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            return Some(head.trim());
        }
        if !line.starts_with('#') {
            break;
        }
    }
    None
}

fn poll_event(last: Option<&(String, String)>, current: &(String, String)) -> PollEvent {
    let Some(last) = last else {
        // Baseline tick after repo open: one settling event, like the
        // watcher's initial flush.
        return PollEvent {
            head_moved: true,
            full: true,
            paths: Vec::new(),
        };
    };
    let head_moved =
        last.0 != current.0 || porcelain_branch_head(&last.1) != porcelain_branch_head(&current.1);
    if last.1 == current.1 {
        // HEAD-only movement (e.g. a commit with a clean tree): refs/HEAD
        // signal, no worktree paths to enumerate.
        return PollEvent {
            head_moved,
            full: false,
            paths: Vec::new(),
        };
    }
    let before: HashMap<String, String> = status_entries(&last.1).into_iter().collect();
    let after_entries = status_entries(&current.1);
    let after: HashMap<String, String> = after_entries.iter().cloned().collect();
    let mut paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (path, line) in &after_entries {
        if before.get(path) != Some(line) && seen.insert(path.clone()) {
            paths.push(path.clone());
            if paths.len() >= MAX_POLL_PATHS {
                break;
            }
        }
    }
    if paths.len() < MAX_POLL_PATHS {
        for (path, line) in &before {
            if after.get(path) != Some(line) && seen.insert(path.clone()) {
                paths.push(path.clone());
                if paths.len() >= MAX_POLL_PATHS {
                    break;
                }
            }
        }
    }
    PollEvent {
        head_moved,
        full: false,
        paths,
    }
}

/// `(path, raw line)` per status entry in a `status --porcelain=v2 --branch
/// -uall` snapshot (header lines dropped). The raw line doubles as the
/// entry's state fingerprint: a path whose line is unchanged between polls
/// did not churn.
fn status_entries(status: &str) -> Vec<(String, String)> {
    status
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .flat_map(|line| {
            status_entry_paths(line)
                .into_iter()
                .map(move |path| (path, line.to_string()))
        })
        .collect()
}

/// The changed path(s) of one porcelain-v2 entry line: `1` (7 fixed tokens
/// then path), `2` (8 fixed tokens then `path\torigPath` — the ORIG side is
/// reported too so a renamed directory entry still matches its old path),
/// `u` (9 fixed tokens then path), `?` (untracked, path only).
fn status_entry_paths(line: &str) -> Vec<String> {
    let Some((kind, rest)) = line.split_once(' ') else {
        return Vec::new();
    };
    let tail = match kind {
        "?" => Some(rest),
        "1" => nth_token(rest, 7),
        "2" => nth_token(rest, 8),
        "u" => nth_token(rest, 9),
        _ => None,
    };
    let Some(tail) = tail else {
        return Vec::new();
    };
    let mut paths: Vec<String> = tail
        .split('\t')
        .map(unquote_path)
        .filter(|p| !p.is_empty())
        .collect();
    paths.dedup();
    if kind == "2" && paths.len() == 2 {
        // Report both ends of the rename; consumers match either.
        return paths;
    }
    paths.into_iter().take(1).collect()
}

/// The remainder after `n` space-separated tokens (porcelain paths are the
/// tail and may themselves contain spaces).
fn nth_token(rest: &str, n: usize) -> Option<&str> {
    let mut parts = rest.splitn(n + 1, ' ');
    let _ = parts.nth(n.checked_sub(1)?);
    parts.next()
}

/// Best-effort unquote of a C-quoted porcelain path (`"weird\tname"`).
fn unquote_path(path: &str) -> String {
    let Some(inner) = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
        return path.to_string();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Wait for `interval` or until `stop` is signaled. Returns `true` if stop was
/// requested (including if already signaled), `false` if the interval elapsed.
fn wait_or_stop(stop: &(Mutex<bool>, Condvar), interval: Duration) -> bool {
    let (lock, cvar) = stop;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return true;
    }
    let (guard, _) = cvar
        .wait_timeout_while(guard, interval, |stopped| !*stopped)
        .unwrap_or_else(|e| e.into_inner());
    *guard
}

pub struct RepoPoller {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RepoPoller {
    /// Start polling one remote repo. The thread exits (and joins on drop)
    /// when the handle is dropped.
    pub fn start(
        repo_id: RepoId,
        generation: Arc<std::sync::atomic::AtomicU64>,
        engine: Arc<RemoteGitEngine>,
        interval: Duration,
        app: tauri::AppHandle,
    ) -> Result<Self, String> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_signal = stop.clone();
        let thread = std::thread::Builder::new()
            .name(format!("remote-poll-{}", repo_id.0))
            .spawn(move || {
                let mut last: Option<(String, String)> = None;
                let mut consecutive_failures: u32 = 0;
                loop {
                    if wait_or_stop(&stop_signal, poll_sleep(interval, consecutive_failures)) {
                        return;
                    }
                    if POLL_PAUSED.load(Ordering::SeqCst) {
                        continue; // tab hidden: skip the probe, keep sleeping
                    }
                    let fingerprint = engine.change_fingerprint();
                    match fingerprint {
                        Ok(Some(current)) => {
                            consecutive_failures = 0;
                            let changed = last.as_ref() != Some(&current);
                            if changed {
                                let event = poll_event(last.as_ref(), &current);
                                tracing::debug!(
                                    repo = %repo_id.0,
                                    head_moved = event.head_moved,
                                    full = event.full,
                                    paths = event.paths.len(),
                                    "remote repo changed (poll)"
                                );
                                generation.fetch_add(1, Ordering::Relaxed);
                                let batch = RepoChangedEvent {
                                    repo_id: repo_id.clone(),
                                    paths: event.paths,
                                    head_moved: event.head_moved,
                                    full: event.full,
                                };
                                if let Err(err) = app.emit(watcher::REPO_CHANGED_EVENT, &batch) {
                                    tracing::warn!(error = %err, "emit repo-changed failed");
                                }
                            }
                            last = Some(current);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            // Device unreachable: stay quiet, the session
                            // status broadcast covers the UX; keep the last
                            // fingerprint so a reconnect re-notifies.
                            consecutive_failures += 1;
                            tracing::debug!(repo = %repo_id.0, error = %err, "poll failed");
                            // Don't sit on a stale closed handle: after a
                            // few failures, run the same ensure/re-dial
                            // path the ops use so the pooled session heals
                            // (and the FE sees the status transition).
                            if consecutive_failures >= POLL_HEAL_AFTER_FAILURES {
                                // Counter intentionally NOT reset: `poll_sleep`
                                // keeps backing off while the device stays
                                // unreachable; the heal runs again after the
                                // next failure streak at the backed-off cadence.
                                let session = engine.session.clone();
                                if let Err(heal_err) =
                                    tauri::async_runtime::block_on(session.ensure_connected())
                                {
                                    tracing::debug!(
                                        repo = %repo_id.0,
                                        error = %heal_err,
                                        "poll re-dial failed"
                                    );
                                }
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn poller: {e}"))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    pub fn stop(&mut self) {
        let (lock, cvar) = &*self.stop;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
        }
        cvar.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RepoPoller {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A realistic `status --porcelain=v2 --branch -uall` snapshot with
    /// every entry kind, headers, a space-bearing path and a quoted path.
    fn snapshot(head: &str, entries: &[&str]) -> (String, String) {
        let mut status = format!("# branch.oid {head}\n# branch.head main\n# branch.ab +0 -0\n");
        for entry in entries {
            status.push_str(entry);
            status.push('\n');
        }
        (head.to_string(), status)
    }

    #[test]
    fn baseline_tick_is_full_resync() {
        let current = snapshot("abc", &["1 .M N... 100644 100644 100644 abc def src/a.ts"]);
        let event = poll_event(None, &current);
        assert_eq!(
            event,
            PollEvent {
                head_moved: true,
                full: true,
                paths: Vec::new(),
            }
        );
    }

    #[test]
    fn worktree_churn_is_not_a_full_resync() {
        // A plain file save must not read as "refs/HEAD moved or resync
        // blind" — `full: true` here restarted the history log stream on
        // every poll (the eternal Streaming… spinner on busy remotes).
        let last = snapshot("abc", &["1 .M N... 100644 100644 100644 abc def src/a.ts"]);
        let current = snapshot("abc", &["1 .M N... 100644 100644 100644 abc 012 src/a.ts"]);
        let event = poll_event(Some(&last), &current);
        assert_eq!(
            event,
            PollEvent {
                head_moved: false,
                full: false,
                paths: vec!["src/a.ts".to_string()],
            }
        );
    }

    #[test]
    fn head_move_reports_head_moved_without_paths() {
        let last = snapshot("abc", &[]);
        let current = snapshot("def", &[]);
        let event = poll_event(Some(&last), &current);
        assert!(event.head_moved);
        assert!(!event.full);
        assert!(event.paths.is_empty());
    }

    #[test]
    fn branch_switch_at_same_sha_reports_head_moved() {
        let last = (
            "abc".to_string(),
            "# branch.oid abc\n# branch.head main\n# branch.ab +0 -0\n".to_string(),
        );
        let current = (
            "abc".to_string(),
            "# branch.oid abc\n# branch.head feature\n# branch.ab +0 -0\n".to_string(),
        );
        let event = poll_event(Some(&last), &current);
        assert_eq!(
            event,
            PollEvent {
                head_moved: true,
                full: false,
                paths: Vec::new(),
            }
        );
    }

    #[test]
    fn head_move_plus_churn_reports_both() {
        let last = snapshot("abc", &["? notes.md"]);
        let current = snapshot("def", &["? notes.md", "? scratch.md"]);
        let event = poll_event(Some(&last), &current);
        assert!(event.head_moved);
        assert!(!event.full);
        assert_eq!(event.paths, vec!["scratch.md".to_string()]);
    }

    #[test]
    fn unchanged_entries_are_not_reported() {
        let last = snapshot(
            "abc",
            &[
                "1 .M N... 100644 100644 100644 abc def src/a.ts",
                "1 .. N... 100644 100644 100644 abc abc src/stable.ts",
                "? untracked.txt",
            ],
        );
        let current = snapshot(
            "abc",
            &[
                "1 M. N... 100644 100644 100644 abc 555 src/a.ts",
                "1 .. N... 100644 100644 100644 abc abc src/stable.ts",
                "? untracked.txt",
                "? new.txt",
            ],
        );
        let event = poll_event(Some(&last), &current);
        assert_eq!(
            event.paths,
            vec!["src/a.ts".to_string(), "new.txt".to_string()]
        );
    }

    #[test]
    fn rename_reports_both_ends() {
        let last = snapshot(
            "abc",
            &["1 .. N... 100644 100644 100644 abc abc old/one.rs"],
        );
        let current = snapshot(
            "abc",
            &["2 R. N... 100644 100644 100644 abc abc R100 new/one.rs\told/one.rs"],
        );
        let event = poll_event(Some(&last), &current);
        assert_eq!(
            event.paths,
            vec!["new/one.rs".to_string(), "old/one.rs".to_string(),]
        );
    }

    #[test]
    fn unmerged_and_space_paths_parse() {
        let entries = status_entries(
            "u AA N... 100644 100644 100644 100644 h1 h2 h3 src/conflict.rs\n\
             1 .M N... 100644 100644 100644 abc def docs/my file.md\n\
             ? \"quoted\\tname.txt\"\n\
             # branch.ab +1 -1\n",
        );
        let paths: Vec<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["src/conflict.rs", "docs/my file.md", "quoted\tname.txt"]
        );
    }

    #[test]
    fn path_list_is_capped() {
        let entries: Vec<String> = (0..MAX_POLL_PATHS + 50)
            .map(|i| format!("? file{i}.txt"))
            .collect();
        let line_refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let last = snapshot("abc", &[]);
        let current = snapshot("abc", &line_refs);
        let event = poll_event(Some(&last), &current);
        assert!(!event.full);
        assert_eq!(event.paths.len(), MAX_POLL_PATHS);
    }

    #[test]
    fn removed_paths_are_deduplicated_and_capped() {
        let entries: Vec<String> = (0..MAX_POLL_PATHS + 20)
            .map(|i| format!("? gone{i}.txt"))
            .collect();
        let line_refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let last = snapshot("abc", &line_refs);
        let current = snapshot("abc", &[]);
        let event = poll_event(Some(&last), &current);
        assert_eq!(event.paths.len(), MAX_POLL_PATHS);
    }

    #[test]
    fn wait_or_stop_wakes_immediately_on_signal() {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_stop = stop.clone();
        let start = std::time::Instant::now();
        let handle =
            std::thread::spawn(move || wait_or_stop(&worker_stop, Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(10));
        {
            let mut stopped = stop.0.lock().unwrap();
            *stopped = true;
        }
        stop.1.notify_all();
        assert!(handle.join().unwrap());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "condvar wakeup took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn wait_or_stop_returns_false_on_timeout() {
        let stop = (Mutex::new(false), Condvar::new());
        assert!(!wait_or_stop(&stop, Duration::from_millis(15)));
    }

    #[test]
    fn poll_sleep_backs_off_to_cap_and_resets() {
        let base = Duration::from_secs(5);
        assert_eq!(poll_sleep(base, 0), base);
        assert_eq!(poll_sleep(base, 1), Duration::from_secs(10));
        assert_eq!(poll_sleep(base, 2), Duration::from_secs(20));
        assert_eq!(poll_sleep(base, 3), Duration::from_secs(40));
        assert_eq!(poll_sleep(base, 4), Duration::from_secs(60)); // capped
        assert_eq!(poll_sleep(base, 30), Duration::from_secs(60)); // saturates
                                                                   // A sub-cap custom interval never sleeps below its base.
        assert_eq!(
            poll_sleep(Duration::from_secs(90), 1),
            Duration::from_secs(90)
        );
    }
}
