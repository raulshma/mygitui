//! Remote terminal sessions: SSH shell channels wired to the same
//! `pty-output` / `pty-exit` events the local PTY panel consumes, so
//! `TerminalPanel.svelte` works unchanged against a device shell.
//!
//! Each session splits the russh channel into read/write halves: a tokio task
//! streams decoded output chunks (16 ms coalesce window like the local PTY)
//! and writes go through the write half. Everything runs on the async
//! runtime — nothing here calls `block_on`, so the GUI thread never waits on
//! SSH backpressure. Closing the write half (kill / registry teardown / app
//! exit) closes the channel and ends the remote shell.

use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::{Stream, StreamExt};
use parking_lot::Mutex;
use russh::client::Msg;
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;
use ts_rs::TS;

use crate::engine::types::RepoId;
use crate::pty::{PtyExit, PtyOutput};
use crate::repo::RepoManager;

/// Max live remote shells (mirrors `pty::MAX_SESSIONS`).
pub const MAX_SESSIONS: usize = 8;

/// Coalescing window for output events (mirrors the local PTY).
const COALESCE_WINDOW: Duration = Duration::from_millis(16);

/// Max bytes in one output event.
const MAX_EVENT_BYTES: usize = 256 * 1024;

/// Upper bound on queued input/resize operations per remote shell session.
/// Bounded so a stalled SSH channel cannot grow host memory without limit;
/// large enough that rapid typing/paste bursts never fill it.
const WRITE_QUEUE_CAP: usize = 1024;

/// Emitter seam (same pattern as `pty::PtySink`) — keeps the tauri emitter
/// out of unit tests.
pub trait ShellSink: Send + Sync {
    fn emit_output(&self, event: &PtyOutput);
    fn emit_exit(&self, event: &PtyExit);
}

/// Production sink on the app handle.
pub struct TauriShellSink {
    app: tauri::AppHandle,
}

impl TauriShellSink {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }
}

impl ShellSink for TauriShellSink {
    fn emit_output(&self, event: &PtyOutput) {
        use tauri::Emitter;
        let _ = self.app.emit(crate::pty::PTY_OUTPUT_EVENT, event);
    }

    fn emit_exit(&self, event: &PtyExit) {
        use tauri::Emitter;
        let _ = self.app.emit(crate::pty::PTY_EXIT_EVENT, event);
    }
}

/// One live remote shell. Abstracted behind a trait so registry lifecycle
/// tests can install fakes (same headless-testability pattern as
/// [`ShellSink`]); production impl is [`ShellSession`]. `enqueue_*` methods
/// push onto the per-session bounded FIFO channel synchronously (used by sync
/// IPC commands so Tauri preserves strict IPC arrival order without blocking
/// the GUI thread); async methods enqueue onto the same queue and await the
/// writer task's completion.
trait ShellChannel: Send + Sync {
    fn enqueue_write(&self, data: Vec<u8>) -> Result<(), String>;
    fn enqueue_resize(&self, rows: u32, cols: u32) -> Result<(), String>;
    #[cfg_attr(not(test), allow(dead_code))]
    fn write_bytes<'a>(&'a self, data: &'a str) -> BoxFuture<'a, Result<(), String>>;
    #[cfg_attr(not(test), allow(dead_code))]
    fn resize<'a>(&'a self, rows: u32, cols: u32) -> BoxFuture<'a, Result<(), String>>;
    /// Flip the closed flag, then close the write half (kill path).
    fn close<'a>(&'a self) -> BoxFuture<'a, ()>;
}

/// What [`ShellSession`] needs from the channel's write half (split out so
/// the session's write ordering can be driven by a fake in tests).
trait ShellWriter: Send + Sync + 'static {
    fn send_input<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>>;
    fn send_resize<'a>(&'a self, rows: u32, cols: u32) -> BoxFuture<'a, Result<(), String>>;
    fn send_close<'a>(&'a self) -> BoxFuture<'a, ()>;
}

impl ShellWriter for ChannelWriteHalf<Msg> {
    fn send_input<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.data(data)
                .await
                .map_err(|e| format!("shell write failed: {e}"))
        })
    }

    fn send_resize<'a>(&'a self, rows: u32, cols: u32) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.window_change(cols, rows, 0, 0)
                .await
                .map_err(|e| format!("window change failed: {e}"))
        })
    }

    fn send_close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.close().await;
        })
    }
}

