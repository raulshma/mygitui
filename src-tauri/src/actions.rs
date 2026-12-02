//! Custom shell action runner (M4, contracts.md "Commands (M4)").
//!
//! `action_run` spawns a user-defined shell command with the repository
//! workdir as its cwd and streams its output as `action-output` events
//! `{run_id, repo_id, name, line, done, exit_code, outcome}`;
//! `action_cancel` kills a running action by run id. Output is streamed raw (user-triggered, no
//! throttle) but capped at [`MAX_OUTPUT_LINES`] emitted lines — the pipe is
//! still drained past the cap so the child never blocks on a full buffer,
//! only the emission stops (one truncation marker is emitted at the cap).
//!
//! Design mirrors `ops.rs`: the emitter is abstracted behind the
//! [`ActionSink`] trait ([`TauriActionSink`] in production, a collector in
//! tests), so the runner compiles and tests headless without an
//! `AppHandle`. A process-global [`ActionRegistry`] (tauri-managed state)
//! tracks live children for cancellation; run ids are `<counter in hex>`.
//!
//! Concurrency: at most [`MAX_CONCURRENT_PER_REPO`] actions per repository
//! (the command rejects with an error past that). Each action runs on its
//! own waiter thread plus one reader thread per piped stream; the waiter
//! polls `try_wait` (never holding the child lock across the wait, so a
//! cancel can always reach `kill`), joins the readers at EOF, then emits
//! the final `done: true` event with the exit code — output lines always
//! land before the done event.
//!
//! Environment: the child inherits the app env, overlaid with the resolved
//! login-shell environment ([`crate::shell_env`]) so user commands resolve
//! the same binaries as in a terminal even when the app was launched from
//! the desktop (no shell profile in a GUI env).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use ts_rs::TS;

/// `action-output` event name (contracts.md, Events M4).
pub const ACTION_OUTPUT_EVENT: &str = "action-output";

/// `action-output-batch` event name: batched non-done [`ActionOutput`]
/// records (`Vec<ActionOutput>`), flushed every 16 ms or at 64 lines and
/// always flushed immediately before a `done: true` event on
/// [`ACTION_OUTPUT_EVENT`].
pub const ACTION_OUTPUT_BATCH_EVENT: &str = "action-output-batch";

/// Max actions running at once per repository (further `action_run` calls
/// reject until one finishes or is cancelled).
pub const MAX_CONCURRENT_PER_REPO: usize = 3;

/// Cap on emitted output lines per run; past the cap the streams are still
/// drained (the child must not block) but nothing more is emitted.
pub const MAX_OUTPUT_LINES: usize = 10_000;

/// Max buffered non-done lines per `TauriActionSink` batch before flushing
/// immediately.
const BATCH_MAX_LINES: usize = 64;

/// Max time a non-empty `TauriActionSink` batch sits buffered before flushing.
const BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(16);

/// Stack buffer size for draining silenced streams (post-cap / post-cancel)
/// without UTF-8 decoding or heap allocations.
const SILENT_DRAIN_BUF_BYTES: usize = 16 * 1024;

/// Adaptive `try_wait` poll schedule (`5 → 15 → 50 ms`): fast actions report
/// exit quickly without spinning on long-running commands.
const WAIT_POLL_BACKOFF: [Duration; 3] = [
    Duration::from_millis(5),
    Duration::from_millis(15),
    Duration::from_millis(50),
];

/// How long the waiter waits for the stream readers to hit EOF before
/// emitting the done event anyway. Normally the readers close instantly
/// with the process; a killed shell's grandchild can hold the inherited
/// pipe open for its whole lifetime, and the done event must not hang on
/// that (late output is dropped via the cancelled flag).
const READER_GRACE: Duration = Duration::from_secs(2);

