//! Tests for the custom action runner (`actions.rs`): registry lifecycle,
//! spawn + streamed output capture (through the collector sink, no tauri),
//! cancellation of long-running children, per-repo concurrency cap and the
//! line budget. Cross-platform: `cmd /C` vs `sh -c` behind
//! [`ActionRegistry`] + `build_shell_command`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::actions::test_sink::CollectorActionSink;
use crate::actions::{
    run_action, ActionOutput, ActionRegistry, ActionSpec, LineBudget, MAX_CONCURRENT_PER_REPO,
    MAX_OUTPUT_LINES,
};

/// Unique scratch directory for a test (never watched, just a cwd).
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mygitui-actions-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A command that runs long enough to cancel reliably (~30s).
fn long_command() -> &'static str {
    if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    }
}

/// Two lines on stdout and one on stderr.
fn mixed_output_command() -> &'static str {
    if cfg!(windows) {
        "echo one & echo two & echo err 1>&2"
    } else {
        "echo one; echo two; echo err 1>&2"
    }
}

fn spec(repo_id: &str, command: &str) -> ActionSpec {
    ActionSpec {
        repo_id: repo_id.to_owned(),
        name: "test action".to_owned(),
        command: command.to_owned(),
        cwd: temp_dir("cwd"),
    }
}

/// Poll the sink until the run's final `done` event lands (or timeout).
fn wait_for_done(
    sink: &Arc<CollectorActionSink>,
    run_id: &str,
    timeout: Duration,
) -> Option<ActionOutput> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(event) = sink
            .snapshot()
            .into_iter()
            .find(|event| event.run_id == run_id && event.done)
        {
            return Some(event);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[test]
fn registry_ids_are_unique_and_lifecycle_tracks_running() {
    let registry = ActionRegistry::default();
    let first = registry.next_run_id();
    let second = registry.next_run_id();
    assert_ne!(first, second);
    assert!(first.starts_with("act-"), "got {first}");

    let child = crate::actions::build_shell_command("echo hi")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let child = Arc::new(parking_lot::Mutex::new(child));
    registry.register(
        &first,
        "repo-1",
        child,
        crate::actions::RunContext::for_test("repo-1"),
    );
    assert_eq!(registry.running_count_for("repo-1"), 1);
    assert_eq!(registry.running_count_for("repo-2"), 0);

    assert!(registry.cancel(&first), "live run cancels");
    registry.set_done(&first);
    assert!(!registry.cancel(&first), "done run refuses cancel");
    assert_eq!(registry.running_count_for("repo-1"), 0);
    assert_eq!(
        registry.tracked_count(),
        0,
        "finished runs are not retained"
    );
}

#[test]
fn run_action_streams_lines_then_done_with_exit_code() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    let launch = run_action(&registry, spec("repo-1", "echo hi"), sink.clone()).unwrap();

    let done = wait_for_done(&sink, &launch.run_id, Duration::from_secs(10))
        .expect("done event within timeout");
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(done.repo_id, "repo-1");
    assert_eq!(done.name, "test action");
    assert!(done.line.is_empty(), "final event carries no line");

    let events = sink.snapshot();
    let lines: Vec<&str> = events
        .iter()
        .filter(|event| !event.done)
        .map(|event| event.line.as_str())
        .collect();
    assert_eq!(lines, vec!["hi"], "stdout captured: {events:?}");
    // Contracts payload keys, exactly.
    let json = serde_json::to_value(&done).unwrap();
    for key in ["run_id", "repo_id", "name", "line", "done", "exit_code"] {
        assert!(json.get(key).is_some(), "missing field {key} in {json}");
    }
}

#[test]
fn run_action_captures_both_streams() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    let launch = run_action(
        &registry,
        spec("repo-1", mixed_output_command()),
        sink.clone(),
    )
    .unwrap();
    let done = wait_for_done(&sink, &launch.run_id, Duration::from_secs(10))
        .expect("done event within timeout");
    assert_eq!(done.exit_code, Some(0));

    let mut lines: Vec<String> = sink
        .snapshot()
        .into_iter()
        .filter(|event| !event.done)
        .map(|event| event.line.trim_end().to_owned())
        .collect();
    lines.sort();
    // cmd's `echo x & echo y` keeps the separator space in the argument,
    // hence the trim.
    assert_eq!(lines, vec!["err", "one", "two"], "stdout+stderr merged");
}

