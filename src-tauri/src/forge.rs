//! M6 forge (lane H2): gh-assisted GitHub flow (contracts.md "Commands (M6
//! forge)").
//!
//! Every GitHub interaction shells out to the **user's** `gh` CLI in JSON
//! mode with the repository workdir as cwd — mygitui stores no GitHub tokens
//! and never talks to the API itself; `gh` brings its own auth. Repos on a
//! device (SSH tabs) keep that contract with "user's machine" = the DEVICE:
//! [`ForgeRepo`] routes gh through the SSH exec channel (`cd <device root>
//! && gh …`, the device's PATH/config/auth) and reads the repo bits forge
//! needs (remote URL, branch, HEAD, upstream state) with short `git` execs —
//! a device repo therefore works with whatever gh the device has, exactly
//! like a local repo works with the local gh. Body payloads travel as
//! `--body-file -` + exec stdin on devices (the local temp-file path does
//! not exist there). Process rules (mirrors `actions.rs`/`cli.rs`
//! discipline): argv arrays only (no shell), piped streams drained
//! concurrently (a chatty child must never block on a full pipe), and a
//! hard timeout — the waiter polls `try_wait` and kills at the deadline
//! (version probe 3 s, `auth status` 10 s, list/checks 30–60 s,
//! `pr create` 120 s).
//!
//! The process runner ([`run_program`]) is generic over the program name so
//! `forge_tests` can exercise the timeout kill and spawn-failure paths with
//! `ping`/`sleep` instead of `gh`; everything else here is either a pure
//! function (remote-URL parsing, gh output parsing — fixture-tested) or a
//! thin `_sync` orchestrator the IPC commands wrap in `spawn_blocking`
//! (no op-queue membership: these are spec'd long ops with their own
//! timeouts, no event stream needed).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::engine::types::LINK_MODE;
use crate::filekind::{self, FileKind};
use crate::remote::quoting::{shell_quote, shell_quote_all};
use crate::remote::transport::DeviceSession;

pub mod api;
pub mod issues;

/// The `gh` binary probed on PATH (production runner target).
const GH: &str = "gh";

/// How often the waiter polls `try_wait` (mirrors `actions.rs`).
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Grace for the pipe readers to hit EOF after exit/kill before the outcome
/// proceeds with whatever was collected (a killed child's pipes close with
/// it; the grace only guards pathological survivors).
const READER_GRACE: Duration = Duration::from_secs(2);

/// `gh --version` probe budget.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
/// `gh auth status` budget (may validate the token against the API).
pub const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// `gh pr create` budget (a real create includes the push-side upload).
pub const CREATE_TIMEOUT: Duration = Duration::from_secs(120);
/// `gh pr list` budget.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// `gh pr checks` budget (JSON attempt and table fallback each).
pub const CHECKS_TIMEOUT: Duration = Duration::from_secs(30);
/// Budget for mutating PR/action commands (merge/close/reopen/checkout/
/// review/comment, run cancel/rerun, workflow dispatch).
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(120);

/// `--json` field list shared by `pr_list` (all optional fields parse
/// tolerantly, so older gh versions still work).
pub const PR_LIST_JSON_FIELDS: &str = "number,title,headRefName,baseRefName,state,isDraft,url,createdAt,updatedAt,mergedAt,closedAt,author,body,additions,deletions,changedFiles,reviewDecision,mergeable,labels,headRefOid";

/// How many PRs `pr_list` requests (`gh pr list --limit`).
pub const PR_LIST_LIMIT: usize = 50;

/// Candidate workdir paths of the pull-request template, tried in order
/// (GitHub's `.github` discovery minus the `docs/` fallback mygitui does
/// not read): the `PULL_REQUEST_TEMPLATE/` directory form wins over the
/// flat file, and the flat file's case variants come last.
pub const PR_TEMPLATE_PATHS: [&str; 3] = [
    ".github/PULL_REQUEST_TEMPLATE/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    ".github/pull_request_template.md",
];

/// Budget for `gh api notifications` reads.
pub const NOTIFICATIONS_TIMEOUT: Duration = Duration::from_secs(60);

/// `--json` field list of `workflow_runs` (`gh run list`).
pub const RUN_LIST_JSON_FIELDS: &str = "attempt,conclusion,createdAt,databaseId,displayTitle,event,headBranch,headSha,name,number,startedAt,status,updatedAt,url,workflowDatabaseId,workflowName";

/// `--json` field list of `workflow_run_detail` (`gh run view`).
pub const RUN_VIEW_JSON_FIELDS: &str = "attempt,conclusion,createdAt,databaseId,displayTitle,event,headBranch,headSha,jobs,name,number,startedAt,status,updatedAt,url,workflowDatabaseId,workflowName";

/// How many runs `workflow_runs` requests by default (`gh run list --limit`).
pub const RUN_LIST_LIMIT: u32 = 30;

/// Upper bound for a caller-supplied run-list limit.
pub const RUN_LIST_LIMIT_MAX: u32 = 100;

/// Budget for run list/detail reads.
pub const RUNS_TIMEOUT: Duration = Duration::from_secs(60);

/// Budget for fetching run logs (gh may download a log archive first).
pub const LOGS_TIMEOUT: Duration = Duration::from_secs(120);

/// Cap on returned log text; a chatty failing run can be tens of MB.
pub const MAX_LOG_CHARS: usize = 1_500_000;

/// Run statuses accepted by `gh run list --status` (the union of lifecycle
/// states and conclusions gh documents).
pub const RUN_STATUSES: [&str; 15] = [
    "queued",
    "completed",
    "in_progress",
    "requested",
    "waiting",
    "pending",
    "action_required",
    "cancelled",
    "failure",
    "neutral",
    "skipped",
    "stale",
    "startup_failure",
    "success",
    "timed_out",
];

/// Cap on a classified error `message` (gh stderr can be a wall of text).
const MAX_ERROR_MESSAGE: usize = 400;

// ---------------------------------------------------------------------------
// Wire types (contracts.md "Commands (M6 forge)"; generated to
// `src/lib/ipc/gen/` via ts-rs, re-exported by `src/lib/ipc/types.ts`)
// ---------------------------------------------------------------------------

/// Result of `forge_status`: is `gh` usable at all?
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default, TS)]
#[ts(export)]
pub struct ForgeStatus {
    /// `gh` was found on PATH and ran.
    pub available: bool,
    /// Parsed `gh --version` number ("2.63.3"); empty when unavailable.
    pub version: String,
    /// `gh auth status` exited 0 (only meaningful when `available`).
    pub authed: bool,
}

/// Owner/repo/branch context of one open repository (forge_context).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgeContext {
    pub owner: String,
    pub repo: String,
    /// Current branch shorthand (commands error on detached HEAD instead).
    pub branch: String,
    /// The `origin` URL the pair was derived from.
    pub remote_url: String,
}

/// `pr_create` success payload.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct PrCreated {
    pub url: String,
    pub number: u64,
}

/// One PR of `pr_list`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct PrInfo {
    pub number: u64,
    pub title: String,
    pub head_ref_name: String,
    /// Head commit sha (`headRefOid`; "" when gh omits it) — the snapshot
    /// uses it to detect PR-head vs local-HEAD divergence.
    pub head_ref_oid: String,
    pub base_ref_name: String,
    /// `OPEN` | `MERGED` | `CLOSED` (verbatim gh value).
    pub state: String,
    pub is_draft: bool,
    pub url: String,
    /// ISO-8601 creation timestamp (optional in tolerant parsing).
    pub created_at: Option<String>,
    /// ISO-8601 last-update timestamp (optional in tolerant parsing).
    pub updated_at: Option<String>,
    /// ISO-8601 merge timestamp (`None` while open/closed-unmerged).
    pub merged_at: Option<String>,
    /// ISO-8601 close timestamp (`None` while open/merged).
    pub closed_at: Option<String>,
    /// Author login (empty when gh omits it).
    pub author: String,
    /// PR description (empty when gh omits it).
    pub body: String,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    /// `APPROVED` | `CHANGES_REQUESTED` | `REVIEW_REQUIRED` (`""` when no
    /// review is required/known).
    pub review_decision: String,
    /// `MERGEABLE` | `CONFLICTING` | `UNKNOWN` (`""` when absent).
    pub mergeable: String,
    /// Label names, in gh order.
    pub labels: Vec<String>,
}

/// One CI check of `pr_checks`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct CheckInfo {
    pub name: String,
    /// Canonical: `"pass" | "fail" | "pending" | "skipping"` (kept as a
    /// string-literal union in the generated TS type — the FE narrows it
    /// via `CheckState`).
    #[ts(type = "\"pass\" | \"fail\" | \"pending\" | \"skipping\"")]
    pub state: String,
}

/// One GitHub Actions workflow run of `workflow_runs`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct WorkflowRun {
    /// GitHub's run id (`databaseId`; used by cancel/rerun/logs).
    pub database_id: u64,
    /// Per-workflow run number (`#27`).
    pub number: u64,
    /// Workflow name (`gh`'s `name`/`workflowName`).
    pub name: String,
    pub display_title: String,
    /// Trigger event (`push`, `pull_request`, `workflow_dispatch`, `schedule`, …).
    pub event: String,
    pub head_branch: String,
    pub head_sha: String,
    /// `queued` | `in_progress` | `completed` | `waiting` | `requested` | …
    pub status: String,
    /// `success` | `failure` | `cancelled` | … (empty while running).
    pub conclusion: String,
    pub url: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub started_at: Option<String>,
    pub attempt: u64,
    pub workflow_database_id: u64,
}

/// One step inside a workflow job.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct WorkflowStep {
    pub number: u64,
    pub name: String,
    pub status: String,
    /// Empty while the step has not completed.
    pub conclusion: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

/// One job of a workflow run.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct WorkflowJob {
    pub database_id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub url: String,
    pub steps: Vec<WorkflowStep>,
}

/// `workflow_run_detail`: the run plus its jobs/steps.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct WorkflowRunDetail {
    pub run: WorkflowRun,
    pub jobs: Vec<WorkflowJob>,
}

/// One workflow file of `workflow_list`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct WorkflowInfo {
    pub id: u64,
    pub name: String,
    /// Path in the repository (`.github/workflows/ci.yml`).
    pub path: String,
    /// `active` | `disabled_manually` | `disabled_inactivity` | …
    pub state: String,
}

/// One `key=value` input of `workflow_dispatch`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct WorkflowInput {
    pub key: String,
    pub value: String,
}

/// One GitHub notification thread (`gh api notifications`; GitHub's default
/// listing is the unread set).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgeNotification {
    /// REST thread id (the mark-read target).
    pub id: u64,
    /// `pull` | `issue` | `commit` | `other` — derived from `subject_url`
    /// (string-literal union in the generated TS type; the FE narrows it
    /// via `ForgeNotificationKind`).
    #[ts(type = "\"pull\" | \"issue\" | \"commit\" | \"other\"")]
    pub kind: String,
    pub subject_title: String,
    /// REST URL of the subject (the PR/issue/commit page the thread is about).
    pub subject_url: String,
    /// Repository name (REST `repository.name`).
    pub repository: String,
    /// ISO-8601 last-update timestamp (optional in tolerant parsing).
    pub updated_at: Option<String>,
    /// Why the user was notified (`review_requested`, `mention`, …).
    pub reason: String,
}

/// Structured `pr_create` failure (the command's rejection value; FE name
/// `ForgeFailure`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgeError {
    /// `NoGh` | `NotAuthed` | `AlreadyExists` | `NotRepo` | `RateLimited` |
    /// `Offline` | `Other` (kept as a string-literal union in the generated
    /// TS type — the FE narrows it via `ForgeFailureKind`; values are the
    /// `KIND_*` consts).
    #[ts(
        type = "\"NoGh\" | \"NotAuthed\" | \"AlreadyExists\" | \"NotRepo\" | \"RateLimited\" | \"Offline\" | \"Other\""
    )]
    pub kind: String,
    pub message: String,
    /// For `AlreadyExists`: the existing PR's URL when parseable. Boxed along
    /// with the request id to keep command errors compact.
    pub url: Option<Box<str>>,
    /// HTTP response status, when `gh api` received a response.
    pub http_status: Option<u16>,
    /// GitHub request correlation id (`X-GitHub-Request-Id`). Boxed to keep
    /// command `Result` error values below clippy's large-error threshold.
    pub request_id: Option<Box<str>>,
    /// GitHub's `Retry-After` hint, in seconds.
    pub retry_after_seconds: Option<u64>,
    /// Unix timestamp from `X-RateLimit-Reset`, when present.
    pub rate_limit_reset_at: Option<u64>,
}

impl Default for ForgeError {
    fn default() -> Self {
        Self {
            kind: KIND_OTHER.to_string(),
            message: String::new(),
            url: None,
            http_status: None,
            request_id: None,
            retry_after_seconds: None,
            rate_limit_reset_at: None,
        }
    }
}

/// `ForgeError.kind` values (contracts.md; E1 adds the degraded-chip kinds —
/// `NotRepo` for non-GitHub/missing remotes, `RateLimited` for 403-quota
/// responses, `Offline` for network-down failures).
pub const KIND_NO_GH: &str = "NoGh";
pub const KIND_NOT_AUTHED: &str = "NotAuthed";
pub const KIND_ALREADY_EXISTS: &str = "AlreadyExists";
pub const KIND_NOT_REPO: &str = "NotRepo";
pub const KIND_RATE_LIMITED: &str = "RateLimited";
pub const KIND_OFFLINE: &str = "Offline";
pub const KIND_OTHER: &str = "Other";

impl ForgeError {
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            kind: KIND_OTHER.to_string(),
            message: message.into(),
            ..Self::default()
        }
    }

    /// `gh` binary not found on PATH (or otherwise unspawnable).
    pub fn no_gh(message: impl Into<String>) -> Self {
        Self {
            kind: KIND_NO_GH.to_string(),
            message: message.into(),
            ..Self::default()
        }
    }
}

impl std::fmt::Display for ForgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

// ---------------------------------------------------------------------------
// GitHub feature gate (mirrored from the frontend settings)
// ---------------------------------------------------------------------------

/// One independently configurable GitHub surface (mirrors
/// `src/lib/state/githubGate.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GithubFeature {
    PullRequests,
    Actions,
    Issues,
    Notifications,
    StatusChips,
}

/// Snapshot of the frontend's GitHub switches. Defaults are all-on so the
/// gate is permissive until the frontend syncs (and in tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GithubSwitches {
    pub enabled: bool,
    pub pull_requests: bool,
    pub actions: bool,
    pub issues: bool,
    pub notifications: bool,
    pub status_chips: bool,
}

impl Default for GithubSwitches {
    fn default() -> Self {
        Self {
            enabled: true,
            pull_requests: true,
            actions: true,
            issues: true,
            notifications: true,
            status_chips: true,
        }
    }
}

impl GithubSwitches {
    /// Master switch plus the feature's own flag.
    pub fn allows(self, feature: GithubFeature) -> bool {
        if !self.enabled {
            return false;
        }
        match feature {
            GithubFeature::PullRequests => self.pull_requests,
            GithubFeature::Actions => self.actions,
            GithubFeature::Issues => self.issues,
            GithubFeature::Notifications => self.notifications,
            GithubFeature::StatusChips => self.status_chips,
        }
    }

    /// True when any surface is on (the machine probe is still allowed).
    pub fn allows_any(self) -> bool {
        self.allows(GithubFeature::PullRequests)
            || self.allows(GithubFeature::Actions)
            || self.allows(GithubFeature::Issues)
            || self.allows(GithubFeature::Notifications)
            || self.allows(GithubFeature::StatusChips)
    }
}

/// Process-global gate read by every gh spawn. Settings live in the
/// frontend's localStorage, so the frontend mirrors them here; this is the
/// defense-in-depth line behind the IPC client's own gate.
pub struct GithubGate {
    enabled: AtomicBool,
    pull_requests: AtomicBool,
    actions: AtomicBool,
    issues: AtomicBool,
    notifications: AtomicBool,
    status_chips: AtomicBool,
}

impl GithubGate {
    /// All-on gate (tests and pre-sync startup).
    pub const fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            pull_requests: AtomicBool::new(true),
            actions: AtomicBool::new(true),
            issues: AtomicBool::new(true),
            notifications: AtomicBool::new(true),
            status_chips: AtomicBool::new(true),
        }
    }

    /// Replaces every switch (one settings sync = one consistent snapshot).
    pub fn store(&self, switches: GithubSwitches) {
        self.enabled.store(switches.enabled, Ordering::Relaxed);
        self.pull_requests
            .store(switches.pull_requests, Ordering::Relaxed);
        self.actions.store(switches.actions, Ordering::Relaxed);
        self.issues.store(switches.issues, Ordering::Relaxed);
        self.notifications
            .store(switches.notifications, Ordering::Relaxed);
        self.status_chips
            .store(switches.status_chips, Ordering::Relaxed);
    }

    /// Reads the switches back (tests/diagnostics).
    pub fn load(&self) -> GithubSwitches {
        GithubSwitches {
            enabled: self.enabled.load(Ordering::Relaxed),
            pull_requests: self.pull_requests.load(Ordering::Relaxed),
            actions: self.actions.load(Ordering::Relaxed),
            issues: self.issues.load(Ordering::Relaxed),
            notifications: self.notifications.load(Ordering::Relaxed),
            status_chips: self.status_chips.load(Ordering::Relaxed),
        }
    }

    /// True when `feature` may spawn gh.
    pub fn allows(&self, feature: GithubFeature) -> bool {
        self.load().allows(feature)
    }

    /// True when any GitHub surface may spawn gh.
    pub fn allows_any(&self) -> bool {
        self.load().allows_any()
    }
}

impl Default for GithubGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Application-wide gate (permissive until the frontend syncs).
pub static GITHUB_GATE: GithubGate = GithubGate::new();

/// Mirrors the frontend switches into the process-global gate.
pub fn configure_github(switches: GithubSwitches) {
    GITHUB_GATE.store(switches);
}

/// True when `feature` may spawn gh.
pub fn github_allows(feature: GithubFeature) -> bool {
    GITHUB_GATE.allows(feature)
}

/// True when any GitHub surface may spawn gh.
pub fn github_allows_any() -> bool {
    GITHUB_GATE.allows_any()
}

/// The spawn-error text a gated gh call reports (also the FE's signal that
/// the backend gate — not a missing binary — blocked it).
pub const GITHUB_DISABLED_MESSAGE: &str = "GitHub integration is disabled in Settings";

// ---------------------------------------------------------------------------
// Process runner (generic so tests can target `ping`/`sleep`)
// ---------------------------------------------------------------------------

/// Outcome of one [`run_program`] launch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcOutcome {
    pub stdout: String,
    pub stderr: String,
    /// Exit code; `None` when killed at the deadline or the code was a
    /// signal.
    pub code: Option<i32>,
    /// True when the deadline was hit and the child was killed.
    pub timed_out: bool,
    /// Spawn failure — usually "program not on PATH".
    pub spawn_error: Option<String>,
}

/// Run `program args…` (argv array, **no shell**) optionally in `cwd`, with
/// piped streams drained by reader threads and a hard `timeout` (kill on
/// exceed). The environment is inherited verbatim — `gh` needs the user's
/// PATH, config, token helpers and proxies exactly as in their shell.
pub fn run_program(
    program: &str,
    cwd: Option<&Path>,
    args: &[String],
    timeout: Duration,
) -> ProcOutcome {
    run_program_with_stdin(program, cwd, args, None, timeout)
}