/// Terminal classification of one action run (`ActionOutput.outcome`),
/// mirroring `ops.rs::OpOutcome`: `cancelled` is reserved for runs aborted
/// through `action_cancel` — any other non-zero exit is a real failure.
/// Absent on non-final events. Additive to the wire: `exit_code` stays so
/// events predating the field still classify, and a cancelled run no
/// longer has to impersonate "failed".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ActionRunOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// `action-output` payload — field names and shapes are fixed by
/// docs/contracts.md; generated to `src/lib/ipc/gen/` and re-exported
/// under the FE name `ActionOutputEvent` by `src/lib/ipc/types.ts`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ActionOutput {
    pub run_id: String,
    pub repo_id: String,
    /// The action definition's display name (from the FE config).
    pub name: String,
    /// One output line (stdout or stderr, order not guaranteed between
    /// streams); empty on the final event.
    pub line: String,
    /// True on the final event of a run.
    pub done: bool,
    /// `null` while running; the process exit code on the final event
    /// (`-1` when no code is available, e.g. killed by a signal).
    pub exit_code: Option<i32>,
    /// `null` while running; how the run ended on the final event.
    pub outcome: Option<ActionRunOutcome>,
}

/// Where `action-output` events go (see `ops.rs::EventSink` for the same
/// pattern on the op queue).
pub trait ActionSink: Send + Sync {
    fn emit(&self, event: &ActionOutput);
}

/// Internal wire seam behind [`TauriActionSink`]: production emits via
/// `tauri::AppHandle`; unit tests plug in an in-memory recorder to verify
/// batch size, timer flush, flush-before-done ordering, and drop flush
/// without needing an `AppHandle`.
pub(crate) trait BatchEmitter: Send + Sync + 'static {
    fn emit_batch(&self, batch: &[ActionOutput]);
    fn emit_done(&self, event: &ActionOutput);
}

struct TauriBatchEmitter {
    app: tauri::AppHandle,
}

impl BatchEmitter for TauriBatchEmitter {
    fn emit_batch(&self, batch: &[ActionOutput]) {
        use tauri::Emitter;
        if let Err(err) = self.app.emit(ACTION_OUTPUT_BATCH_EVENT, batch) {
            let run = batch.first().map(|e| e.run_id.as_str()).unwrap_or("");
            tracing::warn!(
                run = %run,
                count = batch.len(),
                error = %err,
                "emit action-output-batch failed"
            );
        }
    }

    fn emit_done(&self, event: &ActionOutput) {
        use tauri::Emitter;
        if let Err(err) = self.app.emit(ACTION_OUTPUT_EVENT, event) {
            tracing::warn!(
                run = %event.run_id,
                error = %err,
                "emit action-output failed"
            );
        }
    }
}

struct BatchBuf {
    pending: Vec<ActionOutput>,
    first_buffered_at: Option<Instant>,
    closed: bool,
}

struct BatchInner {
    emitter: Arc<dyn BatchEmitter>,
    max_lines: usize,
    flush_interval: Duration,
    /// Serializes wire emissions (`emit_batch` / `emit_done`) so a `done`
    /// record can never overtake an in-flight batch flush.
    ///
    /// Lock order: ALWAYS acquire `emit_mu` before `buf` when flushing or
    /// emitting `done`. Non-flushing `emit` calls acquire `buf` alone.
    emit_mu: Mutex<()>,
    buf: std::sync::Mutex<BatchBuf>,
    cv: Condvar,
    flusher_started: AtomicBool,
}

/// Wire-level batching core shared by [`TauriActionSink`] and unit tests.
/// Non-done records buffer until `max_lines` or `flush_interval`, and are
/// always flushed immediately before any `done == true` record (or on drop).
pub(crate) struct BatchingSink {
    inner: Arc<BatchInner>,
    flusher: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl BatchingSink {
    pub(crate) fn new(
        emitter: Arc<dyn BatchEmitter>,
        max_lines: usize,
        flush_interval: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(BatchInner {
                emitter,
                max_lines: max_lines.max(1),
                flush_interval,
                emit_mu: Mutex::new(()),
                buf: std::sync::Mutex::new(BatchBuf {
                    pending: Vec::new(),
                    first_buffered_at: None,
                    closed: false,
                }),
                cv: Condvar::new(),
                flusher_started: AtomicBool::new(false),
            }),
            flusher: Mutex::new(None),
        }
    }

