//! Per-repository runtime state: discovery, handles, watcher wiring, and
//! stream bookkeeping (contracts: docs/contracts.md).
//!
//! [`RepoManager`] owns one [`RepoHandle`] per open repo tab. A handle keeps
//! the `git2::Repository` opened once (locked per engine call — git2's
//! `Repository` is `Send` but not `Sync`), the engine instance, the bumpable
//! generation counter the FS watcher advances, per-consumer stream
//! cancellation slots (a new stream for the same repo+kind+consumer cancels
//! that consumer's previous one; other consumers are unaffected), and the
//! full-status snapshot for path-gated incremental status refreshes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tauri::Emitter;

use crate::engine::git_engine::{EngineError, EngineResult, GitEngine, GitEngineM12, GitEngineM3};
use crate::engine::types::{RepoId, RepoInfo, RepoStatus, StatusEntry};
use crate::ops::OpQueue;
use crate::watcher::{self, RepoWatcher};

/// Touched-path limit for incremental status merges: beyond it a full
/// rescan is cheaper than splicing the cached snapshot.
const STATUS_INCREMENTAL_PATH_LIMIT: usize = 200;

/// Construct the engine used for newly opened repositories.
///
/// `Libgit2Engine` (engine/libgit2.rs) is the primary `GitEngine` impl; the
/// factory exists so this module depends on the trait, not the concrete type
/// (capability-table fallbacks land post-M1).
pub fn default_engine() -> Arc<dyn GitEngine> {
    Arc::new(crate::engine::libgit2::Libgit2Engine::new())
}

fn m3_engine() -> Arc<dyn GitEngineM3> {
    Arc::new(crate::engine::libgit2::Libgit2Engine::new())
}

fn m12_engine() -> Arc<dyn GitEngineM12> {
    Arc::new(crate::engine::libgit2::Libgit2Engine::new())
}

/// Cancellation token for one active stream thread.
pub struct StreamHandle {
    cancelled: AtomicBool,
    /// Thread that requested the stream (diagnostics).
    pub owner_thread_id: std::thread::ThreadId,
}

impl StreamHandle {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            owner_thread_id: std::thread::current().id(),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Which stream surface a token belongs to (per-consumer slot maps are
/// keyed by kind; see [`RepoHandle::begin_stream`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Log,
    FileHistory,
    Diff,
}

impl StreamKind {
    /// Wire/diagnostic name of the kind.
    pub fn as_str(self) -> &'static str {
        match self {
            StreamKind::Log => "log",
            StreamKind::FileHistory => "file_history",
            StreamKind::Diff => "diff",
        }
    }
}

/// Consumer id used when a stream command does not name one.
const DEFAULT_CONSUMER: &str = "default";

/// Max concurrently installed streams per kind (per repo). Beyond the cap
/// the OLDEST consumer's token is evicted (cancelled) — a hard bound on
/// per-repo stream threads even with buggy clients.
const MAX_STREAMS_PER_KIND: usize = 4;

/// Runtime state for one open repository.
pub struct RepoHandle {
    pub id: RepoId,
    /// Absolute workdir root (no trailing separator, no `\\?\` prefix;
    /// POSIX path on the device for remote repos).
    pub root: PathBuf,
    /// Absolute `.git` directory.
    pub git_dir: PathBuf,
    /// Opened once at discovery; locked for the duration of every engine
    /// call (`git2::Repository` is `Send` but not `Sync`). Only present
    /// for [`RepoBackend::Local`].
    pub repo: Option<Arc<Mutex<git2::Repository>>>,
    /// Where this repo physically lives.
    pub backend: RepoBackend,
    /// Bumped on every watcher batch (or remote poll tick); clients discard
    /// stale stream pages.
    generation: Arc<AtomicU64>,
    engine: Arc<dyn GitEngine>,
    /// M3 power/safety operations (merge, rebase, stash, checkpoints…).
    m3: Arc<dyn GitEngineM3>,
    /// M12: signature verify, branch trash, worktree prune, bisect log.
    m12: Arc<dyn GitEngineM12>,
    /// M2: serial op queue for mutations/net ops (contracts.md M2). M1
    /// read commands bypass it and share the `repo` mutex instead.
    ops: OpQueue,
    /// Per-consumer stream tokens: kind -> (consumer_id, token) pairs in
    /// install order. A new install for the same (kind, consumer) cancels
    /// and replaces only that consumer's token (new view wins within a
    /// consumer); other consumers are unaffected. A Vec, not a map, keeps
    /// insertion order for oldest-eviction at the cap.
    streams: Mutex<StreamSlots>,
    /// Cached full-status snapshot for path-gated incremental refreshes
    /// ([`RepoHandle::status`]); keyed by the generation it was taken at,
    /// so any watcher/mutation bump invalidates it.
    status_cache: Mutex<Option<StatusSnapshot>>,
    /// What the watcher reported as changed SINCE the cached snapshot was
    /// taken (see [`StatusDirty`]). Lock order: `status_dirty` BEFORE
    /// `status_cache` everywhere (the watcher callback holds the dirty lock
    /// and peeks at the snapshot's generation; `status` holds the same
    /// order — never the reverse, or the two threads could deadlock).
    status_dirty: Mutex<StatusDirty>,
    /// Cached gitlink (mode 160000) index paths for `repo_list_dir` and
    /// incremental status submodule checks, keyed by `generation` so folder
    /// clicks skip locking `repo` and linearly scanning the index while nothing
    /// has changed. Leaf lock: never held while acquiring `repo`,
    /// `status_dirty`, or `status_cache`.
    gitlinks_cache: Mutex<Option<GitlinksCache>>,
    closed: AtomicBool,
    watcher: Mutex<Option<RepoWatcher>>,
    /// Where change announcements go once a wiring started the watcher
    /// (see [`ChangeSink`]). Leaf lock: never held while taking another.
    change_sink: Mutex<Option<Arc<ChangeSink>>>,
    /// Test-only probes pinning WHICH engine call a `status` run took
    /// (incremental merge vs full rescan); never read outside `#[cfg(test)]`
    /// builds.
    #[cfg(test)]
    probe_incremental_calls: AtomicU64,
    #[cfg(test)]
    probe_full_calls: AtomicU64,
    #[cfg(test)]
    probe_gitlinks_scans: AtomicU64,
}

/// Cached submodule gitlink paths from the index, valid while the repo
/// generation is unchanged.
struct GitlinksCache {
    generation: u64,
    paths: Arc<Vec<String>>,
}

/// A full-status snapshot cached for [`RepoHandle::status`]'s incremental
/// merge, valid while the repo generation is unchanged.
struct StatusSnapshot {
    generation: u64,
    status: RepoStatus,
}

/// The watcher-reported change set carried forward alongside
/// [`RepoHandle::status_cache`], so a watcher-driven
/// `repo_status(id, Some(paths))` can still merge incrementally even though
/// the batch bumped the generation BEFORE the caller runs: `Paths` says
/// "everything the watcher saw since the snapshot is in this set", so the
/// merge scans the caller's paths unioned with it.
///
/// `Full` is the safe default for anything the exact-set bookkeeping cannot
/// describe: head moves, full resyncs, `.git` churn (index writes can
/// restage every entry), truncated watcher batches (paths beyond the cap
/// exist), and a skipped generation — which is exactly what a mutation's
/// generation bump (`enqueue_mutation`, `enqueue_fs_mutation`,
/// `file_transfer`, manual bumps) produces between two batches, since those
/// bumps never extend the dirty set.
enum StatusDirty {
    /// The snapshot is valid at the current generation (a repopulated
    /// cache resets to this).
    Clean,
    /// Watcher batches since the snapshot unioned into `paths`, last seen
    /// at generation `last_gen` (every batch advanced the generation by
    /// exactly 1 over the snapshot / the previous entry).
    Paths {
        last_gen: u64,
        paths: HashSet<String>,
    },
    /// Unknown changes: only a full rescan refreshes the cache.
    Full,
}

/// Per-kind stream slots: kind name -> (consumer_id, token) pairs in
/// install order (see [`RepoHandle::streams`]).
type StreamSlots = HashMap<&'static str, Vec<(String, Arc<StreamHandle>)>>;

/// Where a repo's change announcements go. Installed by whichever wiring
/// starts the watcher — the desktop app ([`RepoManager::open`], Tauri
/// events) or the Host daemon ([`RepoHandle::ensure_watcher`], Session
/// events) — and shared with the op queue so a completed mutation's
/// announcement ([`RepoHandle::mutation_notifier`]) reaches exactly the
/// consumers the FS watcher feeds, on every lane.
#[derive(Clone)]
pub struct ChangeSink {
    pub on_batch: Arc<dyn Fn(&watcher::WatcherBatch) + Send + Sync>,
    pub on_state: Arc<dyn Fn(&watcher::RepoWatchStateEvent) + Send + Sync>,
}

/// Where a repo lives: the local filesystem, or a remote device over SSH.
#[derive(Clone)]
pub enum RepoBackend {
    Local,
    Remote(Arc<RemoteHandle>),
}

/// Per-repo remote state: the device session plus the change poller.
pub struct RemoteHandle {
    pub device_id: String,
    pub device_name: String,
    /// Absolute POSIX workdir path on the device.
    pub root: String,
    /// Shared cached absolute `.git` directory on the device, pre-populated
    /// from discovery so every [`RemoteGitEngine`] created via [`Self::git`]
    /// hits immediately without an extra SSH exec.
    pub git_dir: Arc<std::sync::OnceLock<String>>,
    pub session: Arc<crate::remote::transport::DeviceSession>,
    /// Repo-change poller (replaces the local FS watcher).
    pub poller: Mutex<Option<crate::remote::polling::RepoPoller>>,
    /// Poll interval seconds (from the device profile).
    pub poll_secs: u32,
}

impl RemoteHandle {
    /// A git engine bound to this repo (cheap: Arc clones).
    pub fn git(&self) -> crate::remote::engine::RemoteGitEngine {
        crate::remote::engine::RemoteGitEngine::with_git_dir(
            self.session.clone(),
            self.root.clone(),
            Arc::clone(&self.git_dir),
        )
    }