/// Run a program with an optional stdin payload. The writer and both pipe
/// readers run concurrently, so neither a large request body nor chatty
/// stdout/stderr can deadlock the child. A broken pipe is expected when a
/// child rejects input and exits early; the child's real status still wins.
pub fn run_program_with_stdin(
    program: &str,
    cwd: Option<&Path>,
    args: &[String],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> ProcOutcome {
    let mut cmd = crate::process::command(program);
    cmd.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ProcOutcome {
                spawn_error: Some(format!("{program}: {err}")),
                ..ProcOutcome::default()
            };
        }
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    if let (Some(payload), Some(pipe)) = (stdin, child.stdin.take()) {
        let payload = payload.to_vec();
        let _ = std::thread::Builder::new()
            .name("forge-stdin".into())
            .spawn(move || {
                let mut pipe = pipe;
                let _ = pipe.write_all(&payload);
                let _ = pipe.flush();
            });
    }

    // One reader per stream: read to EOF (draining so the child never
    // blocks on a full pipe) and hand the bytes over.
    fn spawn_drain(pipe: Option<impl Read + Send + 'static>) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(pipe) = pipe {
            let _ = std::thread::Builder::new()
                .name("forge-drain".into())
                .spawn(move || {
                    let mut buf = Vec::new();
                    let mut pipe = pipe;
                    let _ = pipe.read_to_end(&mut buf);
                    let _ = tx.send(buf);
                });
        }
        rx
    }
    let stdout_rx = spawn_drain(stdout_pipe);
    let stderr_rx = spawn_drain(stderr_pipe);

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(WAIT_POLL_INTERVAL),
            Err(_) => break None,
        }
    };

    ProcOutcome {
        stdout: recv_lossy(&stdout_rx),
        stderr: recv_lossy(&stderr_rx),
        code: status.and_then(|s| s.code()),
        timed_out,
        spawn_error: None,
    }
}

/// Wait (bounded) for one reader channel and decode lossy UTF-8.
fn recv_lossy(rx: &std::sync::mpsc::Receiver<Vec<u8>>) -> String {
    match rx.recv_timeout(READER_GRACE) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Remote runner: gh on the device over SSH
//
// Remote repos keep the exact contract "shells out to the user's gh with the
// repository workdir as cwd" — the user's machine being the DEVICE: gh runs
// there with the device's PATH, config, token helpers and auth, so nothing
// about the gh command surface changes, only where it executes.
// ---------------------------------------------------------------------------

/// `cd '<root>' && gh <args…>` — the device-side command line (pure; argv is
/// shell-quoted because russh `exec` sends one string the remote shell
/// parses — see `remote::quoting`).
pub fn remote_gh_command(root: &str, args: &[String]) -> String {
    format!("cd {} && gh {}", shell_quote(root), shell_quote_all(args))
}

/// Map one remote exec onto the local [`ProcOutcome`] shape so every gh
/// parser/classifier below runs unchanged for device repos. Transport
/// failures are NOT "gh missing" (they must not surface as the install
/// banner): they come back as a failed run with the message on stderr, so
/// the normal failure classification applies (an unreachable device hits
/// the offline markers). A cancelled/timed-out exec maps to `timed_out`.
pub(crate) fn exec_outcome(
    outcome: Result<crate::remote::transport::ExecOutput, String>,
) -> ProcOutcome {
    match outcome {
        Ok(out) => ProcOutcome {
            stdout: out.stdout_str(),
            stderr: out.stderr_str(),
            code: Some(i32::try_from(out.exit_code).unwrap_or(1)),
            timed_out: false,
            spawn_error: None,
        },
        Err(err) if err.contains("timed out") || err.contains("cancelled") => ProcOutcome {
            timed_out: true,
            ..ProcOutcome::default()
        },
        Err(err) => ProcOutcome {
            stderr: format!("device: {err}"),
            ..ProcOutcome::default()
        },
    }
}

/// Run one gh invocation on a device over SSH: `cd '<root>' && gh <args>`
/// with an optional stdin payload (body files travel as `--body-file -`),
/// `timeout` as the hard kill (the exec's own deadline). Acquires a permit from
/// [`DeviceSession::read_permits`] so parallel fan-out helpers (snapshot,
/// job logs, issue metadata/activity) share the device's channel cap with git
/// reads and never exceed the SSH server's session limit. Bridge note: the
/// caller is a `spawn_blocking`/scoped thread (never inside
/// `enqueue_remote_read`), so `block_on` here cannot self-deadlock on the
/// permit pool.
fn run_remote_gh(
    session: &Arc<DeviceSession>,
    root: &str,
    args: &[String],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> ProcOutcome {
    let cmd = remote_gh_command(root, args);
    let outcome = tauri::async_runtime::block_on(async {
        let _permit = session
            .read_permits()
            .acquire_owned()
            .await
            .map_err(|_| "remote read permit pool closed".to_string())?;
        session
            .exec_with_stdin(&cmd, stdin.map(Vec::from), timeout)
            .await
    });
    exec_outcome(outcome)
}

/// One device-side git read (`git --no-optional-locks -C <root> <args>`,
/// stderr-tailed error on non-zero). Same sync-bridge idiom as gh above.
fn remote_git_out(
    session: &Arc<DeviceSession>,
    root: &str,
    args: &str,
    timeout: Duration,
) -> Result<String, String> {
    let cmd = crate::remote::engine::git_command(root, args);
    let out = tauri::async_runtime::block_on(session.exec(&cmd, timeout))?.checked("git")?;
    Ok(out.stdout_str())
}

/// Where one forge command's repository lives: the local machine (gh cwd +
/// git2 reads) or a remote device (gh and git run there — the device's own
/// gh config and auth; mygitui stores no tokens either way). The IPC layer
/// builds one per command from the repo handle.
#[derive(Clone)]
pub struct ForgeRepo {
    /// Workdir root: a local path, or the device-side POSIX path (remote
    /// repos keep `RepoHandle::root` = device path).
    pub root: PathBuf,
    /// Remote backend; `None` = local.
    pub remote: Option<Arc<crate::repo::RemoteHandle>>,
}

impl ForgeRepo {
    /// A local repo (tests, non-IPC callers).
    #[cfg(test)]
    pub fn local(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            remote: None,
        }
    }

    /// Run gh for this repo (no stdin).
    pub fn run_gh(&self, args: &[String], timeout: Duration) -> ProcOutcome {
        self.run_gh_stdin(args, None, timeout)
    }

    /// Run gh for this repo with an optional stdin payload (`--body-file -`
    /// on devices). Local runs keep the spawn; device runs exec over SSH.
    pub fn run_gh_stdin(
        &self,
        args: &[String],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> ProcOutcome {
        // Defense-in-depth: the frontend IPC gate rejects gated commands
        // before invoke, so reaching here while everything is off means a
        // call site bypassed it — refuse to spawn rather than leak a gh
        // request. (Feature-specific gating stays at the call sites: the
        // runner cannot know which toggle owns an arbitrary argv.)
        if !github_allows_any() {
            return ProcOutcome {
                spawn_error: Some(GITHUB_DISABLED_MESSAGE.to_string()),
                ..ProcOutcome::default()
            };
        }
        match &self.remote {
            None => run_program_with_stdin(GH, Some(&self.root), args, stdin, timeout),
            Some(remote) => run_remote_gh(&remote.session, &remote.root, args, stdin, timeout),
        }
    }

    /// One device-side git read; `Err` for local repos (callers only reach
    /// this when `remote` is `Some`).
    pub(crate) fn remote_git(&self, args: &str, timeout: Duration) -> Result<String, String> {
        match &self.remote {
            None => Err("not a remote repository".to_string()),
            Some(remote) => remote_git_out(&remote.session, &remote.root, args, timeout),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure parsing (fixture-tested)
// ---------------------------------------------------------------------------

/// Parse a GitHub remote URL into `(owner, repo)`. Accepted forms (host
/// compared case-insensitively, `www.` stripped, `.git` suffix optional):
/// `https://github.com/o/r`, `http|ssh|git://[git@]github.com/o/r(.git)`,
/// scp-like `git@github.com:o/r(.git)`. Non-GitHub hosts and anything with
/// fewer/more than two path segments yield `None`. (Production resolution
/// goes through [`parse_github_remote_with_hosts`] with the authed-host
/// cache; this github.com-only form stays as the documented helper.)
#[allow(dead_code)]
pub fn parse_github_remote(url: &str) -> Option<(String, String)> {
    parse_github_remote_with_hosts(url, &[])
}

/// Host token of a URL authority (lowercased, `www.` stripped, port and
/// userinfo dropped) — the comparison form for the allowed-host list.
fn normalize_host_token(raw: &str) -> String {
    let host = raw.trim();
    // Drop userinfo (`git@`) and port (`:22`).
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    host.strip_prefix("www.").unwrap_or(&host).to_owned()
}

/// [`parse_github_remote`] against an allowed-host list: `github.com` always
/// matches, plus every host `gh auth status` reported (E1 — GitHub Enterprise
/// remotes resolve on the same machine gh is authed for). Hosts compare
/// case-insensitively with `www.` stripped. Unknown hosts (a coworker's ssh
/// dev-machine alias) yield `None` — the FE renders the muted "off" chip.
pub fn parse_github_remote_with_hosts(
    url: &str,
    allowed_hosts: &[String],
) -> Option<(String, String)> {
    parse_github_remote_location_with_hosts(url, allowed_hosts)
        .map(|(_host, owner, repo)| (owner, repo))
}

/// Host-aware form of [`parse_github_remote_with_hosts`]. The normalized host
/// is returned alongside owner/repo so `gh api --hostname` never silently
/// targets github.com for an Enterprise remote.
pub fn parse_github_remote_location_with_hosts(
    url: &str,
    allowed_hosts: &[String],
) -> Option<(String, String, String)> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }

    let (host, path) = if let Some((_scheme, rest)) = url.split_once("://") {
        // Any scheme (https/http/ssh/git/git+ssh); the host gates.
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, ""),
        };
        (normalize_host_token(authority), path)
    } else {
        let colon = url.find(':')?;
        // scp-like: `git@github.com:owner/repo.git` (no scheme).
        let authority = &url[..colon];
        (normalize_host_token(authority), &url[colon + 1..])
    };

    let host_allowed = host == "github.com"
        || allowed_hosts
            .iter()
            .any(|h| normalize_host_token(h) == host);
    if !host_allowed {
        return None;
    }
    let path = path.trim().trim_end_matches('/');
    // Case-insensitive `.git` suffix strip (byte-safe: `get` only accepts
    // the slice when it lands on a char boundary).
    let path = match path.get(path.len().saturating_sub(4)..) {
        Some(suffix) if suffix.eq_ignore_ascii_case(".git") => &path[..path.len() - 4],
        _ => path,
    };
    let mut segments = path.split('/');
    let owner = segments.next()?.trim();
    let repo = segments.next()?.trim();
    if owner.is_empty() || repo.is_empty() || segments.next().is_some() {
        return None;
    }
    Some((host, owner.to_owned(), repo.to_owned()))
}

/// Hosts `gh auth status` reported, parsed from its output ("✓ Logged in to
/// <host> account …"; older gh printed "as <user>" after the host). Pure,
/// fixture-tested.
pub fn gh_auth_hosts(output: &str) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for line in output.lines() {
        let Some(idx) = line.to_ascii_lowercase().find("logged in to ") else {
            continue;
        };
        let rest = &line[idx + "logged in to ".len()..];
        let token = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| ".,:;()".contains(c));
        if token.is_empty() {
            continue;
        }
        let host = normalize_host_token(token);
        if host.is_empty() || host == "account" || host == "as" {
            continue;
        }
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// The default host: `github.com` is always resolvable (plan §9.1).
pub const DEFAULT_GITHUB_HOST: &str = "github.com";

/// Process-global cache of hosts reported by `gh auth status` (`github.com`
/// always included). Refreshed by [`status_sync`] on auth-state change and by
/// [`hosts_sync`] (the manual-refresh command).
static AUTHED_HOSTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The currently cached host list (`github.com` first; never empty).
pub fn cached_hosts() -> Vec<String> {
    match AUTHED_HOSTS.lock() {
        Ok(guard) => {
            let mut hosts = vec![DEFAULT_GITHUB_HOST.to_string()];
            for host in guard.iter() {
                if host != DEFAULT_GITHUB_HOST && !hosts.contains(host) {
                    hosts.push(host.clone());
                }
            }
            hosts
        }
        Err(_) => vec![DEFAULT_GITHUB_HOST.to_string()],
    }
}

/// Replaces the cache with `hosts` (deduped, `github.com` ensured). Only
/// non-empty input replaces — `gh auth status` on an unauthed machine prints
/// no accounts and must not wipe previously learned Enterprise hosts.
pub fn cache_authed_hosts(hosts: Vec<String>) {
    let learned: Vec<String> = hosts
        .into_iter()
        .map(|h| normalize_host_token(&h))
        .filter(|h| !h.is_empty())
        .collect();
    if learned.is_empty() {
        return;
    }
    if let Ok(mut guard) = AUTHED_HOSTS.lock() {
        *guard = learned;
    }
}

/// Refresh the host cache from `gh auth status` output (no-op on failure).
fn refresh_hosts_from_auth() {
    if !github_allows_any() {
        return;
    }
    let outcome = run_program(
        GH,
        None,
        &["auth".to_string(), "status".to_string()],
        AUTH_TIMEOUT,
    );
    let hosts = gh_auth_hosts(&format!("{}\n{}", outcome.stdout, outcome.stderr));
    cache_authed_hosts(hosts);
}

/// Body of the manual host-refresh command: re-runs `gh auth status`, caches
/// what it reports and returns the live list.
pub fn hosts_sync() -> Vec<String> {
    refresh_hosts_from_auth();
    cached_hosts()
}

/// Parse the version token out of `gh --version` output
/// ("gh version 2.63.3 (2024-12-11)\n…" → `"2.63.3"`; unparsable → `""`).
pub fn version_from_output(output: &str) -> String {
    let first = output.lines().next().unwrap_or("");
    let Some(idx) = first.find("version ") else {
        return String::new();
    };
    let rest = &first[idx + "version ".len()..];
    rest.split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c| c == '(' || c == ')')
        .to_owned()
}

/// Canonical check `bucket` straight from `gh pr checks --json`.
fn canonical_bucket(bucket: &str) -> Option<&'static str> {
    match bucket {
        "pass" => Some("pass"),
        "fail" => Some("fail"),
        "pending" => Some("pending"),
        "skipping" => Some("skipping"),
        _ => None,
    }
}

/// Map a `state` value (`gh pr checks --json` / table words) onto the
/// canonical four-state set. Unknown states degrade to `pending`.
fn check_state_from_state(state: &str) -> &'static str {
    match state.to_ascii_uppercase().as_str() {
        "SUCCESS" => "pass",
        "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => {
            "fail"
        }
        "SKIPPING" | "SKIPPED" | "NEUTRAL" | "BLANK" => "skipping",
        _ => "pending",
    }
}

/// Map a lowercase table word onto the canonical set (`None` when the token
/// is not a state word).
fn word_state(token: &str) -> Option<&'static str> {
    match token {
        "pass" | "passed" | "success" => Some("pass"),
        "fail" | "failed" | "failure" | "error" | "errors" => Some("fail"),
        "pending" | "queued" | "in_progress" | "waiting" | "requested" | "running" => {
            Some("pending")
        }
        "skipping" | "skipped" | "neutral" | "blank" => Some("skipping"),
        _ => None,
    }
}

/// Parse `gh pr list --json …` output (array of objects) tolerantly:
/// entries without a numeric `number` are skipped, missing strings default
/// to `""`/`false`/`None`.
pub fn parse_pr_list_json(payload: &str) -> Vec<PrInfo> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let number = item.get("number")?.as_u64()?;
            let string_field = |key: &str| {
                item.get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let number_field = |key: &str| {
                item.get(key)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            let option_string = |key: &str| {
                item.get(key)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            };
            Some(PrInfo {
                number,
                title: string_field("title"),
                head_ref_name: string_field("headRefName"),
                head_ref_oid: string_field("headRefOid"),
                base_ref_name: string_field("baseRefName"),
                state: string_field("state"),
                is_draft: item
                    .get("isDraft")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                url: string_field("url"),
                created_at: option_string("createdAt"),
                updated_at: option_string("updatedAt"),
                merged_at: option_string("mergedAt"),
                closed_at: option_string("closedAt"),
                author: json_author_login(&item),
                body: string_field("body"),
                additions: number_field("additions"),
                deletions: number_field("deletions"),
                changed_files: number_field("changedFiles"),
                review_decision: string_field("reviewDecision"),
                mergeable: string_field("mergeable"),
                labels: json_label_names(&item),
            })
        })
        .collect()
}

/// Parse `gh pr checks <n> --json name,state,bucket` output, returning `None`
/// when the payload is not a valid JSON array (distinguishing an empty `"[]"`
/// check list from non-JSON output on older `gh` builds).
fn try_parse_pr_checks_json(payload: &str) -> Option<Vec<CheckInfo>> {
    let items = serde_json::from_str::<Vec<serde_json::Value>>(payload).ok()?;
    Some(
        items
            .into_iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.trim().to_owned();
                if name.is_empty() {
                    return None;
                }
                let state = item
                    .get("bucket")
                    .and_then(serde_json::Value::as_str)
                    .and_then(canonical_bucket)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        item.get("state")
                            .and_then(serde_json::Value::as_str)
                            .map(check_state_from_state)
                            .unwrap_or("pending")
                            .to_owned()
                    });
                Some(CheckInfo { name, state })
            })
            .collect(),
    )
}

/// Parse `gh pr checks <n> --json name,state,bucket` output tolerantly:
/// `bucket` wins when canonical, `state` maps otherwise, nameless entries
/// are skipped.
#[allow(dead_code)]
pub fn parse_pr_checks_json(payload: &str) -> Vec<CheckInfo> {
    try_parse_pr_checks_json(payload).unwrap_or_default()
}