    fn ensure_flusher(&self) {
        if self
            .inner
            .flusher_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let inner = Arc::clone(&self.inner);
            match std::thread::Builder::new()
                .name("action-output-batch".to_owned())
                .spawn(move || run_batch_flusher(inner))
            {
                Ok(handle) => {
                    *self.flusher.lock() = Some(handle);
                }
                // Let a later emit retry if thread spawn transiently failed
                // instead of latching `flusher_started` forever.
                Err(_) => {
                    self.inner.flusher_started.store(false, Ordering::Release);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn has_flusher(&self) -> bool {
        self.flusher.lock().is_some()
    }

    #[cfg(test)]
    pub(crate) fn inner_strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    fn flush_now(&self) {
        let _emit_guard = self.inner.emit_mu.lock();
        let batch = {
            let mut state = self.inner.buf.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending.is_empty() {
                return;
            }
            state.first_buffered_at = None;
            std::mem::take(&mut state.pending)
        };
        self.inner.emitter.emit_batch(&batch);
    }
}

impl ActionSink for BatchingSink {
    fn emit(&self, event: &ActionOutput) {
        if event.done {
            // Hold `emit_mu` across both the pending batch flush and the done
            // emission so `done` never overtakes an in-flight timer flush.
            {
                let _emit_guard = self.inner.emit_mu.lock();
                let batch = {
                    let mut state = self.inner.buf.lock().unwrap_or_else(|e| e.into_inner());
                    state.first_buffered_at = None;
                    state.closed = true;
                    self.inner.cv.notify_all();
                    std::mem::take(&mut state.pending)
                };
                if !batch.is_empty() {
                    self.inner.emitter.emit_batch(&batch);
                }
                self.inner.emitter.emit_done(event);
            }
            // Join the flusher AFTER dropping `_emit_guard`: a flusher thread
            // waiting on `emit_mu` will observe `pending.is_empty()` and
            // `closed == true` and exit without deadlocking.
            if let Some(handle) = self.flusher.lock().take() {
                let _ = handle.join();
            }
            return;
        }

        let (was_empty, should_flush) = {
            let mut state = self.inner.buf.lock().unwrap_or_else(|e| e.into_inner());
            let was_empty = state.pending.is_empty();
            state.pending.push(event.clone());
            if was_empty {
                state.first_buffered_at = Some(Instant::now());
                self.inner.cv.notify_one();
            }
            (was_empty, state.pending.len() >= self.inner.max_lines)
        };
        if should_flush {
            self.flush_now();
        } else if was_empty {
            self.ensure_flusher();
        }
    }
}

impl Drop for BatchingSink {
    fn drop(&mut self) {
        {
            let mut state = self.inner.buf.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            self.inner.cv.notify_all();
        }
        if let Some(handle) = self.flusher.lock().take() {
            let _ = handle.join();
        }
        self.flush_now();
    }
}

fn run_batch_flusher(inner: Arc<BatchInner>) {
    loop {
        let should_flush = {
            let mut state = inner.buf.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.closed {
                    break false;
                }
                let Some(since) = state.first_buffered_at else {
                    state = inner.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                    continue;
                };
                let elapsed = since.elapsed();
                if elapsed >= inner.flush_interval {
                    break true;
                }
                let remaining = inner.flush_interval - elapsed;
                let (next, _) = inner
                    .cv
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
            }
        };
        if !should_flush {
            break;
        }
        // Acquire `emit_mu` before `buf` (documented lock order).
        let _emit_guard = inner.emit_mu.lock();
        let batch = {
            let mut state = inner.buf.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending.is_empty() {
                state.first_buffered_at = None;
                continue;
            }
            if state
                .first_buffered_at
                .is_some_and(|t| t.elapsed() < inner.flush_interval)
            {
                continue;
            }
            state.first_buffered_at = None;
            std::mem::take(&mut state.pending)
        };
        inner.emitter.emit_batch(&batch);
    }
}

/// Production sink: batches non-done [`ActionOutput`] records onto
/// [`ACTION_OUTPUT_BATCH_EVENT`] (flushed every 16 ms or at 64 lines, and
/// always before `done: true`) and emits final `done: true` records on
/// [`ACTION_OUTPUT_EVENT`].
pub struct TauriActionSink {
    inner: BatchingSink,
}

impl TauriActionSink {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self {
            inner: BatchingSink::new(
                Arc::new(TauriBatchEmitter { app }),
                BATCH_MAX_LINES,
                BATCH_FLUSH_INTERVAL,
            ),
        }
    }
}

impl ActionSink for TauriActionSink {
    fn emit(&self, event: &ActionOutput) {
        self.inner.emit(event);
    }
}

#[cfg(test)]
pub(crate) mod test_sink {
    //! Test [`ActionSink`] shared with `actions_tests`.