    /// An SFTP workspace bound to this repo.
    pub fn workspace(&self) -> crate::remote::workspace::RemoteWorkspace {
        crate::remote::workspace::RemoteWorkspace::new(self.session.clone(), self.root.clone())
    }
}

impl RepoHandle {
    /// Current generation (0 = no watcher activity since open).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Shared clone of the generation counter (the watcher bumps it).
    pub fn generation_shared(&self) -> Arc<AtomicU64> {
        self.generation.clone()
    }

    pub fn engine(&self) -> Arc<dyn GitEngine> {
        self.engine.clone()
    }

    /// M3 power/safety operations.
    // Unwired until the M3 IPC commands land; nothing reads it yet.
    #[allow(dead_code)]
    pub fn m3(&self) -> Arc<dyn GitEngineM3> {
        self.m3.clone()
    }

    /// M12 operations (signature verify, branch trash, worktree prune,
    /// bisect log).
    pub fn m12(&self) -> Arc<dyn GitEngineM12> {
        self.m12.clone()
    }

    /// M2: this repo's serial op queue (mutations + net ops).
    pub fn ops(&self) -> &OpQueue {
        &self.ops
    }

    /// The local git2 repository (Err for remote repos).
    pub fn repo(&self) -> Result<Arc<Mutex<git2::Repository>>, String> {
        self.repo
            .clone()
            .ok_or_else(|| "this project lives on a remote device".to_string())
    }

    /// The remote backend, when this repo lives on a device.
    pub fn remote(&self) -> Option<&Arc<RemoteHandle>> {
        match &self.backend {
            RepoBackend::Local => None,
            RepoBackend::Remote(remote) => Some(remote),
        }
    }

    pub fn is_remote(&self) -> bool {
        self.remote().is_some()
    }