/// String field of a gh JSON object (`""` when missing/null/non-string).
fn json_string(item: &serde_json::Value, key: &str) -> String {
    item.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Optional string field of a gh JSON object.
fn json_option_string(item: &serde_json::Value, key: &str) -> Option<String> {
    item.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Unsigned field of a gh JSON object (0 when missing/null/non-number).
fn json_u64(item: &serde_json::Value, key: &str) -> u64 {
    item.get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

/// Author login of a gh JSON object (`author.login`; `""` when missing).
fn json_author_login(item: &serde_json::Value) -> String {
    item.get("author")
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Author login of a REST JSON object (`user.login`; `""` when missing).
fn json_rest_user_login(item: &serde_json::Value) -> String {
    item.get("user")
        .and_then(|user| user.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Label names of a gh JSON object (`labels[].name`, in gh order).
fn json_label_names(item: &serde_json::Value) -> Vec<String> {
    item.get("labels")
        .and_then(serde_json::Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| label.get("name").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// One gh run object → [`WorkflowRun`]; `None` when the run id is missing.
fn parse_workflow_run(item: &serde_json::Value) -> Option<WorkflowRun> {
    let database_id = item.get("databaseId")?.as_u64()?;
    let mut name = json_string(item, "name");
    if name.is_empty() {
        name = json_string(item, "workflowName");
    }
    if name.is_empty() {
        name = json_string(item, "displayTitle");
    }
    Some(WorkflowRun {
        database_id,
        number: json_u64(item, "number"),
        name,
        display_title: json_string(item, "displayTitle"),
        event: json_string(item, "event"),
        head_branch: json_string(item, "headBranch"),
        head_sha: json_string(item, "headSha"),
        status: json_string(item, "status"),
        conclusion: json_string(item, "conclusion"),
        url: json_string(item, "url"),
        created_at: json_option_string(item, "createdAt"),
        updated_at: json_option_string(item, "updatedAt"),
        started_at: json_option_string(item, "startedAt"),
        attempt: json_u64(item, "attempt").max(1),
        workflow_database_id: json_u64(item, "workflowDatabaseId"),
    })
}

/// Parse `gh run list --json …` output tolerantly: entries without a
/// numeric `databaseId` are skipped, missing/null strings default empty.
pub fn parse_workflow_runs_json(payload: &str) -> Vec<WorkflowRun> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| parse_workflow_run(&item))
        .collect()
}

/// One gh job object → [`WorkflowJob`] (`None` without a `databaseId`).
fn parse_workflow_job(item: &serde_json::Value) -> Option<WorkflowJob> {
    let database_id = item.get("databaseId")?.as_u64()?;
    let mut name = json_string(item, "name");
    if name.is_empty() {
        name = format!("job {database_id}");
    }
    let steps = item
        .get("steps")
        .and_then(serde_json::Value::as_array)
        .map(|steps| {
            steps
                .iter()
                .map(|step| WorkflowStep {
                    number: json_u64(step, "number"),
                    name: json_string(step, "name"),
                    status: json_string(step, "status"),
                    conclusion: json_string(step, "conclusion"),
                    started_at: json_option_string(step, "startedAt"),
                    completed_at: json_option_string(step, "completedAt"),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(WorkflowJob {
        database_id,
        name,
        status: json_string(item, "status"),
        conclusion: json_string(item, "conclusion"),
        started_at: json_option_string(item, "startedAt"),
        completed_at: json_option_string(item, "completedAt"),
        url: json_string(item, "url"),
        steps,
    })
}

/// Parse `gh run view <id> --json …jobs…` output; `None` when the payload is
/// not an object with a numeric run id.
pub fn parse_workflow_run_detail_json(payload: &str) -> Option<WorkflowRunDetail> {
    let item: serde_json::Value = serde_json::from_str(payload).ok()?;
    if !item.is_object() {
        return None;
    }
    let run = parse_workflow_run(&item)?;
    let jobs = item
        .get("jobs")
        .and_then(serde_json::Value::as_array)
        .map(|jobs| jobs.iter().filter_map(parse_workflow_job).collect())
        .unwrap_or_default();
    Some(WorkflowRunDetail { run, jobs })
}

/// Parse `gh workflow list --all --json id,name,path,state` output.
pub fn parse_workflow_list_json(payload: &str) -> Vec<WorkflowInfo> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_u64()?;
            Some(WorkflowInfo {
                id,
                name: json_string(&item, "name"),
                path: json_string(&item, "path"),
                state: json_string(&item, "state"),
            })
        })
        .collect()
}

/// Notification kind for a subject URL (`/pull/`/`/pulls/` — html vs REST —
/// → pull, `/issues/` → issue, `/commit`/`/commits` → commit, anything else
/// → other). Pure.
pub fn notification_kind(subject_url: &str) -> &'static str {
    if subject_url.contains("/pull/") || subject_url.contains("/pulls/") {
        "pull"
    } else if subject_url.contains("/issues/") {
        "issue"
    } else if subject_url.contains("/commit") {
        "commit"
    } else {
        "other"
    }
}

/// Parse `gh api notifications` output (array of REST thread objects —
/// snake_case keys, `subject`/`repository` nested) tolerantly: entries
/// without a numeric `id` are skipped, missing strings default to `""`/
/// `None`, and `kind` derives from the subject URL.
pub fn parse_notifications_json(payload: &str) -> Vec<ForgeNotification> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_u64()?;
            let subject_title = item
                .get("subject")
                .and_then(|subject| subject.get("title"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let subject_url = item
                .get("subject")
                .and_then(|subject| subject.get("url"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let repository = item
                .get("repository")
                .and_then(|repo| repo.get("name"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(ForgeNotification {
                id,
                kind: notification_kind(&subject_url).to_owned(),
                subject_title,
                subject_url,
                repository,
                updated_at: json_option_string(&item, "updated_at"),
                reason: json_string(&item, "reason"),
            })
        })
        .collect()
}

/// Fallback check parser for `gh pr checks` table output (older gh without
/// `--json`, or non-tty rows). Each non-empty line carries a check name plus
/// a state word (`pass`/`fail`/`pending`/`skipping`, possibly as
/// `success`/`failure`/…) separated by tabs/spaces, or a leading icon
/// (`✓` pass, `✗`/`X` fail, `-` skipping, `*`/`•` pending). Unparsable
/// lines are dropped.
pub fn parse_pr_checks_table(text: &str) -> Vec<CheckInfo> {
    text.lines().filter_map(parse_check_line).collect()
}

/// One table row → `CheckInfo` (see [`parse_pr_checks_table`]).
fn parse_check_line(line: &str) -> Option<CheckInfo> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Word style (non-tty): tab-separated columns, one of which is a state
    // word; the name is the first column that is not one.
    let columns: Vec<&str> = trimmed.split('\t').map(str::trim).collect();
    if let Some(found) = word_scan(&columns) {
        return Some(found);
    }
    // Icon style: `<icon> name host status elapsed url` — the leading icon
    // carries the state (`✓` pass, `✗`/`X` fail, `-` skipping, `*`/`•`
    // pending).
    if let Some((state, rest)) = icon_state(trimmed) {
        let rest = rest.trim_start();
        let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if name_end > 0 {
            return Some(CheckInfo {
                name: rest[..name_end].to_owned(),
                state: state.to_owned(),
            });
        }
    }
    // Space-separated fallback: `<name> … <state word> …`.
    word_scan(&trimmed.split_whitespace().collect::<Vec<_>>())
}

/// `tokens` contains one state word → `(name = first non-state token,
/// state)`; `None` when no token is a state word.
fn word_scan(tokens: &[&str]) -> Option<CheckInfo> {
    for token in tokens {
        if let Some(state) = word_state(&token.to_ascii_lowercase()) {
            let name = tokens
                .iter()
                .copied()
                .find(|t| !t.is_empty() && word_state(&t.to_ascii_lowercase()).is_none())?;
            return Some(CheckInfo {
                name: name.to_owned(),
                state: state.to_owned(),
            });
        }
    }
    None
}

/// Leading status icon of a `gh pr checks` row → `(state, rest of line)`.
fn icon_state(line: &str) -> Option<(&'static str, &str)> {
    const ICONS: [(&str, &str); 7] = [
        ("✓", "pass"),
        ("✗", "fail"),
        ("X", "fail"),
        ("x", "fail"),
        ("-", "skipping"),
        ("*", "pending"),
        ("•", "pending"),
    ];
    for (icon, state) in ICONS {
        if let Some(rest) = line.strip_prefix(icon) {
            return Some((state, rest));
        }
    }
    None
}

/// Parse the number out of a `<segment><digits>` URL (`/pull/12` → 12).
fn number_in_url(url: &str, segment: &str) -> Option<u64> {
    let idx = url.find(segment)? + segment.len();
    let digits: String = url[idx..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Parse the PR number out of a `/pull/<digits>` URL.
pub fn pr_number_of(url: &str) -> Option<u64> {
    number_in_url(url, "/pull/")
}

/// Extract the first `github.com/<owner>/<repo><segment><digits>` URL from
/// gh output (segment e.g. `/pull/` or `/issues/`; the create-success lines
/// and the already-exists errors carry one). Occurrences are tried left to
/// right; a match only counts when digits follow.
fn extract_github_url(text: &str, segment: &str) -> Option<String> {
    const NEEDLE: &str = "github.com/";
    let mut from = 0;
    while let Some(rel) = text[from..].find(NEEDLE) {
        let start = from + rel;
        let rest = &text[start..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '(' | ')' | '<' | '>' | ',' | ';')
            })
            .unwrap_or(rest.len());
        let token = &rest[..end];
        if let Some(url) = segment_url_of_token(token, segment) {
            return Some(url);
        }
        from = start + NEEDLE.len();
    }
    None
}

/// Extract the first PR URL (`…/pull/<n>`) from gh output.
pub fn extract_pull_url(text: &str) -> Option<String> {
    extract_github_url(text, "/pull/")
}

/// `github.com/o/r/issues/12` (with or without scheme prefix in the token)
/// → canonical `https://github.com/o/r/issues/12`.
fn segment_url_of_token(token: &str, segment: &str) -> Option<String> {
    const PREFIX: &str = "github.com/";
    let path = token.strip_prefix(PREFIX)?;
    let mut search = 0;
    while let Some(rel) = path[search..].find(segment) {
        let repo = &path[..search + rel];
        let after = &path[search + rel + segment.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            return Some(format!("https://github.com/{repo}{segment}{digits}"));
        }
        search += rel + segment.len();
    }
    None
}

/// stderr markers (lowercased haystack) that mean "gh is not authenticated".
const AUTH_MARKERS: [&str; 5] = [
    "gh auth login",
    "not logged into",
    "unauthorized",
    "bad credentials",
    "gh: to get started",
];

/// stderr markers (lowercased haystack) that mean GitHub answered 403 with a
/// quota message (the rate-limited degraded state; FE shows "retry in Xm").
const RATE_LIMIT_MARKERS: [&str; 3] = [
    "rate limit exceeded",
    "secondary rate limit",
    "abuse detection",
];

/// stderr markers (lowercased haystack) that mean the machine has no usable
/// network path to GitHub (the offline degraded state).
const OFFLINE_MARKERS: [&str; 6] = [
    "could not resolve host",
    "no such host",
    "connection refused",
    "connection reset by peer",
    "network unreachable",
    "dial tcp",
];

/// Classify one failed gh run into a [`ForgeError`] (contracts.md kinds).
/// Order matters: quota 403s mention auth ("here's the good news: auth") and
/// must classify as `RateLimited` before the auth markers run; offline
/// markers win over the catch-all.
pub fn forge_failure(spawn_error: Option<&str>, combined: &str) -> ForgeError {
    if let Some(err) = spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return ForgeError {
                kind: KIND_OTHER.to_string(),
                message: GITHUB_DISABLED_MESSAGE.to_string(),
                url: None,
                ..ForgeError::default()
            };
        }
        return ForgeError {
            kind: KIND_NO_GH.to_string(),
            message: format!(
                "gh CLI not found on PATH ({err}) — install it from https://cli.github.com/ and run `gh auth login`"
            ),
            url: None,
            ..ForgeError::default()
        };
    }
    let lower = combined.to_ascii_lowercase();
    // Device runs exec `gh` through the remote shell: a missing binary is a
    // 127 with "<shell>: gh: command not found" on stderr — the SSH transport
    // itself succeeded, so there is no spawn_error to classify from (an
    // unclassified miss here would leave the chips in their empty states with
    // no guidance instead of the install banner).
    if lower.contains("command not found") && lower.contains("gh") {
        return ForgeError {
            kind: KIND_NO_GH.to_string(),
            message: format!(
                "gh CLI not found on the repository's machine ({}) — install it there and run `gh auth login`",
                trim_message(combined)
            ),
            url: None,
            ..ForgeError::default()
        };
    }
    if lower.contains("already exists") {
        return ForgeError {
            kind: KIND_ALREADY_EXISTS.to_string(),
            message: "a pull request for this branch already exists".to_string(),
            url: extract_pull_url(combined).map(|url| url.into_boxed_str()),
            ..ForgeError::default()
        };
    }
    if RATE_LIMIT_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return ForgeError {
            kind: KIND_RATE_LIMITED.to_string(),
            message: "GitHub API rate limit reached — retrying with backoff; `gh auth status` shows the account's quota".to_string(),
            url: None,
            ..ForgeError::default()
        };
    }
    if AUTH_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return ForgeError {
            kind: KIND_NOT_AUTHED.to_string(),
            message: "gh is not authenticated — run `gh auth login`".to_string(),
            url: None,
            ..ForgeError::default()
        };
    }
    if OFFLINE_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return ForgeError {
            kind: KIND_OFFLINE.to_string(),
            message: "GitHub is unreachable — check the network connection".to_string(),
            url: None,
            ..ForgeError::default()
        };
    }
    ForgeError::other(trim_message(combined))
}

/// Trim gh output into a bounded error message.
fn trim_message(text: &str) -> String {
    let trimmed = text.trim();
    let mut out = if trimmed.is_empty() {
        "gh command failed".to_string()
    } else {
        trimmed.to_string()
    };
    if out.len() > MAX_ERROR_MESSAGE {
        let mut end = MAX_ERROR_MESSAGE;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------
// Sync orchestrators (IPC commands wrap these in spawn_blocking)
// ---------------------------------------------------------------------------

/// Shared tail of the gh probes: version + auth verdict + host-cache
/// refresh (both an authed run — which lists accounts — and an unauthed one
/// still print host context). Callers degrade to the unavailable default on
/// a failed probe first (local: not on PATH; device: transport failure).
fn status_from_probes(probe: ProcOutcome, auth: ProcOutcome) -> ForgeStatus {
    let version = version_from_output(&probe.stdout);
    let available = probe.code == Some(0) && !version.is_empty();
    let authed = available && !auth.timed_out && auth.code == Some(0);
    if available {
        let hosts = gh_auth_hosts(&format!("{}\n{}", auth.stdout, auth.stderr));
        cache_authed_hosts(hosts);
    }
    ForgeStatus {
        available,
        version,
        authed,
    }
}

/// Body of `forge_status` (no repository needed): PATH probe + auth check.
/// A successful auth probe also refreshes the authed-host cache (plan §9.1:
/// hosts refresh on auth-state change).
pub fn status_sync() -> ForgeStatus {
    if !github_allows_any() {
        return ForgeStatus::default();
    }
    let probe = run_program(GH, None, &["--version".to_string()], VERSION_TIMEOUT);
    if probe.spawn_error.is_some() {
        return ForgeStatus::default();
    }
    let auth = run_program(
        GH,
        None,
        &["auth".to_string(), "status".to_string()],
        AUTH_TIMEOUT,
    );
    status_from_probes(probe, auth)
}

/// One POSIX shell exec probing `gh --version` and `gh auth status` on a
/// device in a single SSH round-trip. Output is four NUL-delimited fields:
/// `1\0<version stdout>\0<auth exit code>\0<auth stdout+stderr>`.
pub(crate) fn remote_status_probe_command(root: &str) -> String {
    let q_root = shell_quote(root);
    format!(
        "cd {q_root} 2>/dev/null || exit 0; \
         ver=$(gh --version 2>/dev/null) || exit 0; \
         printf '1\\0%s\\0' \"$ver\"; \
         auth=$(gh auth status 2>&1); \
         rc=$?; \
         printf '%s\\0%s' \"$rc\" \"$auth\""
    )
}

/// Parse the output of [`remote_status_probe_command`] into `(ForgeStatus,
/// authed hosts)`.
pub(crate) fn parse_remote_status_probe(output: &str) -> (ForgeStatus, Vec<String>) {
    let mut fields = output.splitn(4, '\0');
    let ver_ok = fields.next().map(str::trim).unwrap_or("");
    if ver_ok != "1" {
        return (ForgeStatus::default(), Vec::new());
    }
    let ver_out = fields.next().unwrap_or("");
    let version = version_from_output(ver_out);
    if version.is_empty() {
        return (ForgeStatus::default(), Vec::new());
    }
    let auth_rc = fields.next().map(str::trim).unwrap_or("");
    let auth_out = fields.next().unwrap_or("");
    let authed = auth_rc == "0";
    let hosts = gh_auth_hosts(auth_out);
    (
        ForgeStatus {
            available: true,
            version,
            authed,
        },
        hosts,
    )
}

/// Combine the single-round-trip remote status probe with a fast
/// `gh --version` fallback ONLY when the combined probe times out (e.g. a
/// hanging `gh auth status` on an offline/firewalled device), so an auth
/// timeout still reports `available: true, version, authed: false` without
/// adding a second SSH round-trip on the normal path.
fn status_from_remote_execs<FCombined, FVersion>(
    run_combined: FCombined,
    run_version: FVersion,
) -> (ForgeStatus, Vec<String>)
where
    FCombined: FnOnce() -> Result<crate::remote::transport::ExecOutput, String>,
    FVersion: FnOnce() -> Result<crate::remote::transport::ExecOutput, String>,
{
    match run_combined() {
        Ok(out) if out.exit_code == 0 => parse_remote_status_probe(&out.stdout_str()),
        Ok(_) => (ForgeStatus::default(), Vec::new()),
        Err(err) if err.contains("timed out") => {
            let Ok(ver_out) = run_version() else {
                return (ForgeStatus::default(), Vec::new());
            };
            if ver_out.exit_code != 0 {
                return (ForgeStatus::default(), Vec::new());
            }
            let version = version_from_output(&ver_out.stdout_str());
            if version.is_empty() {
                return (ForgeStatus::default(), Vec::new());
            }
            (
                ForgeStatus {
                    available: true,
                    version,
                    authed: false,
                },
                Vec::new(),
            )
        }
        Err(_) => {
            // Transport failure (device unreachable / channel dead): not "gh
            // missing", but no usable verdict either — the unavailable default
            // keeps the panel in its install banner until the device responds.
            (ForgeStatus::default(), Vec::new())
        }
    }
}

/// Body of `forge_status` for a repository on a device: gh is probed on the
/// DEVICE (`gh --version` + `gh auth status` combined into one SSH exec;
/// the device's authed hosts merge into the same cache, so GHE remotes
/// resolved from device repos parse like local ones). If the combined probe
/// times out (hanging `gh auth status`), falls back to a fast `gh --version`
/// check so an offline/firewalled device still reports `gh` as installed.
pub fn status_sync_remote(session: &Arc<DeviceSession>, root: &str) -> ForgeStatus {
    if !github_allows_any() {
        return ForgeStatus::default();
    }
    let cmd = remote_status_probe_command(root);
    let (status, hosts) = status_from_remote_execs(
        || tauri::async_runtime::block_on(session.exec(&cmd, VERSION_TIMEOUT + AUTH_TIMEOUT)),
        || {
            let ver_cmd = remote_gh_command(root, &["--version".to_string()]);
            tauri::async_runtime::block_on(session.exec(&ver_cmd, VERSION_TIMEOUT))
        },
    );
    if status.available {
        cache_authed_hosts(hosts);
    }
    status
}

/// A GitHub remote resolved from one open repository: the owner/repo pair
/// plus the remote's name and URL (E1 — the snapshot and the remote-override
/// UI both report what was resolved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRemote {
    pub remote_name: String,
    pub remote_url: String,
    /// Normalized API host (`github.com` or an authenticated Enterprise host).
    pub host: String,
    pub owner: String,
    pub repo: String,
}

fn normalize_remote_name(remote_override: Option<&str>) -> String {
    remote_override
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("origin")
        .to_owned()
}

fn missing_remote_error(remote_name: &str) -> ForgeError {
    ForgeError {
        kind: KIND_NOT_REPO.to_string(),
        message: format!("no `{remote_name}` remote configured — the GitHub flow needs one"),
        url: None,
        ..ForgeError::default()
    }
}

fn resolve_remote_url_with_hosts(
    remote_name: String,
    remote_url: String,
    allowed_hosts: &[String],
) -> Result<ResolvedRemote, ForgeError> {
    let (host, owner, name) = parse_github_remote_location_with_hosts(&remote_url, allowed_hosts)
        .ok_or_else(|| ForgeError {
        kind: KIND_NOT_REPO.to_string(),
        message: format!("`{remote_name}` is not a GitHub remote: {remote_url}"),
        ..ForgeError::default()
    })?;
    Ok(ResolvedRemote {
        remote_name,
        remote_url,
        host,
        owner,
        repo: name,
    })
}

fn resolve_remote_local(
    git: &git2::Repository,
    remote_name: String,
    allowed_hosts: &[String],
) -> Result<ResolvedRemote, ForgeError> {
    let remote = git
        .find_remote(&remote_name)
        .map_err(|_| missing_remote_error(&remote_name))?;
    let remote_url = remote.url().map(str::to_owned).map_err(|_| ForgeError {
        kind: KIND_NOT_REPO.to_string(),
        message: format!("`{remote_name}` has no URL"),
        url: None,
        ..ForgeError::default()
    })?;
    resolve_remote_url_with_hosts(remote_name, remote_url, allowed_hosts)
}

/// Shared tail of context/snapshot resolution: find `remote` (default
/// `origin`; the per-repo override wins) and parse it against the cached
/// authed-host list. Local repos read through git2 (short-lived
/// `git2::Repository`, a read that touches no shared engine state); device
/// repos read `git config` over SSH — same errors, same shapes. Failures
/// are structured [`ForgeError`]s with kind `NotRepo` (missing remote /
/// not GitHub) — the FE's degraded "off" chip shows the reason verbatim.
pub fn resolve_remote(
    repo: &ForgeRepo,
    remote_override: Option<&str>,
) -> Result<ResolvedRemote, ForgeError> {
    let remote_name = normalize_remote_name(remote_override);
    let hosts = cached_hosts();
    match &repo.remote {
        None => {
            let git = git2::Repository::discover(&repo.root)
                .map_err(|e| ForgeError::other(format!("not a repository: {e}")))?;
            resolve_remote_local(&git, remote_name, &hosts)
        }
        Some(_) => {
            // The remote name rides a device shell string: quote the whole
            // refname (remote/quoting's invariant — every user-controlled
            // value goes through shell_quote).
            let url = repo
                .remote_git(
                    &format!(
                        "config --get {}",
                        shell_quote(&format!("remote.{remote_name}.url"))
                    ),
                    Duration::from_secs(15),
                )
                .map(|out| out.trim().to_owned())
                .map_err(|_| missing_remote_error(&remote_name))?;
            if url.is_empty() {
                return Err(ForgeError {
                    kind: KIND_NOT_REPO.to_string(),
                    message: format!("`{remote_name}` has no URL"),
                    url: None,
                    ..ForgeError::default()
                });
            }
            resolve_remote_url_with_hosts(remote_name, url, &hosts)
        }
    }
}

/// One POSIX shell exec resolving remote URL and current branch for
/// `context_sync` in a single SSH round-trip. Output is four NUL-delimited
/// fields: `url_ok\0url\0branch_ok\0branch`.
pub(crate) fn remote_context_probe_command(root: &str, remote_name: &str) -> String {
    let q_root = shell_quote(root);
    let q_url_key = shell_quote(&format!("remote.{remote_name}.url"));
    format!(
        "if url=$(git --no-optional-locks -C {q_root} config --get {q_url_key} 2>/dev/null); then \
           url_ok=1; \
         else \
           printf '0\\0\\0%s\\0' 0; exit 0; \
         fi; \
         if branch=$(git --no-optional-locks -C {q_root} branch --show-current 2>/dev/null); then \
           branch_ok=1; \
         else \
           branch_ok=0; \
           branch=$(git --no-optional-locks -C {q_root} branch --show-current 2>&1 >/dev/null); \
         fi; \
         printf '%s\\0%s\\0%s\\0%s' \"$url_ok\" \"$url\" \"$branch_ok\" \"$branch\""
    )
}

/// Parse the output of [`remote_context_probe_command`] into [`ForgeContext`].
pub(crate) fn parse_remote_context_probe(
    output: &str,
    remote_name: &str,
    allowed_hosts: &[String],
) -> Result<ForgeContext, ForgeError> {
    let mut fields = output.splitn(4, '\0');
    let url_ok = fields.next().map(str::trim).unwrap_or("");
    if url_ok != "1" {
        return Err(missing_remote_error(remote_name));
    }
    let url = fields.next().map(str::trim).unwrap_or("").to_owned();
    if url.is_empty() {
        return Err(ForgeError {
            kind: KIND_NOT_REPO.to_string(),
            message: format!("`{remote_name}` has no URL"),
            url: None,
            ..ForgeError::default()
        });
    }
    let resolved = resolve_remote_url_with_hosts(remote_name.to_owned(), url, allowed_hosts)?;
    let branch_ok = fields.next().map(str::trim).unwrap_or("");
    let branch = fields.next().map(str::trim).unwrap_or("").to_owned();
    if branch_ok != "1" {
        return Err(ForgeError::other(format!(
            "current branch could not be determined: {branch}"
        )));
    }
    if branch.is_empty() || branch == "HEAD" {
        return Err(ForgeError::other(
            "detached HEAD — check out a branch to work with pull requests",
        ));
    }
    Ok(ForgeContext {
        owner: resolved.owner,
        repo: resolved.repo,
        branch,
        remote_url: resolved.remote_url,
    })
}

/// Body of `forge_context`: owner/repo from the remote plus the current
/// branch (git2 locally, `git branch --show-current` on the device — empty
/// output there means detached HEAD, matching the local check).
/// `remote_override` selects a non-default remote (per-repo override, E1).
/// Rejection is the structured [`ForgeError`] (`NotRepo` for remote
/// problems) so the FE can render named degraded states.
pub fn context_sync(
    repo: &ForgeRepo,
    remote_override: Option<&str>,
) -> Result<ForgeContext, ForgeError> {
    let remote_name = normalize_remote_name(remote_override);
    let hosts = cached_hosts();
    match &repo.remote {
        None => {
            let git = git2::Repository::discover(&repo.root)
                .map_err(|e| ForgeError::other(format!("not a repository: {e}")))?;
            let resolved = resolve_remote_local(&git, remote_name, &hosts)?;
            if git.head_detached().unwrap_or(false) {
                return Err(ForgeError::other(
                    "detached HEAD — check out a branch to work with pull requests",
                ));
            }
            let head = git
                .head()
                .map_err(|e| ForgeError::other(format!("repository has no HEAD: {e}")))?;
            let shorthand = head.shorthand().map_err(|e| {
                ForgeError::other(format!("current branch could not be determined: {e}"))
            })?;
            let branch = shorthand.to_owned();
            if branch.is_empty() || branch == "HEAD" {
                return Err(ForgeError::other(
                    "detached HEAD — check out a branch to work with pull requests",
                ));
            }
            Ok(ForgeContext {
                owner: resolved.owner,
                repo: resolved.repo,
                branch,
                remote_url: resolved.remote_url,
            })
        }
        Some(remote) => {
            let cmd = remote_context_probe_command(&remote.root, &remote_name);
            let out =
                tauri::async_runtime::block_on(remote.session.exec(&cmd, Duration::from_secs(15)))
                    .ok()
                    .filter(|out| out.exit_code == 0)
                    .map(|out| out.stdout_str())
                    .unwrap_or_default();
            parse_remote_context_probe(&out, &remote_name, &hosts)
        }
    }
}

/// Unique temp file for the PR body (`--body-file`; quoting-proof).
fn write_body_file(body: &str) -> Result<PathBuf, ForgeError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path =
        std::env::temp_dir().join(format!("mygitui-pr-body-{}-{nanos}.md", std::process::id()));
    std::fs::write(&path, body)
        .map_err(|e| ForgeError::other(format!("failed to write PR body temp file: {e}")))?;
    Ok(path)
}

/// Builds the `--body-file` argument pair for `repo` (empty when `body` is
/// None/blank): local runs write the temp file — the caller removes it after
/// the run — while device runs pass `-` and return the body as the exec
/// stdin payload, because the local temp path does not exist on the device.
/// What [`body_file_args`] returns: the `--body-file` argument pair, the
/// exec stdin payload (device runs), and the temp file to remove (local
/// runs).
pub(crate) type BodyFileArgs = (Vec<String>, Option<Vec<u8>>, Option<PathBuf>);

/// Returns `(args, stdin, temp_file_to_remove)`.
pub(crate) fn body_file_args(
    repo: &ForgeRepo,
    body: Option<&str>,
) -> Result<BodyFileArgs, ForgeError> {
    let body = body.map(str::trim).filter(|b| !b.is_empty());
    match body {
        None => Ok((Vec::new(), None, None)),
        Some(body) => match &repo.remote {
            None => {
                let path = write_body_file(body)?;
                Ok((
                    vec![
                        "--body-file".to_string(),
                        path.to_string_lossy().into_owned(),
                    ],
                    None,
                    Some(path),
                ))
            }
            Some(_) => Ok((
                vec!["--body-file".to_string(), "-".to_string()],
                Some(body.as_bytes().to_vec()),
                None,
            )),
        },
    }
}

/// Body of `pr_create`: `gh pr create --base <b> --title <t> --body-file
/// <tmp|-> [--draft]` in the repo cwd (the device's repo dir for device
/// repos; the body travels through stdin there), 120 s timeout, temp body
/// file removed afterwards. Success is the PR URL line in the output;
/// failures classify
/// via [`forge_failure`] (already-exists keeps the existing URL).
pub fn pr_create_sync(
    repo: &ForgeRepo,
    base: &str,
    title: &str,
    body: &str,
    draft: bool,
) -> Result<PrCreated, ForgeError> {
    let base = base.trim();
    let title = title.trim();
    if base.is_empty() {
        return Err(ForgeError::other("base branch must not be empty"));
    }
    if title.is_empty() {
        return Err(ForgeError::other("title must not be empty"));
    }
    let (body_args, stdin, body_file) = body_file_args(repo, Some(body))?;
    let mut args = vec![
        "pr".to_string(),
        "create".to_string(),
        "--base".to_string(),
        base.to_string(),
        "--title".to_string(),
        title.to_string(),
    ];
    args.extend(body_args);
    if draft {
        args.push("--draft".to_string());
    }
    let outcome = repo.run_gh_stdin(&args, stdin.as_deref(), CREATE_TIMEOUT);
    if let Some(path) = body_file {
        let _ = std::fs::remove_file(&path);
    }

    if let Some(err) = &outcome.spawn_error {
        return Err(forge_failure(Some(err), ""));
    }
    let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
    if outcome.code == Some(0) && !outcome.timed_out {
        if let Some(url) = extract_pull_url(&combined) {
            let number = pr_number_of(&url).unwrap_or(0);
            return Ok(PrCreated { url, number });
        }
        return Err(ForgeError::other(format!(
            "gh pr create succeeded but no PR URL was found in its output: {}",
            trim_message(&combined)
        )));
    }
    if outcome.timed_out {
        return Err(ForgeError::other(
            "gh pr create timed out after 120 s and was killed — check `gh pr list` before retrying",
        ));
    }
    Err(forge_failure(None, &combined))
}

/// Normalize a PR-list state filter (`open`/`closed`/`merged`/`all`);
/// blank means `open`.
pub fn normalize_pr_state(state: &str) -> Result<&'static str, String> {
    match state.trim().to_ascii_lowercase().as_str() {
        "" | "open" => Ok("open"),
        "closed" => Ok("closed"),
        "merged" => Ok("merged"),
        "all" => Ok("all"),
        other => Err(format!(
            "invalid PR state filter {other:?} — use open, closed, merged, or all"
        )),
    }
}

/// Arguments of `pr_list` (state filter normalized by the caller).
pub fn pr_list_args(state: &str) -> Result<Vec<String>, String> {
    let normalized = normalize_pr_state(state)?;
    Ok(vec![
        "pr".to_string(),
        "list".to_string(),
        "--state".to_string(),
        normalized.to_string(),
        "--json".to_string(),
        PR_LIST_JSON_FIELDS.to_string(),
        "--limit".to_string(),
        PR_LIST_LIMIT.to_string(),
    ])
}

/// Body of `pr_list`: `gh pr list --state <state> --json … --limit 50`.
pub fn pr_list_sync(repo: &ForgeRepo, state: &str) -> Result<Vec<PrInfo>, ForgeError> {
    let args = pr_list_args(state).map_err(ForgeError::other)?;
    let outcome = repo.run_gh(&args, LIST_TIMEOUT);
    if let Some(err) = &outcome.spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return Err(ForgeError::other(GITHUB_DISABLED_MESSAGE));
        }
        return Err(ForgeError::no_gh(format!(
            "gh CLI not found on PATH ({err})"
        )));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(parse_pr_list_json(&outcome.stdout));
    }
    let combined = format!("{}\n{}", outcome.stderr, outcome.stdout);
    Err(ForgeError::other(trim_message(&combined)))
}