    use super::{ActionOutput, ActionSink};
    use parking_lot::Mutex;
    use std::sync::Arc;

    #[derive(Default)]
    pub struct CollectorActionSink {
        pub events: Mutex<Vec<ActionOutput>>,
    }

    impl CollectorActionSink {
        pub fn shared() -> Arc<Self> {
            Arc::new(Self::default())
        }

        pub fn snapshot(&self) -> Vec<ActionOutput> {
            self.events.lock().clone()
        }
    }

    impl ActionSink for CollectorActionSink {
        fn emit(&self, event: &ActionOutput) {
            self.events.lock().push(event.clone());
        }
    }
}

/// Everything needed to launch one action (validated by the caller).
pub struct ActionSpec {
    pub repo_id: String,
    pub name: String,
    pub command: String,
    /// Working directory for the child (the repo workdir root).
    pub cwd: PathBuf,
}

/// One registered live run (a child plus its bookkeeping). Removed as soon as
/// the run finishes or is aborted so finished sinks/handles are never retained.
struct RunEntry {
    repo_id: String,
    /// Shared with the waiter thread; `cancel` locks it briefly to `kill`
    /// while the waiter only ever holds it for one `try_wait` poll.
    child: Arc<Mutex<std::process::Child>>,
    /// Shared reader/waiter state; `cancel` flips `cancelled` so output
    /// from a killed process tree (surviving grandchildren holding the
    /// pipes) is dropped instead of arriving after the done event.
    ctx: Arc<RunContext>,
}

/// Process-global registry of action runs (tauri-managed state): run id
/// allocation, cancellation, per-repo concurrency accounting.
#[derive(Default)]
pub struct ActionRegistry {
    inner: Arc<RegistryInner>,
}

impl Clone for ActionRegistry {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

#[derive(Default)]
struct RegistryInner {
    runs: Mutex<HashMap<String, RunEntry>>,
    counter: AtomicU64,
}

impl ActionRegistry {
    /// Allocate the next run id (`act-<counter hex>`).
    pub fn next_run_id(&self) -> String {
        format!(
            "act-{:x}",
            self.inner.counter.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// How many runs of `repo_id` are still live (not yet finished).
    pub fn running_count_for(&self, repo_id: &str) -> usize {
        self.inner
            .runs
            .lock()
            .values()
            .filter(|entry| entry.repo_id == repo_id)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn tracked_count(&self) -> usize {
        self.inner.runs.lock().len()
    }

    /// Register a freshly spawned child under `run_id`.
    pub fn register(
        &self,
        run_id: &str,
        repo_id: &str,
        child: Arc<Mutex<std::process::Child>>,
        ctx: Arc<RunContext>,
    ) {
        let replaced = self.inner.runs.lock().insert(
            run_id.to_owned(),
            RunEntry {
                repo_id: repo_id.to_owned(),
                child,
                ctx,
            },
        );
        // Drop any replaced entry after releasing `runs` so a sink's Drop
        // (which may join a flusher thread) never runs under the registry lock.
        drop(replaced);
    }

    /// Mark a run finished (concurrency budget freed, entry dropped outside
    /// the registry lock so its sink/flusher is released immediately).
    pub fn set_done(&self, run_id: &str) {
        let removed = self.inner.runs.lock().remove(run_id);
        drop(removed);
    }

    /// Kill a running child. Returns `false` when the run is unknown or
    /// already finished (never an error — cancel is best-effort).
    pub fn cancel(&self, run_id: &str) -> bool {
        let runs = self.inner.runs.lock();
        let Some(entry) = runs.get(run_id) else {
            return false;
        };
        // Late output from a killed process tree is dropped (grandchildren
        // may outlive the shell and hold the pipes).
        entry.ctx.cancelled.store(true, Ordering::Relaxed);
        // Errors are fine: the child may have exited between the lookup
        // and the kill.
        let _ = entry.child.lock().kill();
        true
    }

    /// Tear down a run whose launch wiring failed (reader/waiter thread
    /// spawn error): kill the child and drop the entry. Without this, the
    /// entry stays live forever — `running_count_for` keeps counting it, so 3
    /// such failures would reject every later action for the repo until app
    /// restart.
    pub fn abort(&self, run_id: &str) {
        let entry = self.inner.runs.lock().remove(run_id);
        if let Some(entry) = entry {
            entry.ctx.cancelled.store(true, Ordering::Relaxed);
            let _ = entry.child.lock().kill();
        }
    }

    /// Kill every live child (graceful app exit). Tauri does not drop
    /// managed state on exit, so without this a local build/watch shell
    /// outlives the window that started it.
    pub fn kill_all(&self) {
        let runs = self.inner.runs.lock();
        for entry in runs.values() {
            entry.ctx.cancelled.store(true, Ordering::Relaxed);
            let _ = entry.child.lock().kill();
        }
    }
}

/// Handle to a launched action.
#[derive(Debug)]
pub struct ActionLaunch {
    pub run_id: String,
    /// Test affordance: resolves with the exit code when the run finishes
    /// (production never reads it — the FE watches the done event).
    #[cfg(test)]
    pub exit_rx: mpsc::Receiver<i32>,
}

/// Validate + spawn `spec` and wire up streaming (see module docs). Returns
/// immediately after the spawn; output flows through the sink.
pub fn run_action(
    registry: &ActionRegistry,
    spec: ActionSpec,
    sink: Arc<dyn ActionSink>,
) -> Result<ActionLaunch, String> {
    if spec.command.trim().is_empty() {
        return Err("action command must not be empty".to_string());
    }
    if registry.running_count_for(&spec.repo_id) >= MAX_CONCURRENT_PER_REPO {
        return Err(format!(
            "repo {} already has {MAX_CONCURRENT_PER_REPO} actions running; cancel one first",
            spec.repo_id
        ));
    }

    let run_id = registry.next_run_id();
    let mut cmd = build_shell_command(&spec.command);
    cmd.current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Run in the user's login-shell environment when it resolved: a
    // GUI-launched app has no shell profile in its own env, so user commands
    // (nvm's node, sdkman's gradle, …) would not resolve. Unresolved, the
    // child inherits the app env verbatim (see shell_env.rs).
    crate::shell_env::apply_resolved(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn action `{}`: {e}", spec.name))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(child));

    // Test builds keep the receiver so tests can await the exact exit code;
    // production drops it (the FE observes the done event instead).
    #[cfg(test)]
    let (exit_tx, exit_rx) = mpsc::channel::<i32>();
    #[cfg(not(test))]
    let (exit_tx, _exit_rx) = mpsc::channel::<i32>();
    let ctx = Arc::new(RunContext {
        run_id: run_id.clone(),
        repo_id: spec.repo_id.clone(),
        name: spec.name,
        sink,
        budget: LineBudget::new(MAX_OUTPUT_LINES),
        cancelled: AtomicBool::new(false),
    });
    registry.register(&run_id, &spec.repo_id, child.clone(), ctx.clone());

    // One reader per stream; each signals its channel at EOF. The waiter
    // waits for the signals (bounded by READER_GRACE) instead of joining,
    // so a killed shell's grandchild holding the inherited pipe can never
    // stall the done event. Any failure past `register` must abort the
    // run — a dead entry would poison the per-repo budget (see
    // [`ActionRegistry::abort`]).
    let wired = (|| {
        let mut closed = Vec::new();
        if let Some(stream) = stdout {
            closed.push(spawn_reader(stream, ctx.clone(), &run_id, "out")?);
        }
        if let Some(stream) = stderr {
            closed.push(spawn_reader(stream, ctx.clone(), &run_id, "err")?);
        }

        let wait_ctx = ctx.clone();
        let wait_run_id = run_id.clone();
        let wait_registry = registry.clone();
        std::thread::Builder::new()
            .name(format!("action-{run_id}"))
            .spawn(move || {
                let code = wait_for_exit(&child, closed).unwrap_or(-1);
                let outcome = if wait_ctx.cancelled.load(Ordering::Relaxed) {
                    ActionRunOutcome::Cancelled
                } else if code == 0 {
                    ActionRunOutcome::Completed
                } else {
                    ActionRunOutcome::Failed
                };
                wait_registry.set_done(&wait_run_id);
                wait_ctx.emit(ActionOutput {
                    run_id: wait_run_id,
                    repo_id: wait_ctx.repo_id.clone(),
                    name: wait_ctx.name.clone(),
                    line: String::new(),
                    done: true,
                    exit_code: Some(code),
                    outcome: Some(outcome),
                });
                let _ = exit_tx.send(code);
            })
            .map_err(|e| format!("failed to spawn action waiter: {e}"))?;
        Ok(())
    })();

    if let Err(e) = wired {
        registry.abort(&run_id);
        return Err(e);
    }

    Ok(ActionLaunch {
        run_id,
        #[cfg(test)]
        exit_rx,
    })
}

/// The platform shell wrapping: `cmd /C` on Windows, `sh -c` elsewhere.
pub fn build_shell_command(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        let mut cmd = crate::process::command("cmd");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = crate::process::command("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

/// Spawn one stream reader thread: drains lines into the context until EOF,
/// then signals its channel (the waiter's EOF proof).
fn spawn_reader(
    stream: impl Read + Send + 'static,
    ctx: Arc<RunContext>,
    run_id: &str,
    which: &str,
) -> Result<mpsc::Receiver<()>, String> {
    let (closed_tx, closed_rx) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name(format!("action-{run_id}-{which}"))
        .spawn(move || {
            drain_stream(stream, &ctx);
            let _ = closed_tx.send(());
        })
        .map_err(|e| format!("failed to spawn action reader: {e}"))?;
    Ok(closed_rx)
}

/// Read `stream` line-by-line (lossy UTF-8, \n / \r\n stripped), emitting
/// each through the budget. Once `ctx.is_silenced()` (cancelled or cap +
/// truncation marker already emitted), switches to draining raw bytes into a
/// stack buffer so the child never blocks on a full pipe (0 UTF-8 decodes,
/// 0 heap allocations).
pub(crate) fn drain_stream(stream: impl Read, ctx: &RunContext) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        if ctx.is_silenced() {
            drop(buf);
            let mut discard = [0u8; SILENT_DRAIN_BUF_BYTES];
            loop {
                match reader.read(&mut discard) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                }
            }
        }
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break, // EOF
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                ctx.emit_line(text.trim_end_matches(['\n', '\r']).to_owned());
            }
            Err(_) => break, // pipe error: the child is gone
        }
    }
}

/// Poll interval for `wait_for_exit` step `step` (`5 → 15 → 50 ms`).
pub(crate) fn wait_poll_interval(step: usize) -> Duration {
    WAIT_POLL_BACKOFF[step.min(WAIT_POLL_BACKOFF.len() - 1)]
}

/// Wait for the process to exit (polling with short adaptive backoff so the
/// child lock is never held across the wait — cancel must always be able to
/// reach `kill`), then give the readers a bounded grace to hit EOF. Returns
/// the exit status code (-1 when the process has none, e.g. killed by a
/// signal).
fn wait_for_exit(
    child: &Arc<Mutex<std::process::Child>>,
    closed: Vec<mpsc::Receiver<()>>,
) -> std::io::Result<i32> {
    let mut poll_step = 0usize;
    let status = loop {
        let polled = child.lock().try_wait();
        match polled {
            Ok(Some(status)) => break status,
            Ok(None) => {
                std::thread::sleep(wait_poll_interval(poll_step));
                poll_step = poll_step.saturating_add(1);
            }
            Err(err) => return Err(err),
        }
    };
    // All lines the sink will ever get for this run are in before the last
    // EOF signal; past the grace (orphaned grandchild holding the pipe) the
    // done event proceeds anyway — late output is dropped via `cancelled`.
    for signal in closed {
        let _ = signal.recv_timeout(READER_GRACE);
    }
    Ok(status.code().unwrap_or(-1))
}

/// Shared per-run state for the reader/waiter threads.
pub(crate) struct RunContext {
    run_id: String,
    repo_id: String,
    name: String,
    sink: Arc<dyn ActionSink>,
    budget: LineBudget,
    /// Set by `cancel`: all further output lines (and the marker) are
    /// dropped, since a killed shell's grandchildren may keep feeding the
    /// inherited pipes after the done event.
    cancelled: AtomicBool,
}

impl RunContext {
    /// True once no further output (neither lines nor the truncation marker)
    /// can ever be emitted for this run: either cancelled or cap+marker spent.
    pub(crate) fn is_silenced(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.budget.is_exhausted()
    }