#[test]
fn run_action_reports_failure_exit_code() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    let command = if cfg!(windows) {
        "cmd /C exit 3"
    } else {
        "exit 3"
    };
    let launch = run_action(&registry, spec("repo-1", command), sink.clone()).unwrap();
    let code = launch
        .exit_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("waiter resolves with the exit code");
    assert_eq!(code, 3);
    let done = wait_for_done(&sink, &launch.run_id, Duration::from_secs(1)).unwrap();
    assert_eq!(done.exit_code, Some(3));
}

#[test]
fn run_action_rejects_empty_command() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    for command in ["", "   "] {
        let err = run_action(&registry, spec("repo-1", command), sink.clone()).unwrap_err();
        assert!(err.contains("must not be empty"), "got: {err}");
    }
    assert_eq!(sink.snapshot().len(), 0, "nothing emitted for rejects");
}

#[test]
fn cancel_kills_a_long_running_child() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    let launch = run_action(&registry, spec("repo-1", long_command()), sink.clone()).unwrap();

    // Let it actually start, then cancel.
    std::thread::sleep(Duration::from_millis(300));
    assert!(registry.cancel(&launch.run_id), "live run cancels");

    let started = Instant::now();
    let code = launch
        .exit_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("killed run still resolves with a code");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "kill must end the ~30s command early (took {:?}, code {code})",
        started.elapsed()
    );
    let done = wait_for_done(&sink, &launch.run_id, Duration::from_secs(1)).unwrap();
    assert!(done.done);
    assert_eq!(done.exit_code, Some(code));
}

#[test]
fn cancel_unknown_run_returns_false() {
    let registry = ActionRegistry::default();
    assert!(!registry.cancel("act-deadbeef"));
}

/// `abort` (the launch-wiring failure path) must tear the run down
/// completely: kill the child, drop the entry and free the per-repo
/// budget. A leaked `done = false` entry would count against
/// `running_count_for` forever, rejecting every later action for the
/// repo after three failed launches.
#[test]
fn abort_tears_down_a_run_and_frees_the_budget() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    let launch = run_action(&registry, spec("repo-abort", long_command()), sink.clone())
        .expect("launch long action");
    assert_eq!(registry.running_count_for("repo-abort"), 1);

    registry.abort(&launch.run_id);
    assert_eq!(
        registry.running_count_for("repo-abort"),
        0,
        "aborted run must free the budget"
    );
    assert!(!registry.cancel(&launch.run_id), "aborted run is unknown");

    // The freed budget accepts a new run for the same repo.
    let next = run_action(&registry, spec("repo-abort", long_command()), sink.clone())
        .expect("budget freed after abort");
    registry.abort(&next.run_id);
    assert_eq!(registry.running_count_for("repo-abort"), 0);
}

#[test]
fn abort_unknown_run_is_a_noop() {
    let registry = ActionRegistry::default();
    registry.abort("act-deadbeef");
    assert_eq!(registry.running_count_for("repo-x"), 0);
}

#[test]
fn per_repo_concurrency_is_capped_at_three() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    let mut launches = Vec::new();
    for _ in 0..MAX_CONCURRENT_PER_REPO {
        launches.push(run_action(&registry, spec("repo-1", long_command()), sink.clone()).unwrap());
    }
    let err = run_action(&registry, spec("repo-1", "echo hi"), sink.clone()).unwrap_err();
    assert!(err.contains("3 actions running"), "got: {err}");
    // Other repos are unaffected.
    assert!(run_action(&registry, spec("repo-2", "echo hi"), sink.clone()).is_ok());

    for launch in &launches {
        assert!(registry.cancel(&launch.run_id));
    }
    for launch in &launches {
        let _ = launch.exit_rx.recv_timeout(Duration::from_secs(10));
    }
    // Budget freed: the same repo accepts new runs again.
    assert!(run_action(&registry, spec("repo-1", "echo hi"), sink.clone()).is_ok());
}

#[test]
fn line_budget_admits_exactly_max_then_one_marker() {
    let budget = LineBudget::new(3);
    assert!(budget.take_line());
    assert!(budget.take_line());
    assert!(budget.take_line());
    // 4th line: over cap, marker fires once.
    assert!(!budget.take_line());
    assert!(budget.take_marker());
    assert!(!budget.take_marker(), "marker never repeats");
    assert!(!budget.take_line());
    assert!(!budget.take_marker());
}