/// Shared runner for mutating gh commands: classify spawn failures, timeouts
/// and non-zero exits; return trimmed stdout on success.
fn run_gh_action(
    repo: &ForgeRepo,
    args: Vec<String>,
    label: &str,
    timeout: Duration,
) -> Result<String, ForgeError> {
    run_gh_action_stdin(repo, args, None, label, timeout)
}

/// [`run_gh_action`] with an optional stdin payload (device body files).
fn run_gh_action_stdin(
    repo: &ForgeRepo,
    args: Vec<String>,
    stdin: Option<&[u8]>,
    label: &str,
    timeout: Duration,
) -> Result<String, ForgeError> {
    let outcome = repo.run_gh_stdin(&args, stdin, timeout);
    if let Some(err) = &outcome.spawn_error {
        return Err(forge_failure(Some(err), ""));
    }
    let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(outcome.stdout.trim().to_owned());
    }
    if outcome.timed_out {
        return Err(ForgeError::other(format!(
            "`gh {label}` timed out after {} s and was killed — check the result before retrying",
            timeout.as_secs()
        )));
    }
    Err(forge_failure(None, &combined))
}

/// [`run_gh_action`] with the shared mutating-command budget.
fn run_gh_mutating(repo: &ForgeRepo, args: Vec<String>, label: &str) -> Result<String, ForgeError> {
    run_gh_action(repo, args, label, ACTION_TIMEOUT)
}

/// Arguments of `pr_merge`: method flag + optional `--delete-branch`/`--auto`.
/// `method` is `merge`, `squash`, or `rebase`.
pub fn pr_merge_args(
    number: u64,
    method: &str,
    delete_branch: bool,
    auto: bool,
) -> Result<Vec<String>, ForgeError> {
    let flag = match method.trim().to_ascii_lowercase().as_str() {
        "merge" => "--merge",
        "squash" => "--squash",
        "rebase" => "--rebase",
        other => {
            return Err(ForgeError::other(format!(
                "unknown merge method {other:?} — use merge, squash, or rebase"
            )))
        }
    };
    let mut args = vec![
        "pr".to_string(),
        "merge".to_string(),
        number.to_string(),
        flag.to_string(),
    ];
    if delete_branch {
        args.push("--delete-branch".to_string());
    }
    if auto {
        args.push("--auto".to_string());
    }
    Ok(args)
}

/// Body of `pr_merge`: merge/squash/rebase, optional branch deletion and
/// auto-merge (merges once required checks pass).
pub fn pr_merge_sync(
    repo: &ForgeRepo,
    number: u64,
    method: &str,
    delete_branch: bool,
    auto: bool,
) -> Result<String, ForgeError> {
    let args = pr_merge_args(number, method, delete_branch, auto)?;
    run_gh_mutating(repo, args, "pr merge")
}

/// Body of `pr_close`: close a PR, optionally leaving a comment.
pub fn pr_close_sync(
    repo: &ForgeRepo,
    number: u64,
    comment: Option<&str>,
) -> Result<String, ForgeError> {
    let mut args = vec!["pr".to_string(), "close".to_string(), number.to_string()];
    if let Some(comment) = comment.map(str::trim).filter(|c| !c.is_empty()) {
        args.push("--comment".to_string());
        args.push(comment.to_string());
    }
    run_gh_mutating(repo, args, "pr close")
}

/// Body of `pr_reopen`: reopen a closed PR, optionally leaving a comment.
pub fn pr_reopen_sync(
    repo: &ForgeRepo,
    number: u64,
    comment: Option<&str>,
) -> Result<String, ForgeError> {
    let mut args = vec!["pr".to_string(), "reopen".to_string(), number.to_string()];
    if let Some(comment) = comment.map(str::trim).filter(|c| !c.is_empty()) {
        args.push("--comment".to_string());
        args.push(comment.to_string());
    }
    run_gh_mutating(repo, args, "pr reopen")
}

/// Body of `pr_ready`: mark ready for review, or convert back to draft
/// (`gh pr ready --undo`).
pub fn pr_ready_sync(repo: &ForgeRepo, number: u64, ready: bool) -> Result<String, ForgeError> {
    let mut args = vec!["pr".to_string(), "ready".to_string(), number.to_string()];
    if !ready {
        args.push("--undo".to_string());
    }
    run_gh_mutating(repo, args, "pr ready")
}

/// Body of `pr_checkout`: check out the PR's head branch locally (on the
/// device for device repos).
pub fn pr_checkout_sync(repo: &ForgeRepo, number: u64) -> Result<String, ForgeError> {
    let args = vec!["pr".to_string(), "checkout".to_string(), number.to_string()];
    run_gh_mutating(repo, args, "pr checkout")
}

/// Body of `pr_comment`: post a comment (`gh pr comment --body-file`; stdin
/// on devices).
pub fn pr_comment_sync(repo: &ForgeRepo, number: u64, body: &str) -> Result<String, ForgeError> {
    let body = body.trim();
    if body.is_empty() {
        return Err(ForgeError::other("comment body must not be empty"));
    }
    let (body_args, stdin, body_file) = body_file_args(repo, Some(body))?;
    let mut args = vec!["pr".to_string(), "comment".to_string(), number.to_string()];
    args.extend(body_args);
    let result = run_gh_action_stdin(repo, args, stdin.as_deref(), "pr comment", ACTION_TIMEOUT);
    if let Some(path) = body_file {
        let _ = std::fs::remove_file(&path);
    }
    result
}

/// Body of `pr_review`: approve, request changes, or leave a review comment.
pub fn pr_review_sync(
    repo: &ForgeRepo,
    number: u64,
    action: &str,
    body: &str,
) -> Result<String, ForgeError> {
    let flag = match action.trim().to_ascii_lowercase().as_str() {
        "approve" => "--approve",
        "request-changes" => "--request-changes",
        "comment" => "--comment",
        other => {
            return Err(ForgeError::other(format!(
                "unknown review action {other:?} — use approve, request-changes, or comment"
            )))
        }
    };
    let body = body.trim();
    if flag == "--comment" && body.is_empty() {
        return Err(ForgeError::other("a review comment must not be empty"));
    }
    let mut args = vec![
        "pr".to_string(),
        "review".to_string(),
        number.to_string(),
        flag.to_string(),
    ];
    let (body_args, stdin, body_file) = body_file_args(repo, Some(body))?;
    args.extend(body_args);
    let result = run_gh_action_stdin(repo, args, stdin.as_deref(), "pr review", ACTION_TIMEOUT);
    if let Some(path) = body_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

// -- PR edit + template ------------------------------------------------------

/// Arguments of `pr_edit` (`gh pr edit <n> [--title <t>] [--body-file …]`).
/// `body_args` is the `--body-file` pair [`body_file_args`] produced for the
/// new body; at least one of title/body must be present (gh rejects an
/// empty edit).
pub fn pr_edit_args(
    number: u64,
    title: Option<&str>,
    body_args: &[String],
) -> Result<Vec<String>, ForgeError> {
    let title = title.map(str::trim).filter(|t| !t.is_empty());
    if title.is_none() && body_args.is_empty() {
        return Err(ForgeError::other(
            "nothing to edit — provide a title or a body",
        ));
    }
    let mut args = vec!["pr".to_string(), "edit".to_string(), number.to_string()];
    if let Some(title) = title {
        args.push("--title".to_string());
        args.push(title.to_string());
    }
    args.extend(body_args.iter().cloned());
    Ok(args)
}

/// Body of `pr_edit`: update a PR's title and/or body (`gh pr edit`, the
/// shared 120 s mutating budget; the body travels through the temp file
/// locally and through stdin on devices, so quoting never matters). The
/// temp file is removed on both success and failure paths.
pub fn pr_edit_sync(
    repo: &ForgeRepo,
    number: u64,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<String, ForgeError> {
    let title = title.map(str::trim).filter(|t| !t.is_empty());
    let (body_args, stdin, body_file) = body_file_args(repo, body)?;
    let result = pr_edit_args(number, title, &body_args).and_then(|args| {
        run_gh_action_stdin(repo, args, stdin.as_deref(), "pr edit", ACTION_TIMEOUT)
    });
    if let Some(path) = body_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// First present template among [`PR_TEMPLATE_PATHS`], resolved through
/// `read` (`None` = no template). A missing file or non-UTF-8 content reads
/// as absent; the first readable candidate wins verbatim.
pub fn pick_pr_template(read: impl Fn(&str) -> Option<String>) -> Option<String> {
    PR_TEMPLATE_PATHS.iter().find_map(|rel| read(rel))
}

/// Body of `pr_template` (local repo): first template file under `root`.
/// The template is an optional convenience, so read errors (permissions)
/// count as "absent" instead of failing the command.
pub fn pr_template_sync(root: &Path) -> Option<String> {
    pick_pr_template(|rel| std::fs::read_to_string(root.join(rel)).ok())
}

fn pr_checks_with_runners(
    run_json: impl FnOnce() -> ProcOutcome,
    run_table: impl FnOnce() -> ProcOutcome,
) -> Result<Vec<CheckInfo>, ForgeError> {
    let outcome = run_json();
    if let Some(err) = &outcome.spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return Err(ForgeError::other(GITHUB_DISABLED_MESSAGE));
        }
        return Err(ForgeError::no_gh(format!(
            "gh CLI not found on PATH ({err})"
        )));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        // Valid JSON array (including `[]`) means `--json` succeeded and no
        // second table-mode subprocess is needed.
        if let Some(checks) = try_parse_pr_checks_json(&outcome.stdout) {
            return Ok(checks);
        }
    }
    // Fallback: plain table output (older gh without `--json` support, or
    // non-zero exit / unparseable JSON).
    let outcome = run_table();
    if let Some(err) = &outcome.spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return Err(ForgeError::other(GITHUB_DISABLED_MESSAGE));
        }
        return Err(ForgeError::no_gh(format!(
            "gh CLI not found on PATH ({err})"
        )));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(parse_pr_checks_table(&outcome.stdout));
    }
    let combined = format!("{}\n{}", outcome.stderr, outcome.stdout);
    Err(ForgeError::other(trim_message(&combined)))
}

