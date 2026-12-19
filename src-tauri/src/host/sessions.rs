//! Host-owned Sessions (spec 03): lifecycle, sequenced event log with
//! resume, presence/roles, editor buffers+locks, approvals.
//!
//! Tier-1 state (`session.json`: tabs/layout/chat/ai bindings) persists on
//! the Host across disconnects and daemon restarts. Tier-2 (live PTYs/jobs)
//! is in-memory; after a restart the Session rehydrates Tier-1 only.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::identity::sha256_hex;
use super::{read_json, write_json_atomic};
use crate::mgp::Event;

pub const MAX_EVENTS_RETAINED: usize = 20_000;
pub const MAX_EVENT_LOG_BYTES: u64 = 64 * 1024 * 1024;
pub const TERMINAL_SCROLLBACK_BYTES: usize = 512 * 1024;
pub const MAX_TERMINALS_PER_SESSION: usize = 8;
pub const CLOSED_SESSION_RETENTION_DAYS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Driver,
    Observer,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PresenceEntry {
    pub client_id: String,
    pub client_name: String,
    pub role: Role,
    pub attached_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_path: Option<String>,
    #[serde(default)]
    pub transport: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CheckoutRecord {
    pub checkout_id: String,
    pub path: String,
    pub display_name: String,
    pub last_opened: String,
    /// Repository identity (ADR 0009), computed by the daemon from the
    /// Checkout's git remotes; `None` for non-git folders and for
    /// records persisted before identity existed (filled lazily).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<super::repository_identity::RepositoryIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tier1State {
    pub session_id: String,
    pub checkout_id: String,
    pub created_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    /// Per-Checkout UI state (tabs/layout/scrolls) — today's per-root
    /// localStorage family re-homed Host-side (spec 03.3).
    #[serde(default)]
    pub ui: serde_json::Value,
    #[serde(default)]
    pub chat: serde_json::Value,
    #[serde(default)]
    pub ai: serde_json::Value,
    #[serde(default)]
    pub autofetch: serde_json::Value,
    #[serde(default)]
    pub bookmarks: serde_json::Value,
}

impl Tier1State {
    /// Single classification site for Session closed-ness (state-machine
    /// archetype 2): `closed_at` is the stored fact, this is the read.
    pub fn is_closed(&self) -> bool {
        self.closed_at.is_some()
    }
}

/// Wire summary of one Session for `host.listSessions` (snake_case wire
/// convention, docs/contracts.md; TS single-sourced via ts-rs).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionSummary {
    pub session_id: String,
    pub checkout_id: String,
    pub closed: bool,
    pub presence: Vec<PresenceEntry>,
    pub terminals: usize,
    pub running_ops: usize,
    pub last_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferRecord {
    pub buffer_id: String,
    pub path: String,
    pub content_b64: String,
    /// SHA-256 hex of the on-disk content at last save/load.
    pub base_sha256: String,
    pub updated_by: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_holder_name: Option<String>,
}

/// Approval lifecycle (spec 03.6): raised pending, answered once by a
/// Driver. Serializes kebab-case on the wire (`pending`, `allow-once`,
/// `allow-always-repo`, `deny`) — the same strings persisted Tier-1 data
/// has always carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalStatus {
    Pending,
    AllowOnce,
    AllowAlwaysRepo,
    Deny,
}

impl ApprovalStatus {
    pub fn from_decision(decision: &str) -> Result<Self, SessionError> {
        match decision {
            "allow-once" => Ok(Self::AllowOnce),
            "allow-always-repo" => Ok(Self::AllowAlwaysRepo),
            "deny" => Ok(Self::Deny),
            other => Err(SessionError::Invalid(format!("bad decision: {other}"))),
        }
    }

    pub fn is_pending(&self) -> bool {
        *self == Self::Pending
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub approval_id: String,
    pub session_id: String,
    pub run_id: String,
    pub tool: String,
    pub detail: serde_json::Value,
    pub status: ApprovalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
}

struct SessionInner {
    tier1: Tier1State,
    /// In-memory tail of the event log (full history is on disk).
    events_cache: Vec<Event>,
    first_retained_seq: u64,
    next_seq: u64,
    presence: HashMap<String, PresenceEntry>,
    buffers: HashMap<String, BufferRecord>,
    /// buffer path -> buffer_id
    buffer_by_path: HashMap<String, String>,
    approvals: HashMap<String, ApprovalRecord>,
    scrollback: HashMap<String, Vec<u8>>,
    terminals: HashSet<String>,
    running_ops: HashSet<String>,
}

pub struct SessionManager {
    data_dir: PathBuf,
    checkouts: Mutex<HashMap<String, CheckoutRecord>>, // path -> record
    checkout_by_id: Mutex<HashMap<String, CheckoutRecord>>,
    sessions: Mutex<HashMap<String, SessionInner>>, // checkout_id -> inner
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl SessionManager {
    pub fn new(data_dir: &Path) -> Self {
        let mgr = Self {
            data_dir: data_dir.to_path_buf(),
            checkouts: Mutex::new(HashMap::new()),
            checkout_by_id: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
        };
        mgr.load_checkouts();
        mgr
    }

    pub fn with_default_dir() -> Self {
        Self::new(&super::host_data_dir())
    }

    // -- Checkout registry ---------------------------------------------------

    fn checkouts_path(&self) -> PathBuf {
        self.data_dir.join("checkouts.json")
    }

    fn load_checkouts(&self) {
        if let Ok(v) = read_json(&self.checkouts_path()) {
            if let Ok(list) = serde_json::from_value::<Vec<CheckoutRecord>>(v) {
                let mut by_path = self.checkouts.lock();
                let mut by_id = self.checkout_by_id.lock();
                for rec in list {
                    by_path.insert(rec.path.clone(), rec.clone());
                    by_id.insert(rec.checkout_id.clone(), rec);
                }
            }
        }
    }

    fn persist_checkouts(&self) {
        let list: Vec<CheckoutRecord> = self.checkout_by_id.lock().values().cloned().collect();
        if let Ok(v) = serde_json::to_value(list) {
            let _ = write_json_atomic(&self.checkouts_path(), &v, false);
        }
    }

    pub fn register_checkout(&self, canonical_path: &Path) -> CheckoutRecord {
        let key = canonical_path.to_string_lossy().into_owned();
        {
            let by_path = self.checkouts.lock();
            if let Some(rec) = by_path.get(&key) {
                return rec.clone();
            }
        }
        let display = canonical_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| key.clone());
        let rec = CheckoutRecord {
            checkout_id: format!("checkout_{}", uuid::Uuid::new_v4()),
            path: key.clone(),
            display_name: display,
            last_opened: crate::mgp::utc_now_iso(),
            identity: super::repository_identity::compute_identity(canonical_path),
        };
        self.checkouts.lock().insert(key, rec.clone());
        self.checkout_by_id
            .lock()
            .insert(rec.checkout_id.clone(), rec.clone());
        self.persist_checkouts();
        rec
    }