#[test]
fn oversized_output_is_capped_with_marker_but_process_completes() {
    let registry = ActionRegistry::default();
    let sink = CollectorActionSink::shared();
    // MAX_OUTPUT_LINES + 5 lines; keep it cheap by echoing a long single
    // command only on unix sh (cmd quoting for this many tokens is fragile
    // — the budget unit test above covers the cap logic portably).
    if cfg!(windows) {
        return;
    }
    let command = format!(
        "i=0; while [ $i -lt {} ]; do echo line$i; i=$((i+1)); done",
        MAX_OUTPUT_LINES + 5
    );
    let launch = run_action(&registry, spec("repo-1", &command), sink.clone()).unwrap();
    let code = launch
        .exit_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("run completes despite the cap");
    assert_eq!(code, 0);

    let events = sink.snapshot();
    let emitted_lines = events.iter().filter(|event| !event.done).count();
    assert_eq!(emitted_lines, MAX_OUTPUT_LINES + 1, "cap + one marker");
    assert!(events[emitted_lines - 1].line.contains("truncated"));
    let done = events.last().unwrap();
    assert!(done.done && done.exit_code == Some(0));
    assert_eq!(registry.running_count_for("repo-1"), 0, "budget freed");
}

// ===== perf: S12 / S13 =====

#[test]
fn wait_poll_interval_uses_adaptive_backoff() {
    use crate::actions::wait_poll_interval;
    assert_eq!(wait_poll_interval(0), Duration::from_millis(5));
    assert_eq!(wait_poll_interval(1), Duration::from_millis(15));
    assert_eq!(wait_poll_interval(2), Duration::from_millis(50));
    assert_eq!(wait_poll_interval(3), Duration::from_millis(50));
    assert_eq!(wait_poll_interval(usize::MAX), Duration::from_millis(50));
}

#[test]
fn drain_stream_switches_to_raw_drain_past_cap_and_consumes_eof() {
    use std::io::Read;

    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        total_read: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let rem = &self.data[self.pos..];
            if rem.is_empty() {
                return Ok(0);
            }
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.pos += n;
            self.total_read
                .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            Ok(n)
        }
    }

    let mut payload = b"line0\nline1\nline2\nline3\n".to_vec();
    // Append 64 KiB of raw bytes (including invalid UTF-8) after the cap.
    payload.extend(std::iter::repeat_n(0xFFu8, 64 * 1024));
    let expected_len = payload.len();

    let total_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reader = CountingReader {
        data: payload,
        pos: 0,
        total_read: Arc::clone(&total_read),
    };
    let sink = CollectorActionSink::shared();
    let ctx = crate::actions::RunContext::for_test_with("repo-1", sink.clone(), 3);
    assert!(!ctx.is_silenced());

    crate::actions::drain_stream(reader, &ctx);

    assert!(ctx.is_silenced(), "context is silenced after cap + marker");
    assert_eq!(
        total_read.load(std::sync::atomic::Ordering::Relaxed),
        expected_len,
        "entire stream drained to EOF"
    );
    let events = sink.snapshot();
    assert_eq!(events.len(), 4, "3 lines + 1 truncation marker: {events:?}");
    assert_eq!(events[0].line, "line0");
    assert_eq!(events[1].line, "line1");
    assert_eq!(events[2].line, "line2");
    assert!(events[3].line.contains("truncated at 3 lines"));
}

#[test]
fn drain_stream_silently_drains_when_already_cancelled() {
    let payload = vec![b'x'; 40 * 1024];
    let mut cursor = std::io::Cursor::new(payload);
    let sink = CollectorActionSink::shared();
    let ctx = crate::actions::RunContext::for_test_with("repo-1", sink.clone(), 100);
    ctx.mark_cancelled();
    assert!(ctx.is_silenced());

    crate::actions::drain_stream(&mut cursor, &ctx);

    assert_eq!(cursor.position() as usize, 40 * 1024);
    assert!(sink.snapshot().is_empty(), "cancelled stream emits nothing");
}

#[test]
fn drain_stream_silent_drain_retries_on_eintr() {
    use std::io::Read;

    struct InterruptingReader {
        data: Vec<u8>,
        pos: usize,
        interrupts_left: usize,
    }

    impl Read for InterruptingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.interrupts_left > 0 {
                self.interrupts_left -= 1;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "EINTR",
                ));
            }
            let rem = &self.data[self.pos..];
            if rem.is_empty() {
                return Ok(0);
            }
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    let mut reader = InterruptingReader {
        data: vec![b'z'; 32 * 1024],
        pos: 0,
        interrupts_left: 3,
    };
    let sink = CollectorActionSink::shared();
    let ctx = crate::actions::RunContext::for_test_with("repo-1", sink.clone(), 100);
    ctx.mark_cancelled();

    crate::actions::drain_stream(&mut reader, &ctx);

    assert_eq!(reader.interrupts_left, 0);
    assert_eq!(
        reader.pos,
        32 * 1024,
        "silent drain must retry EINTR and consume through EOF"
    );
    assert!(sink.snapshot().is_empty());
}