/// Body of `pr_checks`: JSON mode first (`gh pr checks <n> --json
/// name,state,bucket`); when that invocation fails (older gh, unknown flag),
/// fall back to table output and parse the ✓/✗/- columns.
pub fn pr_checks_sync(repo: &ForgeRepo, number: u64) -> Result<Vec<CheckInfo>, ForgeError> {
    let json_args = vec![
        "pr".to_string(),
        "checks".to_string(),
        number.to_string(),
        "--json".to_string(),
        "name,state,bucket".to_string(),
    ];
    let table_args = vec!["pr".to_string(), "checks".to_string(), number.to_string()];
    pr_checks_with_runners(
        || repo.run_gh(&json_args, CHECKS_TIMEOUT),
        || repo.run_gh(&table_args, CHECKS_TIMEOUT),
    )
}

// ---------------------------------------------------------------------------
// Notifications (gh api notifications — list, mark one / all read)
// ---------------------------------------------------------------------------

/// Body of `notifications_list`: the user's unread notification threads
/// (`gh api notifications`).
pub fn notifications_list_sync(repo: &ForgeRepo) -> Result<Vec<ForgeNotification>, ForgeError> {
    let args = vec!["api".to_string(), "notifications".to_string()];
    let output = read_gh(repo, &args, NOTIFICATIONS_TIMEOUT)?;
    Ok(parse_notifications_json(&output))
}

/// Body of `notification_mark_read`: mark one thread read
/// (`gh api threads/<id> -X PATCH`).
pub fn notification_mark_read_sync(repo: &ForgeRepo, id: u64) -> Result<(), ForgeError> {
    let args = vec![
        "api".to_string(),
        format!("threads/{id}"),
        "-X".to_string(),
        "PATCH".to_string(),
    ];
    run_gh_mutating(repo, args, "api threads").map(|_| ())
}

/// Body of `notifications_mark_all_read`: mark every thread read
/// (`gh api notifications -X PUT`).
pub fn notifications_mark_all_read_sync(repo: &ForgeRepo) -> Result<(), ForgeError> {
    let args = vec![
        "api".to_string(),
        "notifications".to_string(),
        "-X".to_string(),
        "PUT".to_string(),
    ];
    run_gh_mutating(repo, args, "api notifications").map(|_| ())
}

// ---------------------------------------------------------------------------
// GitHub Actions (browse runs/jobs/steps, logs, cancel/rerun, dispatch)
// ---------------------------------------------------------------------------

/// Normalize a `gh run list --status` filter; blank means no filter.
pub fn normalize_run_status(status: &str) -> Result<Option<&'static str>, String> {
    let status = status.trim().to_ascii_lowercase();
    if status.is_empty() {
        return Ok(None);
    }
    RUN_STATUSES
        .iter()
        .copied()
        .find(|known| *known == status)
        .map(Some)
        .ok_or_else(|| format!("invalid run status filter {status:?}"))
}

/// Arguments of `workflow_runs` (`gh run list --json … --limit N` with the
/// optional branch/status/workflow filters).
pub fn workflow_runs_args(
    limit: u32,
    branch: &str,
    status: &str,
    workflow: &str,
) -> Result<Vec<String>, String> {
    let limit = limit.clamp(1, RUN_LIST_LIMIT_MAX);
    let mut args = vec![
        "run".to_string(),
        "list".to_string(),
        "--json".to_string(),
        RUN_LIST_JSON_FIELDS.to_string(),
        "--limit".to_string(),
        limit.to_string(),
    ];
    let branch = branch.trim();
    if !branch.is_empty() {
        args.push("--branch".to_string());
        args.push(branch.to_string());
    }
    if let Some(status) = normalize_run_status(status)? {
        args.push("--status".to_string());
        args.push(status.to_string());
    }
    let workflow = workflow.trim();
    if !workflow.is_empty() {
        args.push("--workflow".to_string());
        args.push(workflow.to_string());
    }
    Ok(args)
}

/// Run one read-only gh command in the repo cwd; errors are trimmed and
/// spawn failures say the CLI is missing.
fn read_gh(repo: &ForgeRepo, args: &[String], timeout: Duration) -> Result<String, ForgeError> {
    let outcome = repo.run_gh(args, timeout);
    if let Some(err) = &outcome.spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return Err(ForgeError::other(GITHUB_DISABLED_MESSAGE));
        }
        return Err(ForgeError::no_gh(format!(
            "gh CLI not found on PATH ({err})"
        )));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(outcome.stdout);
    }
    if outcome.timed_out {
        return Err(ForgeError::other(format!(
            "gh timed out after {} s and was killed",
            timeout.as_secs()
        )));
    }
    let combined = format!("{}\n{}", outcome.stderr, outcome.stdout);
    Err(ForgeError::other(trim_message(&combined)))
}

/// Body of `workflow_runs`: recent Actions runs, newest first.
pub fn workflow_runs_sync(
    repo: &ForgeRepo,
    limit: u32,
    branch: &str,
    status: &str,
    workflow: &str,
) -> Result<Vec<WorkflowRun>, ForgeError> {
    let args = workflow_runs_args(limit, branch, status, workflow).map_err(ForgeError::other)?;
    let output = read_gh(repo, &args, RUNS_TIMEOUT)?;
    Ok(parse_workflow_runs_json(&output))
}

/// Body of `workflow_run_detail`: one run with its jobs and steps.
pub fn workflow_run_detail_sync(
    repo: &ForgeRepo,
    run_id: u64,
) -> Result<WorkflowRunDetail, ForgeError> {
    let args = vec![
        "run".to_string(),
        "view".to_string(),
        run_id.to_string(),
        "--json".to_string(),
        RUN_VIEW_JSON_FIELDS.to_string(),
    ];
    let output = read_gh(repo, &args, RUNS_TIMEOUT)?;
    parse_workflow_run_detail_json(&output)
        .ok_or_else(|| ForgeError::other("could not parse `gh run view --json` output"))
}

/// Bound huge log payloads at a char boundary.
pub(crate) fn cap_log(mut text: String) -> String {
    // UTF-8 byte length is always >= char count, so strings within the byte
    // budget can skip scanning altogether.
    if text.len() <= MAX_LOG_CHARS {
        return text;
    }
    let Some((end, _)) = text.char_indices().nth(MAX_LOG_CHARS) else {
        return text;
    };
    text.truncate(end);
    text.push_str("\n… log truncated by mygitui (too large) …\n");
    text
}

/// `gh api …/jobs/<id>/logs` starts with a UTF-8 BOM; drop every BOM so the
/// parser sees the first timestamp.
pub(crate) fn strip_log_bom(text: &str) -> String {
    text.replace('\u{feff}', "")
}

/// The REST job-log payload is plain text. Prefix each line with the job name
/// in `gh run view --log`'s tab-separated shape so step correlation works.
pub(crate) fn prefix_job_log(job_name: &str, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let line_count = text.as_bytes().iter().filter(|&&b| b == b'\n').count()
        + usize::from(!text.ends_with('\n'));
    let capacity = text
        .len()
        .saturating_add(line_count.saturating_mul(job_name.len() + 3));
    let mut combined = String::with_capacity(capacity);
    for line in text.lines() {
        combined.push_str(job_name);
        combined.push_str("\t\t");
        combined.push_str(line);
        combined.push('\n');
    }
    combined
}

/// Bounded worker count for parallel completed-job log fetches.
const JOB_LOG_WORKERS: usize = 4;

/// Fetch completed job logs using at most `max_workers` concurrent workers and
/// assemble them in the input slice's deterministic job order.
fn collect_job_logs_bounded<F>(jobs: &[&WorkflowJob], max_workers: usize, fetch: F) -> String
where
    F: Fn(u64) -> Option<String> + Sync,
{
    if jobs.is_empty() {
        return String::new();
    }
    let worker_count = max_workers.max(1).min(jobs.len());
    let next_index = AtomicUsize::new(0);
    let mut parts: Vec<(usize, String)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..worker_count)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_index.fetch_add(1, Ordering::Relaxed);
                        let Some(job) = jobs.get(idx) else {
                            break;
                        };
                        if let Some(log) = fetch(job.database_id) {
                            local.push((idx, prefix_job_log(&job.name, &log)));
                        }
                    }
                    local
                })
            })
            .collect();
        let mut all = Vec::new();
        for handle in handles {
            if let Ok(mut local) = handle.join() {
                all.append(&mut local);
            }
        }
        all
    });
    parts.sort_by_key(|(idx, _)| *idx);
    let total_len: usize = parts.iter().map(|(_, s)| s.len()).sum();
    let mut combined = String::with_capacity(total_len);
    for (_, part) in parts {
        combined.push_str(&part);
    }
    combined
}

#[cfg(test)]
fn collect_job_logs<F>(jobs: &[&WorkflowJob], fetch: F) -> String
where
    F: Fn(u64) -> Option<String> + Sync,
{
    collect_job_logs_bounded(jobs, JOB_LOG_WORKERS, fetch)
}

/// Fetch one completed job's log archive. `None` while GitHub has not
/// published it yet (in-progress jobs return `404 BlobNotFound`).
fn fetch_job_log(repo: &ForgeRepo, job_id: u64) -> Option<String> {
    let api_args = vec![
        "api".to_string(),
        format!("repos/:owner/:repo/actions/jobs/{job_id}/logs"),
    ];
    let outcome = repo.run_gh(&api_args, Duration::from_secs(30));
    if outcome.code == Some(0) && !outcome.stdout.trim().is_empty() {
        Some(strip_log_bom(&outcome.stdout))
    } else {
        None
    }
}

/// Conclusion values that count as a failed job for the failed-only filter.
fn workflow_job_failed(job: &WorkflowJob) -> bool {
    matches!(
        job.conclusion.as_str(),
        "failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure"
    )
}

/// Body of `workflow_run_logs`: full run log, one job's log, and/or only
/// failed steps (`gh run view <id> [--job <id>] --log[-failed]`).
///
/// `gh run view --log` only serves the completed archive. While a run is in
/// progress (or the archive is still being built), fall back to the per-job
/// REST logs GitHub publishes as each job finishes. In-progress jobs have no
/// log text through the API; the caller polls again and the UI links to the
/// live console on GitHub. Empty output while the run is active is a normal
/// state, not an error.
pub fn workflow_run_logs_sync(
    repo: &ForgeRepo,
    run_id: u64,
    job_id: Option<u64>,
    failed_only: bool,
) -> Result<String, ForgeError> {
    let mut args = vec!["run".to_string(), "view".to_string(), run_id.to_string()];
    if let Some(job_id) = job_id {
        args.push("--job".to_string());
        args.push(job_id.to_string());
    }
    args.push(if failed_only { "--log-failed" } else { "--log" }.to_string());
    let output = read_gh(repo, &args, LOGS_TIMEOUT);
    if let Ok(out) = &output {
        if !out.trim().is_empty() {
            return Ok(cap_log(strip_log_bom(out)));
        }
    }

    // Live logs fallback for in-progress runs / pending archives. The detail
    // lookup also tells us whether an empty result is expected.
    let detail = workflow_run_detail_sync(repo, run_id).ok();
    let run_active = detail
        .as_ref()
        .map(|detail| detail.run.status != "completed")
        .unwrap_or(false);

    if let Some(job_id) = job_id {
        let job = detail
            .as_ref()
            .and_then(|detail| detail.jobs.iter().find(|job| job.database_id == job_id));
        if let Some(log) = fetch_job_log(repo, job_id) {
            let name = job.map(|job| job.name.as_str()).unwrap_or("Logs");
            return Ok(cap_log(prefix_job_log(name, &log)));
        }
        if run_active || job.map(|job| job.status != "completed").unwrap_or(false) {
            return Ok(String::new());
        }
    } else if let Some(detail) = detail.as_ref() {
        // Only completed jobs have a log archive; the next poll picks up
        // the jobs that finish in the meantime.
        let completed_jobs: Vec<&WorkflowJob> = detail
            .jobs
            .iter()
            .filter(|job| job.status == "completed" && (!failed_only || workflow_job_failed(job)))
            .collect();
        let max_workers = if repo.remote.is_some() {
            JOB_LOG_WORKERS.min(DeviceSession::READ_PERMITS)
        } else {
            JOB_LOG_WORKERS
        };
        let combined =
            collect_job_logs_bounded(&completed_jobs, max_workers, |id| fetch_job_log(repo, id));
        if !combined.is_empty() {
            return Ok(cap_log(combined));
        }
        if run_active {
            return Ok(String::new());
        }
    }

    output.map(cap_log)
}

/// Body of `workflow_run_cancel`: cancel a queued or running run.
pub fn workflow_run_cancel_sync(repo: &ForgeRepo, run_id: u64) -> Result<String, ForgeError> {
    let args = vec!["run".to_string(), "cancel".to_string(), run_id.to_string()];
    run_gh_action(repo, args, "run cancel", ACTION_TIMEOUT)
}

/// Body of `workflow_run_rerun`: rerun all jobs or only failed ones.
pub fn workflow_run_rerun_sync(
    repo: &ForgeRepo,
    run_id: u64,
    failed_only: bool,
) -> Result<String, ForgeError> {
    let mut args = vec!["run".to_string(), "rerun".to_string(), run_id.to_string()];
    if failed_only {
        args.push("--failed".to_string());
    }
    run_gh_action(repo, args, "run rerun", ACTION_TIMEOUT)
}

/// Arguments of `workflow_dispatch`.
pub fn workflow_dispatch_args(
    workflow: &str,
    git_ref: &str,
    inputs: &[WorkflowInput],
) -> Result<Vec<String>, ForgeError> {
    let workflow = workflow.trim();
    if workflow.is_empty() {
        return Err(ForgeError::other("a workflow must be selected"));
    }
    let mut args = vec![
        "workflow".to_string(),
        "run".to_string(),
        workflow.to_string(),
    ];
    let git_ref = git_ref.trim();
    if !git_ref.is_empty() {
        args.push("--ref".to_string());
        args.push(git_ref.to_string());
    }
    for input in inputs {
        let key = input.key.trim();
        if key.is_empty() {
            return Err(ForgeError::other("workflow input names must not be empty"));
        }
        args.push("--raw-field".to_string());
        args.push(format!("{key}={}", input.value));
    }
    Ok(args)
}

/// Body of `workflow_dispatch`: trigger a `workflow_dispatch` run on a ref.
pub fn workflow_dispatch_sync(
    repo: &ForgeRepo,
    workflow: &str,
    git_ref: &str,
    inputs: &[WorkflowInput],
) -> Result<String, ForgeError> {
    let args = workflow_dispatch_args(workflow, git_ref, inputs)?;
    run_gh_action(repo, args, "workflow run", ACTION_TIMEOUT)
}

/// Body of `workflow_list`: workflow files, including disabled ones.
pub fn workflow_list_sync(repo: &ForgeRepo) -> Result<Vec<WorkflowInfo>, ForgeError> {
    let args = vec![
        "workflow".to_string(),
        "list".to_string(),
        "--all".to_string(),
        "--json".to_string(),
        "id,name,path,state".to_string(),
        "--limit".to_string(),
        "100".to_string(),
    ];
    let output = read_gh(repo, &args, RUNS_TIMEOUT)?;
    Ok(parse_workflow_list_json(&output))
}

// ---------------------------------------------------------------------------
// Snapshot (E1, plan §9.3): one batched read of the branch's live GitHub
// state — branch PR, HEAD check-runs, PR-head check-runs, latest branch run
// — fanned out over at most 4 CONCURRENT gh calls, with content hashes so
// unchanged snapshots skip FE re-renders.
// ---------------------------------------------------------------------------

/// Content hashes of a [`ForgeSnapshot`]'s four parts (FNV-1a over the
/// serialized part). Equal hashes ⇒ the FE keeps its previous render.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgeSnapshotHashes {
    pub pr: u64,
    pub head_checks: u64,
    pub pr_head_checks: u64,
    pub run: u64,
}

/// One repo's batched GitHub snapshot (E1 footer chips + popovers).
#[derive(Debug, Clone, Serialize, PartialEq, TS)]
#[ts(export)]
pub struct ForgeSnapshot {
    /// Current branch shorthand (`None` on detached HEAD — no branch PR/run
    /// then, but HEAD checks still resolve).
    pub branch: Option<String>,
    /// HEAD commit sha (`None` on an unborn repo).
    pub head_sha: Option<String>,
    /// HEAD is reachable from the remote-tracking branch (`Some(false)` =
    /// unpushed; `None` = unknown — no tracking ref).
    pub pushed: Option<bool>,
    /// The branch's PR, open one preferred (merged/closed kept for the chip's
    /// merged/closed states).
    pub pr: Option<PrInfo>,
    /// Commit-level check-runs of the local HEAD sha.
    pub head_checks: Vec<CheckInfo>,
    /// The branch PR's head sha (`headRefOid`), when gh reported one.
    pub pr_head_sha: Option<String>,
    /// PR-head check-runs — fetched only when the PR head differs from the
    /// local HEAD (`None` = same sha, the head checks cover it).
    pub pr_head_checks: Option<Vec<CheckInfo>>,
    /// Latest Actions run for the branch, newest first's first entry.
    pub run: Option<WorkflowRun>,
    pub hashes: ForgeSnapshotHashes,
    /// Highest-priority failure among the snapshot's parts (NoGh beats
    /// NotAuthed beats RateLimited beats Offline beats Other); `None` when
    /// every part resolved. Missing individual parts with no error just mean
    /// "no such object" (no PR / no runs).
    pub error: Option<ForgeError>,
}

/// One file of a PR's diff (`forge_pr_files`; REST `pulls/<n>/files`). The
/// last two fields arrived with ADR 0020 and stay optional on the wire.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgePrFile {
    pub path: String,
    /// GitHub's file status (`added` | `removed` | `modified` | `renamed` |
    /// `copied` | `changed` | `unchanged`; verbatim REST value).
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    /// Unified patch (REST omits it above its size cap / for binaries).
    pub patch: Option<String>,
    /// Rename/copy source path (REST `previous_filename`) — the old side's
    /// path of a `forge_pr_blob` read.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub previous_filename: Option<String>,
    /// Blob oid of the file at the PR head (REST `sha`).
    #[serde(default)]
    #[ts(optional = nullable)]
    pub sha: Option<String>,
}

/// Where a PR diff's two sides are read (`forge_pr_refs`, ADR 0020). The
/// REST file list is a three-dot diff, so the old side is the **merge base**,
/// not the base branch tip.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgePrRefs {
    /// Base branch tip (`base.sha`).
    pub base_sha: String,
    /// PR head (`head.sha`).
    pub head_sha: String,
    /// `merge_base_commit.sha` of `compare/{base}...{head}`; the base tip
    /// when the compare read names none.
    pub merge_base_sha: String,
}

/// One side of a PR diff file's content (`forge_pr_blob`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgePrBlobSide {
    pub oid: String,
    pub size: u64,
    /// The unified classifier's verdict — over the content cap, from the
    /// extension hint alone (the shared over-cap rule).
    pub kind: FileKind,
    pub mime: String,
    /// The bytes, base64; `None` when `size` exceeds the lane's content cap.
    pub content_b64: Option<String>,
}

/// Both sides of one PR diff file at fixed refs (`forge_pr_blob`). A side
/// whose path does not exist at its ref (an added or removed file) is
/// `None`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgePrBlob {
    pub base: Option<ForgePrBlobSide>,
    pub head: Option<ForgePrBlobSide>,
}

/// Which sides of a [`ForgePrBlob`] carry content (`forge_pr_blob`'s
/// `sides`); both sides' oid and size always come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobSides {
    Both,
    Head,
    Base,
}

impl BlobSides {
    pub fn parse(sides: Option<&str>) -> Result<Self, ForgeError> {
        match sides.map(str::trim) {
            None | Some("") | Some("both") => Ok(Self::Both),
            Some("head") => Ok(Self::Head),
            Some("base") => Ok(Self::Base),
            Some(other) => Err(ForgeError::other(format!(
                "unknown sides `{other}` (expected both, head or base)"
            ))),
        }
    }
    /// Whether the `head` side (`true`) or the base side (`false`) downloads.
    pub fn wants(self, head: bool) -> bool {
        match self {
            Self::Both => true,
            Self::Head => head,
            Self::Base => !head,
        }
    }
}

/// The GraphQL read behind [`pr_blob_oids_args`]: names both sides' blobs
/// in one call — sizes arrive with the oids, so an over-cap side is known
/// before anything downloads.
pub const PR_BLOB_QUERY: &str =
    "query($owner: String!, $name: String!, $base: String!, $head: String!) \
{ repository(owner: $owner, name: $name) { base: object(expression: $base) { ... on Blob \
{ oid byteSize } } head: object(expression: $head) { ... on Blob { oid byteSize } } } }";