    pub fn checkout_by_id(&self, checkout_id: &str) -> Option<CheckoutRecord> {
        self.checkout_by_id.lock().get(checkout_id).cloned()
    }

    /// Recomputes one Checkout's repository identity from its current
    /// git remotes (ADR 0009: identity refreshes on `session.open`, so a
    /// remote-URL change re-groups the Checkout on the Client). Persists
    /// only when the identity actually changed.
    pub fn refresh_checkout_identity(&self, checkout_id: &str) -> Option<CheckoutRecord> {
        let path = {
            let by_id = self.checkout_by_id.lock();
            by_id.get(checkout_id).map(|rec| rec.path.clone())?
        };
        let identity = super::repository_identity::compute_identity(Path::new(&path));
        let changed = {
            let mut by_id = self.checkout_by_id.lock();
            let rec = by_id.get_mut(checkout_id)?;
            if rec.identity != identity {
                rec.identity = identity.clone();
                true
            } else {
                false
            }
        };
        if changed {
            let mut by_path = self.checkouts.lock();
            if let Some(rec) = self.checkout_by_id.lock().get(checkout_id).cloned() {
                by_path.insert(rec.path.clone(), rec);
            }
            self.persist_checkouts();
        }
        self.checkout_by_id.lock().get(checkout_id).cloned()
    }

    pub fn list_checkouts(&self) -> Vec<CheckoutRecord> {
        // Records persisted before identity existed (or still missing
        // one) get a lazy fill so pre-upgrade checkouts group too; the
        // git2 reads are local and the registry is small.
        let missing: Vec<(String, String)> = {
            let by_id = self.checkout_by_id.lock();
            by_id
                .values()
                .filter(|rec| rec.identity.is_none())
                .map(|rec| (rec.checkout_id.clone(), rec.path.clone()))
                .collect()
        };
        for (checkout_id, path) in missing {
            if let Some(identity) = super::repository_identity::compute_identity(Path::new(&path)) {
                let mut by_path = self.checkouts.lock();
                let mut by_id = self.checkout_by_id.lock();
                if let Some(rec) = by_id.get_mut(&checkout_id) {
                    if rec.identity.is_none() {
                        rec.identity = Some(identity);
                    }
                    let updated = rec.clone();
                    by_path.insert(updated.path.clone(), updated);
                }
                drop(by_id);
                drop(by_path);
                self.persist_checkouts();
            }
        }
        self.checkout_by_id.lock().values().cloned().collect()
    }

    // -- Session lifecycle ---------------------------------------------------

    fn session_dir(&self, session_id: &str) -> PathBuf {
        self.data_dir.join("sessions").join(session_id)
    }

    fn find_by_checkout_locked(
        sessions: &HashMap<String, SessionInner>,
        checkout_id: &str,
    ) -> Option<String> {
        sessions
            .values()
            .find(|s| s.tier1.checkout_id == checkout_id)
            .map(|s| s.tier1.session_id.clone())
    }