enum ShellWriteCmd {
    Input {
        data: Vec<u8>,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
    Resize {
        rows: u32,
        cols: u32,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
    Close {
        reply: Option<tokio::sync::oneshot::Sender<()>>,
    },
}

/// Spawn on the current Tokio runtime when called inside one (production and
/// `#[tokio::test]`), falling back to Tauri's global runtime when called from
/// a sync context (sync unit tests).
fn spawn_shell_task(fut: impl Future<Output = ()> + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(fut);
    } else {
        tauri::async_runtime::spawn(fut);
    }
}

/// Dedicated per-session writer task draining `ShellWriteCmd` strictly FIFO:
/// each input/resize completes whole before the next begins, so concurrent
/// keystrokes never reorder or interleave across chunk boundaries, and a slow
/// SSH channel never blocks the GUI thread.
async fn run_writer<W: ShellWriter>(
    writer: W,
    mut rx: tokio::sync::mpsc::Receiver<ShellWriteCmd>,
    close_sent: Arc<AtomicBool>,
) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            ShellWriteCmd::Input { data, reply } => {
                let res = writer.send_input(&data).await;
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellWriteCmd::Resize { rows, cols, reply } => {
                let res = writer.send_resize(rows, cols).await;
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellWriteCmd::Close { reply } => {
                writer.send_close().await;
                if let Some(tx) = reply {
                    let _ = tx.send(());
                }
                return;
            }
        }
    }
    // Session dropped without explicit `close()`: send CHANNEL_CLOSE once.
    if !close_sent.swap(true, Ordering::AcqRel) {
        writer.send_close().await;
    }
}

struct ShellSession {
    /// Bounded FIFO command channel feeding this session's `run_writer` task.
    cmd_tx: tokio::sync::mpsc::Sender<ShellWriteCmd>,
    /// Set by `close`; the reader task ends when it flips.
    closed: watch::Sender<bool>,
    /// A channel is closed once: `kill` closes it, and the writer task's
    /// drop-cleanup (right after) must not send a second CHANNEL_CLOSE.
    close_sent: Arc<AtomicBool>,
}

impl ShellSession {
    fn new<W: ShellWriter>(writer: W, closed: watch::Sender<bool>) -> Self {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(WRITE_QUEUE_CAP);
        let close_sent = Arc::new(AtomicBool::new(false));
        spawn_shell_task(run_writer(writer, cmd_rx, Arc::clone(&close_sent)));
        Self {
            cmd_tx,
            closed,
            close_sent,
        }
    }

    fn send_cmd(&self, cmd: ShellWriteCmd) -> Result<(), String> {
        self.cmd_tx.try_send(cmd).map_err(|err| match err {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                "remote shell write queue full".to_string()
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                "remote shell session closed".to_string()
            }
        })
    }
}

impl ShellChannel for ShellSession {
    fn enqueue_write(&self, data: Vec<u8>) -> Result<(), String> {
        self.send_cmd(ShellWriteCmd::Input { data, reply: None })
    }

    fn enqueue_resize(&self, rows: u32, cols: u32) -> Result<(), String> {
        self.send_cmd(ShellWriteCmd::Resize {
            rows,
            cols,
            reply: None,
        })
    }

    fn write_bytes<'a>(&'a self, data: &'a str) -> BoxFuture<'a, Result<(), String>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let enqueue = self.send_cmd(ShellWriteCmd::Input {
            data: data.as_bytes().to_vec(),
            reply: Some(reply_tx),
        });
        Box::pin(async move {
            enqueue?;
            reply_rx
                .await
                .map_err(|_| "shell write failed: session closed".to_string())?
        })
    }

    fn resize<'a>(&'a self, rows: u32, cols: u32) -> BoxFuture<'a, Result<(), String>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let enqueue = self.send_cmd(ShellWriteCmd::Resize {
            rows,
            cols,
            reply: Some(reply_tx),
        });
        Box::pin(async move {
            enqueue?;
            reply_rx
                .await
                .map_err(|_| "window change failed: session closed".to_string())?
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.closed.send(true);
            if self.close_sent.swap(true, Ordering::AcqRel) {
                return;
            }
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            if self
                .cmd_tx
                .send(ShellWriteCmd::Close {
                    reply: Some(reply_tx),
                })
                .await
                .is_ok()
            {
                let _ = reply_rx.await;
            }
        })
    }
}

impl Drop for ShellSession {
    fn drop(&mut self) {
        // No `block_on` here: Drop may run on the GUI thread or inside an
        // async worker. Flip the reader flag immediately; dropping `cmd_tx`
        // signals `run_writer` to finish and send CHANNEL_CLOSE once if
        // `close()` has not already done so.
        let _ = self.closed.send(true);
    }
}