    fn emit(&self, event: ActionOutput) {
        self.sink.emit(&event);
    }

    /// Emit one output line, honoring the line budget (see module docs).
    fn emit_line(&self, line: String) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        if !self.budget.take_line() {
            if self.budget.take_marker() {
                self.emit(ActionOutput {
                    run_id: self.run_id.clone(),
                    repo_id: self.repo_id.clone(),
                    name: self.name.clone(),
                    line: format!(
                        "— output truncated at {} lines; still running —",
                        self.budget.max
                    ),
                    done: false,
                    exit_code: None,
                    outcome: None,
                });
            }
            return;
        }
        self.emit(ActionOutput {
            run_id: self.run_id.clone(),
            repo_id: self.repo_id.clone(),
            name: self.name.clone(),
            line,
            done: false,
            exit_code: None,
            outcome: None,
        });
    }
}

/// Emission budget for one run: the first [`LineBudget::max`] lines pass,
/// exactly one truncation marker fires once the cap is crossed, everything
/// after is dropped (the stream is still drained by the reader).
pub(crate) struct LineBudget {
    pub(crate) max: usize,
    emitted: AtomicUsize,
    marker_sent: AtomicBool,
}

impl LineBudget {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            max,
            emitted: AtomicUsize::new(0),
            marker_sent: AtomicBool::new(false),
        }
    }