    /// `session.open`: resolve/create the Session for a Checkout (spec 03.2).
    /// One live Session per Checkout; a previously closed Tier-1 record is
    /// resurrected (accidental-close recovery) when within retention.
    pub fn open_session(&self, checkout_id: &str) -> Result<Tier1State, SessionError> {
        let mut sessions = self.sessions.lock();
        if let Some(sid) = Self::find_by_checkout_locked(&sessions, checkout_id) {
            let inner = sessions.get(&sid).expect("found");
            if !inner.tier1.is_closed() {
                return Ok(inner.tier1.clone());
            }
            // Closed within retention → resurrect Tier-1 as a fresh live run.
            let closed_secs = inner
                .tier1
                .closed_at
                .as_deref()
                .and_then(parse_iso_secs)
                .unwrap_or(0);
            if now_secs().saturating_sub(closed_secs) > CLOSED_SESSION_RETENTION_DAYS * 86_400 {
                sessions.remove(&sid);
            } else {
                let inner = sessions.get_mut(&sid).expect("found");
                inner.tier1.closed_at = None;
                inner.next_seq = inner.events_cache.last().map(|e| e.seq + 1).unwrap_or(1);
                let t = inner.tier1.clone();
                self.persist_tier1(&t);
                return Ok(t);
            }
        }
        // Try rehydrating a Tier-1 record left by a previous daemon run.
        if let Some(rec) = self.checkout_by_id.lock().get(checkout_id).cloned() {
            let _ = rec;
            if let Some(tier1) = self.load_tier1_for_checkout(checkout_id) {
                let sid = tier1.session_id.clone();
                let mut inner = SessionInner {
                    first_retained_seq: 1,
                    next_seq: 1,
                    presence: HashMap::new(),
                    buffers: HashMap::new(),
                    buffer_by_path: HashMap::new(),
                    approvals: HashMap::new(),
                    scrollback: HashMap::new(),
                    terminals: HashSet::new(),
                    running_ops: HashSet::new(),
                    tier1: tier1.clone(),
                    events_cache: Vec::new(),
                };
                inner.events_cache = self.load_events_tail(&sid);
                inner.first_retained_seq = inner.events_cache.first().map(|e| e.seq).unwrap_or(1);
                inner.next_seq = inner.events_cache.last().map(|e| e.seq + 1).unwrap_or(1);
                self.load_buffers(&mut inner, &sid);
                sessions.insert(sid, inner);
                return Ok(tier1);
            }
        }
        let tier1 = Tier1State {
            session_id: format!("session_{}", uuid::Uuid::new_v4()),
            checkout_id: checkout_id.to_string(),
            created_at: crate::mgp::utc_now_iso(),
            closed_at: None,
            ui: serde_json::json!({}),
            chat: serde_json::json!({}),
            ai: serde_json::json!({}),
            autofetch: serde_json::json!({}),
            bookmarks: serde_json::json!({}),
        };
        let inner = SessionInner {
            tier1: tier1.clone(),
            events_cache: Vec::new(),
            first_retained_seq: 1,
            next_seq: 1,
            presence: HashMap::new(),
            buffers: HashMap::new(),
            buffer_by_path: HashMap::new(),
            approvals: HashMap::new(),
            scrollback: HashMap::new(),
            terminals: HashSet::new(),
            running_ops: HashSet::new(),
        };
        self.persist_tier1(&tier1);
        sessions.insert(tier1.session_id.clone(), inner);
        Ok(tier1)
    }