/// Process-global registry of remote shell sessions (tauri-managed state).
#[derive(Default)]
pub struct RemoteShellRegistry {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    sessions: Mutex<HashMap<String, Arc<dyn ShellChannel>>>,
    counter: AtomicU64,
}

impl RegistryInner {
    /// End-of-life for one session: unregister it, then announce the exit.
    /// Removal happens BEFORE the event (mirrors `pty.rs`'s exit waiter and
    /// the `pty-exit` contract: "the session is unregistered before it
    /// fires"). Idempotent — the entry may already be gone via `kill`, and
    /// unknown ids still emit the exit event.
    fn finish_session(&self, session_id: &str, code: i32, sink: &dyn ShellSink) {
        self.sessions.lock().remove(session_id);
        sink.emit_exit(&PtyExit {
            session_id: session_id.to_owned(),
            code,
        });
    }

    /// Cap check for `create` (extracted so tests can exercise it with
    /// manually inserted sessions).
    fn ensure_slot(&self) -> Result<(), String> {
        let sessions = self.sessions.lock();
        if sessions.len() >= MAX_SESSIONS {
            return Err(format!("too many terminal sessions (max {MAX_SESSIONS})"));
        }
        Ok(())
    }
}

impl RemoteShellRegistry {
    /// Create a shell session on the device behind `repo_id`. The shell
    /// starts in the repo's workdir on the device (`remote.root`), not in
    /// the device user's home dir — on POSIX devices the channel execs
    /// `cd <root> && exec $SHELL`, and on Windows drive roots it runs an
    /// encoded PowerShell `-NoLogo -NoProfile -NoExit` command (see
    /// `DeviceSession::shell`).
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        _repo_id: &RepoId,
        remote: &crate::repo::RemoteHandle,
        rows: u16,
        cols: u16,
        sink: Arc<dyn ShellSink>,
    ) -> Result<String, String> {
        self.inner.ensure_slot()?;
        let channel = remote
            .git()
            .session
            .shell(rows.max(1) as u32, cols.max(1) as u32, Some(&remote.root))
            .await?;
        let (read_half, write_half) = channel.split();
        let id = format!(
            "rshell-{:x}",
            self.inner.counter.fetch_add(1, Ordering::Relaxed)
        );
        let (closed, closed_reader) = watch::channel(false);
        let session: Arc<dyn ShellChannel> = Arc::new(ShellSession::new(write_half, closed));
        self.inner
            .sessions
            .lock()
            .insert(id.clone(), session.clone());

        // Reader task: stream decoded output through the coalescer. The
        // task owns the session's end-of-life: when the channel closes on
        // the device side (shell exit, network drop) nobody else would call
        // `rshell_kill`, so the reader unregisters the session itself —
        // exactly like the local pty's exit waiter. Without this, entries
        // accumulate until `rshell_create` hits the session cap.
        let inner = self.inner.clone();
        let reader_id = id.clone();
        tauri::async_runtime::spawn(run_reader(
            message_stream(read_half),
            closed_reader,
            reader_id,
            inner,
            sink,
        ));
        Ok(id)
    }

    /// Non-blocking FIFO write enqueue (used by sync [`rshell_write`] so Tauri
    /// preserves strict IPC arrival order without blocking the GUI thread).
    pub fn enqueue_write(&self, session_id: &str, data: String) -> Result<(), String> {
        self.get(session_id)?.enqueue_write(data.into_bytes())
    }

    /// Non-blocking FIFO resize enqueue (same per-session queue as
    /// [`Self::enqueue_write`] so resizes never overtake queued keystrokes).
    pub fn enqueue_resize(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), String> {
        self.get(session_id)?
            .enqueue_resize(rows.max(1) as u32, cols.max(1) as u32)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn write(&self, session_id: &str, data: &str) -> Result<(), String> {
        self.get(session_id)?.write_bytes(data).await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn resize(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), String> {
        self.get(session_id)?
            .resize(rows.max(1) as u32, cols.max(1) as u32)
            .await
    }

    /// Kill a session (idempotent; false when unknown).
    pub async fn kill(&self, session_id: &str) -> bool {
        // Drop the sessions guard before awaiting the close: the reader
        // flushes and unregisters as soon as the flag flips, and the mutex
        // is not reentrant.
        let session = self.inner.sessions.lock().remove(session_id);
        match session {
            Some(session) => {
                session.close().await;
                true
            }
            None => false,
        }
    }

    fn get(&self, session_id: &str) -> Result<Arc<dyn ShellChannel>, String> {
        self.inner
            .sessions
            .lock()
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("unknown remote shell session: {session_id}"))
    }
}