    /// The device id for remote repos (None for local).
    pub fn device_id(&self) -> Option<String> {
        self.remote().map(|r| r.device_id.clone())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Gitlink (mode 160000) index paths — submodule checkout directories —
    /// cached by `generation`. Returns immediately on a cache hit without
    /// locking `self.repo`; on a miss, scans the index once and caches the
    /// result if the generation did not advance during the scan.
    pub fn gitlinks(&self) -> Arc<Vec<String>> {
        let generation = self.generation();
        if let Some(cached) = self.gitlinks_cache.lock().as_ref() {
            if cached.generation == generation {
                return Arc::clone(&cached.paths);
            }
        }
        let Some(repo) = &self.repo else {
            return Arc::new(Vec::new());
        };
        #[cfg(test)]
        self.probe_gitlinks_scans.fetch_add(1, Ordering::Relaxed);
        let paths: Arc<Vec<String>> = {
            let guard = repo.lock();
            match guard.index() {
                Ok(index) => Arc::new(
                    index
                        .iter()
                        .filter(|entry| entry.mode == 0o160000)
                        .map(|entry| String::from_utf8_lossy(&entry.path).into_owned())
                        .collect(),
                ),
                // Do not poison the cache on transient index read errors.
                Err(_) => return Arc::new(Vec::new()),
            }
        };
        if self.generation() == generation {
            *self.gitlinks_cache.lock() = Some(GitlinksCache {
                generation,
                paths: Arc::clone(&paths),
            });
        }
        paths
    }

    /// Cached gitlink paths using an already-borrowed [`git2::Repository`]
    /// (called from [`Self::status`], which already holds `self.repo`'s lock).
    /// Returns `None` if reading the index fails so callers can fall back
    /// conservatively without poisoning the cache.
    fn gitlinks_with_repo(
        &self,
        repo: &git2::Repository,
        generation: u64,
    ) -> Option<Arc<Vec<String>>> {
        if let Some(cached) = self.gitlinks_cache.lock().as_ref() {
            if cached.generation == generation {
                return Some(Arc::clone(&cached.paths));
            }
        }
        let index = repo.index().ok()?;
        let paths = Arc::new(
            index
                .iter()
                .filter(|entry| entry.mode == 0o160000)
                .map(|entry| String::from_utf8_lossy(&entry.path).into_owned())
                .collect::<Vec<_>>(),
        );
        if self.generation() == generation {
            *self.gitlinks_cache.lock() = Some(GitlinksCache {
                generation,
                paths: Arc::clone(&paths),
            });
        }
        Some(paths)
    }

    /// Current FS-watcher backend (`recommended` | `poll` | `dead`),
    /// mirrored from the debounce thread. `None` for remote repos, which
    /// poll instead of watching (diagnostics: `watch_mode`).
    pub fn watch_mode(&self) -> Option<crate::watcher::WatchMode> {
        self.watcher.lock().as_ref().map(|w| w.mode())
    }

    /// Start the FS watcher with caller-provided callbacks and remember
    /// them as this repo's [`ChangeSink`]. Both wirings go through here:
    /// the desktop app ([`RepoManager::open`]: emit Tauri events) and the
    /// Host daemon (no Tauri AppHandle: emit Session events). Status-cache
    /// bookkeeping (`note_watcher_batch`) runs before `on_batch`. Idempotent:
    /// a live watcher is kept and so is its sink; a dead one (restart
    /// budget + poll fallback exhausted) is replaced and the revival is
    /// announced through `on_state`.
    pub fn ensure_watcher<F, G>(self: &Arc<Self>, on_batch: F, on_state: G)
    where
        F: Fn(&watcher::WatcherBatch) + Send + Sync + 'static,
        G: Fn(&watcher::RepoWatchStateEvent) + Send + Sync + 'static,
    {
        let sink = Arc::new(ChangeSink {
            on_batch: Arc::new(on_batch),
            on_state: Arc::new(on_state),
        });
        let mut slot = self.watcher.lock();
        if slot.as_ref().is_none_or(|w| w.is_dead()) {
            let revived = slot.as_ref().is_some_and(|w| w.is_dead());
            let handle = self.clone();
            let batch_sink = Arc::clone(&sink);
            let state_sink = Arc::clone(&sink);
            *slot = Some(watcher::RepoWatcher::start(
                self.id.clone(),
                self.root.clone(),
                self.generation_shared(),
                move |batch: watcher::WatcherBatch| {
                    handle.note_watcher_batch(&batch);
                    (batch_sink.on_batch)(&batch);
                },
                move |state: watcher::RepoWatchStateEvent| (state_sink.on_state)(&state),
            ));
            *self.change_sink.lock() = Some(Arc::clone(&sink));
            if revived {
                (sink.on_state)(&watcher::RepoWatchStateEvent {
                    repo_id: self.id.clone(),
                    alive: true,
                    mode: watcher::WatchMode::Recommended,
                });
            }
        }
    }

    /// A clonable hook for the op queue's enqueue paths, called right
    /// after a ref-affecting mutation's generation bump. It announces the
    /// change to the watcher's own sink as a synthetic batch (`head_moved`
    /// and `full` set, no paths), so every consumer that restarts on a
    /// significant `repo-changed` — history, refs, the open diff, status —
    /// hears about the op the moment it finished.
    ///
    /// Before this, a mutation only bumped the generation and freshness
    /// depended on the FS watcher noticing the ref/index write, which a
    /// dead or degraded watcher, a paused remote poller, or a renamed repo
    /// id never delivered; the stale view then held until the next
    /// unrelated event or an app restart.
    ///
    /// Returns `None` when no wiring installed a sink (unwatched handles,
    /// unit tests).
    pub(crate) fn mutation_notifier(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let sink = self.change_sink.lock().clone()?;
        let repo_id = self.id.clone();
        Some(Arc::new(move || {
            (sink.on_batch)(&watcher::WatcherBatch {
                event: watcher::RepoChangedEvent {
                    repo_id: repo_id.clone(),
                    paths: Vec::new(),
                    head_moved: true,
                    full: true,
                },
                truncated: false,
            })
        }))
    }

    /// Register a stream token for `(kind, consumer)`, cancelling the
    /// previous token of the SAME consumer only (new view wins within a
    /// consumer; other consumers are unaffected). When the per-kind cap
    /// ([`MAX_STREAMS_PER_KIND`]) would overflow, the oldest consumer's
    /// token is evicted (cancelled). `consumer_id` absent → "default".
    pub fn begin_stream(&self, kind: StreamKind, consumer_id: Option<&str>) -> Arc<StreamHandle> {
        let consumer = consumer_id.unwrap_or(DEFAULT_CONSUMER).to_owned();
        let mut streams = self.streams.lock();
        let slots = streams.entry(kind.as_str()).or_default();
        if let Some(pos) = slots.iter().position(|(id, _)| *id == consumer) {
            let (_, previous) = slots.remove(pos);
            tracing::debug!(
                kind = kind.as_str(),
                consumer = %consumer,
                owner_thread = ?previous.owner_thread_id,
                "begin_stream: cancelled the consumer's previous stream"
            );
            previous.cancel();
        }
        let token = Arc::new(StreamHandle::new());
        slots.push((consumer, token.clone()));
        if slots.len() > MAX_STREAMS_PER_KIND {
            let (_, evicted) = slots.remove(0);
            tracing::debug!(
                kind = kind.as_str(),
                "begin_stream: cap exceeded, evicted the oldest consumer's stream"
            );
            evicted.cancel();
        }
        token
    }

    /// Cancel and remove the stream slot for `(kind, consumer)`, signalling
    /// the running stream thread via its [`StreamHandle`] token. Other
    /// consumers and other kinds are unaffected. `consumer_id` absent →
    /// "default" (same defaulting as [`Self::begin_stream`]). Returns
    /// `true` when a slot existed and was cancelled.
    pub fn cancel_stream(&self, kind: StreamKind, consumer_id: Option<&str>) -> bool {
        let consumer = consumer_id.unwrap_or(DEFAULT_CONSUMER);
        let mut streams = self.streams.lock();
        let Some(slots) = streams.get_mut(kind.as_str()) else {
            return false;
        };
        let Some(pos) = slots.iter().position(|(id, _)| id == consumer) else {
            return false;
        };
        let (_, token) = slots.remove(pos);
        tracing::debug!(
            kind = kind.as_str(),
            consumer = %consumer,
            owner_thread = ?token.owner_thread_id,
            "cancel_stream: cancelled the consumer's stream"
        );
        token.cancel();
        true
    }

    /// Status with path-gated incremental merge (contracts.md
    /// `repo_status`): with `Some(paths)` on a usable cache, only the
    /// touched pathspecs are rescanned and the fresh entries are spliced
    /// into the cached full snapshot. The cache is usable when it was taken
    /// at the current generation, OR when the watcher has carried forward
    /// an exact dirty-path set to the current generation
    /// ([`StatusDirty::Paths`], see [`RepoHandle::note_watcher_batch`]) —
    /// in which case the scan covers the caller's paths UNIONED with the
    /// dirty set, so a caller that only saw part of the changes still
    /// rescans all of them. A no-paths request (task 2.1: tab activation)
    /// is served straight from the cached snapshot — zero scans — when
    /// the dirty tracker is [`StatusDirty::Clean`] AND the snapshot sits
    /// at the current generation: `Clean` means the watcher chain saw
    /// nothing change since that snapshot, and every mutation bumps the
    /// generation, which the snapshot check catches. Every other case —
    /// a no-paths request with a `Paths`/`Full` tracker or a stale or
    /// absent snapshot, git-dir paths (index churn can restage
    /// everything), or a touched set over the size budget — falls back
    /// to a full rescan, which repopulates the cache. The returned
    /// [`RepoStatus`] has the same shape and path-sorted entries either
    /// way. The cache is keyed by the repo generation: any watcher batch
    /// or mutation bump invalidates it.
    pub fn status(
        &self,
        repo: &git2::Repository,
        paths: Option<&[String]>,
    ) -> EngineResult<RepoStatus> {
        let generation = self.generation();
        // Cached full serve (task 2.1): no-paths + Clean tracker + a
        // snapshot at the current generation returns the snapshot clone
        // without scanning (neither probe counter moves). Lock order:
        // `status_dirty` before `status_cache`; the generation is
        // re-checked under the locks so a bump racing this call misses
        // the cache instead of serving a snapshot the bump just staled.
        if paths.is_none_or(|p| p.is_empty()) {
            let dirty = self.status_dirty.lock();
            if matches!(&*dirty, StatusDirty::Clean) && self.generation() == generation {
                let cache = self.status_cache.lock();
                if let Some(snapshot) = cache.as_ref() {
                    if snapshot.generation == generation {
                        return Ok(snapshot.status.clone());
                    }
                }
            }
        }
        // Incremental eligibility (cheap checks first; conservative
        // fallbacks): a non-empty touched set within the size budget, no
        // git-dir paths (index churn can restage everything), and a cache
        // snapshot that is either fresh at this exact generation or carried
        // forward to it by an unbroken watcher dirty-path chain.
        let incremental: Option<(Vec<String>, Vec<StatusEntry>)> = match paths {
            Some(slice)
                if !slice.is_empty()
                    && slice.len() <= STATUS_INCREMENTAL_PATH_LIMIT
                    && !slice.iter().any(|p| is_incremental_disqualifying_path(p)) =>
            {
                // Lock order: status_dirty before status_cache (see the
                // field docs).
                let dirty = self.status_dirty.lock();
                let cache = self.status_cache.lock();
                match cache.as_ref() {
                    Some(snapshot)
                        if snapshot.generation == generation
                            || matches!(
                                &*dirty,
                                StatusDirty::Paths { last_gen, .. } if *last_gen == generation
                            ) =>
                    {
                        // Scan the caller's paths plus everything the
                        // watcher tracked at this generation.
                        let mut scan: Vec<String> = match &*dirty {
                            StatusDirty::Paths { last_gen, paths } if *last_gen == generation => {
                                paths.iter().cloned().collect()
                            }
                            _ => Vec::new(),
                        };
                        for p in slice {
                            if !scan.contains(p) {
                                scan.push(p.clone());
                            }
                        }
                        // The union can outgrow the budget (or start touching
                        // disqualifying paths) even when the caller's list
                        // alone fit: over it, splicing costs more than a fresh
                        // scan and rule/metadata edits need a full rescan.
                        if scan.len() <= STATUS_INCREMENTAL_PATH_LIMIT
                            && !scan.iter().any(|p| is_incremental_disqualifying_path(p))
                        {
                            Some((scan, snapshot.status.entries.clone()))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        // Refine the incremental candidate after releasing `status_dirty` and
        // `status_cache`:
        // - submodule gitlinks: edits inside a submodule affect the
        //   superproject's gitlink entry, which a nested pathspec misses;
        // - staged renames: HEAD→Index rename detection requires both sides of
        //   a rename to be visible, so touching either side forces a full
        //   rescan instead of corrupting the rename into Added/Deleted.
        let incremental: Option<(Vec<String>, Vec<StatusEntry>, git2::Pathspec)> = match incremental
        {
            Some((scan_paths, cached_entries)) => {
                let touches_submodule = match self.gitlinks_with_repo(repo, generation) {
                    Some(gitlinks) => scan_paths.iter().any(|p| {
                        gitlinks
                            .iter()
                            .any(|g| path_is_within(p, g) || path_is_within(g, p))
                    }),
                    None => true,
                };
                if touches_submodule {
                    None
                } else {
                    // Same pathspec semantics the engine scan uses, so removal
                    // and insertion cover exactly the same path set.
                    let spec = git2::Pathspec::new(scan_paths.iter().map(|p| p.as_str()))?;
                    let touches_rename = cached_entries.iter().any(|entry| {
                        entry.old_path.as_deref().is_some_and(|old| {
                            spec.matches_path(Path::new(&entry.path), git2::PathspecFlags::empty())
                                || spec.matches_path(Path::new(old), git2::PathspecFlags::empty())
                        })
                    });
                    if touches_rename {
                        None
                    } else {
                        Some((scan_paths, cached_entries, spec))
                    }
                }
            }
            None => None,
        };
        let status = match incremental {
            // Incremental merge: fresh entries for the touched paths only.
            Some((scan_paths, cached_entries, spec)) => {
                #[cfg(test)]
                self.probe_incremental_calls.fetch_add(1, Ordering::Relaxed);
                let mut fresh = self.engine.status(repo, Some(&scan_paths))?;
                let mut entries: Vec<StatusEntry> = cached_entries
                    .into_iter()
                    .filter(|entry| {
                        let touched_path =
                            spec.matches_path(Path::new(&entry.path), git2::PathspecFlags::empty());
                        let touched_old = entry.old_path.as_deref().is_some_and(|old| {
                            spec.matches_path(Path::new(old), git2::PathspecFlags::empty())
                        });
                        !(touched_path || touched_old)
                    })
                    .collect();
                entries.append(&mut fresh.entries);
                entries.sort_by(|a, b| {
                    a.path
                        .cmp(&b.path)
                        .then_with(|| a.old_path.cmp(&b.old_path))
                });
                fresh.entries = entries;
                fresh
            }
            // Full rescan.
            None => {
                #[cfg(test)]
                self.probe_full_calls.fetch_add(1, Ordering::Relaxed);
                self.engine.status(repo, None)?
            }
        };
        // Repopulate the cache only when the repo stayed still during the
        // scan: a mid-scan generation move means the snapshot is already
        // stale and the next call must rescan (and the batch's callback —
        // which runs only after its own bump — keeps the dirty tracker
        // authoritative).
        if self.generation() == generation {
            // Lock order: status_dirty before status_cache. Re-check
            // generation inside `status_dirty` so a watcher callback that
            // bumped and updated `status_dirty` right before we locked cannot
            // be overwritten with `Clean`.
            let mut dirty = self.status_dirty.lock();
            if self.generation() == generation {
                *self.status_cache.lock() = Some(StatusSnapshot {
                    generation,
                    status: status.clone(),
                });
                // The snapshot now describes the current generation exactly.
                *dirty = StatusDirty::Clean;
            }
        }
        Ok(status)
    }

    /// Watcher-side cache bookkeeping, called from `RepoManager::open`'s
    /// `on_batch` callback AFTER [`watcher`]'s generation bump: a plain
    /// path batch (no head move, no full resync, no `.git` path, not
    /// truncated) extends [`StatusDirty::Paths`] when it continues the
    /// exactly-one-generation chain from the cached snapshot / the previous
    /// entry; anything else degrades to [`StatusDirty::Full`]. The chain
    /// gap also covers mutation-driven generation bumps, which never extend
    /// the dirty set: a batch arriving after one sees a gap of 2+ and falls
    /// back to Full, and a `repo_status(Some(paths))` racing a mutation
    /// finds `last_gen` behind the current generation and rescans fully.
    /// Lock order: `status_dirty` before `status_cache`.
    fn note_watcher_batch(&self, batch: &watcher::WatcherBatch) {
        let event = &batch.event;
        let current = self.generation();
        let trackable = !batch.truncated
            && !event.full
            && !event.head_moved
            && !event.paths.is_empty()
            && !event
                .paths
                .iter()
                .any(|p| is_incremental_disqualifying_path(p));
        if !trackable {
            *self.status_dirty.lock() = StatusDirty::Full;
            return;
        }
        let mut dirty = self.status_dirty.lock();
        // The chain continues from the most recent tracked point: the
        // previous dirty entry, or the cached snapshot when the tracker was
        // clean. No snapshot (never scanned) means there is nothing to
        // carry forward.
        let anchor = match &*dirty {
            StatusDirty::Paths { last_gen, .. } => Some(*last_gen),
            StatusDirty::Clean => self
                .status_cache
                .lock()
                .as_ref()
                .map(|snapshot| snapshot.generation),
            StatusDirty::Full => None,
        };
        if anchor != current.checked_sub(1) {
            *dirty = StatusDirty::Full;
            return;
        }
        match &mut *dirty {
            StatusDirty::Paths { last_gen, paths } => {
                *last_gen = current;
                // Union: overlapping batches must never drop a path.
                paths.extend(event.paths.iter().cloned());
            }
            _ => {
                *dirty = StatusDirty::Paths {
                    last_gen: current,
                    paths: event.paths.iter().cloned().collect(),
                };
            }
        }
        // A dirty set over the merge budget can never be consumed
        // incrementally anyway (the union check in `status` falls back to a
        // full scan) — degrade to Full and bound the tracker's memory (a
        // hidden window can coalesce many batches into one refresh).
        let over_budget = matches!(
            &*dirty,
            StatusDirty::Paths { paths, .. } if paths.len() > STATUS_INCREMENTAL_PATH_LIMIT
        );
        if over_budget {
            *dirty = StatusDirty::Full;
        }
    }

    /// Test-only: `(incremental merges run, full rescans run)` since open,
    /// pinning WHICH engine call each `status` took.
    #[cfg(test)]
    fn status_path_counts(&self) -> (u64, u64) {
        (
            self.probe_incremental_calls.load(Ordering::Relaxed),
            self.probe_full_calls.load(Ordering::Relaxed),
        )
    }

    /// Tear down: mark closed, cancel streams, stop the watcher (or the
    /// remote poller). Idempotent.
    fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for (_, slots) in self.streams.lock().drain() {
            for (_, token) in slots {
                token.cancel();
            }
        }
        // M2 op queue: stop accepting new ops; the worker drains its
        // backlog (jobs still resolve) and then exits.
        self.ops.shutdown();
        // Dropping the watcher joins its debounce thread; dropping the
        // remote poller stops its thread.
        if let Some(remote) = self.remote() {
            drop(remote.poller.lock().take());
        }
        drop(self.watcher.lock().take());
    }
}

impl Drop for RepoHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Owns the handles for every open repo tab.
pub struct RepoManager {
    repos: Mutex<HashMap<RepoId, Arc<RepoHandle>>>,
    id_counter: AtomicU64,
}

impl RepoManager {
    pub fn new() -> Self {
        Self {
            repos: Mutex::new(HashMap::new()),
            id_counter: AtomicU64::new(0),
        }
    }

    pub fn get(&self, id: &RepoId) -> Option<Arc<RepoHandle>> {
        self.repos.lock().get(id).cloned()
    }

    /// Snapshot of every open handle (unordered) — diagnostics
    /// (`diagnostics_bundle`).
    pub fn all(&self) -> Vec<Arc<RepoHandle>> {
        self.repos.lock().values().cloned().collect()
    }

    /// Open (or reuse) the repo at/above `path` and start its FS watcher.
    /// IPC entry point for `repo_open`.
    pub fn open(&self, app: &tauri::AppHandle, path: &Path) -> EngineResult<RepoInfo> {
        let info = self.open_unwatched(path)?;
        if let Some(handle) = self.get(&info.repo_id) {
            // M2: op-progress events flow over the app emitter.
            handle
                .ops()
                .set_sink(Arc::new(crate::ops::TauriEventSink::new(app.clone())));
            // The watcher (and this repo's change sink, which the op
            // queue's post-mutation announcement shares) is wired by
            // `ensure_watcher`: a live watcher is kept, and one that
            // exhausted its restart budget AND its poll fallback is
            // replaced — making "reopen the repo to retry" literally
            // true. Without that check, `repo_open` reused the handle and
            // the repo silently watched nothing forever. Status-cache
            // bookkeeping runs in there on the watcher thread BEFORE the
            // frontend can react to the event: `repo_status(id,
            // Some(paths))` arrives after the batch and needs it folded
            // into the dirty tracker.
            let batch_app = app.clone();
            let state_app = app.clone();
            handle.ensure_watcher(
                move |batch| {
                    if let Err(err) = batch_app.emit(watcher::REPO_CHANGED_EVENT, &batch.event) {
                        tracing::warn!(
                            repo = %batch.event.repo_id.0,
                            error = %err,
                            "emit repo-changed failed"
                        );
                    }
                },
                move |state| {
                    if let Err(err) = state_app.emit(watcher::REPO_WATCH_STATE_EVENT, &state) {
                        tracing::warn!(
                            repo = %state.repo_id.0,
                            mode = ?state.mode,
                            error = %err,
                            "emit repo-watch-state failed"
                        );
                    }
                },
            );
        }
        Ok(info)
    }

    /// Open a repo without starting a watcher: discovery, bare rejection,
    /// handle insertion. Used by unit tests and by [`RepoManager::open`].
    pub fn open_unwatched(&self, path: &Path) -> EngineResult<RepoInfo> {
        let repo = git2::Repository::discover(path)?;
        if repo.is_bare() {
            return Err(EngineError::Invalid(format!(
                "bare repositories are not supported in M1: {}",
                repo.path().display()
            )));
        }
        let workdir = repo.workdir().ok_or_else(|| {
            EngineError::Invalid(format!(
                "repository has no workdir: {}",
                repo.path().display()
            ))
        })?;
        let root = normalize_root(workdir.to_path_buf());
        let git_dir = normalize_root(repo.path().to_path_buf());

        // Reuse an open handle for the same workdir: one watcher per repo.
        {
            let repos = self.repos.lock();
            for handle in repos.values() {
                if handle.root == root {
                    return Ok(repo_info_of(handle));
                }
            }
        }

        let repo_id = self.next_repo_id();
        let git_dir_for_gc = normalize_root(repo.path().to_path_buf());
        let handle = Arc::new(RepoHandle {
            id: repo_id.clone(),
            ops: OpQueue::new(repo_id),
            root,
            git_dir,
            repo: Some(Arc::new(Mutex::new(repo))),
            backend: RepoBackend::Local,
            generation: Arc::new(AtomicU64::new(0)),
            engine: default_engine(),
            m3: m3_engine(),
            m12: m12_engine(),
            streams: Mutex::new(HashMap::new()),
            status_cache: Mutex::new(None),
            status_dirty: Mutex::new(StatusDirty::Clean),
            gitlinks_cache: Mutex::new(None),
            closed: AtomicBool::new(false),
            watcher: Mutex::new(None),
            change_sink: Mutex::new(None),
            #[cfg(test)]
            probe_incremental_calls: AtomicU64::new(0),
            #[cfg(test)]
            probe_full_calls: AtomicU64::new(0),
            #[cfg(test)]
            probe_gitlinks_scans: AtomicU64::new(0),
        });
        let info = repo_info_of(&handle);
        self.repos.lock().insert(handle.id.clone(), handle);

        // M12: best-effort checkpoint auto-GC. The marker check + ref walk
        // run on their own thread so even a huge repo never delays an open;
        // the engine reopens its own handle (gc only reads/deletes hidden
        // refs) and every error is swallowed inside `maybe_auto_gc`.
        let _ = std::thread::Builder::new()
            .name("ckpt-auto-gc".to_owned())
            .spawn(move || {
                if let Ok(repo) = git2::Repository::open(&git_dir_for_gc) {
                    crate::engine::checkpoints::maybe_auto_gc(&repo);
                }
            });

        Ok(info)
    }

    /// Close a repo: cancel its streams, stop its watcher, drop the handle.
    /// Returns `false` when the repo was not open. Idempotent.
    pub fn close(&self, id: &RepoId) -> bool {
        match self.repos.lock().remove(id) {
            Some(handle) => {
                // Auth prompts belonging to this repo's net ops resolve as
                // cancelled now, not at their 60 s timeout (registry #4).
                crate::auth::broker().cancel_for_repo(id.0.as_str());
                handle.shutdown();
                true
            }
            None => false,
        }
    }

    /// Open (or reuse) a repo living on a remote device. `session` must be
    /// connected; discovery (toplevel resolve, bare rejection) runs on the
    /// device. Starts the change poller instead of an FS watcher.
    #[allow(clippy::too_many_arguments)]
    pub fn open_remote(
        &self,
        app: &tauri::AppHandle,
        device_id: &str,
        device_name: &str,
        poll_secs: u32,
        session: Arc<crate::remote::transport::DeviceSession>,
        path: &str,
    ) -> Result<RepoInfo, String> {
        let (root, git_dir) = crate::remote::engine::RemoteGitEngine::discover(&session, path)?;

        // Reuse an open handle for the same device+workdir (one poller per
        // repo). Local dedupe keys on root only; remote roots are device-
        // scoped, so compare the device first.
        {
            let repos = self.repos.lock();
            for handle in repos.values() {
                if let Some(remote) = handle.remote() {
                    if remote.device_id == device_id && remote.root == root {
                        let mut info = repo_info_of(handle);
                        info.device_id = Some(device_id.to_string());
                        return Ok(info);
                    }
                }
            }
        }

        let repo_id = self.next_repo_id();
        let cached_git_dir = Arc::new(std::sync::OnceLock::new());
        let _ = cached_git_dir.set(git_dir.clone());
        let remote = Arc::new(RemoteHandle {
            device_id: device_id.to_string(),
            device_name: device_name.to_string(),
            root: root.clone(),
            git_dir: cached_git_dir,
            session,
            poller: Mutex::new(None),
            poll_secs,
        });
        let handle = Arc::new(RepoHandle {
            id: repo_id.clone(),
            ops: OpQueue::new(repo_id.clone()),
            root: PathBuf::from(&root),
            git_dir: PathBuf::from(&git_dir),
            repo: None,
            backend: RepoBackend::Remote(remote.clone()),
            generation: Arc::new(AtomicU64::new(0)),
            engine: default_engine(),
            m3: m3_engine(),
            m12: m12_engine(),
            streams: Mutex::new(HashMap::new()),
            status_cache: Mutex::new(None),
            status_dirty: Mutex::new(StatusDirty::Clean),
            gitlinks_cache: Mutex::new(None),
            closed: AtomicBool::new(false),
            watcher: Mutex::new(None),
            change_sink: Mutex::new(None),
            #[cfg(test)]
            probe_incremental_calls: AtomicU64::new(0),
            #[cfg(test)]
            probe_full_calls: AtomicU64::new(0),
            #[cfg(test)]
            probe_gitlinks_scans: AtomicU64::new(0),
        });
        let mut info = repo_info_of(&handle);
        info.device_id = Some(device_id.to_string());
        self.repos.lock().insert(handle.id.clone(), handle.clone());

        // Progress events + the change poller (the remote watcher twin).
        handle
            .ops()
            .set_sink(Arc::new(crate::ops::TauriEventSink::new(app.clone())));
        let poller = crate::remote::polling::RepoPoller::start(
            repo_id.clone(),
            handle.generation_shared(),
            Arc::new(remote.git()),
            std::time::Duration::from_secs(poll_secs.max(1) as u64),
            app.clone(),
        )?;
        *remote.poller.lock() = Some(poller);

        Ok(info)
    }

    /// Unique repo id: timestamp + pid + counter, hex — no uuid dependency.
    fn next_repo_id(&self) -> RepoId {
        let counter = self.id_counter.fetch_add(1, Ordering::Relaxed);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        RepoId(format!("{millis:x}-{:x}-{counter:x}", std::process::id()))
    }
}

impl Default for RepoManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a repo-relative path disqualifies incremental status merging and
/// forces a full rescan:
/// - `.git` at root or nested inside a submodule (index/HEAD/ref churn can
///   affect arbitrary entries);
/// - `.gitignore`, `.gitattributes`, or `.gitmodules` at any depth (rule
///   changes can change the status of untouched paths across the tree);
/// - fnmatch glob metacharacters (`*`, `?`, `[`, `]`, `\`) so literal paths
///   such as `src/routes/[id]/page.svelte` are never misinterpreted as globs
///   by libgit2 pathspec matching.
fn is_incremental_disqualifying_path(path: &str) -> bool {
    path.split('/').any(|seg| {
        matches!(
            seg,
            ".git" | ".gitignore" | ".gitattributes" | ".gitmodules"
        )
    }) || path
        .bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'[' | b']' | b'\\'))
}

/// Whether repo-relative POSIX `path` equals `dir` or is nested strictly under
/// `dir`.
fn path_is_within(path: &str, dir: &str) -> bool {
    !dir.is_empty()
        && (path == dir
            || (path.len() > dir.len()
                && path.starts_with(dir)
                && path.as_bytes()[dir.len()] == b'/'))
}

/// Trim one trailing separator (keeping drive roots like `C:\` intact).
pub(crate) fn normalize_root(path: PathBuf) -> PathBuf {
    let s = path.as_os_str().to_string_lossy();
    if s.len() > 3 && (s.ends_with('/') || s.ends_with('\\')) {
        PathBuf::from(&s[..s.len() - 1])
    } else {
        path
    }
}

fn repo_info_of(handle: &RepoHandle) -> RepoInfo {
    let root = handle.root.to_string_lossy().into_owned();
    let name = handle
        .root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.clone());
    RepoInfo {
        repo_id: handle.id.clone(),
        root,
        name,
        bare: false,
        git_dir: handle.git_dir.to_string_lossy().into_owned(),
        device_id: handle.device_id(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mygitui project root: `CARGO_MANIFEST_DIR` is `src-tauri`, so one
    /// `pop()` reaches the root that holds `scripts/` and `fixtures/`.
    fn project_root() -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p
    }

    fn fixtures_basic() -> PathBuf {
        project_root().join("fixtures").join("basic")
    }

    fn fixtures_conflicted() -> PathBuf {
        project_root().join("fixtures").join("conflicted")
    }

    /// Generate fixtures if missing (requires git; `bash` from Git Bash on
    /// Windows). Tolerates a concurrent regeneration by another lane's test
    /// bootstrap: the script wipes and recreates `fixtures/`, so generation
    /// is single-flighted — parallel tests queue on the lock instead of each
    /// running the script and wiping it out from under the others.
    fn ensure_fixtures() {
        static BOOTSTRAP: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        if fixtures_basic().join(".git").exists() {
            return;
        }
        let _guard = BOOTSTRAP.lock();
        // A sibling test may have finished generating while we waited.
        if fixtures_basic().join(".git").exists() {
            return;
        }
        // On Windows, a bare `bash` on PATH can resolve to the WSL launcher
        // (System32\bash.exe), which exits 1 on distro-less runner images.
        // Fall back to Git for Windows' own bash, which the script targets.
        #[cfg(windows)]
        let candidates: Vec<std::ffi::OsString> = vec![
            "bash".into(),
            "C:\\Program Files\\Git\\bin\\bash.exe".into(),
        ];
        #[cfg(not(windows))]
        let candidates: Vec<std::ffi::OsString> = vec!["bash".into()];
        let mut last_status = None;
        for _ in 0..3 {
            for bash in &candidates {
                let Ok(status) = std::process::Command::new(bash)
                    .arg("scripts/make-fixtures.sh")
                    .current_dir(project_root())
                    .status()
                else {
                    last_status = None;
                    continue;
                };
                last_status = Some(status);
                if status.success() && fixtures_basic().join(".git").exists() {
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        panic!(
            "scripts/make-fixtures.sh failed (last status: {last_status:?}); fixtures still missing under {}",
            fixtures_basic().display()
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mygitui-repo-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn open_close_roundtrip() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&fixtures_basic()).expect("open basic");

        assert!(!info.bare);
        assert_eq!(info.name, "basic");
        assert!(info.root.replace('\\', "/").ends_with("fixtures/basic"));
        assert!(info
            .git_dir
            .replace('\\', "/")
            .ends_with("fixtures/basic/.git"));

        let id = info.repo_id;
        assert!(mgr.get(&id).is_some());
        assert!(mgr.close(&id));
        assert!(mgr.get(&id).is_none());
        assert!(!mgr.close(&id), "close must be idempotent");
    }

    #[test]
    fn discover_from_subdirectory_finds_root() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let from_root = mgr.open_unwatched(&fixtures_basic()).expect("open");
        let from_src = mgr
            .open_unwatched(&fixtures_basic().join("src"))
            .expect("discover from subdir");
        // Same workdir → the open handle is reused.
        assert_eq!(from_root.repo_id, from_src.repo_id);
        assert!(from_src.root.replace('\\', "/").ends_with("fixtures/basic"));
    }

    #[test]
    fn reopen_same_workdir_reuses_handle() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let first = mgr.open_unwatched(&fixtures_basic()).unwrap();
        let second = mgr.open_unwatched(&fixtures_basic()).unwrap();
        assert_eq!(first.repo_id, second.repo_id);
    }

    #[test]
    fn different_repos_get_different_ids() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let basic = mgr.open_unwatched(&fixtures_basic()).unwrap();
        let conflicted = mgr.open_unwatched(&fixtures_conflicted()).unwrap();
        assert_ne!(basic.repo_id, conflicted.repo_id);
        assert!(mgr.close(&basic.repo_id));
        assert!(mgr.close(&conflicted.repo_id));
    }

    #[test]
    fn bare_repo_rejected() {
        let dir = temp_dir("bare");
        git2::Repository::init_opts(&dir, git2::RepositoryInitOptions::new().bare(true))
            .expect("init bare repo");
        let mgr = RepoManager::new();
        let err = mgr.open_unwatched(&dir).expect_err("bare must be rejected");
        assert!(matches!(err, EngineError::Invalid(_)), "got: {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_repo_rejected() {
        let dir = temp_dir("empty");
        let mgr = RepoManager::new();
        let err = mgr
            .open_unwatched(&dir)
            .expect_err("non-repo path must be rejected");
        assert!(matches!(err, EngineError::Git(_)), "got: {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generation_counter_is_shared() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&fixtures_basic()).unwrap();
        let handle = mgr.get(&info.repo_id).unwrap();
        assert_eq!(handle.generation(), 0);
        // The watcher holds exactly this counter.
        handle.generation_shared().fetch_add(1, Ordering::Relaxed);
        assert_eq!(handle.generation(), 1);
        mgr.close(&info.repo_id);
    }

    #[test]
    fn same_consumer_replacement_cancels_and_close_cancels_all() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&fixtures_basic()).unwrap();
        let handle = mgr.get(&info.repo_id).unwrap();

        let first = handle.begin_stream(StreamKind::Log, Some("main"));
        assert!(!first.is_cancelled());
        let second = handle.begin_stream(StreamKind::Log, Some("main"));
        assert!(
            first.is_cancelled(),
            "same-consumer replacement cancels the old token"
        );
        assert!(!second.is_cancelled());

        // Other consumers on the same kind are unaffected (new view wins
        // within a consumer only).
        let other = handle.begin_stream(StreamKind::Log, Some("popout"));
        assert!(!second.is_cancelled());
        assert!(!other.is_cancelled());

        // Stream kinds are independent maps.
        let history = handle.begin_stream(StreamKind::FileHistory, None);
        let diff = handle.begin_stream(StreamKind::Diff, None);
        assert!(!second.is_cancelled());
        assert!(!history.is_cancelled());
        assert!(!diff.is_cancelled());

        mgr.close(&info.repo_id);
        assert!(second.is_cancelled());
        assert!(other.is_cancelled());
        assert!(history.is_cancelled());
        assert!(diff.is_cancelled());
        assert!(handle.is_closed());
    }

    #[test]
    fn per_kind_stream_cap_evicts_the_oldest_consumer() {
        ensure_fixtures();
        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&fixtures_basic()).unwrap();
        let handle = mgr.get(&info.repo_id).unwrap();

        let mut tokens = Vec::new();
        for i in 0..MAX_STREAMS_PER_KIND {
            tokens.push(handle.begin_stream(StreamKind::Log, Some(&format!("c{i}"))));
        }
        assert!(
            tokens.iter().all(|t| !t.is_cancelled()),
            "up to the cap nothing is evicted"
        );
        // One more consumer: the oldest entry ("c0") is evicted+cancelled.
        let newest = handle.begin_stream(StreamKind::Log, Some("overflow"));
        assert!(tokens[0].is_cancelled(), "oldest consumer evicted at cap");
        assert!(
            tokens[1..].iter().all(|t| !t.is_cancelled()),
            "later consumers survive eviction"
        );
        assert!(!newest.is_cancelled());

        // Same-consumer re-install does not evict anyone else.
        let replaced = handle.begin_stream(StreamKind::Log, Some("c1"));
        assert!(tokens[1].is_cancelled(), "replaced consumer cancelled");
        assert!(!replaced.is_cancelled());
        assert!(!newest.is_cancelled(), "other consumers untouched");
        mgr.close(&info.repo_id);
    }

    #[test]
    fn incremental_status_merge_matches_full_rescan() {
        use crate::engine::types::ChangeKind;

        let dir = temp_dir("status-incr");
        git2::Repository::init(&dir).expect("init repo");
        let base = dir.join("a.txt");
        let other = dir.join("b.txt");
        std::fs::write(&base, "one\n").unwrap();
        std::fs::write(&other, "two\n").unwrap();
        // The index borrows its repo: keep the handle alive alongside it.
        // Commit both files so the baseline status is clean (unborn HEAD
        // would list the staged files as index-side additions).
        let setup_repo = git2::Repository::open(&dir).unwrap();
        let mut index = setup_repo.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.add_path(Path::new("b.txt")).unwrap();
        let tree_oid = index.write_tree().unwrap();
        let sig = git2::Signature::now("t", "t@example.test").unwrap();
        {
            let tree = setup_repo.find_tree(tree_oid).unwrap();
            setup_repo
                .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        index.write().unwrap();
        drop(index);
        drop(setup_repo);

        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&dir).unwrap();
        let handle = mgr.get(&info.repo_id).unwrap();
        let repo = handle.repo().unwrap();

        // Full rescan populates the cache.
        let full = handle.status(&repo.lock(), None).unwrap();
        assert!(full.entries.is_empty(), "clean baseline");

        // Modify a.txt, then an incremental refresh over [a.txt]: the cache
        // is still fresh (no watcher runs here — the touched path is the
        // caller's claim), so the merge path runs and must equal a full
        // rescan (same entries, same order).
        std::fs::write(&base, "one\ntwo\n").unwrap();
        let incremental = handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        let full_after = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(incremental.entries, full_after.entries);
        assert_eq!(incremental.entries.len(), 1);
        assert_eq!(incremental.entries[0].path, "a.txt");
        assert_eq!(incremental.entries[0].worktree, ChangeKind::Modified);

        // Delete + add mix in one batch: merge covers both paths.
        std::fs::remove_file(&other).unwrap();
        let added = dir.join("c.txt");
        std::fs::write(&added, "three\n").unwrap();
        let incremental = handle
            .status(
                &repo.lock(),
                Some(&["b.txt".to_string(), "c.txt".to_string()]),
            )
            .unwrap();
        let full_after = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(incremental.entries, full_after.entries);
        assert_eq!(
            incremental
                .entries
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a.txt", "b.txt", "c.txt"],
            "a.txt still modified, b.txt reported deleted, c.txt added, path-sorted"
        );
        assert_eq!(incremental.entries[1].worktree, ChangeKind::Deleted);

        // Staging touches `.git/index`: git-dir paths fall back to a full
        // rescan (conservative — staging can restage everything).
        let staging_repo = git2::Repository::open(&dir).unwrap();
        let mut index = staging_repo.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.write().unwrap();
        drop(index);
        drop(staging_repo);
        let staged = handle
            .status(&repo.lock(), Some(&[".git/index".to_string()]))
            .unwrap();
        let full_after = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(staged.entries, full_after.entries);
        assert!(
            staged
                .entries
                .iter()
                .any(|e| e.path == "a.txt" && e.index != ChangeKind::Unmodified),
            "staged entry present after the fallback rescan"
        );

        // A generation move invalidates the cache: the merge must not run
        // against a stale snapshot (next call rescans fully and matches).
        handle.generation_shared().fetch_add(1, Ordering::Relaxed);
        std::fs::write(&base, "one\ntwo\nthree\n").unwrap();
        let after_bump = handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        let full_after = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(after_bump.entries, full_after.entries);

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ===== perf: R1 =====
    //
    // Watch-driven cache contract: a watcher batch followed by
    // `repo_status(id, Some(paths))` must take the incremental hit path on
    // plain workdir edits, while `.git/index` batches, `head_moved`, `full`
    // batches, truncated batches, and mutation-style generation bumps all
    // force a full rescan. Batches are driven directly — the generation
    // bump + `note_watcher_batch` pair is exactly what `watcher::emit` and
    // `RepoManager::open`'s `on_batch` closure do — so plain `cargo test`
    // needs no OS watcher. The observable for "which path ran" is the
    // test-only probe counters on the engine call sites.

    /// A repo with committed `a.txt` + `b.txt`, opened unwatched so tests
    /// drive batches themselves.
    fn committed_two_file_repo(tag: &str) -> (PathBuf, RepoManager, RepoInfo, Arc<RepoHandle>) {
        let dir = temp_dir(tag);
        git2::Repository::init(&dir).expect("init repo");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "two\n").unwrap();
        let repo = git2::Repository::open(&dir).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.add_path(Path::new("b.txt")).unwrap();
        let tree_oid = index.write_tree().unwrap();
        let sig = git2::Signature::now("t", "t@example.test").unwrap();
        {
            let tree = repo.find_tree(tree_oid).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        index.write().unwrap();
        drop(index);
        drop(repo);

        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&dir).expect("open");
        let handle = mgr.get(&info.repo_id).expect("handle");
        (dir, mgr, info, handle)
    }

    /// Deliver one batch exactly as production does: `watcher::emit` bumps
    /// the generation BEFORE invoking `on_batch`, and the callback folds
    /// the batch into the dirty tracker.
    fn deliver_batch(
        handle: &RepoHandle,
        paths: &[&str],
        head_moved: bool,
        full: bool,
        truncated: bool,
    ) {
        handle.generation_shared().fetch_add(1, Ordering::Relaxed);
        handle.note_watcher_batch(&watcher::WatcherBatch {
            event: watcher::RepoChangedEvent {
                repo_id: handle.id.clone(),
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                head_moved,
                full,
            },
            truncated,
        });
    }

    /// A watch-triggered `repo_status(id, Some(paths))` on a plain workdir
    /// edit takes the incremental hit path (one incremental engine call,
    /// zero extra full scans) and matches a full rescan exactly.
    #[test]
    fn watch_batch_paths_take_the_incremental_hit_path() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-hit");
        let repo = handle.repo().unwrap();

        // Baseline full scan populates the cache.
        let baseline = handle.status(&repo.lock(), None).unwrap();
        assert!(baseline.entries.is_empty(), "clean baseline");
        assert_eq!(handle.status_path_counts(), (0, 1));

        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        deliver_batch(&handle, &["a.txt"], false, false, false);
        let incremental = handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (1, 1),
            "the watch-driven call must take the incremental hit path"
        );
        assert_eq!(incremental.entries.len(), 1);
        assert_eq!(incremental.entries[0].path, "a.txt");
        assert_eq!(incremental.entries[0].worktree, ChangeKind::Modified);
        let full = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(
            incremental.entries, full.entries,
            "merge equals a full rescan"
        );

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Overlapping watcher batches union into the dirty set: a caller that
    /// only learned of the LAST batch's paths still rescans every batched
    /// path.
    #[test]
    fn overlapping_watcher_batches_union_never_drops_a_path() {
        let (dir, mgr, info, handle) = committed_two_file_repo("r1-union");
        let repo = handle.repo().unwrap();
        handle.status(&repo.lock(), None).unwrap();

        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("b.txt"), "two\nthree\n").unwrap();
        deliver_batch(&handle, &["a.txt"], false, false, false);
        deliver_batch(&handle, &["b.txt"], false, false, false);

        // The caller only passes the newest batch's path; the dirty union
        // must carry a.txt into the scan.
        let merged = handle
            .status(&repo.lock(), Some(&["b.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (1, 1),
            "incremental despite the one-path caller"
        );
        let paths: Vec<&str> = merged.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["a.txt", "b.txt"],
            "both batched paths rescanned"
        );

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.git/index` batch degrades to Full even when the caller passes
    /// clean workdir paths (index churn can restage every entry), and the
    /// rescan sees the staged change.
    #[test]
    fn git_index_batches_force_a_full_rescan() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-gitindex");
        let repo = handle.repo().unwrap();
        handle.status(&repo.lock(), None).unwrap();

        // Modify a.txt in the workdir, then stage it (staging an
        // unmodified file would record HEAD's content and change nothing).
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        let staging = git2::Repository::open(&dir).unwrap();
        let mut index = staging.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.write().unwrap();
        drop(index);
        drop(staging);

        deliver_batch(&handle, &[".git/index"], false, false, false);
        let staged = handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "a .git/ batch must degrade the cache to Full"
        );
        assert!(
            staged
                .entries
                .iter()
                .any(|e| e.path == "a.txt" && e.index != ChangeKind::Unmodified),
            "the full rescan sees the staged entry"
        );

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `head_moved`, `full`, and truncated batches all transition the
    /// tracker to Full: each watch-driven refresh rescans fully.
    #[test]
    fn head_moved_full_and_truncated_batches_force_a_full_rescan() {
        enum BatchVariant {
            HeadMoved,
            Full,
            Truncated,
        }
        let (dir, mgr, info, handle) = committed_two_file_repo("r1-full-variants");
        let repo = handle.repo().unwrap();

        let variants = [
            ("head_moved", BatchVariant::HeadMoved),
            ("full", BatchVariant::Full),
            ("truncated", BatchVariant::Truncated),
        ];
        for (label, variant) in variants {
            // Fresh cache at the current generation.
            handle.status(&repo.lock(), None).unwrap();
            let (incremental_before, full_before) = handle.status_path_counts();
            std::fs::write(dir.join("a.txt"), format!("edit for {label}\n")).unwrap();
            match variant {
                BatchVariant::HeadMoved => {
                    deliver_batch(&handle, &["src/x.rs"], true, false, false)
                }
                BatchVariant::Full => deliver_batch(&handle, &[], false, true, false),
                BatchVariant::Truncated => {
                    deliver_batch(&handle, &["src/x.rs"], false, false, true)
                }
            }
            handle
                .status(&repo.lock(), Some(&["a.txt".to_string()]))
                .unwrap();
            let (incremental_after, full_after) = handle.status_path_counts();
            assert_eq!(
                incremental_after, incremental_before,
                "{label} batch must not take an incremental merge"
            );
            assert_eq!(
                full_after,
                full_before + 1,
                "{label} batch must force exactly one full rescan"
            );
        }

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mutation-style generation bumps (no batch, no dirty update — what
    /// `enqueue_mutation` / `enqueue_fs_mutation` / `file_transfer` and a
    /// manual bump do) force a full rescan on the next
    /// `repo_status(Some(paths))`, and the chain recovers afterwards.
    #[test]
    fn mutation_bumps_force_full_then_the_chain_recovers() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-mutation");
        let repo = handle.repo().unwrap();
        handle.status(&repo.lock(), None).unwrap();

        // A mutation bumps the generation without extending the dirty set.
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        handle.generation_shared().fetch_add(1, Ordering::Relaxed);
        handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "a bare generation bump must force a full rescan"
        );
        // The rescan repopulated the cache at the new generation: the next
        // chained batch takes the incremental path again (deltas, since the
        // verification rescan below also counts as a full).
        let full_after = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(full_after.entries[0].worktree, ChangeKind::Modified);
        let (incremental_before, full_before) = handle.status_path_counts();
        std::fs::write(dir.join("b.txt"), "two\nthree\n").unwrap();
        deliver_batch(&handle, &["b.txt"], false, false, false);
        let merged = handle
            .status(&repo.lock(), Some(&["b.txt".to_string()]))
            .unwrap();
        let (incremental_after, full_after) = handle.status_path_counts();
        assert_eq!(
            (
                incremental_after - incremental_before,
                full_after - full_before
            ),
            (1, 0),
            "the dirty chain rebuilds after the mutation-driven rescan"
        );
        assert_eq!(merged.entries.len(), 2);

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A generation skipped BETWEEN batches (a mutation raced between two
    /// watcher batches) breaks the +1 chain: the next batch degrades to
    /// Full, and a rescan re-arms the chain.
    #[test]
    fn skipped_generation_between_batches_degrades_to_full() {
        let (dir, mgr, info, handle) = committed_two_file_repo("r1-gap");
        let repo = handle.repo().unwrap();
        handle.status(&repo.lock(), None).unwrap();

        deliver_batch(&handle, &["a.txt"], false, false, false); // gen 1: Paths{1}
        handle.generation_shared().fetch_add(1, Ordering::Relaxed); // gen 2: mutation
        deliver_batch(&handle, &["b.txt"], false, false, false); // gen 3: gap 1→3

        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "a skipped generation must degrade the chain to Full"
        );

        // A rescan re-arms the chain for the next batch (deltas: the
        // verification rescan itself counts as a full).
        handle.status(&repo.lock(), None).unwrap();
        let (incremental_before, full_before) = handle.status_path_counts();
        std::fs::write(dir.join("b.txt"), "two\nthree\n").unwrap();
        deliver_batch(&handle, &["b.txt"], false, false, false);
        handle
            .status(&repo.lock(), Some(&["b.txt".to_string()]))
            .unwrap();
        let (incremental_after, full_after) = handle.status_path_counts();
        assert_eq!(
            (
                incremental_after - incremental_before,
                full_after - full_before
            ),
            (1, 0),
            "the chain re-arms after the full rescan"
        );

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dirty set over the incremental budget can never be merged: a
    /// single oversized (but not truncated, not `.git/`) batch degrades to
    /// Full and the refresh rescans fully.
    #[test]
    fn oversized_dirty_set_degrades_to_a_full_rescan() {
        let (dir, mgr, info, handle) = committed_two_file_repo("r1-overbudget");
        let repo = handle.repo().unwrap();
        handle.status(&repo.lock(), None).unwrap();

        let oversized: Vec<String> = (0..=STATUS_INCREMENTAL_PATH_LIMIT)
            .map(|i| format!("f{i}.txt"))
            .collect();
        let refs: Vec<&str> = oversized.iter().map(|s| s.as_str()).collect();
        deliver_batch(&handle, &refs, false, false, false);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "an over-budget dirty set must fall back to a full rescan"
        );

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ===== task 2.1: cached status on tab activation =====

    /// A no-paths (`None`, or the empty-slice spelling of the same full
    /// request) status call on a `Clean` tracker with a snapshot at the
    /// current generation returns the cached snapshot with ZERO scans
    /// (neither probe counter moves) — this is what makes tab activation
    /// of an untouched repo free. A watcher batch that moves the tracker
    /// to `Paths` (or `Full` via `head_moved`) forces the next no-paths
    /// call to scan fully and see the edit; the rescan re-arms the serve.
    #[test]
    fn no_paths_status_serves_the_clean_cache_without_scanning() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-cached-full-serve");
        let repo = handle.repo().unwrap();

        // First-ever call: no snapshot exists yet, so it scans (the
        // tracker starts `Clean`, but there is nothing to serve).
        let first = handle.status(&repo.lock(), None).unwrap();
        assert!(first.entries.is_empty(), "clean baseline");
        assert_eq!(handle.status_path_counts(), (0, 1));

        // Warm cache + Clean + current generation: served, no scan.
        let cached = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 1),
            "a clean no-paths call must return the cached snapshot, not rescan"
        );
        assert_eq!(cached.entries, first.entries);
        // `Some(&[])` is the same full request and serves the same way.
        let empty = handle.status(&repo.lock(), Some(&[])).unwrap();
        assert_eq!(handle.status_path_counts(), (0, 1));
        assert_eq!(empty.entries, first.entries);

        // A watcher batch moves the tracker to `Paths`: the next
        // no-paths call must NOT serve the (now stale) snapshot — it
        // rescans fully (full +1, no incremental) and sees the edit.
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        deliver_batch(&handle, &["a.txt"], false, false, false);
        let after_batch = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "a Paths-dirty no-paths call must fall back to a full rescan"
        );
        assert_eq!(after_batch.entries.len(), 1);
        assert_eq!(after_batch.entries[0].path, "a.txt");
        assert_eq!(after_batch.entries[0].worktree, ChangeKind::Modified);

        // The rescan repopulated the cache and reset the tracker to
        // Clean at the new generation: served again, still no scans.
        let served = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(handle.status_path_counts(), (0, 2));
        assert_eq!(served.entries, after_batch.entries);

        // A `head_moved` batch degrades the tracker to `Full`: again the
        // no-paths call scans instead of serving.
        std::fs::write(dir.join("b.txt"), "two\nthree\n").unwrap();
        deliver_batch(&handle, &["b.txt"], true, false, false);
        let after_head = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 3),
            "a Full-dirty no-paths call must fall back to a full rescan"
        );
        assert_eq!(after_head.entries.len(), 2);

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bare generation bump (mutation-style: no watcher batch, tracker
    /// untouched and still `Clean`) invalidates the cached snapshot by
    /// the generation check alone: the next no-paths call scans fully
    /// and sees the change, then serves from the repopulated cache.
    #[test]
    fn generation_bump_invalidates_the_cached_full_snapshot() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-cached-gen-bump");
        let repo = handle.repo().unwrap();

        handle.status(&repo.lock(), None).unwrap();
        assert_eq!(handle.status_path_counts(), (0, 1));
        // Warm + Clean: the activation-style call is served for free.
        handle.status(&repo.lock(), None).unwrap();
        assert_eq!(handle.status_path_counts(), (0, 1));

        std::fs::write(dir.join("b.txt"), "two\nthree\n").unwrap();
        handle.generation_shared().fetch_add(1, Ordering::Relaxed);
        let after = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "a generation bump must force a scan even though the tracker is still Clean"
        );
        assert_eq!(after.entries.len(), 1);
        assert_eq!(after.entries[0].path, "b.txt");
        assert_eq!(after.entries[0].worktree, ChangeKind::Modified);

        // Repopulated at the new generation: the next call serves again.
        let served = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(handle.status_path_counts(), (0, 2));
        assert_eq!(served.entries, after.entries);

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ===== perf: R14 =====

    #[test]
    fn gitlinks_cache_hits_same_generation_and_invalidates_on_bump() {
        let (dir, mgr, info, handle) = committed_two_file_repo("r14-gitlinks");

        // First call scans the index (no submodules yet).
        let first = handle.gitlinks();
        assert!(first.is_empty());
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 1);

        // Second call at the same generation hits the cache (zero extra index scans).
        let second = handle.gitlinks();
        assert!(second.is_empty());
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(&first, &second));

        // Add a gitlink (mode 0o160000) entry to the index and bump generation.
        {
            let repo = handle.repo().unwrap();
            let guard = repo.lock();
            let head_oid = guard.head().unwrap().peel_to_commit().unwrap().id();
            let mut idx = guard.index().unwrap();
            idx.add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o160000,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: head_oid,
                flags: 0,
                flags_extended: 0,
                path: b"vendor/sub".to_vec(),
            })
            .unwrap();
            idx.write().unwrap();
        }
        handle.generation_shared().fetch_add(1, Ordering::Relaxed);

        let third = handle.gitlinks();
        assert_eq!(*third, vec!["vendor/sub".to_string()]);
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 2);

        // Subsequent call at the new generation hits the cache again.
        let fourth = handle.gitlinks();
        assert_eq!(*fourth, vec!["vendor/sub".to_string()]);
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 2);

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitignore_gitattributes_and_gitmodules_edits_force_full_rescan() {
        let (dir, mgr, info, handle) = committed_two_file_repo("r1-rule-files");
        let repo = handle.repo().unwrap();

        // Untracked file that a subsequent `.gitignore` edit will hide.
        std::fs::write(dir.join("build.log"), "noisy\n").unwrap();
        let baseline = handle.status(&repo.lock(), None).unwrap();
        assert!(baseline.entries.iter().any(|e| e.path == "build.log"));
        assert_eq!(handle.status_path_counts(), (0, 1));

        // Adding `.gitignore` must degrade to a full rescan so `build.log`
        // disappears even though only `.gitignore` was reported changed.
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        deliver_batch(&handle, &[".gitignore"], false, false, false);
        let after = handle
            .status(&repo.lock(), Some(&[".gitignore".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            ".gitignore edits must force a full rescan"
        );
        // Since 1.7 the engine surfaces ignored entries (dir-collapsed) in
        // their own kind instead of dropping them: after the forced full
        // rescan `build.log` must be present as Ignored, not Untracked.
        let build_log = after
            .entries
            .iter()
            .find(|e| e.path == "build.log")
            .unwrap_or_else(|| panic!("build.log missing after full rescan: {:?}", after.entries));
        assert_eq!(
            build_log.worktree,
            crate::engine::types::ChangeKind::Ignored,
            "ignored file must report Ignored after full rescan: {:?}",
            after.entries
        );
        assert!(after.entries.iter().any(|e| e.path == ".gitignore"));

        // Nested `.gitignore`, `.gitattributes`, `.gitmodules`, and nested `.git`
        // segments also disqualify incremental status.
        for path in [
            "nested/.gitignore",
            ".gitattributes",
            "dir/.gitattributes",
            ".gitmodules",
            "sub/.git",
            "sub/.git/HEAD",
            ".git",
        ] {
            assert!(
                is_incremental_disqualifying_path(path),
                "{path} must disqualify incremental status"
            );
        }
        assert!(!is_incremental_disqualifying_path(
            ".github/workflows/ci.yml"
        ));
        assert!(!is_incremental_disqualifying_path("src/main.rs"));

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_rename_touch_forces_full_rescan_and_preserves_rename() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-staged-rename");
        let repo = handle.repo().unwrap();

        // Stage a rename `a.txt` -> `a_renamed.txt`.
        std::fs::rename(dir.join("a.txt"), dir.join("a_renamed.txt")).unwrap();
        {
            let staging = git2::Repository::open(&dir).unwrap();
            let mut idx = staging.index().unwrap();
            idx.remove_path(Path::new("a.txt")).unwrap();
            idx.add_path(Path::new("a_renamed.txt")).unwrap();
            idx.write().unwrap();
        }

        let baseline = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(baseline.entries.len(), 1);
        assert_eq!(baseline.entries[0].path, "a_renamed.txt");
        assert_eq!(baseline.entries[0].old_path.as_deref(), Some("a.txt"));
        assert_eq!(baseline.entries[0].index, ChangeKind::Renamed);
        assert_eq!(handle.status_path_counts(), (0, 1));

        // Touching the new side of the staged rename forces a full rescan so
        // HEAD→Index rename detection keeps `old_path: Some("a.txt")`.
        std::fs::write(dir.join("a_renamed.txt"), "one\nedited\n").unwrap();
        deliver_batch(&handle, &["a_renamed.txt"], false, false, false);
        let after_new = handle
            .status(&repo.lock(), Some(&["a_renamed.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "touching a staged rename's new path must fall back to full rescan"
        );
        let renamed = after_new
            .entries
            .iter()
            .find(|e| e.path == "a_renamed.txt")
            .expect("renamed entry preserved");
        assert_eq!(renamed.old_path.as_deref(), Some("a.txt"));
        assert_eq!(renamed.index, ChangeKind::Renamed);
        assert_eq!(renamed.worktree, ChangeKind::Modified);

        // Touching the old side of the staged rename also falls back to full.
        std::fs::write(dir.join("a.txt"), "brand new file at old path\n").unwrap();
        deliver_batch(&handle, &["a.txt"], false, false, false);
        let after_old = handle
            .status(&repo.lock(), Some(&["a.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 3),
            "touching a staged rename's old path must fall back to full rescan"
        );
        let full_check = handle.status(&repo.lock(), None).unwrap();
        assert_eq!(after_old.entries, full_check.entries);

        // Touching an unrelated file (`b.txt`) still takes the incremental path
        // while keeping the cached rename intact.
        let (inc_before, full_before) = handle.status_path_counts();
        std::fs::write(dir.join("b.txt"), "two\nchanged\n").unwrap();
        deliver_batch(&handle, &["b.txt"], false, false, false);
        let after_other = handle
            .status(&repo.lock(), Some(&["b.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (inc_before + 1, full_before),
            "unrelated edits still use incremental merge"
        );
        assert!(after_other
            .entries
            .iter()
            .any(|e| e.path == "a_renamed.txt" && e.old_path.as_deref() == Some("a.txt")));
        assert!(after_other
            .entries
            .iter()
            .any(|e| e.path == "b.txt" && e.worktree == ChangeKind::Modified));

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_metacharacter_path_forces_full_rescan() {
        use crate::engine::types::ChangeKind;

        let (dir, mgr, info, handle) = committed_two_file_repo("r1-glob-path");
        let repo = handle.repo().unwrap();

        handle.status(&repo.lock(), None).unwrap();
        assert_eq!(handle.status_path_counts(), (0, 1));

        let rel = "src/routes/[id]/page.svelte";
        let full_path = dir
            .join("src")
            .join("routes")
            .join("[id]")
            .join("page.svelte");
        std::fs::create_dir_all(full_path.parent().unwrap()).unwrap();
        std::fs::write(&full_path, "<h1>detail</h1>\n").unwrap();

        deliver_batch(&handle, &[rel], false, false, false);
        let status = handle
            .status(&repo.lock(), Some(&[rel.to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "glob metacharacter path must fall back to full rescan"
        );
        assert!(
            status
                .entries
                .iter()
                .any(|e| e.path == rel && e.worktree == ChangeKind::Untracked),
            "literal bracket path must appear in status: {:?}",
            status.entries
        );

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn submodule_nested_file_edit_updates_superproject_status() {
        use crate::engine::types::ChangeKind;

        let sandbox = temp_dir("r1-submodule-nested");
        let child = sandbox.join("child");
        let parent = sandbox.join("parent");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&parent).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "protocol.file.allow=always",
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.test",
                ])
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&child, &["init", "-b", "main"]);
        std::fs::write(child.join("lib.txt"), "v1\n").unwrap();
        run_git(&child, &["add", "-A"]);
        run_git(&child, &["commit", "-m", "child v1"]);

        run_git(&parent, &["init", "-b", "main"]);
        std::fs::write(parent.join("README.md"), "super\n").unwrap();
        run_git(&parent, &["add", "-A"]);
        run_git(&parent, &["commit", "-m", "parent init"]);
        run_git(&parent, &["submodule", "add", "../child", "sub"]);
        run_git(&parent, &["commit", "-m", "add submodule"]);

        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&parent).expect("open parent");
        let handle = mgr.get(&info.repo_id).expect("handle");
        let repo = handle.repo().unwrap();

        let baseline = handle.status(&repo.lock(), None).unwrap();
        assert!(baseline.entries.is_empty(), "clean superproject baseline");
        assert_eq!(handle.status_path_counts(), (0, 1));

        // Edit a nested file inside the submodule: watcher reports `sub/lib.txt`.
        std::fs::write(parent.join("sub").join("lib.txt"), "v1\ndirty\n").unwrap();
        deliver_batch(&handle, &["sub/lib.txt"], false, false, false);
        let after = handle
            .status(&repo.lock(), Some(&["sub/lib.txt".to_string()]))
            .unwrap();
        assert_eq!(
            handle.status_path_counts(),
            (0, 2),
            "nested submodule edit must fall back to full rescan"
        );
        assert!(
            after
                .entries
                .iter()
                .any(|e| e.path == "sub" && e.worktree == ChangeKind::Modified),
            "superproject must report dirty submodule `sub`: {:?}",
            after.entries
        );

        // Plain edits outside the submodule still use the incremental path.
        std::fs::write(parent.join("README.md"), "super\nedited\n").unwrap();
        deliver_batch(&handle, &["README.md"], false, false, false);
        let after_readme = handle
            .status(&repo.lock(), Some(&["README.md".to_string()]))
            .unwrap();
        assert_eq!(handle.status_path_counts(), (1, 2));
        assert!(after_readme
            .entries
            .iter()
            .any(|e| e.path == "README.md" && e.worktree == ChangeKind::Modified));
        assert!(after_readme
            .entries
            .iter()
            .any(|e| e.path == "sub" && e.worktree == ChangeKind::Modified));

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn gitlinks_error_does_not_poison_cache() {
        let dir = temp_dir("r14-gitlinks-err");
        git2::Repository::init(&dir).expect("init repo");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        {
            let setup = git2::Repository::open(&dir).unwrap();
            let mut idx = setup.index().unwrap();
            idx.add_path(Path::new("a.txt")).unwrap();
            let tree_oid = idx.write_tree().unwrap();
            let sig = git2::Signature::now("t", "t@example.test").unwrap();
            let commit_oid = {
                let tree = setup.find_tree(tree_oid).unwrap();
                setup
                    .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                    .unwrap()
            };
            idx.add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o160000,
                uid: 0,
                gid: 0,
                file_size: 0,
                id: commit_oid,
                flags: 0,
                flags_extended: 0,
                path: b"vendor/sub".to_vec(),
            })
            .unwrap();
            idx.write().unwrap();
        }

        let mgr = RepoManager::new();
        let info = mgr.open_unwatched(&dir).expect("open");
        let handle = mgr.get(&info.repo_id).expect("handle");

        // Temporarily corrupt `.git/index` before the handle opens its index.
        let index_path = dir.join(".git").join("index");
        let saved_index = std::fs::read(&index_path).unwrap();
        std::fs::write(&index_path, b"not-a-valid-git-index").unwrap();

        let failed = handle.gitlinks();
        assert!(failed.is_empty());
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 1);

        // Restore the valid index WITHOUT bumping generation: a non-poisoned
        // cache must retry the scan and return the real gitlink.
        std::fs::write(&index_path, &saved_index).unwrap();
        let recovered = handle.gitlinks();
        assert_eq!(*recovered, vec!["vendor/sub".to_string()]);
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 2);

        // Subsequent call at the same generation now hits the populated cache.
        let cached = handle.gitlinks();
        assert_eq!(*cached, vec!["vendor/sub".to_string()]);
        assert_eq!(handle.probe_gitlinks_scans.load(Ordering::Relaxed), 2);

        mgr.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
