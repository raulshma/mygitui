//! Network lane: fetch/pull/push (queued net ops with credential routing +
//! throttled progress), the git2 `repo_clone` with `clone-progress` events,
//! the CLI `clone_blobless`, and the FE's `auth_respond` answer to
//! `auth-request` events.
//!
//! Net ops must not touch the shared long-lived repo handle ([`
//! open_net_handle`]); credentials are attributed to the repo through
//! `auth::with_netop_context`, and the CLI fallbacks (unshallow fetch,
//! pre-push hooks) poll the op's cancel token so `op_cancel` can kill a
//! hung child.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use serde::Serialize;
use tauri::State;
use tokio::sync::oneshot;
use ts_rs::TS;

use crate::cli;
use crate::engine::failure::OpSubject;
use crate::engine::git_engine::{EngineError, FetchProgress, PushProgress};
use crate::engine::types::{FetchOptions, NetStats, PullOptions, PushOptions, RepoId};
use crate::ops::OpCtx;
use crate::repo::{RepoHandle, RepoManager};

use super::{diagnosed_fresh_err, diagnosed_raw, finish_op, get_handle};

// ---------------------------------------------------------------------------
// Clone (B4 lane, appended): `repo_clone` + `clone-progress` events.
//
// Clones a remote URL into a local destination with git2's `RepoBuilder`
// (fetch options + transfer-progress callback), emitting throttled
// `clone-progress` events `{url, received, total, objects, run_id}` over
// the app emitter. `received` counts bytes; `total`/`objects` count git objects —
// libgit2's transfer progress has no total-bytes estimate, so the FE bar
// fills by objects. Pure helpers (`clone_emit_ready`,
// `clone_progress_event`, `validate_clone_destination`) are unit-tested
// without touching the network.
// ---------------------------------------------------------------------------

use parking_lot::Mutex;
use tauri::Emitter;

/// `clone-progress` event payload (TS name `CloneProgressEvent`; generated
/// to `src/lib/ipc/gen/` and re-exported under the FE name by types.ts).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct CloneProgress {
    /// URL of the clone this progress belongs to (multi-clone discriminator).
    pub url: String,
    /// Bytes received so far.
    pub received: usize,
    /// Total objects the remote announced (0 = not yet known).
    pub total: usize,
    /// Objects received so far.
    pub objects: usize,
    /// FE-minted run id (`repo_clone`'s `run_id` argument) — the strict
    /// multi-clone discriminator (URLs repeat; run ids do not). `None`
    /// only for callers predating the argument.
    pub run_id: Option<String>,
}

/// Minimum interval between two `clone-progress` events; the libgit2
/// callback fires per network chunk and would flood the IPC bridge.
const CLONE_EMIT_INTERVAL_MS: u64 = 80;

/// Throttle decision: emit when the interval elapsed or the transfer is
/// done (so the final update always lands).
pub(crate) fn clone_emit_ready(elapsed_ms: u64, done: bool) -> bool {
    done || elapsed_ms >= CLONE_EMIT_INTERVAL_MS
}

/// Owned snapshot of `git2::Progress` (its lifetime is bound to the callback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloneStats {
    pub received_bytes: usize,
    pub received_objects: usize,
    pub total_objects: usize,
}

impl<'a> From<&git2::Progress<'a>> for CloneStats {
    fn from(progress: &git2::Progress<'a>) -> Self {
        Self {
            received_bytes: progress.received_bytes(),
            received_objects: progress.received_objects(),
            total_objects: progress.total_objects(),
        }
    }
}

/// In-flight clone cancellations, keyed by the FE-minted `run_id` (the
/// same correlation id `clone-progress` events echo). Clones are not on a
/// per-repo op queue — no repository exists yet — so `op_cancel` cannot
/// reach them; this registry is the clone lane's token store instead:
/// `repo_clone` / `clone_blobless` register a fresh token before spawning
/// and unregister it when the clone settles, and [`clone_cancel`] flips
/// the token a running clone polls (git2 transfer callback / the CLI
/// lane's token-polled wait).
static CLONE_CANCELS: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn clone_cancel_register(run_id: &str) -> Arc<AtomicBool> {
    let token = Arc::new(AtomicBool::new(false));
    CLONE_CANCELS
        .lock()
        .insert(run_id.to_owned(), token.clone());
    token
}

fn clone_cancel_unregister(run_id: &str, token: &Arc<AtomicBool>) {
    let mut cancels = CLONE_CANCELS.lock();
    // Only drop our own entry: a same-id clone started after this one
    // settled must not lose its token to this unregister.
    if cancels
        .get(run_id)
        .is_some_and(|current| Arc::ptr_eq(current, token))
    {
        cancels.remove(run_id);
    }
}

fn clone_cancel_signal(run_id: &str) -> bool {
    match CLONE_CANCELS.lock().get(run_id) {
        Some(token) => {
            token.store(true, Ordering::Release);
            true
        }
        None => false,
    }
}

