//! Remote action runs: execute project scripts on the device over SSH exec,
//! streaming output through the same `action-output` events the local
//! Actions panel consumes.
//!
//! Cancellation: flipping the run's flag makes the streaming loop drop the
//! exec channel; the remote process gets the connection-closed SIGHUP the
//! same way an OpenSSH client's Ctrl-C would.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;
use ts_rs::TS;

use crate::actions::{ActionOutput, ActionRunOutcome, ActionSink, MAX_OUTPUT_LINES};
use crate::remote::engine::RemoteGitEngine;
use crate::remote::parsers::redact_prompt;
use crate::remote::quoting::shell_quote;

/// Output line budget for remote actions (mirrors `actions.rs`'s cap).
struct LineBudget {
    max: usize,
    emitted: usize,
    truncated_notified: bool,
}

enum LineDecision {
    Emit,
    EmitTruncationMarker,
    Drop,
}

impl LineBudget {
    fn new(max: usize) -> Self {
        Self {
            max,
            emitted: 0,
            truncated_notified: false,
        }
    }

    fn take(&mut self) -> LineDecision {
        if self.emitted < self.max {
            self.emitted += 1;
            LineDecision::Emit
        } else if !self.truncated_notified {
            self.truncated_notified = true;
            LineDecision::EmitTruncationMarker
        } else {
            LineDecision::Drop
        }
    }
}

/// Process-global registry of remote action runs (tauri-managed state).
#[derive(Default)]
pub struct RemoteActionRegistry {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    runs: Mutex<HashMap<String, Arc<AtomicBool>>>,
    counter: AtomicU64,
}

impl RemoteActionRegistry {
    /// Launch `command` in the repo's workdir on the device. Returns the
    /// run id; output flows through `sink` as `action-output` events.
    pub fn run(
        &self,
        repo_id: &str,
        name: &str,
        command: &str,
        git: Arc<RemoteGitEngine>,
        sink: Arc<dyn ActionSink>,
    ) -> Result<String, String> {
        let run_id = format!(
            "ract-{:x}",
            self.inner.counter.fetch_add(1, Ordering::Relaxed)
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        self.inner
            .runs
            .lock()
            .insert(run_id.clone(), cancelled.clone());

        let run_id_task = run_id.clone();
        let run_id_cleanup = run_id.clone();
        let registry = self.inner.clone();
        let repo_id = repo_id.to_string();
        let name = name.to_string();
        let command = command.to_string();
        tauri::async_runtime::spawn(async move {
            // Same trust model as local actions: the command comes from
            // the user's own action config; the workdir is quoted. A
            // Windows drive root needs `cd /d` (cross-drive) with the
            // native double-quoted form; POSIX roots keep `cd '<root>'`.
            let cmd = match super::transport::windows_native_path(&git.root) {
                Some(_) => format!(
                    "cd /d {} && ({})",
                    super::quoting::quote_path_for_exec(&git.root),
                    command
                ),
                None => format!("cd {} && ({})", shell_quote(&git.root), command),
            };
            let mut budget = LineBudget::new(MAX_OUTPUT_LINES);
            let result = git
                .session
                .exec_stream_uncaptured(
                    &cmd,
                    std::time::Duration::from_secs(60 * 60),
                    || cancelled.load(Ordering::SeqCst),
                    |_is_stderr, line| {
                        // Cancel aborts the exec itself: returning false
                        // makes the transport drop the channel, so the
                        // remote process gets the connection-closed SIGHUP
                        // the same way an OpenSSH client's Ctrl-C would.
                        if cancelled.load(Ordering::SeqCst) {
                            return false;
                        }
                        match budget.take() {
                            LineDecision::Emit => {
                                sink.emit(&ActionOutput {
                                    run_id: run_id_task.clone(),
                                    repo_id: repo_id.clone(),
                                    name: name.clone(),
                                    line: redact_prompt(line),
                                    done: false,
                                    exit_code: None,
                                    outcome: None,
                                });
                            }
                            LineDecision::EmitTruncationMarker => {
                                sink.emit(&ActionOutput {
                                    run_id: run_id_task.clone(),
                                    repo_id: repo_id.clone(),
                                    name: name.clone(),
                                    line: format!(
                                        "— output truncated at {MAX_OUTPUT_LINES} lines; still running —"
                                    ),
                                    done: false,
                                    exit_code: None,
                                    outcome: None,
                                });
                            }
                            LineDecision::Drop => {}
                        }
                        true
                    },
                )
                .await;
            // Cancel wins over the transport result: dropping the exec
            // channel reads as an error/kill, but the user asked for it.
            let outcome = if cancelled.load(Ordering::SeqCst) {
                ActionRunOutcome::Cancelled
            } else {
                match &result {
                    Ok(out) if out.exit_code == 0 => ActionRunOutcome::Completed,
                    Ok(_) => ActionRunOutcome::Failed,
                    Err(_) => ActionRunOutcome::Failed,
                }
            };
            let exit_code = match result {
                Ok(out) => i32::try_from(out.exit_code).unwrap_or(-1),
                Err(_) => -1,
            };
            sink.emit(&ActionOutput {
                run_id: run_id_task.clone(),
                repo_id,
                name,
                line: String::new(),
                done: true,
                exit_code: Some(exit_code),
                outcome: Some(outcome),
            });
            // Finished runs leave the registry so a later `cancel`
            // reports false (mirrors the local registry's done flag).
            registry.runs.lock().remove(&run_id_cleanup);
            let _ = &git;
        });
        Ok(run_id)
    }

    /// Cancel a run (`false` when unknown/finished).
    pub fn cancel(&self, run_id: &str) -> bool {
        match self.inner.runs.lock().get(run_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }
}

/// `remote action` payload re-export for FE discoverability.
#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct RemoteActionRunInfo {
    pub run_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_budget_emits_up_to_cap_then_single_truncation_marker() {
        let mut budget = LineBudget::new(2);
        assert!(matches!(budget.take(), LineDecision::Emit));
        assert!(matches!(budget.take(), LineDecision::Emit));
        assert!(matches!(budget.take(), LineDecision::EmitTruncationMarker));
        assert!(matches!(budget.take(), LineDecision::Drop));
        assert!(matches!(budget.take(), LineDecision::Drop));
    }
}