    /// Reserve one emitted line; `false` past the cap.
    pub(crate) fn take_line(&self) -> bool {
        self.emitted.fetch_add(1, Ordering::Relaxed) < self.max
    }

    /// `true` exactly once, on the first over-cap line.
    pub(crate) fn take_marker(&self) -> bool {
        self.emitted.load(Ordering::Relaxed) > self.max
            && !self.marker_sent.swap(true, Ordering::Relaxed)
    }

    /// `true` once the cap was crossed AND the single truncation marker has
    /// already been claimed.
    pub(crate) fn is_exhausted(&self) -> bool {
        self.marker_sent.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
impl RunContext {
    /// Registry-lifecycle tests need a context to register; the collector
    /// sink keeps it observable.
    pub(crate) fn for_test(repo_id: &str) -> Arc<RunContext> {
        Self::for_test_with(
            repo_id,
            test_sink::CollectorActionSink::shared(),
            MAX_OUTPUT_LINES,
        )
    }

    pub(crate) fn for_test_with(
        repo_id: &str,
        sink: Arc<dyn ActionSink>,
        max_lines: usize,
    ) -> Arc<RunContext> {
        Arc::new(Self {
            run_id: "act-test".to_owned(),
            repo_id: repo_id.to_owned(),
            name: "test".to_owned(),
            sink,
            budget: LineBudget::new(max_lines),
            cancelled: AtomicBool::new(false),
        })
    }

    pub(crate) fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