mod batching_sink_tests {
    use super::*;
    use crate::actions::{
        ActionRunOutcome, ActionSink, BatchEmitter, BatchingSink, ACTION_OUTPUT_BATCH_EVENT,
    };
    use parking_lot::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Recorded {
        Batch(Vec<ActionOutput>),
        Done(ActionOutput),
    }

    #[derive(Default)]
    struct RecordingEmitter {
        events: Mutex<Vec<Recorded>>,
    }

    impl RecordingEmitter {
        fn snapshot(&self) -> Vec<Recorded> {
            self.events.lock().clone()
        }
    }

    impl BatchEmitter for RecordingEmitter {
        fn emit_batch(&self, batch: &[ActionOutput]) {
            self.events.lock().push(Recorded::Batch(batch.to_vec()));
        }

        fn emit_done(&self, event: &ActionOutput) {
            self.events.lock().push(Recorded::Done(event.clone()));
        }
    }

    fn line_event(line: &str) -> ActionOutput {
        ActionOutput {
            run_id: "act-1".to_owned(),
            repo_id: "repo-1".to_owned(),
            name: "build".to_owned(),
            line: line.to_owned(),
            done: false,
            exit_code: None,
            outcome: None,
        }
    }

    fn done_event(code: i32) -> ActionOutput {
        ActionOutput {
            run_id: "act-1".to_owned(),
            repo_id: "repo-1".to_owned(),
            name: "build".to_owned(),
            line: String::new(),
            done: true,
            exit_code: Some(code),
            outcome: Some(ActionRunOutcome::Completed),
        }
    }

    #[test]
    fn batch_event_name_matches_contract() {
        assert_eq!(ACTION_OUTPUT_BATCH_EVENT, "action-output-batch");
    }

    #[test]
    fn flushes_immediately_at_64_lines_without_joining() {
        let rec = Arc::new(RecordingEmitter::default());
        // Long interval so only the 64-line threshold triggers during the test.
        let sink = BatchingSink::new(rec.clone(), 64, Duration::from_secs(60));

        for i in 0..63 {
            sink.emit(&line_event(&format!("L{i}")));
        }
        assert!(rec.snapshot().is_empty(), "63 lines stay buffered");

        sink.emit(&line_event("L63"));
        let events = rec.snapshot();
        assert_eq!(events.len(), 1, "64th line flushes one batch immediately");
        match &events[0] {
            Recorded::Batch(batch) => {
                assert_eq!(batch.len(), 64);
                assert_eq!(batch[0].line, "L0");
                assert_eq!(batch[63].line, "L63");
                assert!(
                    batch.iter().all(|item| !item.line.contains('\n')),
                    "lines are never joined with newlines"
                );
            }
            other => panic!("expected Batch, got {other:?}"),
        }
    }