/// An oid as the REST API spells it: 40 (SHA-1) or 64 (SHA-256) hex digits —
/// the only values ever spliced into an API path.
pub fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A repo-relative path for a GraphQL `expression` (`<oid>:<path>`): not
/// empty, no leading `/`, no `.`/`..` segment, no control characters.
pub fn is_rev_path(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('/')
        && s.split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && !s.chars().any(char::is_control)
}

/// Arguments of the PR refs read (REST via `gh api`): `pulls/<n>` carries
/// `base.sha` and `head.sha`.
pub fn pr_refs_args(slug: &str, number: u64) -> Vec<String> {
    vec!["api".to_string(), format!("repos/{slug}/pulls/{number}")]
}

/// Arguments of the merge-base read: `compare/{base}...{head}` names
/// `merge_base_commit`. Both refs are validated oids ([`is_oid`]).
pub fn pr_merge_base_args(slug: &str, base_sha: &str, head_sha: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        format!("repos/{slug}/compare/{base_sha}...{head_sha}"),
    ]
}

/// Arguments of the blob-oid lookup (GraphQL via `gh api`). Paths travel as
/// JSON variables, never as URL segments.
pub fn pr_blob_oids_args(owner: &str, name: &str, base_expr: &str, head_expr: &str) -> Vec<String> {
    let field = |key: &str, value: &str| vec!["--raw-field".to_string(), format!("{key}={value}")];
    [
        vec![String::from("api"), String::from("graphql")],
        field("query", PR_BLOB_QUERY),
        field("owner", owner),
        field("name", name),
        field("base", base_expr),
        field("head", head_expr),
    ]
    .concat()
}

/// Arguments of the blob content read (REST `git/blobs/<oid>`: base64 JSON,
/// the API's own 100 MiB ceiling — the content cap stops far below it).
pub fn pr_blob_args(slug: &str, oid: &str) -> Vec<String> {
    vec!["api".to_string(), format!("repos/{slug}/git/blobs/{oid}")]
}

/// Largest slice one `forge_pr_blob_range` answer carries (the FE's
/// 4 MiB assembly chunk): base64 of it fits one 16 MiB MGP frame on the
/// Host lane with room to spare.
pub const PR_BLOB_RANGE_MAX: u64 = 4 * 1024 * 1024;

/// Largest blob a range read downloads whole before slicing (the blobs
/// API is whole-blob only; past this the side reports metadata only).
pub const PR_BLOB_FETCH_MAX: u64 = 100 * 1024 * 1024;

/// A symlink's blob is its target path — never longer than a path can be.
const SYMLINK_PROBE_MAX: u64 = 4096;

/// Arguments of the commit read that names a commit's tree (REST
/// `git/commits/<sha>`), first step of the entry-mode walk.
pub fn pr_commit_args(slug: &str, commit_sha: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        format!("repos/{slug}/git/commits/{commit_sha}"),
    ]
}

/// Arguments of one tree listing (REST `git/trees/<sha>`, non-recursive:
/// the mode walk descends one level per path segment).
pub fn pr_tree_args(slug: &str, tree_sha: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        format!("repos/{slug}/git/trees/{tree_sha}"),
    ]
}

/// `tree.sha` of a `git/commits/<sha>` payload.
pub fn parse_tree_sha_json(payload: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    value
        .get("tree")
        .and_then(|tree| tree.get("sha"))
        .and_then(serde_json::Value::as_str)
        .filter(|sha| is_oid(sha))
        .map(str::to_owned)
}

/// One `git/trees/<sha>` entry: name, octal mode string, type, sha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntryLite {
    pub name: String,
    pub mode: String,
    pub entry_type: String,
    pub sha: String,
}

/// The `tree` array of a `git/trees/<sha>` payload (entries missing a
/// field are dropped, never guessed).
pub fn parse_tree_entries_json(payload: &str) -> Option<Vec<TreeEntryLite>> {
    let value = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    let tree = value.get("tree")?.as_array()?;
    Some(
        tree.iter()
            .filter_map(|entry| {
                let field = |key: &str| {
                    entry
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                };
                Some(TreeEntryLite {
                    name: field("path")?,
                    mode: field("mode")?,
                    entry_type: field("type")?,
                    sha: field("sha")?,
                })
            })
            .collect(),
    )
}

/// The entry named `segment` in one tree level.
pub fn tree_entry_for<'a>(
    entries: &'a [TreeEntryLite],
    segment: &str,
) -> Option<&'a TreeEntryLite> {
    entries.iter().find(|entry| entry.name == segment)
}

/// The git mode of `path` at `commit_sha`, walked tree by tree (the
/// GraphQL blob lookup carries no mode, and only the mode separates a
/// symlink blob from a tiny text file). Best-effort: any failed read
/// yields `None` and the caller falls back to classifying the content.
fn pr_entry_mode(repo: &ForgeRepo, slug: &str, commit_sha: &str, path: &str) -> Option<u32> {
    let stdout = run_gh_part(repo, pr_commit_args(slug, commit_sha), LIST_TIMEOUT).ok()?;
    let mut tree_sha = parse_tree_sha_json(&stdout)?;
    let segments: Vec<&str> = path.split('/').collect();
    for (index, segment) in segments.iter().enumerate() {
        let stdout = run_gh_part(repo, pr_tree_args(slug, &tree_sha), LIST_TIMEOUT).ok()?;
        let entries = parse_tree_entries_json(&stdout)?;
        let entry = tree_entry_for(&entries, segment)?;
        if index + 1 == segments.len() {
            return u32::from_str_radix(entry.mode.trim(), 8).ok();
        }
        if entry.entry_type != "tree" || !is_oid(&entry.sha) {
            return None;
        }
        tree_sha = entry.sha.clone();
    }
    None
}

/// A revision expression for the blob lookup: `<oid>:<path>`.
fn rev_expression(oid: &str, path: &str) -> String {
    format!("{oid}:{path}")
}

/// `base.sha` + `head.sha` of a `pulls/<n>` payload (`None` unless both
/// are oids).
pub fn parse_pr_refs_json(payload: &str) -> Option<(String, String)> {
    let value = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    let sha = |key: &str| {
        value
            .get(key)
            .and_then(|side| side.get("sha"))
            .and_then(serde_json::Value::as_str)
            .filter(|sha| is_oid(sha))
            .map(str::to_owned)
    };
    Some((sha("base")?, sha("head")?))
}

/// `merge_base_commit.sha` of a compare payload (`None` when absent or not
/// an oid).
pub fn parse_merge_base_json(payload: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    value
        .get("merge_base_commit")
        .and_then(|commit| commit.get("sha"))
        .and_then(serde_json::Value::as_str)
        .filter(|sha| is_oid(sha))
        .map(str::to_owned)
}

/// One side's blob as the GraphQL lookup names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobOid {
    pub oid: String,
    pub size: u64,
}

/// Both sides of a [`pr_blob_oids_args`] response, `(base, head)`. A path
/// that is no blob at its ref (missing file, directory) is `None`; a
/// response without `data` (GraphQL `errors`) is `Err`.
pub fn parse_blob_oids_json(payload: &str) -> Result<(Option<BlobOid>, Option<BlobOid>), String> {
    let value = serde_json::from_str::<serde_json::Value>(payload)
        .map_err(|e| format!("blob lookup is not JSON: {e}"))?;
    let repository = value
        .get("data")
        .and_then(|data| data.get("repository"))
        .ok_or_else(|| "blob lookup returned no repository".to_string())?;
    let side = |key: &str| -> Option<BlobOid> {
        let blob = repository.get(key)?;
        let oid = blob.get("oid").and_then(serde_json::Value::as_str)?;
        if !is_oid(oid) {
            return None;
        }
        Some(BlobOid {
            oid: oid.to_owned(),
            size: blob
                .get("byteSize")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        })
    };
    Ok((side("base"), side("head")))
}

/// The fields of a `git/blobs/<oid>` payload that matter (streamed — a
/// 32 MiB blob is a 43 MiB `content` string, never a JSON tree).
#[derive(Deserialize)]
struct RawBlob {
    content: String,
    encoding: String,
    #[serde(default)]
    size: u64,
}

/// Decode a `git/blobs/<oid>` payload: `None` unless it is base64 of
/// exactly `size` bytes (GitHub wraps `content` every 60 columns).
pub fn parse_blob_json(payload: &str) -> Option<Vec<u8>> {
    let blob: RawBlob = serde_json::from_str(payload).ok()?;
    if blob.encoding != "base64" {
        return None;
    }
    let compact: Vec<u8> = blob
        .content
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .ok()?;
    (bytes.len() as u64 == blob.size).then_some(bytes)
}

/// One review comment of a PR (`forge_pr_review_threads`; REST
/// `pulls/<n>/comments`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgeReviewComment {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub created_at: Option<String>,
}

/// One review thread (a top-level review comment plus its replies, read-only
/// for E2's PR-detail view).
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ForgeReviewThread {
    pub id: u64,
    pub path: String,
    /// The commented line (`None` for file-level comments).
    pub line: Option<u64>,
    /// GitHub's "outdated" flag (the commented lines have changed).
    pub outdated: bool,
    pub author: String,
    pub body: String,
    pub created_at: Option<String>,
    pub replies: Vec<ForgeReviewComment>,
}

/// FNV-1a 64-bit (pure, fixture-tested) — the snapshot content hash.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Content hash of any serializable snapshot part (0 on serialization
/// failure — a hash collision with real content is harmless: the FE would
/// just skip a re-render it did not need anyway).
pub fn hash_serialized<T: serde::Serialize>(value: &T) -> u64 {
    match serde_json::to_vec(value) {
        Ok(bytes) => fnv1a64(&bytes),
        Err(_) => 0,
    }
}

/// The branch's PR: the first entry whose head branch matches, preferring
/// `OPEN` over MERGED/CLOSED (mirrors the FE's `prForBranch`). Pure.
pub fn branch_pr_of(prs: &[PrInfo], branch: &str) -> Option<PrInfo> {
    if branch.is_empty() {
        return None;
    }
    let mut open: Option<&PrInfo> = None;
    let mut other: Option<&PrInfo> = None;
    for pr in prs {
        if pr.head_ref_name != branch {
            continue;
        }
        if pr.state == "OPEN" {
            open = Some(pr);
        }
        other = other.or(Some(pr));
    }
    open.or(other).cloned()
}

/// Canonical [`CheckInfo`] state of one REST check-run
/// (`repos/…/commits/<sha>/check-runs`): a not-completed run is pending; a
/// completed conclusion maps through the shared token table.
pub fn check_run_state(status: &str, conclusion: &str) -> &'static str {
    if status != "completed" || conclusion.is_empty() {
        return "pending";
    }
    check_state_from_state(conclusion)
}

/// Parse `gh api repos/:owner/:repo/commits/<sha>/check-runs` output
/// tolerantly (`{check_runs: [...]}`; a bare array also parses). Nameless
/// entries are skipped.
pub fn parse_commit_check_runs_json(payload: &str) -> Vec<CheckInfo> {
    let value: serde_json::Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let runs = match &value {
        serde_json::Value::Array(items) => items.as_slice(),
        _ => value
            .get("check_runs")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    };
    runs.iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.trim().to_owned();
            if name.is_empty() {
                return None;
            }
            let status = item
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let conclusion = item
                .get("conclusion")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            Some(CheckInfo {
                name,
                state: check_run_state(status, conclusion).to_owned(),
            })
        })
        .collect()
}

/// Parse the REST `pulls/<n>/files` payload tolerantly.
pub fn parse_pr_files_json(payload: &str) -> Vec<ForgePrFile> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let path = item.get("filename")?.as_str()?.trim().to_owned();
            if path.is_empty() {
                return None;
            }
            let option_string = |key: &str| {
                item.get(key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            };
            Some(ForgePrFile {
                path,
                status: item
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("modified")
                    .to_owned(),
                additions: item
                    .get("additions")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                deletions: item
                    .get("deletions")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                patch: item
                    .get("patch")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                previous_filename: option_string("previous_filename"),
                sha: option_string("sha"),
            })
        })
        .collect()
}

/// One REST review comment (`pulls/<n>/comments`), ungrouped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawReviewComment {
    pub id: u64,
    pub in_reply_to_id: Option<u64>,
    pub path: String,
    pub line: Option<u64>,
    pub outdated: bool,
    pub author: String,
    pub body: String,
    pub created_at: Option<String>,
}

/// Parse the REST `pulls/<n>/comments` payload tolerantly.
pub fn parse_review_comments_json(payload: &str) -> Vec<RawReviewComment> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(payload) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_u64()?;
            Some(RawReviewComment {
                id,
                in_reply_to_id: item
                    .get("in_reply_to_id")
                    .and_then(serde_json::Value::as_u64),
                path: item
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                line: item.get("line").and_then(serde_json::Value::as_u64),
                outdated: item
                    .get("outdated")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                author: json_rest_user_login(&item),
                body: item
                    .get("body")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                created_at: json_option_string(&item, "created_at"),
            })
        })
        .collect()
}

/// Groups flat review comments into threads: top-level comments (no
/// `in_reply_to_id`) open threads in list order; replies attach to their
/// parent. A reply whose parent is missing (GitHub pagination) becomes its
/// own thread rather than being dropped. Pure, fixture-tested.
pub fn group_review_threads(comments: Vec<RawReviewComment>) -> Vec<ForgeReviewThread> {
    let mut threads: Vec<ForgeReviewThread> = Vec::new();
    let mut positions: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    for comment in comments {
        let to_thread = |comment: &RawReviewComment| ForgeReviewThread {
            id: comment.id,
            path: comment.path.clone(),
            line: comment.line,
            outdated: comment.outdated,
            author: comment.author.clone(),
            body: comment.body.clone(),
            created_at: comment.created_at.clone(),
            replies: Vec::new(),
        };
        match comment.in_reply_to_id {
            None => {
                positions.insert(comment.id, threads.len());
                threads.push(to_thread(&comment));
            }
            Some(parent) => match positions.get(&parent).copied() {
                Some(index) => threads[index].replies.push(ForgeReviewComment {
                    id: comment.id,
                    author: comment.author,
                    body: comment.body,
                    created_at: comment.created_at,
                }),
                None => {
                    positions.insert(comment.id, threads.len());
                    threads.push(to_thread(&comment));
                }
            },
        }
    }
    threads
}

/// Degraded-state priority of an error kind (lower wins — the FE shows the
/// most fundamental problem first: no gh means nothing else can work).
fn error_priority(kind: &str) -> u8 {
    match kind {
        KIND_NO_GH => 0,
        KIND_NOT_AUTHED => 1,
        KIND_RATE_LIMITED => 2,
        KIND_OFFLINE => 3,
        _ => 4,
    }
}

/// Highest-priority error of a snapshot's failed parts (`None` when all
/// resolved). Pure, tested.
pub fn worst_part_error(errors: Vec<ForgeError>) -> Option<ForgeError> {
    errors.into_iter().min_by(|a, b| {
        error_priority(&a.kind)
            .cmp(&error_priority(&b.kind))
            .then_with(|| a.message.cmp(&b.message))
    })
}

/// Snapshot gh arguments: the branch's PR (explicit `--repo` slug so a
/// non-default remote resolves the right repository regardless of gh's own
/// remote detection).
pub fn snapshot_pr_args(slug: &str, branch: &str) -> Vec<String> {
    vec![
        "pr".to_string(),
        "list".to_string(),
        "--repo".to_string(),
        slug.to_string(),
        "--state".to_string(),
        "all".to_string(),
        "--head".to_string(),
        branch.to_string(),
        "--json".to_string(),
        PR_LIST_JSON_FIELDS.to_string(),
        "--limit".to_string(),
        "10".to_string(),
    ]
}

/// Fallback arguments of the branch-PR lookup for gh versions that reject
/// `--head`/`--repo` combinations: the unfiltered list, branch-filtered in
/// Rust by [`branch_pr_of`].
pub fn snapshot_pr_list_args(slug: &str) -> Vec<String> {
    vec![
        "pr".to_string(),
        "list".to_string(),
        "--repo".to_string(),
        slug.to_string(),
        "--state".to_string(),
        "all".to_string(),
        "--json".to_string(),
        PR_LIST_JSON_FIELDS.to_string(),
        "--limit".to_string(),
        "50".to_string(),
    ]
}

/// Snapshot gh arguments: the latest run of one branch.
pub fn snapshot_run_args(slug: &str, branch: &str) -> Vec<String> {
    vec![
        "run".to_string(),
        "list".to_string(),
        "--repo".to_string(),
        slug.to_string(),
        "--branch".to_string(),
        branch.to_string(),
        "--limit".to_string(),
        "1".to_string(),
        "--json".to_string(),
        RUN_LIST_JSON_FIELDS.to_string(),
    ]
}

/// Arguments of the commit-level check-runs read (REST via `gh api`).
pub fn commit_check_runs_args(slug: &str, sha: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        format!("repos/{slug}/commits/{sha}/check-runs"),
    ]
}

/// Arguments of the PR-files read (REST via `gh api`).
pub fn pr_files_args(slug: &str, number: u64) -> Vec<String> {
    vec![
        "api".to_string(),
        format!("repos/{slug}/pulls/{number}/files"),
    ]
}

/// Arguments of the PR review-threads read (REST via `gh api`).
pub fn review_threads_args(slug: &str, number: u64) -> Vec<String> {
    vec![
        "api".to_string(),
        format!("repos/{slug}/pulls/{number}/comments"),
    ]
}

/// Is HEAD reachable from the remote-tracking branch? `merge_base(head,
/// remote) == head` answers it without a full walk. `None` = no tracking
/// ref (never pushed). Local variant (git2).
fn head_pushed(
    repo: &git2::Repository,
    remote_name: &str,
    branch: &str,
    head_oid: &git2::Oid,
) -> Option<bool> {
    let reference = repo
        .find_reference(&format!("refs/remotes/{remote_name}/{branch}"))
        .ok()?;
    let remote_oid = reference.target()?;
    if remote_oid == *head_oid {
        return Some(true);
    }
    match repo.merge_base(*head_oid, remote_oid) {
        Ok(base) => Some(base == *head_oid),
        // Unrelated histories: HEAD is certainly not on the remote.
        Err(_) => Some(false),
    }
}

/// Parsed output of [`remote_snapshot_probe_command`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteSnapshotProbe {
    pub remote: ResolvedRemote,
    pub head_sha: Option<String>,
    pub branch: Option<String>,
    pub pushed: Option<bool>,
}

/// One compound POSIX shell exec that resolves the remote URL, HEAD sha,
/// current branch, tracking ref, and ancestor push check in a single SSH
/// round-trip. Every caller-controlled input (`root`, `remote_name`, config
/// key) passes through [`shell_quote`]. Output is five NUL-delimited fields:
/// `url_ok\0url\0head\0branch\0pushed`.
pub(crate) fn remote_snapshot_probe_command(root: &str, remote_name: &str) -> String {
    let q_root = shell_quote(root);
    let q_remote = shell_quote(remote_name);
    let q_url_key = shell_quote(&format!("remote.{remote_name}.url"));
    format!(
        "r={q_remote}; \
         if url=$(git --no-optional-locks -C {q_root} config --get {q_url_key} 2>/dev/null); then \
           url_ok=1; \
         else \
           printf '0\\0\\0\\0\\0'; exit 0; \
         fi; \
         head=$(git --no-optional-locks -C {q_root} rev-parse -q --verify HEAD 2>/dev/null || true); \
         branch=$(git --no-optional-locks -C {q_root} branch --show-current 2>/dev/null || true); \
         pushed=''; \
         if [ -n \"$head\" ] && [ -n \"$branch\" ] && [ \"$branch\" != \"HEAD\" ]; then \
           if rsha=$(git --no-optional-locks -C {q_root} rev-parse -q --verify \"refs/remotes/$r/$branch\" 2>/dev/null) && [ -n \"$rsha\" ]; then \
             if [ \"$rsha\" = \"$head\" ]; then \
               pushed=1; \
             else \
               git --no-optional-locks -C {q_root} merge-base --is-ancestor \"$head\" \"$rsha\" 2>/dev/null; \
               rc=$?; \
               if [ \"$rc\" -eq 0 ]; then pushed=1; elif [ \"$rc\" -eq 1 ]; then pushed=0; fi; \
             fi; \
           fi; \
         fi; \
         printf '%s\\0%s\\0%s\\0%s\\0%s' \"$url_ok\" \"$url\" \"$head\" \"$branch\" \"$pushed\""
    )
}