    fn load_tier1_for_checkout(&self, checkout_id: &str) -> Option<Tier1State> {
        let root = self.data_dir.join("sessions");
        for entry in std::fs::read_dir(&root).ok()? {
            let entry = entry.ok()?;
            let session_json = entry.path().join("session.json");
            if let Ok(v) = read_json(&session_json) {
                if let Ok(t) = serde_json::from_value::<Tier1State>(v) {
                    if t.checkout_id == checkout_id && !t.is_closed() {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    fn load_events_tail(&self, session_id: &str) -> Vec<Event> {
        let path = self.session_dir(session_id).join("events.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let mut events: Vec<Event> = Vec::new();
        for line in text.lines() {
            match serde_json::from_str::<Event>(line) {
                Ok(e) => events.push(e),
                Err(_) => break, // corrupt trailing line: truncate at last valid seq (03.2)
            }
        }
        if events.len() > MAX_EVENTS_RETAINED {
            let skip = events.len() - MAX_EVENTS_RETAINED;
            events.drain(..skip);
        }
        events
    }

    fn load_buffers(&self, inner: &mut SessionInner, session_id: &str) {
        let dir = self.session_dir(session_id).join("buffers");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                if let Ok(v) = read_json(&entry.path()) {
                    if let Ok(mut rec) = serde_json::from_value::<BufferRecord>(v) {
                        // A reloaded buffer comes from a previous daemon
                        // run: its persisted lock holder is a stale live
                        // connection, so the restart releases the lock
                        // (the reconnecting owner re-acquires explicitly).
                        rec.lock_holder = None;
                        rec.lock_holder_name = None;
                        inner
                            .buffer_by_path
                            .insert(rec.path.clone(), rec.buffer_id.clone());
                        inner.buffers.insert(rec.buffer_id.clone(), rec);
                    }
                }
            }
        }
    }

    fn persist_tier1(&self, tier1: &Tier1State) {
        let path = self.session_dir(&tier1.session_id).join("session.json");
        if let Ok(v) = serde_json::to_value(tier1) {
            let _ = write_json_atomic(&path, &v, false);
        }
    }

    pub fn tier1(&self, session_id: &str) -> Option<Tier1State> {
        self.sessions
            .lock()
            .get(session_id)
            .map(|s| s.tier1.clone())
    }

    pub fn update_tier1(
        &self,
        session_id: &str,
        patch: serde_json::Value,
    ) -> Result<Tier1State, SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let obj = patch.as_object().ok_or(SessionError::Invalid(
            "tier1 patch must be an object".into(),
        ))?;
        if let Some(v) = obj.get("ui") {
            inner.tier1.ui = v.clone();
        }
        if let Some(v) = obj.get("chat") {
            inner.tier1.chat = v.clone();
        }
        if let Some(v) = obj.get("ai") {
            inner.tier1.ai = v.clone();
        }
        if let Some(v) = obj.get("autofetch") {
            inner.tier1.autofetch = v.clone();
        }
        if let Some(v) = obj.get("bookmarks") {
            inner.tier1.bookmarks = v.clone();
        }
        let t = inner.tier1.clone();
        self.persist_tier1(&t);
        Ok(t)
    }

    /// Close blockers for `session.close` refusal (spec 03.2).
    pub fn close_blockers(&self, session_id: &str) -> Vec<String> {
        let sessions = self.sessions.lock();
        let Some(inner) = sessions.get(session_id) else {
            return vec!["session_not_found".into()];
        };
        let mut blockers = Vec::new();
        if !inner.terminals.is_empty() {
            blockers.push(format!("terminals:{}", inner.terminals.len()));
        }
        if !inner.running_ops.is_empty() {
            blockers.push(format!("running_ops:{}", inner.running_ops.len()));
        }
        let pending = inner
            .approvals
            .values()
            .filter(|a| a.status.is_pending())
            .count();
        if pending > 0 {
            blockers.push(format!("pending_approvals:{pending}"));
        }
        let held_by_others = inner
            .buffers
            .values()
            .filter(|b| b.lock_holder.is_some())
            .count();
        if held_by_others > 0 {
            blockers.push(format!("editor_locks:{held_by_others}"));
        }
        blockers
    }

    pub fn close_session(&self, session_id: &str, force: bool) -> Result<(), SessionError> {
        let blockers = self.close_blockers(session_id);
        if !force && !blockers.is_empty() {
            return Err(SessionError::Busy(blockers));
        }
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        inner.terminals.clear();
        inner.running_ops.clear();
        inner.scrollback.clear();
        inner.presence.clear();
        for b in inner.buffers.values_mut() {
            b.lock_holder = None;
            b.lock_holder_name = None;
        }
        inner.tier1.closed_at = Some(crate::mgp::utc_now_iso());
        let t = inner.tier1.clone();
        // Delete the event log (Tier-2 ephemeral); Tier-1 retained 30 days.
        let log_path = self.session_dir(session_id).join("events.jsonl");
        let _ = std::fs::remove_file(&log_path);
        inner.events_cache.clear();
        inner.first_retained_seq = 1;
        drop(sessions);
        self.persist_tier1(&t);
        Ok(())
    }

    pub fn list_sessions(&self) -> Vec<SessionSummary> {
        let sessions = self.sessions.lock();
        sessions
            .values()
            .map(|s| SessionSummary {
                session_id: s.tier1.session_id.clone(),
                checkout_id: s.tier1.checkout_id.clone(),
                closed: s.tier1.is_closed(),
                presence: s.presence.values().cloned().collect(),
                terminals: s.terminals.len(),
                running_ops: s.running_ops.len(),
                last_seq: s.next_seq.saturating_sub(1),
            })
            .collect()
    }

    // -- Event log (spec 03.3/03.4) -------------------------------------------

    /// Append before broadcast (write-ahead). Returns the sequenced event.
    pub fn append_event(
        &self,
        session_id: &str,
        kind: &str,
        data: serde_json::Value,
    ) -> Result<Event, SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let event = Event {
            seq,
            ts: crate::mgp::utc_now_iso(),
            kind: kind.to_string(),
            session_id: Some(session_id.to_string()),
            data,
        };
        inner.events_cache.push(event.clone());
        // Retention: 20,000 events or 64 MiB (checked on disk length lazily
        // by count here; byte bound enforced at persist time via file size).
        if inner.events_cache.len() > MAX_EVENTS_RETAINED {
            let drop_n = inner.events_cache.len() - MAX_EVENTS_RETAINED;
            inner.events_cache.drain(..drop_n);
            inner.first_retained_seq = inner.events_cache.first().map(|e| e.seq).unwrap_or(seq);
        }
        self.append_events_disk(session_id, std::slice::from_ref(&event));
        Ok(event)
    }

    fn append_events_disk(&self, session_id: &str, events: &[Event]) {
        use std::io::Write;
        let dir = self.session_dir(session_id);
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let path = dir.join("events.jsonl");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            for e in events {
                if let Ok(line) = serde_json::to_string(e) {
                    let _ = writeln!(f, "{line}");
                }
            }
            // Byte-bound pruning: rewrite tail when the file outgrows 64MiB.
            // (Done from the file itself — callers hold the sessions lock.)
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() > MAX_EVENT_LOG_BYTES {
                    drop(f);
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        let lines: Vec<&str> = text.lines().collect();
                        // Keep roughly the last half by bytes.
                        let mut kept: Vec<&str> = Vec::new();
                        let mut bytes = 0u64;
                        for line in lines.iter().rev() {
                            bytes += line.len() as u64 + 1;
                            if bytes > MAX_EVENT_LOG_BYTES / 2 {
                                break;
                            }
                            kept.push(line);
                        }
                        kept.reverse();
                        let tmp = path.with_extension("jsonl.tmp");
                        let joined = kept.join("\n") + "\n";
                        if std::fs::write(&tmp, joined).is_ok() {
                            let _ = std::fs::rename(&tmp, &path);
                        }
                    }
                }
            }
        }
    }

    /// Replay `seq > after_seq`. `Err(ResumeGap)` when the cursor was pruned.
    pub fn resume(&self, session_id: &str, after_seq: u64) -> Result<Vec<Event>, SessionError> {
        let sessions = self.sessions.lock();
        let inner = sessions.get(session_id).ok_or(SessionError::NotFound)?;
        if after_seq + 1 < inner.first_retained_seq {
            return Err(SessionError::ResumeGap {
                oldest: inner.first_retained_seq,
            });
        }
        // Disk may hold more than the cache tail after a restart-rehydrate;
        // the cache is loaded with the retained tail at open, so serving
        // from it is exact.
        Ok(inner
            .events_cache
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect())
    }

    pub fn last_seq(&self, session_id: &str) -> Option<u64> {
        self.sessions
            .lock()
            .get(session_id)
            .map(|s| s.next_seq.saturating_sub(1))
    }

    // -- Presence & roles (spec 03.5) ----------------------------------------