    #[test]
    fn flushes_buffered_lines_after_16ms_timer() {
        let rec = Arc::new(RecordingEmitter::default());
        let sink = BatchingSink::new(rec.clone(), 64, Duration::from_millis(16));

        for i in 0..3 {
            sink.emit(&line_event(&format!("tick{i}")));
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while rec.snapshot().is_empty() {
            assert!(Instant::now() < deadline, "timer flush did not fire");
            std::thread::sleep(Duration::from_millis(5));
        }
        let events = rec.snapshot();
        assert_eq!(events.len(), 1);
        match &events[0] {
            Recorded::Batch(batch) => {
                let lines: Vec<&str> = batch.iter().map(|e| e.line.as_str()).collect();
                assert_eq!(lines, vec!["tick0", "tick1", "tick2"]);
            }
            other => panic!("expected Batch, got {other:?}"),
        }
    }

    #[test]
    fn flushes_pending_batch_strictly_before_done_event() {
        let rec = Arc::new(RecordingEmitter::default());
        let sink = BatchingSink::new(rec.clone(), 64, Duration::from_secs(60));

        for i in 0..5 {
            sink.emit(&line_event(&format!("out{i}")));
        }
        sink.emit(&done_event(0));

        let events = rec.snapshot();
        assert_eq!(events.len(), 2, "batch then done: {events:?}");
        match (&events[0], &events[1]) {
            (Recorded::Batch(batch), Recorded::Done(done)) => {
                assert_eq!(batch.len(), 5);
                assert_eq!(batch[4].line, "out4");
                assert!(done.done);
                assert_eq!(done.exit_code, Some(0));
            }
            other => panic!("expected [Batch, Done], got {other:?}"),
        }

        // Done with an empty buffer emits only Done (no empty batch).
        let rec2 = Arc::new(RecordingEmitter::default());
        let sink2 = BatchingSink::new(rec2.clone(), 64, Duration::from_secs(60));
        sink2.emit(&done_event(0));
        let events2 = rec2.snapshot();
        assert_eq!(events2.len(), 1);
        assert!(matches!(events2[0], Recorded::Done(_)));
    }

    #[test]
    fn flushes_remaining_lines_on_drop() {
        let rec = Arc::new(RecordingEmitter::default());
        {
            let sink = BatchingSink::new(rec.clone(), 64, Duration::from_secs(60));
            for i in 0..4 {
                sink.emit(&line_event(&format!("drop{i}")));
            }
            assert!(rec.snapshot().is_empty());
        }
        let events = rec.snapshot();
        assert_eq!(events.len(), 1, "drop flushes buffered lines");
        match &events[0] {
            Recorded::Batch(batch) => {
                assert_eq!(batch.len(), 4);
                assert_eq!(batch[0].line, "drop0");
                assert_eq!(batch[3].line, "drop3");
            }
            other => panic!("expected Batch, got {other:?}"),
        }
    }

    /// Emitting `done: true` must terminate the flusher thread eagerly —
    /// before `Drop` runs — so a finished run never leaves a parked 16 ms
    /// timer thread behind for the registry to clean up.
    #[test]
    fn done_event_joins_the_flusher_thread_before_drop() {
        let rec = Arc::new(RecordingEmitter::default());
        let sink = BatchingSink::new(rec.clone(), 64, Duration::from_millis(16));
        for i in 0..3 {
            sink.emit(&line_event(&format!("tick{i}")));
        }
        // Wait until the timer flusher is actually running (it spawned on the
        // first non-empty emit).
        let deadline = Instant::now() + Duration::from_secs(2);
        while !sink.has_flusher() {
            assert!(Instant::now() < deadline, "flusher thread never spawned");
            std::thread::sleep(Duration::from_millis(5));
        }

        sink.emit(&done_event(0));

        assert!(!sink.has_flusher(), "done must take (join) the flusher");
        // `inner` is shared with the flusher thread; its refcount back to 1
        // proves the thread has fully exited (it owned an Arc clone).
        let deadline = Instant::now() + Duration::from_secs(2);
        while sink.inner_strong_count() > 1 {
            assert!(Instant::now() < deadline, "flusher thread never exited");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sink.inner_strong_count(), 1, "only the sink holds `inner`");

        // Done after done is still safe (idempotent, no thread to join).
        sink.emit(&done_event(0));
    }

    /// The full runner lifecycle: a completed action must not retain its
    /// `BatchingSink` (and therefore its flusher thread) in the registry
    /// after the done event — the entry is removed on `set_done`, so each
    /// finished run releases its resources instead of accumulating.
    #[test]
    fn registry_releases_finished_runs_and_their_flusher_threads() {
        let registry = crate::actions::ActionRegistry::default();
        for _ in 0..3 {
            let rec = Arc::new(RecordingEmitter::default());
            let sink = Arc::new(BatchingSink::new(rec.clone(), 64, Duration::from_secs(60)));
            let launch = run_action(&registry, spec("repo-fini", "echo hi"), sink.clone()).unwrap();
            let code = launch
                .exit_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("run finishes");
            assert_eq!(code, 0);

            assert!(!sink.has_flusher(), "flusher joined on done");
            assert_eq!(
                sink.inner_strong_count(),
                1,
                "flusher thread dropped its Arc<BatchInner>"
            );
            // Wait briefly for the waiter thread to finish dropping its local
            // `wait_ctx` after sending on `exit_tx`.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Arc::strong_count(&sink) > 1 {
                assert!(
                    Instant::now() < deadline,
                    "ActionRegistry must not retain finished BatchingSink"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(registry.running_count_for("repo-fini"), 0);
        assert_eq!(
            registry.tracked_count(),
            0,
            "no finished BatchingSink-bearing entries stay registered"
        );
    }
}