/// Parse the NUL-delimited output of [`remote_snapshot_probe_command`],
/// preserving `KIND_NOT_REPO` error messages and `pushed` tri-state semantics.
pub(crate) fn parse_remote_snapshot_probe(
    output: &str,
    remote_name: &str,
    allowed_hosts: &[String],
) -> Result<RemoteSnapshotProbe, ForgeError> {
    let mut fields = output.splitn(5, '\0');
    let url_ok = fields.next().map(str::trim).unwrap_or("");
    if url_ok != "1" {
        return Err(missing_remote_error(remote_name));
    }
    let url = fields.next().map(str::trim).unwrap_or("").to_owned();
    if url.is_empty() {
        return Err(ForgeError {
            kind: KIND_NOT_REPO.to_string(),
            message: format!("`{remote_name}` has no URL"),
            url: None,
            ..ForgeError::default()
        });
    }
    let remote = resolve_remote_url_with_hosts(remote_name.to_owned(), url, allowed_hosts)?;
    let head_sha = fields
        .next()
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(str::to_owned);
    let branch = fields
        .next()
        .map(str::trim)
        .filter(|b| !b.is_empty() && *b != "HEAD")
        .map(str::to_owned);
    let pushed_raw = fields.next().map(str::trim).unwrap_or("");
    let pushed = match (&head_sha, &branch, pushed_raw) {
        (Some(_), Some(_), "1") => Some(true),
        (Some(_), Some(_), "0") => Some(false),
        _ => None,
    };
    Ok(RemoteSnapshotProbe {
        remote,
        head_sha,
        branch,
        pushed,
    })
}

/// One snapshot gh read classified into [`ForgeError`] (snapshot parts carry
/// structured kinds — the chips' degraded states).
fn run_gh_part(
    repo: &ForgeRepo,
    args: Vec<String>,
    timeout: Duration,
) -> Result<String, ForgeError> {
    let outcome = repo.run_gh(&args, timeout);
    if let Some(err) = &outcome.spawn_error {
        return Err(forge_failure(Some(err), ""));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(outcome.stdout);
    }
    if outcome.timed_out {
        return Err(ForgeError::other(format!(
            "gh timed out after {} s and was killed",
            timeout.as_secs()
        )));
    }
    let combined = format!("{}\n{}", outcome.stderr, outcome.stdout);
    Err(forge_failure(None, &combined))
}

/// Snapshot part: the branch's PR. `Ok(None)` = no PR for the branch (a
/// normal state, not an error). Older gh versions that reject the
/// `--head`/`--repo` combination fall back to the unfiltered list.
pub fn snapshot_branch_pr_sync(
    repo: &ForgeRepo,
    slug: &str,
    branch: &str,
) -> Result<Option<PrInfo>, ForgeError> {
    let outcome = run_gh_part(repo, snapshot_pr_args(slug, branch), LIST_TIMEOUT);
    match outcome {
        Ok(stdout) => Ok(branch_pr_of(&parse_pr_list_json(&stdout), branch)),
        Err(err) if err.kind == KIND_OTHER => {
            // Retry once with the unfiltered list before surfacing the error.
            let fallback = run_gh_part(repo, snapshot_pr_list_args(slug), LIST_TIMEOUT);
            match fallback {
                Ok(stdout) => Ok(branch_pr_of(&parse_pr_list_json(&stdout), branch)),
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Snapshot part: the latest Actions run of the branch (`None` = none).
pub fn snapshot_branch_run_sync(
    repo: &ForgeRepo,
    slug: &str,
    branch: &str,
) -> Result<Option<WorkflowRun>, ForgeError> {
    let stdout = run_gh_part(repo, snapshot_run_args(slug, branch), RUNS_TIMEOUT)?;
    Ok(parse_workflow_runs_json(&stdout).into_iter().next())
}

/// Commit-level check-runs of one sha (the snapshot's HEAD/PR-head parts and
/// the standalone `forge_commit_checks` command).
pub fn commit_check_runs_sync(
    repo: &ForgeRepo,
    slug: &str,
    sha: &str,
) -> Result<Vec<CheckInfo>, ForgeError> {
    let stdout = run_gh_part(repo, commit_check_runs_args(slug, sha), CHECKS_TIMEOUT)?;
    Ok(parse_commit_check_runs_json(&stdout))
}

/// Body of `forge_snapshot`: resolve the remote, read branch/HEAD/push state
/// (one `git2::Repository::discover` locally, one compound POSIX shell exec
/// on the device), then fan the GitHub reads out over at most 4 CONCURRENT gh
/// calls (plan §9.3). Per-repo `remote_override` selects a non-default remote.
pub fn forge_snapshot_sync(
    repo: &ForgeRepo,
    remote_override: Option<&str>,
) -> Result<ForgeSnapshot, ForgeError> {
    let remote_name = normalize_remote_name(remote_override);
    let hosts = cached_hosts();
    let (resolved, head_sha, branch, pushed) = match &repo.remote {
        None => {
            let git = git2::Repository::discover(&repo.root)
                .map_err(|e| ForgeError::other(format!("not a repository: {e}")))?;
            let resolved = resolve_remote_local(&git, remote_name, &hosts)?;
            let head = git.head().ok();
            let head_commit = head.as_ref().and_then(|h| h.peel_to_commit().ok());
            let head_oid = head_commit.as_ref().map(git2::Commit::id);
            let head_sha = head_oid.map(|oid| oid.to_string());
            let detached = git.head_detached().unwrap_or(false);
            let branch: Option<String> = if detached {
                None
            } else {
                head.as_ref()
                    .and_then(|h| h.shorthand().ok())
                    .filter(|b| !b.is_empty() && *b != "HEAD")
                    .map(str::to_owned)
            };
            let pushed = match (head_oid.as_ref(), branch.as_deref()) {
                (Some(oid), Some(branch_name)) => {
                    head_pushed(&git, &resolved.remote_name, branch_name, oid)
                }
                _ => None,
            };
            (resolved, head_sha, branch, pushed)
        }
        Some(remote) => {
            let cmd = remote_snapshot_probe_command(&remote.root, &remote_name);
            let out =
                tauri::async_runtime::block_on(remote.session.exec(&cmd, Duration::from_secs(15)))
                    .ok()
                    .filter(|out| out.exit_code == 0)
                    .map(|out| out.stdout_str())
                    .unwrap_or_default();
            let probe = parse_remote_snapshot_probe(&out, &remote_name, &hosts)?;
            (probe.remote, probe.head_sha, probe.branch, probe.pushed)
        }
    };
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    // Feature gates: turning pull requests off skips the branch-PR and
    // check-run reads; turning Actions off skips the run read. The frontend
    // usually never calls the snapshot when both are off, but a partial
    // feature set must not leak the other feature's gh calls.
    let allow_prs = github_allows(GithubFeature::PullRequests);
    let allow_runs = github_allows(GithubFeature::Actions);

    // Phase 1 — three independent reads in parallel (branch PR, HEAD checks,
    // latest run). Phase 2 — PR-head checks, which depend on phase 1's PR
    // head sha; concurrent calls never exceed 4 (§9.3). ForgeRepo clones are
    // cheap (the remote backend rides an Arc).
    let (pr_part, head_checks_part, run_part) = std::thread::scope(|scope| {
        let pr = branch.clone().filter(|_| allow_prs).map(|branch_name| {
            let repo = repo.clone();
            let slug = slug.clone();
            scope.spawn(move || snapshot_branch_pr_sync(&repo, &slug, &branch_name))
        });
        let head_checks = head_sha.clone().filter(|_| allow_prs).map(|sha| {
            let repo = repo.clone();
            let slug = slug.clone();
            scope.spawn(move || commit_check_runs_sync(&repo, &slug, &sha))
        });
        let run = branch.clone().filter(|_| allow_runs).map(|branch_name| {
            let repo = repo.clone();
            let slug = slug.clone();
            scope.spawn(move || snapshot_branch_run_sync(&repo, &slug, &branch_name))
        });
        let pr_part = pr.map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(ForgeError::other("snapshot pr worker failed")))
        });
        let head_checks_part = head_checks.map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(ForgeError::other("snapshot checks worker failed")))
        });
        let run_part = run.map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(ForgeError::other("snapshot run worker failed")))
        });
        (pr_part, head_checks_part, run_part)
    });

    let mut errors: Vec<ForgeError> = Vec::new();
    let pr = match pr_part {
        Some(Ok(pr)) => pr,
        Some(Err(err)) => {
            errors.push(err);
            None
        }
        None => None,
    };
    let head_checks = match head_checks_part {
        Some(Ok(checks)) => checks,
        Some(Err(err)) => {
            errors.push(err);
            Vec::new()
        }
        None => Vec::new(),
    };
    let run = match run_part {
        Some(Ok(run)) => run,
        Some(Err(err)) => {
            errors.push(err);
            None
        }
        None => None,
    };

    // Phase 2 — PR-head checks, only when the PR head diverges from the
    // local HEAD (same sha ⇒ the head checks already cover the PR).
    let pr_head_sha = pr
        .as_ref()
        .map(|pr| pr.head_ref_oid.clone())
        .filter(|sha| !sha.is_empty());
    let pr_head_checks: Option<Vec<CheckInfo>> = match (&pr_head_sha, &head_sha) {
        (Some(pr_sha), Some(local_sha)) if allow_prs && pr_sha != local_sha => {
            match commit_check_runs_sync(repo, &slug, pr_sha) {
                Ok(checks) => Some(checks),
                Err(err) => {
                    errors.push(err);
                    None
                }
            }
        }
        _ => None,
    };

    // Hashes before the struct literal moves the parts into it.
    let hashes = ForgeSnapshotHashes {
        pr: pr.as_ref().map_or(0, hash_serialized),
        head_checks: hash_serialized(&head_checks),
        pr_head_checks: pr_head_checks.as_ref().map_or(0, hash_serialized),
        run: run.as_ref().map_or(0, hash_serialized),
    };
    Ok(ForgeSnapshot {
        branch,
        head_sha,
        pushed,
        pr,
        head_checks,
        pr_head_sha,
        pr_head_checks,
        run,
        hashes,
        error: worst_part_error(errors),
    })
}

/// Body of `forge_commit_checks`: commit-level check-runs for an arbitrary
/// sha (E2's commit surfaces; also the snapshot's part reader).
pub fn forge_commit_checks_sync(repo: &ForgeRepo, sha: &str) -> Result<Vec<CheckInfo>, ForgeError> {
    let resolved = resolve_remote(repo, None)?;
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    commit_check_runs_sync(repo, &slug, sha.trim())
}

/// Body of `forge_pr_files`: the PR's changed files with their patches
/// (E2's PR diff view).
pub fn forge_pr_files_sync(repo: &ForgeRepo, number: u64) -> Result<Vec<ForgePrFile>, ForgeError> {
    let resolved = resolve_remote(repo, None)?;
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    let args = pr_files_args(&slug, number);
    let outcome = repo.run_gh(&args, LIST_TIMEOUT);
    if let Some(err) = &outcome.spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return Err(ForgeError::other(GITHUB_DISABLED_MESSAGE));
        }
        return Err(ForgeError::no_gh(format!(
            "gh CLI not found on PATH ({err})"
        )));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(parse_pr_files_json(&outcome.stdout));
    }
    let combined = format!("{}\n{}", outcome.stderr, outcome.stdout);
    Err(ForgeError::other(trim_message(&combined)))
}

/// Budget for one `git/blobs/<oid>` content download (the 32 MiB preview
/// cap is the largest thing ever fetched).
pub const BLOB_TIMEOUT: Duration = Duration::from_secs(120);

/// Body of `forge_pr_refs`: where a PR diff's two sides are read. Two REST
/// reads — `pulls/<n>` for base/head, `compare` for the merge base the old
/// side needs (the file list is a three-dot diff). A compare read that
/// fails or names no merge base degrades to the base tip instead of failing
/// the lookup: the viewer's fallback for a mismatched old side is the REST
/// patch it already has.
pub fn forge_pr_refs_sync(repo: &ForgeRepo, number: u64) -> Result<ForgePrRefs, ForgeError> {
    let resolved = resolve_remote(repo, None)?;
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    let stdout = run_gh_part(repo, pr_refs_args(&slug, number), LIST_TIMEOUT)?;
    let (base_sha, head_sha) = parse_pr_refs_json(&stdout).ok_or_else(|| {
        ForgeError::other(format!(
            "PR #{number} on {slug} reports no base/head commit sha"
        ))
    })?;
    let merge_base_sha = run_gh_part(
        repo,
        pr_merge_base_args(&slug, &base_sha, &head_sha),
        LIST_TIMEOUT,
    )
    .ok()
    .and_then(|stdout| parse_merge_base_json(&stdout))
    .unwrap_or_else(|| base_sha.clone());
    Ok(ForgePrRefs {
        base_sha,
        head_sha,
        merge_base_sha,
    })
}

/// Shared request validation of the PR blob reads: paths are
/// repo-relative (a rename's old path defaults to `path`) and both refs
/// are full commit shas. Returns the old side's path.
fn validate_pr_blob_paths(
    path: &str,
    previous_path: Option<&str>,
    base_sha: &str,
    head_sha: &str,
) -> Result<String, ForgeError> {
    let old_path = previous_path.filter(|p| !p.is_empty()).unwrap_or(path);
    if !is_rev_path(path) || !is_rev_path(old_path) {
        return Err(ForgeError::other(
            "`path` and `previous_path` must be repository-relative file paths",
        ));
    }
    if !is_oid(base_sha) || !is_oid(head_sha) {
        return Err(ForgeError::other(
            "`base_sha` and `head_sha` must be full commit shas",
        ));
    }
    Ok(old_path.to_string())
}

/// Body of `forge_pr_blob`: both sides of one PR diff file at `base_sha`
/// (the merge base) and `head_sha` — lazy, called only when the viewer needs
/// side content (media, binaries, patch-less text), never for hunks the REST
/// patch covers. `content_cap` is the lane's byte cap per side: the in-process
/// command passes the 32 MiB preview cap, the Host daemon one MGP frame's
/// worth; an over-cap side still reports oid, size and an extension-hinted
/// kind, with no content.
pub fn forge_pr_blob_sync(
    repo: &ForgeRepo,
    path: &str,
    previous_path: Option<&str>,
    base_sha: &str,
    head_sha: &str,
    sides: Option<&str>,
    content_cap: u64,
) -> Result<ForgePrBlob, ForgeError> {
    let sides = BlobSides::parse(sides)?;
    use base64::Engine;
    let old_path = validate_pr_blob_paths(path, previous_path, base_sha, head_sha)?;
    let old_path = old_path.as_str();
    let resolved = resolve_remote(repo, None)?;
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    let stdout = run_gh_part(
        repo,
        pr_blob_oids_args(
            &resolved.owner,
            &resolved.repo,
            &rev_expression(base_sha, old_path),
            &rev_expression(head_sha, path),
        ),
        LIST_TIMEOUT,
    )?;
    let (base, head) = parse_blob_oids_json(&stdout).map_err(ForgeError::other)?;

    let side = |is_head: bool, blob: Option<BlobOid>, at: &str| {
        let Some(blob) = blob else {
            return Ok(None);
        };
        let at = Path::new(at);
        if blob.size > content_cap || !sides.wants(is_head) {
            // Nothing downloads: the kind is the extension hint alone.
            let hinted = filekind::classify_unreadable(at);
            return Ok(Some(ForgePrBlobSide {
                oid: blob.oid,
                size: blob.size,
                kind: hinted.kind,
                mime: hinted.mime.to_owned(),
                content_b64: None,
            }));
        }
        let stdout = run_gh_part(repo, pr_blob_args(&slug, &blob.oid), BLOB_TIMEOUT)?;
        let bytes = parse_blob_json(&stdout).ok_or_else(|| {
            ForgeError::other(format!(
                "blob {} is not base64 of {} bytes as documented",
                blob.oid, blob.size
            ))
        })?;
        // A symlink blob is its target text; only the tree entry's mode
        // separates it from a tiny text file, and only a plausible
        // target length is probed.
        let symlink = blob.size <= SYMLINK_PROBE_MAX
            && pr_entry_mode(
                repo,
                &slug,
                if is_head { head_sha } else { base_sha },
                if is_head { path } else { old_path },
            ) == Some(LINK_MODE);
        let classified = filekind::classify(&bytes, true, at);
        let (kind, mime) = if symlink {
            (FileKind::Symlink, filekind::SYMLINK_MIME)
        } else {
            (classified.kind, classified.mime)
        };
        Ok(Some(ForgePrBlobSide {
            content_b64: Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
            oid: blob.oid,
            size: blob.size,
            kind,
            mime: mime.to_owned(),
        }))
    };
    Ok(ForgePrBlob {
        base: side(false, base, old_path)?,
        head: side(true, head, path)?,
    })
}

/// Body of `forge_pr_blob_range`: one side (`base` or `head`) of one PR
/// diff file, sliced to `[offset, offset + length)` (length clamped to
/// [`PR_BLOB_RANGE_MAX`]). The blobs API downloads whole server-side up
/// to [`PR_BLOB_FETCH_MAX`]; past that the side reports oid/size/kind
/// with `content_b64: None`. `size` is always the blob's total size and
/// the path at that ref may not exist (`Ok(None)`), exactly like
/// [`forge_pr_blob_sync`]'s sides. This is the lane that lets the FE
/// assemble up to the 32 MiB preview cap on the Host daemon, where one
/// `forge_pr_blob` answer fits a single MGP frame (5 MiB a side).
#[allow(clippy::too_many_arguments)]
pub fn forge_pr_blob_range_sync(
    repo: &ForgeRepo,
    path: &str,
    previous_path: Option<&str>,
    base_sha: &str,
    head_sha: &str,
    side: &str,
    offset: u64,
    length: u64,
) -> Result<Option<ForgePrBlobSide>, ForgeError> {
    use base64::Engine;
    let old_path = validate_pr_blob_paths(path, previous_path, base_sha, head_sha)?;
    let (is_head, at_path, at_sha) = match side.trim() {
        "head" => (true, path, head_sha),
        "base" => (false, old_path.as_str(), base_sha),
        other => {
            return Err(ForgeError::other(format!(
                "unknown side `{other}` (expected base or head)"
            )));
        }
    };
    let resolved = resolve_remote(repo, None)?;
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    let stdout = run_gh_part(
        repo,
        pr_blob_oids_args(
            &resolved.owner,
            &resolved.repo,
            &rev_expression(base_sha, &old_path),
            &rev_expression(head_sha, path),
        ),
        LIST_TIMEOUT,
    )?;
    let (base, head) = parse_blob_oids_json(&stdout).map_err(ForgeError::other)?;
    let Some(blob) = (if is_head { head } else { base }) else {
        return Ok(None);
    };
    let at = Path::new(at_path);
    if blob.size > PR_BLOB_FETCH_MAX {
        let hinted = filekind::classify_unreadable(at);
        return Ok(Some(ForgePrBlobSide {
            oid: blob.oid,
            size: blob.size,
            kind: hinted.kind,
            mime: hinted.mime.to_owned(),
            content_b64: None,
        }));
    }
    let stdout = run_gh_part(repo, pr_blob_args(&slug, &blob.oid), BLOB_TIMEOUT)?;
    let bytes = parse_blob_json(&stdout).ok_or_else(|| {
        ForgeError::other(format!(
            "blob {} is not base64 of {} bytes as documented",
            blob.oid, blob.size
        ))
    })?;
    let length = length.min(PR_BLOB_RANGE_MAX);
    let start = (offset.min(bytes.len() as u64)) as usize;
    let end = start.saturating_add(length as usize).min(bytes.len());
    let slice = &bytes[start..end];
    // Symlink verdicts need the mode and the whole (tiny) blob in view.
    let whole = start == 0 && end == bytes.len();
    let symlink = whole
        && blob.size <= SYMLINK_PROBE_MAX
        && pr_entry_mode(repo, &slug, at_sha, at_path) == Some(LINK_MODE);
    let classified = filekind::classify(slice, end == bytes.len(), at);
    let (kind, mime) = if symlink {
        (FileKind::Symlink, filekind::SYMLINK_MIME)
    } else {
        (classified.kind, classified.mime)
    };
    Ok(Some(ForgePrBlobSide {
        oid: blob.oid,
        size: blob.size,
        kind,
        mime: mime.to_owned(),
        content_b64: Some(base64::engine::general_purpose::STANDARD.encode(slice)),
    }))
}