/// Cancel the in-flight clone started with this `run_id` (either lane:
/// git2 `repo_clone` or CLI `clone_blobless`). `true` when a live clone
/// was signalled; the clone then aborts and its command resolves with the
/// shared `"cancelled"` error. Best-effort, mirroring `action_cancel`:
/// unknown/finished ids are `false`, never an error.
#[tauri::command(rename_all = "snake_case")]
pub fn clone_cancel(run_id: String) -> bool {
    clone_cancel_signal(&run_id)
}

/// One parsed segment of CLI clone progress (`git clone --progress`
/// stderr). Receiving segments may omit the byte counter (small/local
/// transfers print just `Receiving objects: 100% (3/3)`), in which case
/// the caller keeps the last byte count it saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloneProgressPart {
    Receiving {
        received_objects: usize,
        total_objects: usize,
        received_bytes: Option<usize>,
    },
    Resolving {
        done_objects: usize,
        total_objects: usize,
    },
}

/// Parse one `\r`-separated progress segment: `Receiving objects:  42%
/// (5/12), 1.23 MiB | 2.34 MiB/s` or `Resolving deltas:  50% (3/6)`.
/// Anything else (Cloning into…, remote: sideband lines) parses to `None`.
fn parse_clone_progress_segment(segment: &str) -> Option<CloneProgressPart> {
    let segment = segment.trim();
    let (rest, receiving) = if let Some(rest) = segment.strip_prefix("Receiving objects:") {
        (rest, true)
    } else {
        (segment.strip_prefix("Resolving deltas:")?, false)
    };
    let counts = rest.split_once('(')?.1.split_once(')')?;
    let (received, total) = counts.0.split_once('/')?;
    let received: usize = received.trim().parse().ok()?;
    let total: usize = total.trim().parse().ok()?;
    if receiving {
        Some(CloneProgressPart::Receiving {
            received_objects: received,
            total_objects: total,
            received_bytes: parse_clone_received_bytes(counts.1),
        })
    } else {
        Some(CloneProgressPart::Resolving {
            done_objects: received,
            total_objects: total,
        })
    }
}

/// Byte counter from the tail of a Receiving segment (`), 1.23 MiB | …`):
/// the float+unit pair right after the closing paren. `, done.` / end of
/// line carry no counter -> `None` (caller keeps the previous count).
fn parse_clone_received_bytes(tail: &str) -> Option<usize> {
    let tail = tail.trim().trim_start_matches(',').trim();
    let mut tokens = tail.split_whitespace();
    let value: f64 = tokens.next()?.parse().ok()?;
    let factor = match tokens.next()? {
        "B" | "byte" | "bytes" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * factor).round() as usize)
}

/// All progress segments in one streamed line. Piped stderr usually
/// terminates each update with `\n` (already split by the reader), but a
/// TTY-style run uses `\r`; splitting on `\r` covers both.
pub(crate) fn parse_clone_progress_line(line: &str) -> Vec<CloneProgressPart> {
    line.split('\r')
        .filter_map(parse_clone_progress_segment)
        .collect()
}

/// Remove a failed/aborted clone's partial destination. Only ever called
/// after [`validate_clone_destination`] passed, so the tree was missing or
/// an empty dir at start and everything inside is git-created: a missing
/// destination is removed wholesale; a pre-existing empty dir keeps the
/// directory itself and loses only its (git-created) children.
pub(crate) fn cleanup_failed_clone(dest: &Path, existed_before: bool) {
    if !existed_before {
        let _ = std::fs::remove_dir_all(dest);
        return;
    }
    let Ok(entries) = std::fs::read_dir(dest) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_dir {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Production `clone-progress` emitter over the app handle, shared by
/// both clone lanes (tests inject a collector instead).
fn app_clone_progress_emitter(app: &tauri::AppHandle) -> impl Fn(CloneProgress) + Send + Sync {
    let app = app.clone();
    move |payload: CloneProgress| {
        if let Err(err) = app.emit("clone-progress", &payload) {
            tracing::warn!(
                url = %payload.url,
                error = %err,
                "emit clone-progress failed"
            );
        }
    }
}

/// Builds the event payload from a stats snapshot.
fn clone_progress_event(url: &str, run_id: Option<&str>, stats: &CloneStats) -> CloneProgress {
    CloneProgress {
        url: url.to_string(),
        received: stats.received_bytes,
        total: stats.total_objects,
        objects: stats.received_objects,
        run_id: run_id.map(String::from),
    }
}

/// Destination guard: missing paths and empty directories are fine;
/// anything else (files, non-empty dirs) would make git2 half-write.
fn validate_clone_destination(path: &Path) -> Result<(), String> {
    if path.exists() && !path.is_dir() {
        return Err(format!(
            "destination exists and is not a directory: {}",
            path.display()
        ));
    }
    match std::fs::read_dir(path) {
        Err(_) => Ok(()), // missing — git2 creates it
        Ok(mut entries) => {
            if entries.next().is_some() {
                Err(format!(
                    "destination exists and is not empty: {}",
                    path.display()
                ))
            } else {
                Ok(())
            }
        }
    }
}

/// Clone `url` into `destination` (missing or empty), optionally shallow
/// (`depth`), emitting `clone-progress` events. Resolves with the path;
/// a clone cancelled via [`clone_cancel`] resolves with the shared
/// `"cancelled"` error.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_clone(
    url: String,
    destination: String,
    depth: Option<u32>,
    // FE-minted correlation id echoed in every `clone-progress` event for
    // this run (additive argument; `None` keeps URL-keyed matching). When
    // present it also keys the cancel registry, so `clone_cancel(run_id)`
    // aborts this clone.
    run_id: Option<String>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    // Register before spawning so a cancel arriving while the blocking
    // task is still queued already flips the token the clone checks.
    let token = run_id.as_deref().map(clone_cancel_register);
    let unregister_key = run_id.clone();
    let task_token = token.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let emit = app_clone_progress_emitter(&app);
        clone_sync(
            &url,
            &destination,
            depth,
            run_id.as_deref(),
            &emit,
            task_token.as_deref(),
        )
    })
    .await;
    if let (Some(id), Some(token)) = (unregister_key.as_deref(), token.as_ref()) {
        clone_cancel_unregister(id, token);
    }
    result
        .map_err(|e| format!("clone task failed: {e}"))?
        .map_err(|e| diagnosed_raw("clone", e, &OpSubject::default()))
}