/// The channel's incoming messages as a stream; it ends when the device
/// closes the channel.
fn message_stream(mut read_half: ChannelReadHalf) -> impl Stream<Item = ChannelMsg> + Send {
    futures_util::stream::poll_fn(move |cx| {
        // `wait()` is a plain `recv` — cancel-safe — so building a fresh
        // future per poll is sound; `select!` drops it whenever the flush
        // timer or the close flag wins.
        let mut wait = pin!(read_half.wait());
        wait.as_mut().poll(cx)
    })
}

/// Stream one channel's output to the sink until the device closes the
/// channel (`msgs` ends) or the session is closed locally (`closed` flips,
/// or its sender is dropped with the session).
///
/// The flush timer is armed only while bytes are pending, so an idle shell
/// never wakes the task, and `window_start` is never reset while idle — a
/// chunk arriving right after a flush is flushed 16 ms later, not on some
/// periodic tick.
async fn run_reader<S>(
    mut msgs: S,
    mut closed: watch::Receiver<bool>,
    session_id: String,
    inner: Arc<RegistryInner>,
    sink: Arc<dyn ShellSink>,
) where
    S: Stream<Item = ChannelMsg> + Send + Unpin,
{
    let mut pending: Vec<u8> = Vec::new();
    let mut window_start = Instant::now();
    loop {
        tokio::select! {
            // biased: a local close always wins, and a due flush goes out
            // before the next chunk is read.
            biased;

            _ = closed.changed() => {
                // Output the device already delivered is not dropped with
                // the kill: take what has arrived, then stop (the final
                // flush below sends it).
                take_ready(&mut msgs, |msg| {
                    absorb_msg(msg, &mut pending, &mut window_start, &session_id, sink.as_ref());
                });
                break;
            }
            _ = tokio::time::sleep_until(window_start + COALESCE_WINDOW), if !pending.is_empty() => {
                flush_pending(&mut pending, &mut window_start, &session_id, sink.as_ref());
            }
            msg = msgs.next() => match msg {
                None => break, // channel closed
                Some(msg) => {
                    absorb_msg(msg, &mut pending, &mut window_start, &session_id, sink.as_ref());
                }
            },
        }
    }
    // Final flush, unregister, exit event.
    flush_pending(&mut pending, &mut window_start, &session_id, sink.as_ref());
    inner.finish_session(&session_id, 0, sink.as_ref());
}

/// Everything the stream already holds, without waiting for more.
fn take_ready<S: Stream + Unpin>(msgs: &mut S, mut on_msg: impl FnMut(S::Item)) {
    let waker = futures_util::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    while let Poll::Ready(Some(msg)) = msgs.poll_next_unpin(&mut cx) {
        on_msg(msg);
    }
}

/// One channel message into the coalescer.
fn absorb_msg(
    msg: ChannelMsg,
    pending: &mut Vec<u8>,
    window_start: &mut Instant,
    session_id: &str,
    sink: &dyn ShellSink,
) {
    match msg {
        ChannelMsg::Data { data } => {
            pending.extend_from_slice(&data);
            if pending.len() > MAX_EVENT_BYTES || window_start.elapsed() >= COALESCE_WINDOW {
                flush_pending(pending, window_start, session_id, sink);
            }
        }
        ChannelMsg::ExtendedData { data, .. } => {
            pending.extend_from_slice(&data);
        }
        ChannelMsg::ExitStatus { exit_status } => {
            sink.emit_output(&PtyOutput {
                session_id: session_id.to_owned(),
                data: String::new(),
            });
            let _ = exit_status;
        }
        _ => {}
    }
}

fn flush_pending(
    pending: &mut Vec<u8>,
    window_start: &mut Instant,
    session_id: &str,
    sink: &dyn ShellSink,
) {
    if pending.is_empty() {
        *window_start = Instant::now();
        return;
    }
    let data = String::from_utf8_lossy(pending).into_owned();
    pending.clear();
    *window_start = Instant::now();
    sink.emit_output(&PtyOutput {
        session_id: session_id.to_string(),
        data,
    });
}

// ---------- IPC commands ----------