    pub fn attach(
        &self,
        session_id: &str,
        entry: PresenceEntry,
    ) -> Result<PresenceEntry, SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        if inner.tier1.is_closed() {
            return Err(SessionError::Closed);
        }
        inner
            .presence
            .insert(entry.client_id.clone(), entry.clone());
        Ok(entry)
    }

    pub fn detach(&self, session_id: &str, client_id: &str) {
        if let Some(inner) = self.sessions.lock().get_mut(session_id) {
            inner.presence.remove(client_id);
            // Release this client's editor locks (spec 03.7).
            for b in inner.buffers.values_mut() {
                if b.lock_holder.as_deref() == Some(client_id) {
                    b.lock_holder = None;
                    b.lock_holder_name = None;
                }
            }
        }
    }

    pub fn presence(&self, session_id: &str) -> Vec<PresenceEntry> {
        self.sessions
            .lock()
            .get(session_id)
            .map(|s| s.presence.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Live terminal keys (`stream-{id}`) registered for a Session —
    /// used by session close to kill its PTY children (spec 03 §2).
    pub fn terminal_ids(&self, session_id: &str) -> Vec<String> {
        self.sessions
            .lock()
            .get(session_id)
            .map(|s| s.terminals.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn role_of(&self, session_id: &str, client_id: &str) -> Option<Role> {
        self.sessions
            .lock()
            .get(session_id)
            .and_then(|s| s.presence.get(client_id))
            .map(|e| e.role)
    }

    /// Observer may not mutate (spec 03.5). Drivers and unattached-but-paired
    /// callers (ops before attach) pass; the daemon calls this for mutating
    /// ops once the client is attached as Observer.
    pub fn assert_can_mutate(&self, session_id: &str, client_id: &str) -> Result<(), SessionError> {
        // Fail closed (spec 03.5): only an attached Driver may mutate.
        // Unattached callers are NOT implicitly trusted; the dispatch
        // gate exempts same-machine `mode=local` connections explicitly.
        match self.role_of(session_id, client_id) {
            Some(Role::Driver) => Ok(()),
            _ => Err(SessionError::ForbiddenRole),
        }
    }

    pub fn set_role(
        &self,
        session_id: &str,
        client_id: &str,
        role: Role,
    ) -> Result<(), SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let entry = inner
            .presence
            .get_mut(client_id)
            .ok_or(SessionError::NotFound)?;
        // Upgrade Observer→Driver in the same attachment is refused; the
        // client must reattach to regain Driver (spec 03.5).
        if entry.role == Role::Observer && role == Role::Driver {
            return Err(SessionError::ForbiddenRole);
        }
        entry.role = role;
        Ok(())
    }

    // -- Terminals / ops bookkeeping ------------------------------------------

    pub fn register_terminal(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<(), SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        if inner.terminals.len() >= MAX_TERMINALS_PER_SESSION
            && !inner.terminals.contains(terminal_id)
        {
            return Err(SessionError::Invalid(format!(
                "terminal cap per session ({MAX_TERMINALS_PER_SESSION})"
            )));
        }
        inner.terminals.insert(terminal_id.to_string());
        Ok(())
    }

    pub fn unregister_terminal(&self, session_id: &str, terminal_id: &str) {
        if let Some(inner) = self.sessions.lock().get_mut(session_id) {
            inner.terminals.remove(terminal_id);
            inner.scrollback.remove(terminal_id);
        }
    }

    pub fn append_scrollback(&self, session_id: &str, terminal_id: &str, chunk: &[u8]) {
        if let Some(inner) = self.sessions.lock().get_mut(session_id) {
            let buf = inner.scrollback.entry(terminal_id.to_string()).or_default();
            buf.extend_from_slice(chunk);
            if buf.len() > TERMINAL_SCROLLBACK_BYTES {
                let excess = buf.len() - TERMINAL_SCROLLBACK_BYTES;
                buf.drain(..excess);
            }
        }
    }

    pub fn scrollback(&self, session_id: &str, terminal_id: &str) -> Vec<u8> {
        self.sessions
            .lock()
            .get(session_id)
            .and_then(|s| s.scrollback.get(terminal_id).cloned())
            .unwrap_or_default()
    }

    pub fn op_started(&self, session_id: &str, op_id: &str) {
        if let Some(inner) = self.sessions.lock().get_mut(session_id) {
            inner.running_ops.insert(op_id.to_string());
        }
    }

    pub fn op_finished(&self, session_id: &str, op_id: &str) {
        if let Some(inner) = self.sessions.lock().get_mut(session_id) {
            inner.running_ops.remove(op_id);
        }
    }

    // -- Editor buffers & locks (spec 03.7) -----------------------------------

    pub fn buffer_for_path(&self, session_id: &str, path: &str) -> Option<BufferRecord> {
        let sessions = self.sessions.lock();
        let inner = sessions.get(session_id)?;
        let id = inner.buffer_by_path.get(path)?;
        inner.buffers.get(id).cloned()
    }

    /// Acquire the exclusive edit lock for a buffer (created on first use
    /// seeded with the current on-disk content + its hash as the base
    /// version, so a save without prior edits rewrites identical bytes
    /// rather than truncating the file).
    pub fn acquire_lock(
        &self,
        session_id: &str,
        path: &str,
        client_id: &str,
        client_name: &str,
        on_disk_sha256: &str,
        initial_content_b64: &str,
    ) -> Result<BufferRecord, SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let buffer_id = match inner.buffer_by_path.get(path).cloned() {
            Some(id) => id,
            None => {
                let id = format!("buffer_{}", uuid::Uuid::new_v4());
                inner.buffer_by_path.insert(path.to_string(), id.clone());
                inner.buffers.insert(
                    id.clone(),
                    BufferRecord {
                        buffer_id: id.clone(),
                        path: path.to_string(),
                        content_b64: initial_content_b64.to_string(),
                        base_sha256: on_disk_sha256.to_string(),
                        updated_by: client_id.to_string(),
                        updated_at: crate::mgp::utc_now_iso(),
                        lock_holder: None,
                        lock_holder_name: None,
                    },
                );
                id
            }
        };
        let buf = inner.buffers.get_mut(&buffer_id).expect("buffer");
        match &buf.lock_holder {
            None => {
                buf.lock_holder = Some(client_id.to_string());
                buf.lock_holder_name = Some(client_name.to_string());
                Ok(buf.clone())
            }
            Some(holder) if holder == client_id => Ok(buf.clone()),
            Some(holder) => Err(SessionError::EditorLocked {
                holder: holder.clone(),
                holder_name: buf.lock_holder_name.clone(),
            }),
        }
    }

    pub fn release_lock(
        &self,
        session_id: &str,
        buffer_id: &str,
        client_id: &str,
    ) -> Result<(), SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let buf = inner
            .buffers
            .get_mut(buffer_id)
            .ok_or(SessionError::NotFound)?;
        if buf.lock_holder.as_deref() == Some(client_id) {
            buf.lock_holder = None;
            buf.lock_holder_name = None;
        }
        Ok(())
    }

    /// Version-guarded buffer write: `current_disk_sha256` must equal the
    /// buffer's base version unless `force`.
    pub fn write_buffer(
        &self,
        session_id: &str,
        buffer_id: &str,
        client_id: &str,
        content_b64: &str,
        current_disk_sha256: &str,
        force: bool,
    ) -> Result<BufferRecord, SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let buf = inner
            .buffers
            .get_mut(buffer_id)
            .ok_or(SessionError::NotFound)?;
        if buf.lock_holder.as_deref() != Some(client_id) {
            return Err(SessionError::EditorLocked {
                holder: buf.lock_holder.clone().unwrap_or_default(),
                holder_name: buf.lock_holder_name.clone(),
            });
        }
        if !force && buf.base_sha256 != current_disk_sha256 {
            return Err(SessionError::BufferConflict {
                base: buf.base_sha256.clone(),
                current: current_disk_sha256.to_string(),
            });
        }
        buf.content_b64 = content_b64.to_string();
        buf.updated_by = client_id.to_string();
        buf.updated_at = crate::mgp::utc_now_iso();
        Ok(buf.clone())
    }

    pub fn mark_buffer_saved(&self, session_id: &str, buffer_id: &str, new_sha256: &str) {
        if let Some(inner) = self.sessions.lock().get_mut(session_id) {
            if let Some(buf) = inner.buffers.get_mut(buffer_id) {
                buf.base_sha256 = new_sha256.to_string();
            }
        }
    }

    pub fn persist_buffer(&self, session_id: &str, buffer_id: &str) {
        let record = {
            let sessions = self.sessions.lock();
            sessions
                .get(session_id)
                .and_then(|s| s.buffers.get(buffer_id).cloned())
        };
        if let Some(rec) = record {
            let path = self
                .session_dir(session_id)
                .join("buffers")
                .join(format!("{buffer_id}.json"));
            if let Ok(v) = serde_json::to_value(&rec) {
                let _ = write_json_atomic(&path, &v, false);
            }
        }
    }

    // -- Approvals (spec 03.6/07.5): first Driver answer wins ----------------

    pub fn raise_approval(
        &self,
        session_id: &str,
        run_id: &str,
        tool: &str,
        detail: serde_json::Value,
    ) -> Result<ApprovalRecord, SessionError> {
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        let rec = ApprovalRecord {
            approval_id: format!("approval_{}", uuid::Uuid::new_v4()),
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            tool: tool.to_string(),
            detail,
            status: ApprovalStatus::Pending,
            decided_by: None,
            decided_at: None,
        };
        inner.approvals.insert(rec.approval_id.clone(), rec.clone());
        self.persist_approvals_locked(session_id, inner);
        Ok(rec)
    }

    fn persist_approvals_locked(&self, session_id: &str, inner: &SessionInner) {
        let list: Vec<&ApprovalRecord> = inner.approvals.values().collect();
        if let Ok(v) = serde_json::to_value(list) {
            let path = self.session_dir(session_id).join("approvals.json");
            let _ = write_json_atomic(&path, &v, false);
        }
    }

    /// First Driver answer wins; Observers are refused; later answers are
    /// no-ops reporting the recorded decision.
    pub fn respond_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        client_id: &str,
        decision: &str,
    ) -> Result<ApprovalRecord, SessionError> {
        let decision_status = ApprovalStatus::from_decision(decision)?;
        let mut sessions = self.sessions.lock();
        let inner = sessions.get_mut(session_id).ok_or(SessionError::NotFound)?;
        // Approvals are answered by Drivers only (spec 03.6/07.5);
        // unattached callers cannot answer either (fail closed).
        match inner.presence.get(client_id).map(|e| e.role) {
            Some(Role::Driver) => {}
            _ => return Err(SessionError::ForbiddenRole),
        }
        let out = {
            let rec = inner
                .approvals
                .get_mut(approval_id)
                .ok_or(SessionError::NotFound)?;
            if !rec.status.is_pending() {
                return Ok(rec.clone());
            }
            rec.status = decision_status;
            rec.decided_by = Some(client_id.to_string());
            rec.decided_at = Some(crate::mgp::utc_now_iso());
            rec.clone()
        };
        self.persist_approvals_locked(session_id, inner);
        Ok(out)
    }

    pub fn pending_approvals(&self, session_id: &str) -> Vec<ApprovalRecord> {
        self.sessions
            .lock()
            .get(session_id)
            .map(|s| {
                s.approvals
                    .values()
                    .filter(|a| a.status.is_pending())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SessionError {
    #[error("session not found")]
    NotFound,
    #[error("session is closed")]
    Closed,
    #[error("session busy: {0:?}")]
    Busy(Vec<String>),
    #[error("resume gap: oldest retained seq is {oldest}")]
    ResumeGap { oldest: u64 },
    #[error("observer role cannot perform this action")]
    ForbiddenRole,
    #[error("buffer is locked by {holder_name:?} ({holder})")]
    EditorLocked {
        holder: String,
        holder_name: Option<String>,
    },
    #[error("buffer conflict: base {base} != current {current}")]
    BufferConflict { base: String, current: String },
    #[error("invalid: {0}")]
    Invalid(String),
}

impl SessionError {
    pub fn code(&self) -> &'static str {
        match self {
            SessionError::NotFound => "session_not_found",
            SessionError::Closed => "session_closed",
            SessionError::Busy(_) => "session_busy",
            SessionError::ResumeGap { .. } => "resume_gap",
            SessionError::ForbiddenRole => "forbidden_role",
            SessionError::EditorLocked { .. } => "editor_locked",
            SessionError::BufferConflict { .. } => "buffer_conflict",
            SessionError::Invalid(_) => "invalid",
        }
    }
}

pub fn file_sha256(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

fn parse_iso_secs(s: &str) -> Option<u64> {
    // "YYYY-MM-DDTHH:MM:SSZ" → epoch seconds (inverse of mgp::format_unix).
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let y = num(0, 4)?;
    let mo = num(5, 7)?;
    let d = num(8, 10)?;
    let h = num(11, 13)?;
    let mi = num(14, 16)?;
    let sec = num(17, 19)?;
    // days-from-civil (Hinnant)
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3_600 + mi * 60 + sec;
    u64::try_from(secs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(tag: &str) -> (SessionManager, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-sess-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (SessionManager::new(&dir), dir)
    }

    fn presence(id: &str, role: Role) -> PresenceEntry {
        PresenceEntry {
            client_id: id.into(),
            client_name: id.into(),
            role,
            attached_at: crate::mgp::utc_now_iso(),
            focused_path: None,
            transport: "test".into(),
        }
    }

    #[test]
    fn open_is_idempotent_per_checkout() {
        let (m, dir) = manager("idem");
        let co = m.register_checkout(Path::new("/tmp/repo-a"));
        let a = m.open_session(&co.checkout_id).unwrap();
        let b = m.open_session(&co.checkout_id).unwrap();
        assert_eq!(a.session_id, b.session_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Restart recovery (spec Q25): a fresh SessionManager over the
    /// same data dir (a daemon restart) resurrects the persisted
    /// Session AND its unsaved editor buffers, with stale edit locks
    /// released (holders were live connections of the old run).
    #[test]
    fn restart_restores_unsaved_buffers() {
        let (m1, dir) = manager("restart");
        let co = m1.register_checkout(Path::new("/tmp/repo-restart"));
        let s = m1.open_session(&co.checkout_id).unwrap();
        let buf = m1
            .acquire_lock(
                &s.session_id,
                "src/main.rs",
                "client-a",
                "Tester",
                "disksha",
                "b2xk",
            )
            .unwrap();
        m1.write_buffer(
            &s.session_id,
            &buf.buffer_id,
            "client-a",
            "bmV3IGNvbnRlbnQ=",
            "disksha",
            false,
        )
        .unwrap();
        // The daemon dispatch persists on every write (editor.writeBuffer).
        m1.persist_buffer(&s.session_id, &buf.buffer_id);
        drop(m1);

        // Daemon restart: fresh manager over the same data dir. The
        // checkout registry persisted, so re-registering resolves the
        // same checkout_id and open_session rehydrates Tier-1.
        let m2 = SessionManager::new(&dir);
        let co2 = m2.register_checkout(Path::new("/tmp/repo-restart"));
        assert_eq!(co2.checkout_id, co.checkout_id);
        let s2 = m2.open_session(&co2.checkout_id).unwrap();
        assert_eq!(s2.session_id, s.session_id);
        let restored = m2
            .buffer_for_path(&s.session_id, "src/main.rs")
            .expect("unsaved buffer restored after restart");
        assert_eq!(restored.content_b64, "bmV3IGNvbnRlbnQ=");
        assert_eq!(restored.base_sha256, "disksha");
        assert_eq!(
            restored.lock_holder, None,
            "restart must release the stale edit lock"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_log_resume_and_gap() {
        let (m, dir) = manager("resume");
        let co = m.register_checkout(Path::new("/tmp/repo-b"));
        let s = m.open_session(&co.checkout_id).unwrap();
        for i in 0..5 {
            m.append_event(&s.session_id, "op.progress", serde_json::json!({"i": i}))
                .unwrap();
        }
        let replay = m.resume(&s.session_id, 2).unwrap();
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[0].seq, 3);
        assert!(m.resume(&s.session_id, 0).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_gap_after_prune() {
        let (m, dir) = manager("gap");
        let co = m.register_checkout(Path::new("/tmp/repo-c"));
        let s = m.open_session(&co.checkout_id).unwrap();
        // Force the retention window small by appending past the cap is too
        // slow at 20k in a unit test on some CI; instead directly verify the
        // boundary logic via first_retained_seq manipulation through many
        // appends would be 20k writes — acceptable (<1s tmpfs).
        for _ in 0..(MAX_EVENTS_RETAINED + 10) {
            m.append_event(&s.session_id, "k", serde_json::json!({}))
                .unwrap();
        }
        let err = m.resume(&s.session_id, 1).unwrap_err();
        assert!(matches!(err, SessionError::ResumeGap { .. }), "{err:?}");
        assert_eq!(err.code(), "resume_gap");
        assert!(m.resume(&s.session_id, MAX_EVENTS_RETAINED as u64).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn observer_cannot_mutate_or_approve() {
        let (m, dir) = manager("observer");
        let co = m.register_checkout(Path::new("/tmp/repo-d"));
        let s = m.open_session(&co.checkout_id).unwrap();
        m.attach(&s.session_id, presence("drv", Role::Driver))
            .unwrap();
        m.attach(&s.session_id, presence("obs", Role::Observer))
            .unwrap();
        assert!(m.assert_can_mutate(&s.session_id, "obs").is_err());
        let ap = m
            .raise_approval(&s.session_id, "run-1", "bash", serde_json::json!({}))
            .unwrap();
        assert!(m
            .respond_approval(&s.session_id, &ap.approval_id, "obs", "allow-once")
            .is_err());
        let decided = m
            .respond_approval(&s.session_id, &ap.approval_id, "drv", "deny")
            .unwrap();
        assert_eq!(decided.status, ApprovalStatus::Deny);
        assert_eq!(decided.decided_by.as_deref(), Some("drv"));
        // First answer wins: a later Driver answer does not change it.
        m.attach(&s.session_id, presence("drv2", Role::Driver))
            .unwrap();
        let again = m
            .respond_approval(&s.session_id, &ap.approval_id, "drv2", "allow-once")
            .unwrap();
        assert_eq!(again.status, ApprovalStatus::Deny);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_sessions_wire_is_snake_case() {
        let (m, dir) = manager("summary");
        let co = m.register_checkout(Path::new("/tmp/repo-s"));
        let s = m.open_session(&co.checkout_id).unwrap();
        let list = m.list_sessions();
        assert_eq!(list.len(), 1);
        let v = serde_json::to_value(&list[0]).unwrap();
        assert_eq!(v["session_id"], s.session_id);
        assert_eq!(v["checkout_id"], co.checkout_id);
        assert_eq!(v["closed"], false);
        assert!(v.get("sessionId").is_none(), "wire keys stay snake_case");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_lock_and_hash_guard() {
        let (m, dir) = manager("editor");
        let co = m.register_checkout(Path::new("/tmp/repo-e"));
        let s = m.open_session(&co.checkout_id).unwrap();
        let buf = m
            .acquire_lock(
                &s.session_id,
                "src/main.rs",
                "drv",
                "Laptop",
                "hash-v1",
                "eA==",
            )
            .unwrap();
        assert_eq!(buf.content_b64, "eA==");
        // Second driver is refused with the holder named.
        let err = m
            .acquire_lock(
                &s.session_id,
                "src/main.rs",
                "drv2",
                "Other",
                "hash-v1",
                "eA==",
            )
            .unwrap_err();
        assert_eq!(err.code(), "editor_locked");
        // Stale base version conflicts (someone else saved meanwhile).
        let conflict = m
            .write_buffer(
                &s.session_id,
                &buf.buffer_id,
                "drv",
                "eA==",
                "hash-v2",
                false,
            )
            .unwrap_err();
        assert_eq!(conflict.code(), "buffer_conflict");
        // Matching base succeeds; detach releases the lock.
        m.write_buffer(
            &s.session_id,
            &buf.buffer_id,
            "drv",
            "eA==",
            "hash-v1",
            false,
        )
        .unwrap();
        m.detach(&s.session_id, "drv");
        let buf2 = m
            .acquire_lock(
                &s.session_id,
                "src/main.rs",
                "drv2",
                "Other",
                "hash-v2",
                "eA==",
            )
            .unwrap();
        assert_eq!(buf2.lock_holder.as_deref(), Some("drv2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_refuses_when_busy_unless_forced() {
        let (m, dir) = manager("close");
        let co = m.register_checkout(Path::new("/tmp/repo-f"));
        let s = m.open_session(&co.checkout_id).unwrap();
        m.register_terminal(&s.session_id, "term-1").unwrap();
        let err = m.close_session(&s.session_id, false).unwrap_err();
        assert_eq!(err.code(), "session_busy");
        m.close_session(&s.session_id, true).unwrap();
        // Reopen resurrects Tier-1 (same session id, closed_at cleared).
        let again = m.open_session(&co.checkout_id).unwrap();
        assert_eq!(again.session_id, s.session_id);
        assert!(!again.is_closed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier1_persists_across_manager_restart() {
        let (m, dir) = manager("persist");
        let co = m.register_checkout(Path::new("/tmp/repo-g"));
        let s = m.open_session(&co.checkout_id).unwrap();
        m.update_tier1(
            &s.session_id,
            serde_json::json!({"ui": {"tabs": ["/tmp/repo-g"]}}),
        )
        .unwrap();
        drop(m);
        let m2 = SessionManager::new(&dir);
        let co2 = m2.register_checkout(Path::new("/tmp/repo-g"));
        assert_eq!(co2.checkout_id, co.checkout_id);
        let s2 = m2.open_session(&co.checkout_id).unwrap();
        assert_eq!(s2.session_id, s.session_id);
        assert_eq!(s2.ui["tabs"][0], "/tmp/repo-g");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