#[allow(clippy::too_many_arguments)]
fn clone_sync(
    url: &str,
    destination: &str,
    depth: Option<u32>,
    run_id: Option<&str>,
    emit: &(dyn Fn(CloneProgress) + Send + Sync),
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if url.trim().is_empty() {
        return Err("clone url must not be empty".to_string());
    }
    if destination.trim().is_empty() {
        return Err("clone destination must not be empty".to_string());
    }
    let dest = Path::new(destination);
    validate_clone_destination(dest)?;
    // A pre-cancelled clone must not create the destination at all (and a
    // tiny local transfer might finish before its first progress tick).
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Err(crate::ops::CANCELLED_ERR.to_string());
    }
    let existed_before = dest.exists();

    let mut callbacks = git2::RemoteCallbacks::new();
    // Same credential path as fetch/push (`engine/netops.rs`): the broker's
    // chain covers HTTPS (cache → keyring → git credential helpers → FE
    // prompt) and SSH (agent → passphrase prompt). No repo exists yet, so
    // auth-request events carry an empty repo_id (no `with_netop_context`).
    callbacks.credentials(crate::auth::broker().credentials());
    let event_url = url.to_string();
    let last_emit = Mutex::new(std::time::Instant::now());
    let emit_ref = emit;
    callbacks.transfer_progress(move |stats| {
        // Returning false aborts the pack transfer (git2 surfaces it as a
        // generic clone error, translated below via the token).
        if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
            return false;
        }
        let stats = CloneStats::from(&stats);
        let done = stats.total_objects > 0 && stats.received_objects >= stats.total_objects;
        let ready = {
            let mut last = last_emit.lock();
            let ready = clone_emit_ready(last.elapsed().as_millis() as u64, done);
            if ready {
                *last = std::time::Instant::now();
            }
            ready
        };
        if ready {
            emit_ref(clone_progress_event(&event_url, run_id, &stats));
        }
        true
    });

    let mut fetch = git2::FetchOptions::new();
    fetch.remote_callbacks(callbacks);
    if let Some(depth) = depth {
        fetch.depth(depth as i32);
    }
    let mut builder = git2::build::RepoBuilder::new();
    builder.fetch_options(fetch);
    match builder.clone(url, dest) {
        Ok(_repo) => Ok(destination.to_string()),
        Err(err) => {
            cleanup_failed_clone(dest, existed_before);
            if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
                Err(crate::ops::CANCELLED_ERR.to_string())
            } else {
                Err(format!("clone failed: {err}"))
            }
        }
    }
}