/// Open a remote shell for `repo_id` (must be a remote project). Async: the
/// SSH connect + auth/host-key handshake can take minutes, and sync Tauri
/// commands run on the main thread — a parked main thread could never answer
/// those prompts.
#[tauri::command(rename_all = "snake_case")]
pub async fn rshell_create(
    repo_id: RepoId,
    rows: Option<u16>,
    cols: Option<u16>,
    app: tauri::AppHandle,
    repos: tauri::State<'_, RepoManager>,
    registry: tauri::State<'_, RemoteShellRegistry>,
) -> Result<String, String> {
    let handle = repos
        .get(&repo_id)
        .ok_or_else(|| format!("repo not open: {}", repo_id.0))?;
    let remote = handle
        .remote()
        .ok_or_else(|| "terminal over SSH requires a remote project".to_string())?;
    registry
        .create(
            &repo_id,
            remote,
            rows.unwrap_or(24),
            cols.unwrap_or(80),
            Arc::new(TauriShellSink::new(app)),
        )
        .await
}

/// Send frontend input (keystrokes, paste) to the remote shell. Sync so Tauri
/// dispatches calls strictly in IPC arrival order without spawning racing async
/// tasks, while only doing a non-blocking `try_send` onto the session's bounded
/// FIFO queue (the per-session writer task awaits SSH backpressure off the GUI
/// thread).
#[tauri::command(rename_all = "snake_case")]
pub fn rshell_write(
    session_id: String,
    data: String,
    registry: tauri::State<'_, RemoteShellRegistry>,
) -> Result<(), String> {
    registry.enqueue_write(&session_id, data)
}

/// Resize the remote shell's pty (sync + same FIFO queue as [`rshell_write`]
/// so resizes never reorder against queued keystrokes or block the GUI thread).
#[tauri::command(rename_all = "snake_case")]
pub fn rshell_resize(
    session_id: String,
    rows: u16,
    cols: u16,
    registry: tauri::State<'_, RemoteShellRegistry>,
) -> Result<(), String> {
    registry.enqueue_resize(&session_id, rows, cols)
}

/// Kill the remote shell session.
#[tauri::command(rename_all = "snake_case")]
pub async fn rshell_kill(
    session_id: String,
    registry: tauri::State<'_, RemoteShellRegistry>,
) -> Result<(), String> {
    registry.kill(&session_id).await;
    Ok(())
}