/// Body of `forge_pr_review_threads`: the PR's review threads, read-only
/// (E2's review-thread panel).
pub fn forge_pr_review_threads_sync(
    repo: &ForgeRepo,
    number: u64,
) -> Result<Vec<ForgeReviewThread>, ForgeError> {
    let resolved = resolve_remote(repo, None)?;
    let slug = format!("{}/{}", resolved.owner, resolved.repo);
    let args = review_threads_args(&slug, number);
    let outcome = repo.run_gh(&args, LIST_TIMEOUT);
    if let Some(err) = &outcome.spawn_error {
        if err == GITHUB_DISABLED_MESSAGE {
            return Err(ForgeError::other(GITHUB_DISABLED_MESSAGE));
        }
        return Err(ForgeError::no_gh(format!(
            "gh CLI not found on PATH ({err})"
        )));
    }
    if outcome.code == Some(0) && !outcome.timed_out {
        return Ok(group_review_threads(parse_review_comments_json(
            &outcome.stdout,
        )));
    }
    let combined = format!("{}\n{}", outcome.stderr, outcome.stdout);
    Err(ForgeError::other(trim_message(&combined)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_hosts() -> Vec<String> {
        vec![DEFAULT_GITHUB_HOST.to_string()]
    }

    #[test]
    fn remote_snapshot_probe_command_quotes_root_and_remote() {
        let cmd = remote_snapshot_probe_command("/home/u/my 'repo'", "up'stream");
        assert!(cmd.contains("'/home/u/my '\\''repo'\\'''"));
        assert!(cmd.contains("r='up'\\''stream'"));
        assert!(cmd.contains("'remote.up'\\''stream.url'"));
    }

    #[test]
    fn parse_remote_snapshot_probe_handles_tri_state_pushed_and_errors() {
        let hosts = default_hosts();

        // Pushed = Some(true)
        let probe = parse_remote_snapshot_probe(
            "1\0git@github.com:acme/widget.git\0abc123\0main\x001",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(probe.remote.owner, "acme");
        assert_eq!(probe.remote.repo, "widget");
        assert_eq!(probe.remote.remote_name, "origin");
        assert_eq!(probe.head_sha.as_deref(), Some("abc123"));
        assert_eq!(probe.branch.as_deref(), Some("main"));
        assert_eq!(probe.pushed, Some(true));

        // Pushed = Some(false) (ahead / diverged / unrelated)
        let probe = parse_remote_snapshot_probe(
            "1\0https://github.com/acme/widget\0def456\0feat/x\x000",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(probe.pushed, Some(false));
        assert_eq!(probe.branch.as_deref(), Some("feat/x"));

        // Pushed = None (no upstream tracking ref)
        let probe = parse_remote_snapshot_probe(
            "1\0https://github.com/acme/widget\0def456\0feat/new\0",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(probe.pushed, None);

        // Detached HEAD (empty branch or literal "HEAD"): branch = None, pushed = None
        let probe = parse_remote_snapshot_probe(
            "1\0https://github.com/acme/widget\0def456\0\x001",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(probe.branch, None);
        assert_eq!(probe.pushed, None);
        assert_eq!(probe.head_sha.as_deref(), Some("def456"));

        let probe = parse_remote_snapshot_probe(
            "1\0https://github.com/acme/widget\0def456\0HEAD\x001",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(probe.branch, None);
        assert_eq!(probe.pushed, None);

        // Unborn repo (empty head): head_sha = None, pushed = None
        let probe = parse_remote_snapshot_probe(
            "1\0https://github.com/acme/widget\0\0main\x001",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(probe.head_sha, None);
        assert_eq!(probe.branch.as_deref(), Some("main"));
        assert_eq!(probe.pushed, None);

        // Missing remote (url_ok = 0) and empty/unreachable output -> exact KIND_NOT_REPO
        for raw in ["0\0\0\0\0", ""] {
            let err = parse_remote_snapshot_probe(raw, "origin", &hosts).unwrap_err();
            assert_eq!(err.kind, KIND_NOT_REPO);
            assert_eq!(
                err.message,
                "no `origin` remote configured — the GitHub flow needs one"
            );
        }

        // Empty URL -> exact KIND_NOT_REPO
        let err = parse_remote_snapshot_probe("1\0\0abc\0main\0", "upstream", &hosts).unwrap_err();
        assert_eq!(err.kind, KIND_NOT_REPO);
        assert_eq!(err.message, "`upstream` has no URL");

        // Non-GitHub URL -> exact KIND_NOT_REPO
        let err = parse_remote_snapshot_probe(
            "1\0https://gitlab.example.com/acme/widget.git\0abc\0main\0",
            "origin",
            &hosts,
        )
        .unwrap_err();
        assert_eq!(err.kind, KIND_NOT_REPO);
        assert_eq!(
            err.message,
            "`origin` is not a GitHub remote: https://gitlab.example.com/acme/widget.git"
        );

        // Enterprise host resolves when present in allowed hosts
        let ghe_hosts = vec!["github.com".to_string(), "ghe.example.com".to_string()];
        let probe = parse_remote_snapshot_probe(
            "1\0https://ghe.example.com/acme/widget.git\0abc\0main\x001",
            "origin",
            &ghe_hosts,
        )
        .unwrap();
        assert_eq!(probe.remote.host, "ghe.example.com");
    }

    #[test]
    fn parse_remote_context_probe_preserves_errors_and_fields() {
        let hosts = default_hosts();

        let ctx = parse_remote_context_probe(
            "1\0https://github.com/acme/widget.git\x001\0main",
            "origin",
            &hosts,
        )
        .unwrap();
        assert_eq!(ctx.owner, "acme");
        assert_eq!(ctx.repo, "widget");
        assert_eq!(ctx.branch, "main");
        assert_eq!(ctx.remote_url, "https://github.com/acme/widget.git");

        // Detached HEAD
        let err = parse_remote_context_probe(
            "1\0https://github.com/acme/widget.git\x001\0",
            "origin",
            &hosts,
        )
        .unwrap_err();
        assert_eq!(err.kind, KIND_OTHER);
        assert_eq!(
            err.message,
            "detached HEAD — check out a branch to work with pull requests"
        );

        // Branch command failure
        let err = parse_remote_context_probe(
            "1\0https://github.com/acme/widget.git\x000\0fatal: not a git repository",
            "origin",
            &hosts,
        )
        .unwrap_err();
        assert_eq!(err.kind, KIND_OTHER);
        assert_eq!(
            err.message,
            "current branch could not be determined: fatal: not a git repository"
        );

        // Missing remote / empty URL / non-GitHub URL
        let err = parse_remote_context_probe("0\0\x000\0", "origin", &hosts).unwrap_err();
        assert_eq!(err.kind, KIND_NOT_REPO);
        assert_eq!(
            err.message,
            "no `origin` remote configured — the GitHub flow needs one"
        );

        let err = parse_remote_context_probe("1\0\x001\0main", "origin", &hosts).unwrap_err();
        assert_eq!(err.kind, KIND_NOT_REPO);
        assert_eq!(err.message, "`origin` has no URL");
    }

    #[test]
    fn remote_context_probe_command_avoids_octal_nul_and_stderr_merge_on_success() {
        let cmd = remote_context_probe_command("/home/u/my 'repo'", "up'stream");
        assert!(cmd.contains("'/home/u/my '\\''repo'\\'''"));
        assert!(cmd.contains("'remote.up'\\''stream.url'"));
        assert!(
            cmd.contains("printf '0\\0\\0%s\\0' 0"),
            "must not emit octal \\00 in POSIX printf: {cmd}"
        );
        assert!(
            !cmd.contains("\\00"),
            "POSIX printf interprets \\00 as octal NUL: {cmd}"
        );
        assert!(
            cmd.contains("branch --show-current 2>/dev/null"),
            "success path must not merge stderr into branch stdout: {cmd}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_context_probe_shell_script_emits_four_fields_and_clean_branch() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-forge-ctx-probe-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let hosts = default_hosts();

        let run_raw = |remote_name: &str| {
            let cmd = remote_context_probe_command(&root, remote_name);
            let out = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let repo = git2::Repository::init(&dir).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let empty_tree = {
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            repo.find_tree(tree_id).unwrap()
        };

        // Missing remote: exact 4 NUL-delimited fields `0\0\00\0`.
        let raw_missing = run_raw("origin");
        assert_eq!(
            raw_missing.as_bytes(),
            b"0\x00\x000\x00",
            "POSIX printf must emit 4 NUL-delimited fields"
        );
        let err = parse_remote_context_probe(&raw_missing, "origin", &hosts).unwrap_err();
        assert_eq!(err.kind, KIND_NOT_REPO);

        // Configured GitHub remote + branch `main`.
        repo.remote("origin", "https://github.com/acme/widget.git")
            .unwrap();
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "c1", &empty_tree, &[])
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let ctx = parse_remote_context_probe(&run_raw("origin"), "origin", &hosts).unwrap();
        assert_eq!(ctx.owner, "acme");
        assert_eq!(ctx.repo, "widget");
        assert_eq!(ctx.branch, "main");

        // Detached HEAD -> KIND_OTHER detached message.
        repo.set_head_detached(c1).unwrap();
        let err = parse_remote_context_probe(&run_raw("origin"), "origin", &hosts).unwrap_err();
        assert_eq!(err.kind, KIND_OTHER);
        assert!(
            err.message.contains("detached HEAD"),
            "got: {}",
            err.message
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_from_remote_execs_recovers_version_on_timeout_only() {
        use crate::remote::transport::ExecOutput;

        // Happy path: combined probe succeeds, version fallback is NOT called.
        let version_calls = AtomicUsize::new(0);
        let (status, hosts) = status_from_remote_execs(
            || {
                Ok(ExecOutput {
                    exit_code: 0,
                    stdout: b"1\x00gh version 2.63.3 (2024-12-11)\n\x000\x00github.com\n  Logged in to github.com account alice\n".to_vec(),
                    stderr: Vec::new(),
                })
            },
            || {
                version_calls.fetch_add(1, Ordering::Relaxed);
                unreachable!("version fallback must not run on happy path")
            },
        );
        assert_eq!(version_calls.load(Ordering::Relaxed), 0);
        assert!(status.available);
        assert_eq!(status.version, "2.63.3");
        assert!(status.authed);
        assert_eq!(hosts, vec!["github.com".to_string()]);

        // Auth hang / timeout: combined probe times out -> fallback recovers
        // `available: true, version, authed: false`.
        let version_calls = AtomicUsize::new(0);
        let (status, hosts) = status_from_remote_execs(
            || Err("remote command timed out".to_string()),
            || {
                version_calls.fetch_add(1, Ordering::Relaxed);
                Ok(ExecOutput {
                    exit_code: 0,
                    stdout: b"gh version 2.60.1 (2024-10-01)\n".to_vec(),
                    stderr: Vec::new(),
                })
            },
        );
        assert_eq!(version_calls.load(Ordering::Relaxed), 1);
        assert!(status.available);
        assert_eq!(status.version, "2.60.1");
        assert!(!status.authed);
        assert!(hosts.is_empty());

        // Non-timeout transport failure: does NOT invoke fallback, returns default.
        let version_calls = AtomicUsize::new(0);
        let (status, hosts) = status_from_remote_execs(
            || Err("device refused the session channel".to_string()),
            || {
                version_calls.fetch_add(1, Ordering::Relaxed);
                unreachable!("version fallback must not run on non-timeout errors")
            },
        );
        assert_eq!(version_calls.load(Ordering::Relaxed), 0);
        assert_eq!(status, ForgeStatus::default());
        assert!(hosts.is_empty());
    }

    #[test]
    fn parse_remote_status_probe_extracts_version_auth_and_hosts() {
        let (status, hosts) = parse_remote_status_probe(
            "1\0gh version 2.63.3 (2024-12-11)\n\x000\0github.com\n  ✓ Logged in to github.com account alice\n  ✓ Logged in to ghe.corp.io account alice\n",
        );
        assert!(status.available);
        assert_eq!(status.version, "2.63.3");
        assert!(status.authed);
        assert_eq!(
            hosts,
            vec!["github.com".to_string(), "ghe.corp.io".to_string()]
        );

        // Available but unauthed still parses any host lines
        let (status, _hosts) = parse_remote_status_probe(
            "1\0gh version 2.50.0\x001\0You are not logged into any GitHub hosts.",
        );
        assert!(status.available);
        assert_eq!(status.version, "2.50.0");
        assert!(!status.authed);

        // Missing gh / empty output / bad version -> default unavailable
        assert_eq!(parse_remote_status_probe("").0, ForgeStatus::default());
        assert_eq!(
            parse_remote_status_probe("1\0not a version\x000\0").0,
            ForgeStatus::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_snapshot_probe_shell_script_matches_local_tri_state_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-forge-probe-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let hosts = default_hosts();

        let run_probe = |remote_name: &str| {
            let cmd = remote_snapshot_probe_command(&root, remote_name);
            let out = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .output()
                .unwrap();
            assert!(out.status.success());
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            parse_remote_snapshot_probe(&stdout, remote_name, &hosts)
        };

        let repo = git2::Repository::init(&dir).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let empty_tree = {
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            repo.find_tree(tree_id).unwrap()
        };

        // Missing origin remote -> KIND_NOT_REPO
        let err = run_probe("origin").unwrap_err();
        assert_eq!(err.kind, KIND_NOT_REPO);

        // Configure GitHub origin, first commit on branch `main`, no tracking ref -> pushed: None
        repo.remote("origin", "https://github.com/acme/widget.git")
            .unwrap();
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "c1", &empty_tree, &[])
            .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let probe = run_probe("origin").unwrap();
        assert_eq!(probe.branch.as_deref(), Some("main"));
        assert_eq!(probe.head_sha.as_deref(), Some(c1.to_string().as_str()));
        assert_eq!(probe.pushed, None);

        // Tracking ref equals HEAD -> pushed: Some(true)
        repo.reference("refs/remotes/origin/main", c1, true, "track c1")
            .unwrap();
        assert_eq!(run_probe("origin").unwrap().pushed, Some(true));

        // Ahead of tracking ref -> pushed: Some(false)
        let c1_obj = repo.find_commit(c1).unwrap();
        let c2 = repo
            .commit(
                Some("refs/heads/main"),
                &sig,
                &sig,
                "c2",
                &empty_tree,
                &[&c1_obj],
            )
            .unwrap();
        assert_eq!(run_probe("origin").unwrap().pushed, Some(false));

        // HEAD behind tracking ref (ancestor) -> pushed: Some(true)
        repo.reference("refs/remotes/origin/main", c2, true, "track c2")
            .unwrap();
        repo.reference("refs/heads/main", c1, true, "reset to c1")
            .unwrap();
        assert_eq!(run_probe("origin").unwrap().pushed, Some(true));

        // Unrelated histories -> pushed: Some(false)
        let orphan = repo
            .commit(None, &sig, &sig, "orphan", &empty_tree, &[])
            .unwrap();
        repo.reference("refs/remotes/origin/main", orphan, true, "track orphan")
            .unwrap();
        assert_eq!(run_probe("origin").unwrap().pushed, Some(false));

        // Detached HEAD -> branch: None, pushed: None
        repo.set_head_detached(c1).unwrap();
        let detached = run_probe("origin").unwrap();
        assert_eq!(detached.branch, None);
        assert_eq!(detached.pushed, None);
        assert_eq!(detached.head_sha.as_deref(), Some(c1.to_string().as_str()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_checks_skips_table_fallback_on_valid_empty_json() {
        let fallback_calls = AtomicUsize::new(0);
        let checks = pr_checks_with_runners(
            || ProcOutcome {
                stdout: "[]\n".to_string(),
                code: Some(0),
                ..ProcOutcome::default()
            },
            || {
                fallback_calls.fetch_add(1, Ordering::Relaxed);
                ProcOutcome::default()
            },
        )
        .unwrap();
        assert!(checks.is_empty());
        assert_eq!(
            fallback_calls.load(Ordering::Relaxed),
            0,
            "empty JSON array must not spawn a table fallback"
        );
    }

    #[test]
    fn pr_checks_falls_back_to_table_on_non_zero_or_invalid_json() {
        // Non-zero exit (older gh rejecting `--json`) -> table fallback runs
        let fallback_calls = AtomicUsize::new(0);
        let checks = pr_checks_with_runners(
            || ProcOutcome {
                stderr: "unknown flag: --json".to_string(),
                code: Some(1),
                ..ProcOutcome::default()
            },
            || {
                fallback_calls.fetch_add(1, Ordering::Relaxed);
                ProcOutcome {
                    stdout: "ci\tpass\t10s\thttps://example.com\n".to_string(),
                    code: Some(0),
                    ..ProcOutcome::default()
                }
            },
        )
        .unwrap();
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 1);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "ci");
        assert_eq!(checks[0].state, "pass");

        // Exit 0 with non-JSON output -> table fallback runs
        let fallback_calls = AtomicUsize::new(0);
        let checks = pr_checks_with_runners(
            || ProcOutcome {
                stdout: "not json".to_string(),
                code: Some(0),
                ..ProcOutcome::default()
            },
            || {
                fallback_calls.fetch_add(1, Ordering::Relaxed);
                ProcOutcome {
                    stdout: "lint\tfail\t5s\n".to_string(),
                    code: Some(0),
                    ..ProcOutcome::default()
                }
            },
        )
        .unwrap();
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 1);
        assert_eq!(checks[0].state, "fail");
    }

    #[test]
    fn cap_log_fast_path_and_multibyte_truncation() {
        // Fast path: well under byte budget
        let small = "hello\nworld".to_string();
        assert_eq!(cap_log(small.clone()), small);

        // Multi-byte UTF-8: byte len > MAX_LOG_CHARS, char count <= MAX_LOG_CHARS -> untouched
        let exact_multibyte = "é".repeat(MAX_LOG_CHARS);
        assert!(exact_multibyte.len() > MAX_LOG_CHARS);
        assert_eq!(
            cap_log(exact_multibyte.clone()).len(),
            exact_multibyte.len()
        );

        // Over char limit: truncated on a char boundary with exact suffix
        let over = "é".repeat(MAX_LOG_CHARS + 5);
        let capped = cap_log(over);
        assert!(capped.ends_with("\n… log truncated by mygitui (too large) …\n"));
        assert_eq!(
            capped
                .strip_suffix("\n… log truncated by mygitui (too large) …\n")
                .unwrap()
                .chars()
                .count(),
            MAX_LOG_CHARS
        );
    }

    #[test]
    fn prefix_job_log_preserves_formatting_for_all_line_endings() {
        assert_eq!(prefix_job_log("build", ""), "");
        assert_eq!(prefix_job_log("build", "one"), "build\t\tone\n");
        assert_eq!(
            prefix_job_log("build", "one\ntwo\n"),
            "build\t\tone\nbuild\t\ttwo\n"
        );
        assert_eq!(
            prefix_job_log("build", "one\r\ntwo\r\n"),
            "build\t\tone\nbuild\t\ttwo\n"
        );
    }

    #[test]
    fn collect_job_logs_bounds_workers_and_preserves_job_order() {
        let jobs: Vec<WorkflowJob> = (1..=10)
            .map(|id| WorkflowJob {
                database_id: id,
                name: format!("job-{id}"),
                status: "completed".to_string(),
                conclusion: "success".to_string(),
                started_at: None,
                completed_at: None,
                url: String::new(),
                steps: Vec::new(),
            })
            .collect();
        let job_refs: Vec<&WorkflowJob> = jobs.iter().collect();
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);

        let combined = collect_job_logs(&job_refs, |id| {
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            // Reverse sleep order so later jobs finish before earlier ones.
            std::thread::sleep(Duration::from_millis((11 - id) * 2));
            active.fetch_sub(1, Ordering::SeqCst);
            if id == 5 {
                None
            } else {
                Some(format!("line-{id}"))
            }
        });

        assert!(
            peak.load(Ordering::SeqCst) <= JOB_LOG_WORKERS,
            "worker pool must stay bounded to {JOB_LOG_WORKERS}"
        );
        let expected: String = (1..=10)
            .filter(|&id| id != 5)
            .map(|id| format!("job-{id}\t\tline-{id}\n"))
            .collect();
        assert_eq!(combined, expected);
    }
}