#[cfg(test)]
mod clone_tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn emit_ready_throttles_by_interval_but_always_when_done() {
        assert!(!clone_emit_ready(0, false));
        assert!(!clone_emit_ready(CLONE_EMIT_INTERVAL_MS - 1, false));
        assert!(clone_emit_ready(CLONE_EMIT_INTERVAL_MS, false));
        // The final callback always flushes.
        assert!(clone_emit_ready(0, true));
    }

    #[test]
    fn progress_event_maps_stats_fields() {
        let stats = CloneStats {
            received_bytes: 4096,
            received_objects: 10,
            total_objects: 42,
        };
        let event = clone_progress_event("https://host/repo.git", None, &stats);
        assert_eq!(
            event,
            CloneProgress {
                url: "https://host/repo.git".to_string(),
                received: 4096,
                total: 42,
                objects: 10,
                run_id: None,
            }
        );
        // With a run id it is echoed verbatim (the strict discriminator).
        let identified = clone_progress_event("https://host/repo.git", Some("clone-1"), &stats);
        assert_eq!(identified.run_id.as_deref(), Some("clone-1"));
        // Serializes with the documented field names.
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["url"], "https://host/repo.git");
        assert_eq!(json["received"], 4096);
        assert_eq!(json["total"], 42);
        assert_eq!(json["objects"], 10);
        assert_eq!(json["run_id"], serde_json::Value::Null);
    }

    #[test]
    fn destination_validation_accepts_missing_and_empty() {
        let dir = std::env::temp_dir().join(format!("mygitui-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Missing: fine.
        assert!(validate_clone_destination(&dir).is_ok());
        // Empty dir: fine.
        std::fs::create_dir_all(&dir).unwrap();
        assert!(validate_clone_destination(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn destination_validation_rejects_nonempty_and_files() {
        let dir = std::env::temp_dir().join(format!("mygitui-clone-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("occupied.txt"), b"x").unwrap();
        let err = validate_clone_destination(&dir).unwrap_err();
        assert!(err.contains("not empty"), "got: {err}");

        let file = dir.join("occupied.txt");
        let err = validate_clone_destination(&file).unwrap_err();
        assert!(err.contains("not a directory"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clone_progress_parser_reads_receiving_and_resolving_segments() {
        // Full segment with a byte counter (1.23 MiB = 1_289_748.48 B).
        assert_eq!(
            parse_clone_progress_segment("Receiving objects:  42% (5/12), 1.23 MiB | 2.34 MiB/s"),
            Some(CloneProgressPart::Receiving {
                received_objects: 5,
                total_objects: 12,
                received_bytes: Some(1_289_748),
            })
        );
        // Small/local transfers omit the byte counter; `, done.` tails too.
        assert_eq!(
            parse_clone_progress_segment("Receiving objects: 100% (12/12), done."),
            Some(CloneProgressPart::Receiving {
                received_objects: 12,
                total_objects: 12,
                received_bytes: None,
            })
        );
        assert_eq!(
            parse_clone_progress_segment("Receiving objects:   0% (1/12)"),
            Some(CloneProgressPart::Receiving {
                received_objects: 1,
                total_objects: 12,
                received_bytes: None,
            })
        );
        assert_eq!(
            parse_clone_progress_segment("  Resolving deltas:  50% (3/6) "),
            Some(CloneProgressPart::Resolving {
                done_objects: 3,
                total_objects: 6,
            })
        );
        // TTY-style `\r` updates arrive as one streamed line; split them.
        assert_eq!(
            parse_clone_progress_line(
                "Receiving objects: 10% (1/10)\rReceiving objects: 20% (2/10)\r"
            ),
            vec![
                CloneProgressPart::Receiving {
                    received_objects: 1,
                    total_objects: 10,
                    received_bytes: None,
                },
                CloneProgressPart::Receiving {
                    received_objects: 2,
                    total_objects: 10,
                    received_bytes: None,
                },
            ]
        );
        // Non-progress lines (including remote sideband) parse to nothing.
        assert!(parse_clone_progress_line("Cloning into 'dest'...").is_empty());
        assert!(parse_clone_progress_line("remote: Enumerating objects: 3, done.").is_empty());
        assert!(parse_clone_progress_line("").is_empty());
    }

    #[test]
    fn clone_cancel_registry_signals_and_unregisters() {
        let token = clone_cancel_register("registry-test-run");
        assert!(!token.load(Ordering::Acquire));
        assert!(clone_cancel_signal("registry-test-run"));
        assert!(token.load(Ordering::Acquire));
        clone_cancel_unregister("registry-test-run", &token);
        assert!(!clone_cancel_signal("registry-test-run"));
        // Unknown ids are a soft false, never an error.
        assert!(!clone_cancel_signal("registry-test-unknown"));
    }

    /// Source repo for the real-clone tests below: one commit under a temp
    /// root, addressed by `file://` (no network, no credentials).
    fn make_clone_source(tag: &str) -> (PathBuf, String) {
        let root =
            std::env::temp_dir().join(format!("mygitui-clone-src-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).expect("create source dir");
        let mut opts = git2::RepositoryInitOptions::new();
        opts.initial_head("main");
        let repo = git2::Repository::init_opts(&src, &opts).expect("init source repo");
        repo.config()
            .and_then(|mut config| {
                config.set_str("user.name", "Clone Test")?;
                config.set_str("user.email", "clone@test.local")?;
                // Lets the blobless CLI lane negotiate a real filter
                // instead of the server ignoring it.
                config.set_str("uploadpack.allowFilter", "true")
            })
            .expect("configure source repo");
        std::fs::write(src.join("file.txt"), b"payload\n").expect("write source file");
        let mut index = repo.index().expect("source index");
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .expect("stage source file");
        index.write().expect("write source index");
        let tree = repo
            .find_tree(index.write_tree().expect("source tree"))
            .expect("tree");
        let sig = repo.signature().expect("source signature");
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .expect("source commit");
        // `index`/`tree`/`sig` borrow `repo` and drop (reverse declaration
        // order) before it at scope end — no explicit drops here.
        let path = src.to_string_lossy().replace('\\', "/");
        let url = if path.starts_with('/') {
            format!("file://{path}")
        } else {
            format!("file:///{path}")
        };
        (root, url)
    }

    fn progress_collector() -> (
        Arc<std::sync::Mutex<Vec<CloneProgress>>>,
        impl Fn(CloneProgress) + Send + Sync,
    ) {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        (events, move |event: CloneProgress| {
            sink.lock().unwrap().push(event)
        })
    }

    /// A token cancelled before the clone starts aborts it up front: the
    /// shared "cancelled" error comes back and no destination is created.
    #[test]
    fn clone_pre_cancelled_token_aborts_before_creating_destination() {
        let (root, url) = make_clone_source("git2-cancel");
        let dest = root.join("dest-cancelled");
        let token = AtomicBool::new(true);
        let err = clone_sync(
            &url,
            dest.to_str().unwrap(),
            None,
            Some("run-git2-cancel"),
            &|_| {},
            Some(&token),
        )
        .expect_err("pre-cancelled git2 clone must fail");
        assert_eq!(err, crate::ops::CANCELLED_ERR);
        assert!(!dest.exists(), "cancelled clone created no destination");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clone_file_url_succeeds() {
        let (root, url) = make_clone_source("git2-ok");
        let dest = root.join("dest-ok");
        let (events, emit) = progress_collector();
        let path = clone_sync(
            &url,
            dest.to_str().unwrap(),
            None,
            Some("run-git2-ok"),
            &emit,
            None,
        )
        .expect("file:// clone succeeds");
        assert_eq!(path, dest.to_str().unwrap());
        assert!(git2::Repository::open(&dest).is_ok(), "clone is a repo");
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .all(|event| event.run_id.as_deref() == Some("run-git2-ok")),
            "every progress event echoes the run id"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Blobless lane, same pre-cancel contract as the git2 lane.
    #[test]
    fn blobless_clone_pre_cancelled_token_aborts() {
        let (root, url) = make_clone_source("blobless-cancel");
        let dest = root.join("dest-cancelled");
        let token = AtomicBool::new(true);
        let err = clone_blobless_sync(
            &url,
            dest.to_str().unwrap(),
            None,
            Some("run-blobless-cancel"),
            &|_| {},
            Some(&token),
        )
        .expect_err("pre-cancelled blobless clone must fail");
        assert_eq!(err, crate::ops::CANCELLED_ERR);
        assert!(!dest.exists(), "cancelled clone created no destination");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Blobless lane end-to-end: the CLI clone succeeds over `file://` and
    /// its stderr progress is forwarded as `clone-progress` events ending
    /// at a complete (objects == total) tick.
    #[test]
    fn blobless_clone_file_url_succeeds_and_emits_progress() {
        let (root, url) = make_clone_source("blobless-ok");
        let dest = root.join("dest-ok");
        let (events, emit) = progress_collector();
        let path = clone_blobless_sync(
            &url,
            dest.to_str().unwrap(),
            None,
            Some("run-blobless-ok"),
            &emit,
            None,
        )
        .expect("blobless file:// clone succeeds");
        assert_eq!(path, dest.to_str().unwrap());
        assert!(git2::Repository::open(&dest).is_ok(), "clone is a repo");
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.total > 0 && event.objects == event.total),
            "a complete progress tick was emitted: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| event.run_id.as_deref() == Some("run-blobless-ok")),
            "every progress event echoes the run id"
        );
        drop(events);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Forward one libgit2 fetch/pull progress callback to the op's throttled
/// `op-progress` stream.
fn emit_fetch_progress(ctx: &OpCtx, progress: &FetchProgress) {
    ctx.emit_progress(
        &format!(
            "{}/{} objects",
            progress.objects_received, progress.objects_total
        ),
        fetch_pct(progress.objects_received, progress.objects_total),
    );
}

/// Pure: fetch/pull percentage; `None` until the remote announces a total
/// (contracts.md: `pct: number | null`).
pub(crate) fn fetch_pct(received: u32, total: u32) -> Option<f64> {
    (total > 0).then(|| received as f64 / total as f64 * 100.0)
}

/// Pure: push percentage, same null rule as [`fetch_pct`].
pub(crate) fn push_pct(current: u32, total: u32) -> Option<f64> {
    (total > 0).then(|| current as f64 / total as f64 * 100.0)
}

fn emit_push_progress(ctx: &OpCtx, progress: &PushProgress) {
    let message = if progress.message.is_empty() {
        format!("{}/{} refs", progress.current, progress.total)
    } else {
        progress.message.clone()
    };
    ctx.emit_progress(&message, push_pct(progress.current, progress.total));
}

/// Common enqueue body for fetch/pull/push: initial progress line, engine
/// op with the repo lock held and credentials attributed to this repo
/// (`auth::with_netop_context`), progress wiring, generation bump. The
/// op's remote/branch is captured by the network closure so a failure can be
/// diagnosed into a plan that names them.
fn enqueue_net_op<T, F>(
    handle: &RepoHandle,
    kind: &'static str,
    opening: String,
    subject: OpSubject,
    f: F,
) -> oneshot::Receiver<Result<T, String>>
where
    T: Send + 'static,
    F: for<'a> FnOnce(&'a OpCtx, &'a mut dyn FnMut(FetchProgress)) -> Result<T, EngineError>
        + Send
        + 'static,
{
    let generation = handle.generation_shared();
    let net_repo = handle.id.clone();
    let root = handle.root.clone();
    let (_op_id, rx) = handle.ops().enqueue(kind, move |ctx| {
        ctx.emit_progress(&opening, None);
        let result = crate::auth::with_netop_context(&net_repo, || {
            f(&ctx, &mut |p| {
                emit_fetch_progress(&ctx, &p);
            })
        });
        generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        result.map_err(|e| diagnosed_fresh_err(kind, e, &root, &subject))
    });
    rx
}

/// Fresh repository handle for a network op. Net ops must not touch the
/// shared long-lived handle: holding its mutex across a transfer would
/// stall every status/log/diff/blame refresh for the repo until the network
/// finishes. Git's own file locking keeps concurrent ref/object writes
/// (fetch here, user commit on the shared handle) safe.
fn open_net_handle(workdir: &Path) -> Result<git2::Repository, EngineError> {
    git2::Repository::open(workdir).map_err(EngineError::from)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn fetch(
    repo_id: RepoId,
    options: FetchOptions,
    state: State<'_, RepoManager>,
) -> Result<NetStats, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote net op: same queue kind, opening line, and throttled
        // progress forwarding as the local net op (via `OpCtx`); the device
        // session brings its own SSH credentials, so no auth-broker context.
        let remote = Arc::clone(remote);
        let opening = format!("fetching {}", options.remote);
        let subject = OpSubject::net(&options.remote, "");
        let generation = handle.generation_shared();
        let (_op_id, rx) = handle.ops().enqueue("fetch", move |ctx| {
            ctx.emit_progress(&opening, None);
            let git = remote.git();
            let result = git.fetch(&options, &mut |p| emit_fetch_progress(&ctx, &p));
            generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            result.map_err(|e| diagnosed_raw("fetch", e, &subject))
        });
        return finish_op(rx).await;
    }
    let workdir = handle.root.clone();
    let opening = format!("fetching {}", options.remote);
    finish_op(enqueue_net_op(
        &handle,
        "fetch",
        opening,
        OpSubject::net(&options.remote, ""),
        move |ctx, progress| {
            // Cancellation-aware ext path: `op_cancel` flips the ctx token
            // and the fetch polls it between phases and inside the transfer
            // callbacks. DELIBERATE `Libgit2Engine` exception to the dispatch
            // rule: the cancellation variants (`fetch_impl_ext`) take the
            // cancel token and are not on a trait — the engine is stateless,
            // so a fresh instance behaves identically to `handle.engine()`.
            let engine = crate::engine::libgit2::Libgit2Engine::new();
            let outcome = open_net_handle(&workdir).and_then(|net_repo| {
                engine.fetch_impl_ext(&net_repo, &options, progress, ctx.cancel_token().as_deref())
            });
            match outcome {
                // libgit2 cannot unshallow (`FetchOptions.unshallow`): the
                // engine asks for the CLI, same routing as the atomic push.
                // Stream the fetch report into op-log.
                Err(EngineError::Unsupported(reason)) => {
                    ctx.emit_log(&format!("using git CLI: {reason}"));
                    let cancel = ctx.cancel_token();
                    cli::fetch_via_cli(
                        &workdir,
                        &options,
                        &mut |line| ctx.emit_log(line),
                        cancel.as_deref(),
                    )
                    .map_err(EngineError::cli)
                }
                other => other,
            }
        },
    ))
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn pull(
    repo_id: RepoId,
    options: PullOptions,
    state: State<'_, RepoManager>,
) -> Result<NetStats, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote net op (see `fetch`): queue + progress forwarding.
        let remote = Arc::clone(remote);
        let opening = format!("pulling {}", options.remote);
        let subject = OpSubject::net(&options.remote, &options.branch);
        let generation = handle.generation_shared();
        let (_op_id, rx) = handle.ops().enqueue("pull", move |ctx| {
            ctx.emit_progress(&opening, None);
            let git = remote.git();
            let result = git.pull(&options, &mut |p| emit_fetch_progress(&ctx, &p));
            generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            result.map_err(|e| diagnosed_raw("pull", e, &subject))
        });
        return finish_op(rx).await;
    }
    let workdir = handle.root.clone();
    let opening = format!("pulling {}", options.remote);
    finish_op(enqueue_net_op(
        &handle,
        "pull",
        opening,
        OpSubject::net(&options.remote, &options.branch),
        move |ctx, progress| {
            // Cancellation-aware ext path (see fetch): `op_cancel` flips the
            // ctx token and pull polls it inside the fetch transfer callbacks
            // and between the fetch + merge phases. DELIBERATE `Libgit2Engine`
            // exception to the dispatch rule: the cancellation variants
            // (`pull_impl_ext`) take the cancel token and are not on a trait —
            // the engine is stateless, so a fresh instance behaves identically
            // to `handle.engine()`.
            let engine = crate::engine::libgit2::Libgit2Engine::new();
            let net_repo = open_net_handle(&workdir)?;
            engine.pull_impl_ext(&net_repo, &options, progress, ctx.cancel_token().as_deref())
        },
    ))
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn push(
    repo_id: RepoId,
    options: PushOptions,
    state: State<'_, RepoManager>,
) -> Result<NetStats, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote net op (see `fetch`): queue + progress forwarding.
        let remote = Arc::clone(remote);
        let opening = if options.branch.is_empty() {
            format!("pushing to {}", options.remote)
        } else {
            format!("pushing {} to {}", options.branch, options.remote)
        };
        let subject = OpSubject::net(&options.remote, &options.branch);
        let generation = handle.generation_shared();
        let (_op_id, rx) = handle.ops().enqueue("push", move |ctx| {
            ctx.emit_progress(&opening, None);
            let git = remote.git();
            let result = git.push(&options, &mut |p| emit_push_progress(&ctx, &p));
            generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            result.map_err(|e| diagnosed_raw("push", e, &subject))
        });
        return finish_op(rx).await;
    }
    let workdir = handle.root.clone();
    let generation = handle.generation_shared();
    let net_repo = handle.id.clone();
    let root = handle.root.clone();
    let opening = if options.branch.is_empty() {
        format!("pushing to {}", options.remote)
    } else {
        format!("pushing {} to {}", options.branch, options.remote)
    };
    let subject = OpSubject::net(&options.remote, &options.branch);
    let (_op_id, rx) = handle.ops().enqueue("push", move |ctx| {
        ctx.emit_progress(&opening, None);
        // Cancellation-aware ext path (see fetch): op_cancel flips the ctx
        // token; push polls it between phases. Deliberate `Libgit2Engine`
        // exception to the dispatch rule — `push_impl_ext` is not on a
        // trait (same reason as fetch).
        let engine = crate::engine::libgit2::Libgit2Engine::new();
        let result = crate::auth::with_netop_context(&net_repo, || {
            let outcome = open_net_handle(&workdir).and_then(|net_handle| {
                engine.push_impl_ext(
                    &net_handle,
                    &options,
                    &mut |p| {
                        emit_push_progress(&ctx, &p);
                    },
                    ctx.cancel_token().as_deref(),
                )
            });
            match outcome {
                // libgit2 cannot run hooks: the engine asks for the CLI
                // (pre-push present). Stream the hook output into op-log.
                Err(EngineError::Unsupported(reason)) => {
                    ctx.emit_log(&format!("using git CLI: {reason}"));
                    // Cancel-aware CLI path (see git_stream): the polled
                    // child wait kills a hung pre-push hook on op_cancel.
                    let cancel = ctx.cancel_token();
                    cli::push_via_cli(
                        &workdir,
                        &options,
                        &mut |line| ctx.emit_log(line),
                        cancel.as_deref(),
                    )
                    .map_err(|e| {
                        crate::engine::failure::hook_aware(
                            reason.starts_with("pre-push hook present"),
                            EngineError::cli(e),
                        )
                    })
                }
                other => other,
            }
        });
        generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        result.map_err(|e| diagnosed_fresh_err("push", e, &root, &subject))
    });
    finish_op(rx).await
}

/// FE answer to an `auth-request` event: routes `(username, password,
/// store)` to the blocked credentials callback (auth broker).
#[tauri::command(rename_all = "snake_case")]
pub fn auth_respond(
    op_id: String,
    username: Option<String>,
    password: Option<String>,
    store: bool,
) -> Result<(), String> {
    let delivered = crate::auth::broker().answer(
        op_id.clone(),
        crate::auth::AuthAnswer {
            username,
            password,
            store,
        },
    );
    if delivered {
        Ok(())
    } else {
        Err(format!("no pending auth request for op {op_id}"))
    }
}

#[cfg(test)]
mod m2_tests {
    use super::*;

    #[test]
    fn fetch_pct_null_until_total_known() {
        assert_eq!(fetch_pct(5, 0), None);
        assert_eq!(fetch_pct(0, 8), Some(0.0));
        assert_eq!(fetch_pct(4, 8), Some(50.0));
        assert_eq!(fetch_pct(8, 8), Some(100.0));
    }

    #[test]
    fn push_pct_null_until_total_known() {
        assert_eq!(push_pct(1, 0), None);
        assert_eq!(push_pct(3, 4), Some(75.0));
    }
}

/// Argument guard for the CLI clone, same family as [`archive_arg_ok`]
/// (the check itself lives in `maintenance` next to the other CLI-lane
/// guards, shared with `submodule_add`).
fn clone_args_ok(url: &str, destination: &str) -> bool {
    crate::maintenance::clone_args_ok(url, destination)
}

/// Blobless (partial) clone via the git CLI: `git clone --filter=blob:none`.
/// Streams `clone-progress` events from the child's stderr progress lines
/// (same payload as the git2 lane) and is cancellable via
/// [`clone_cancel`] when `run_id` is supplied. Cancelling resolves with
/// the shared `"cancelled"` error.
#[tauri::command(rename_all = "snake_case")]
pub async fn clone_blobless(
    url: String,
    destination: String,
    depth: Option<u32>,
    // FE-minted correlation id (additive, same role as `repo_clone`'s):
    // echoed in every `clone-progress` event and keys the cancel registry.
    run_id: Option<String>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    if !clone_args_ok(&url, &destination) {
        return Err("invalid clone arguments".into());
    }
    let token = run_id.as_deref().map(clone_cancel_register);
    let unregister_key = run_id.clone();
    let task_token = token.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let emit = app_clone_progress_emitter(&app);
        clone_blobless_sync(
            &url,
            &destination,
            depth,
            run_id.as_deref(),
            &emit,
            task_token.as_deref(),
        )
    })
    .await;
    if let (Some(id), Some(token)) = (unregister_key.as_deref(), token.as_ref()) {
        clone_cancel_unregister(id, token);
    }
    result
        .map_err(|e| format!("clone_blobless task failed: {e}"))?
        .map_err(|e| diagnosed_raw("clone", e, &OpSubject::default()))
}

#[allow(clippy::too_many_arguments)]
fn clone_blobless_sync(
    url: &str,
    destination: &str,
    depth: Option<u32>,
    run_id: Option<&str>,
    emit: &(dyn Fn(CloneProgress) + Send + Sync),
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    if !clone_args_ok(url, destination) {
        return Err("invalid clone arguments".into());
    }
    let dest = Path::new(destination);
    // Same missing-or-empty guard as the git2 lane (the CLI would fail on
    // its own, less readably); it also bounds what cleanup may remove.
    validate_clone_destination(dest)?;
    if cancel.is_some_and(|token| token.load(Ordering::Acquire)) {
        return Err(crate::ops::CANCELLED_ERR.to_string());
    }
    let existed_before = dest.exists();
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.to_path_buf())
        .unwrap_or_else(|| Path::new(".").to_path_buf());

    let mut args: Vec<String> = vec![
        "clone".into(),
        "--progress".into(),
        "--filter=blob:none".into(),
    ];
    if let Some(depth) = depth {
        args.push(format!("--depth={depth}"));
    }
    args.push(url.to_owned());
    args.push(destination.to_owned());

    let event_url = url.to_owned();
    let run_id_owned = run_id.map(str::to_owned);
    let mut last_emit = std::time::Instant::now();
    let mut last_stats = CloneStats {
        received_bytes: 0,
        received_objects: 0,
        total_objects: 0,
    };
    // Token-polled streaming wait (replaces the blocking `git_run`
    // capture): a cancel kills the child mid-transfer and returns the
    // shared sentinel, which passes through verbatim below.
    let result = crate::cli::git_stream(
        &parent,
        &args,
        &mut |line| {
            for part in parse_clone_progress_line(line) {
                let done = match part {
                    CloneProgressPart::Receiving {
                        received_objects,
                        total_objects,
                        received_bytes,
                    } => {
                        last_stats.received_objects = received_objects;
                        last_stats.total_objects = total_objects;
                        if let Some(bytes) = received_bytes {
                            last_stats.received_bytes = bytes;
                        }
                        total_objects > 0 && received_objects >= total_objects
                    }
                    CloneProgressPart::Resolving {
                        done_objects,
                        total_objects,
                    } => {
                        // Deltas resolve after every object arrived; keep
                        // the bar at the received total (bytes retained).
                        if last_stats.total_objects == 0 {
                            last_stats.total_objects = total_objects;
                        }
                        if last_stats.total_objects > 0 {
                            last_stats.received_objects = last_stats.total_objects;
                        }
                        total_objects > 0 && done_objects >= total_objects
                    }
                };
                if clone_emit_ready(last_emit.elapsed().as_millis() as u64, done) {
                    last_emit = std::time::Instant::now();
                    emit(clone_progress_event(
                        &event_url,
                        run_id_owned.as_deref(),
                        &last_stats,
                    ));
                }
            }
        },
        cancel,
    );
    match result {
        Ok(_output) => Ok(destination.to_string()),
        Err(detail) => {
            cleanup_failed_clone(dest, existed_before);
            Err(detail)
        }
    }
}

#[cfg(test)]
mod clone_blobless_tests {
    use super::clone_args_ok;

    #[test]
    fn url_guard_rejects_option_shaped_and_metacharacters() {
        assert!(clone_args_ok("https://example.com/repo.git", "/tmp/dest"));
        assert!(clone_args_ok("git@github.com:me/repo.git", "dest"));
        // A leading dash would be parsed as a git flag (option injection).
        assert!(!clone_args_ok("--upload-pack=touch /tmp/x", "dest"));
        assert!(!clone_args_ok("-ufoo", "dest"));
        // The original metacharacter contract stays.
        assert!(!clone_args_ok("https://example.com/x.git;rm -rf /", "dest"));
        assert!(!clone_args_ok("", "dest"));
        assert!(!clone_args_ok("https://example.com/repo.git", ""));
    }
}