/// `rshell_*` payload re-export for the FE (identical to the local PTY
/// events, listed here for discoverability).
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct RemoteShellSessionInfo {
    pub session_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    use parking_lot::Mutex as StdMutex;
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct FakeChannel {
        closed: StdMutex<Vec<()>>,
    }

    impl ShellChannel for FakeChannel {
        fn enqueue_write(&self, _data: Vec<u8>) -> Result<(), String> {
            Ok(())
        }
        fn enqueue_resize(&self, _rows: u32, _cols: u32) -> Result<(), String> {
            Ok(())
        }
        fn write_bytes<'a>(&'a self, _data: &'a str) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn resize<'a>(&'a self, _rows: u32, _cols: u32) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.closed.lock().push(());
            })
        }
    }

    /// Everything the sink saw, in order, so tests can pin "pending bytes
    /// go out before the exit event".
    type Seen = Result<PtyOutput, PtyExit>;

    #[derive(Default)]
    struct SinkCollector {
        events: StdMutex<Vec<Seen>>,
        /// Bumped on every event so async tests can await them.
        signal: watch::Sender<usize>,
    }

    impl SinkCollector {
        fn events(&self) -> Vec<Seen> {
            self.events.lock().clone()
        }

        fn exits(&self) -> Vec<PtyExit> {
            self.events
                .lock()
                .iter()
                .filter_map(|e| e.clone().err())
                .collect()
        }

        /// Wait until the sink's output, concatenated, equals `expected`.
        async fn wait_for_output(&self, expected: &str) {
            let mut rx = self.signal.subscribe();
            loop {
                if output_data(&self.events()).concat() == expected {
                    return;
                }
                tokio::time::timeout(Duration::from_secs(2), rx.changed())
                    .await
                    .expect("sink never received the expected output")
                    .expect("sender dropped");
            }
        }
    }

    impl ShellSink for SinkCollector {
        fn emit_output(&self, event: &PtyOutput) {
            self.events.lock().push(Ok(event.clone()));
            self.signal.send_modify(|n| *n += 1);
        }
        fn emit_exit(&self, event: &PtyExit) {
            self.events.lock().push(Err(event.clone()));
            self.signal.send_modify(|n| *n += 1);
        }
    }

    fn fake(id: &str, inner: &RegistryInner) -> Arc<FakeChannel> {
        let channel = Arc::new(FakeChannel::default());
        inner
            .sessions
            .lock()
            .insert(id.to_owned(), channel.clone() as Arc<dyn ShellChannel>);
        channel
    }

    /// Device-side close: the reader's finish_session must unregister the
    /// session (the FE never calls `rshell_kill` for it) BEFORE the exit
    /// event fires — the leak this regression test pins: 8 device-side
    /// shell exits used to wedge `rshell_create` at the cap until restart.
    #[test]
    fn finish_session_unregisters_then_emits_exit() {
        let inner = RegistryInner::default();
        let sink = SinkCollector::default();
        fake("rshell-a", &inner);

        inner.finish_session("rshell-a", 0, &sink);
        assert!(inner.sessions.lock().is_empty(), "entry must be removed");
        let exits = sink.exits();
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0].session_id, "rshell-a");
        assert_eq!(exits[0].code, 0);
    }

    /// Idempotent end-of-life: after `kill` already removed the entry, the
    /// reader's finish_session is a no-op removal but still announces the
    /// exit (the contract: `pty-exit` fires even for killed sessions).
    #[test]
    fn finish_session_is_idempotent_and_emits_for_unknown_ids() {
        let inner = RegistryInner::default();
        let sink = SinkCollector::default();
        fake("rshell-a", &inner);
        inner.sessions.lock().remove("rshell-a"); // kill() got there first

        inner.finish_session("rshell-a", 0, &sink);
        assert_eq!(sink.exits().len(), 1);
    }

    /// kill(): removes the entry and closes the channel (awaited, so the
    /// close has been handed to the SSH session when it returns); unknown
    /// ids return false without touching anything.
    #[tokio::test]
    async fn kill_removes_and_closes() {
        let registry = RemoteShellRegistry::default();
        assert!(!registry.kill("rshell-x").await);
        let channel = Arc::new(FakeChannel::default());
        registry.inner.sessions.lock().insert(
            "rshell-x".to_owned(),
            channel.clone() as Arc<dyn ShellChannel>,
        );
        assert!(registry.kill("rshell-x").await);
        assert_eq!(channel.closed.lock().len(), 1);
        assert!(registry.inner.sessions.lock().is_empty());
        assert!(!registry.kill("rshell-x").await);
    }

    /// The cap check counts live sessions; at MAX it rejects.
    #[test]
    fn ensure_slot_rejects_at_cap() {
        let inner = RegistryInner::default();
        for i in 0..MAX_SESSIONS {
            assert!(inner.ensure_slot().is_ok());
            fake(&format!("rshell-{i}"), &inner);
        }
        assert!(inner.ensure_slot().is_err());
    }

    // ===== ShellSession write path =====

    /// Record of what a writer was asked to send, in send order. Shared out
    /// of the writer so a test can keep reading it after the session is
    /// dropped.
    #[derive(Default)]
    struct WriterLog {
        sent: StdMutex<Vec<String>>,
    }

    /// Sends each input as two chunks with a yield between them, the way a
    /// multi-packet write waits on SSH backpressure — unsynchronised
    /// concurrent sends would interleave the chunks.
    #[derive(Clone)]
    struct FakeWriter(Arc<WriterLog>);

    impl ShellWriter for FakeWriter {
        fn send_input<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let (a, b) = data.split_at(data.len() / 2);
                self.0
                    .sent
                    .lock()
                    .push(String::from_utf8_lossy(a).into_owned());
                tokio::task::yield_now().await;
                self.0
                    .sent
                    .lock()
                    .push(String::from_utf8_lossy(b).into_owned());
                Ok(())
            })
        }
        fn send_resize<'a>(&'a self, rows: u32, cols: u32) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.0.sent.lock().push(format!("resize:{rows}x{cols}"));
                Ok(())
            })
        }
        fn send_close<'a>(&'a self) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.sent.lock().push("close".to_owned());
            })
        }
    }

    fn sent(log: &WriterLog) -> Vec<String> {
        log.sent.lock().clone()
    }

    fn session_with(log: Arc<WriterLog>) -> (ShellSession, watch::Receiver<bool>) {
        let (closed, closed_reader) = watch::channel(false);
        let session = ShellSession::new(FakeWriter(log), closed);
        (session, closed_reader)
    }

    /// Concurrent inputs each go out whole: the per-session writer task drains
    /// one write completely before starting the next, so chunks never
    /// interleave.
    #[tokio::test]
    async fn concurrent_inputs_are_sent_whole() {
        let log = Arc::new(WriterLog::default());
        let (session, _closed) = session_with(Arc::clone(&log));
        let session = Arc::new(session);
        let (first, second) = (Arc::clone(&session), Arc::clone(&session));

        let (a, b) = tokio::join!(async { first.write_bytes("ab").await }, async {
            second.write_bytes("cd").await
        },);
        a.unwrap();
        b.unwrap();

        let log = sent(&log);
        assert!(
            log == ["a", "b", "c", "d"] || log == ["c", "d", "a", "b"],
            "chunks interleaved: {log:?}"
        );
    }

    /// Synchronous enqueue preserves strict FIFO order across interleaved
    /// writes and resizes, even when every send yields on SSH backpressure.
    #[tokio::test]
    async fn enqueued_writes_and_resizes_execute_in_strict_fifo_order() {
        let log = Arc::new(WriterLog::default());
        let (session, _closed) = session_with(Arc::clone(&log));

        session.enqueue_write(b"12".to_vec()).unwrap();
        session.enqueue_write(b"34".to_vec()).unwrap();
        session.enqueue_resize(40, 100).unwrap();
        session.enqueue_write(b"56".to_vec()).unwrap();
        session.close().await;

        assert_eq!(
            sent(&log),
            ["1", "2", "3", "4", "resize:40x100", "5", "6", "close"]
        );
    }

    /// Resize enters the same FIFO queue, so it lands after an in-flight input
    /// has finished sending (a window change in the middle of a paste would
    /// split the paste around it).
    #[tokio::test]
    async fn resize_queues_behind_an_in_flight_input() {
        let log = Arc::new(WriterLog::default());
        let (session, _closed) = session_with(Arc::clone(&log));
        let session = Arc::new(session);
        let writer = Arc::clone(&session);
        let input = tokio::spawn(async move { writer.write_bytes("ab").await });
        // Let the writer task start sending and park between its two chunks.
        while sent(&log).is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(sent(&log), ["a"]);

        session.resize(30, 120).await.unwrap();
        input.await.unwrap().unwrap();

        assert_eq!(sent(&log), ["a", "b", "resize:30x120"]);
    }

    /// close(): flips the flag the reader waits on and sends CHANNEL_CLOSE
    /// once; the Drop that follows must not send it again.
    #[tokio::test]
    async fn close_flips_the_flag_and_closes_the_channel_once() {
        let log = Arc::new(WriterLog::default());
        let (session, mut closed) = session_with(Arc::clone(&log));

        session.close().await;
        assert!(*closed.borrow_and_update(), "reader flag not set");
        assert_eq!(sent(&log), ["close"]);

        drop(session);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(sent(&log), ["close"], "Drop sent a second close");
    }

    /// Dropping a session (registry teardown / app exit) still closes the
    /// channel — from a detached task, since Drop cannot `block_on`. Run as
    /// a sync test: Drop works off the runtime too.
    #[test]
    fn drop_closes_the_channel_from_a_detached_task() {
        let log = Arc::new(WriterLog::default());
        let (session, closed) = session_with(Arc::clone(&log));
        drop(session);
        assert!(*closed.borrow(), "reader flag not set on drop");

        let deadline = Instant::now() + Duration::from_secs(2);
        while sent(&log).is_empty() {
            assert!(Instant::now() < deadline, "detached close never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sent(&log), ["close"]);
    }

    // ===== reader =====

    const READER_ID: &str = "rshell-r";

    /// Drives `run_reader` against a queue of channel messages, the way a
    /// live channel delivers them. The entry the reader unregisters is a
    /// fake registered under the same id, as `create` would.
    struct ReaderHarness {
        msgs: mpsc::UnboundedSender<ChannelMsg>,
        closed: watch::Sender<bool>,
        inner: Arc<RegistryInner>,
        sink: Arc<SinkCollector>,
        reader: tokio::task::JoinHandle<()>,
    }

    impl ReaderHarness {
        fn new() -> Self {
            let (msgs, mut rx) = mpsc::unbounded_channel();
            let (closed, closed_reader) = watch::channel(false);
            let inner = Arc::new(RegistryInner::default());
            let sink = Arc::new(SinkCollector::default());
            fake(READER_ID, &inner);
            let queued = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
            let reader = tokio::spawn(run_reader(
                queued,
                closed_reader,
                READER_ID.to_owned(),
                Arc::clone(&inner),
                Arc::clone(&sink) as Arc<dyn ShellSink>,
            ));
            Self {
                msgs,
                closed,
                inner,
                sink,
                reader,
            }
        }

        fn push(&self, data: &str) {
            self.msgs
                .send(ChannelMsg::Data {
                    data: data.as_bytes().to_vec().into(),
                })
                .expect("reader dropped its message queue");
        }

        /// The device closes the channel: the message stream ends while the
        /// local close flag stays false.
        fn end_channel(&mut self) {
            self.msgs = mpsc::unbounded_channel().0;
        }

        fn registered(&self) -> bool {
            self.inner.sessions.lock().contains_key(READER_ID)
        }

        /// What the reader produced, plus the registry state once it has
        /// ended.
        async fn join(self) -> (Vec<Seen>, bool) {
            let Self {
                reader,
                sink,
                inner,
                ..
            } = self;
            reader.await.expect("reader task panicked");
            let registered = inner.sessions.lock().contains_key(READER_ID);
            (sink.events(), registered)
        }
    }

    fn output_data(events: &[Seen]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| e.clone().ok().map(|out| out.data))
            .collect()
    }

    fn exit(events: &[Seen]) -> PtyExit {
        events.last().expect("no exit event").clone().err().unwrap()
    }

    /// A chunk is flushed by the coalesce timer when no further message
    /// arrives — the reader never sits on bytes waiting for the next one —
    /// and stays registered while the channel is open.
    #[tokio::test]
    async fn reader_flushes_a_lone_chunk_on_the_coalesce_timer() {
        let h = ReaderHarness::new();
        h.push("echo-1");

        h.sink.wait_for_output("echo-1").await;
        assert!(
            h.registered(),
            "reader must keep running while the channel is open"
        );

        let _ = h.closed.send(true);
        assert_eq!(
            h.join().await,
            (vec![Ok(output("echo-1")), Err(exit_event(0))], false)
        );
    }

    /// Two chunks of one burst are delivered within one coalesce window of
    /// the second — never held back for a periodic tick (a 200 ms stall on
    /// every keystroke echo that landed just after a flush).
    #[tokio::test]
    async fn reader_delivers_a_follow_up_chunk_within_the_coalesce_window() {
        let h = ReaderHarness::new();
        h.push("echo-1");
        tokio::task::yield_now().await;
        h.push("echo-2");

        // Generous bound for a loaded machine, still well under the 200 ms
        // the periodic-tick reader used to stall for.
        tokio::time::timeout(
            Duration::from_millis(150),
            h.sink.wait_for_output("echo-1echo-2"),
        )
        .await
        .expect("follow-up chunk stalled on a periodic tick");

        let _ = h.closed.send(true);
        h.join().await;
    }

    /// Kill path: bytes the device delivered before the close are flushed
    /// (not dropped with the unread queue), THEN the entry is unregistered,
    /// THEN `pty-exit` fires.
    #[tokio::test]
    async fn reader_flushes_delivered_bytes_and_unregisters_before_a_local_close() {
        let h = ReaderHarness::new();
        h.push("last-bytes");
        let _ = h.closed.send(true);
        assert!(h.registered());

        assert_eq!(
            h.join().await,
            (vec![Ok(output("last-bytes")), Err(exit_event(0))], false)
        );
    }

    /// Device-side close (shell exit / network drop): the message stream
    /// ends, the reader unregisters the session and announces the exit even
    /// though nobody called `rshell_kill`.
    #[tokio::test]
    async fn reader_ends_when_the_device_closes_the_channel() {
        let mut h = ReaderHarness::new();
        h.push("tail");
        h.end_channel();

        assert_eq!(
            h.join().await,
            (vec![Ok(output("tail")), Err(exit_event(0))], false)
        );
    }

    /// Non-data channel messages keep their handling: stderr joins the byte
    /// stream, an exit status emits the empty marker event.
    #[tokio::test]
    async fn reader_keeps_stderr_and_exit_status_handling() {
        let mut h = ReaderHarness::new();
        h.push("out-");
        h.msgs
            .send(ChannelMsg::ExtendedData {
                data: b"err".to_vec().into(),
                ext: 1,
            })
            .unwrap();
        h.msgs
            .send(ChannelMsg::ExitStatus { exit_status: 0 })
            .unwrap();
        h.end_channel();

        let (events, _) = h.join().await;
        let data = output_data(&events);
        assert_eq!(data.iter().filter(|d| d.is_empty()).count(), 1);
        assert_eq!(
            data.iter()
                .filter(|d| !d.is_empty())
                .map(String::as_str)
                .collect::<String>(),
            "out-err"
        );
        assert_eq!(exit(&events), exit_event(0));
    }

    fn output(data: &str) -> PtyOutput {
        PtyOutput {
            session_id: READER_ID.to_owned(),
            data: data.to_owned(),
        }
    }

    fn exit_event(code: i32) -> PtyExit {
        PtyExit {
            session_id: READER_ID.to_owned(),
            code,
        }
    }
}
