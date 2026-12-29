//! Repository-wide text search for the Search panel (VS Code-style).
//!
//! One-shot, cancellable and bounded: the local lane walks the worktree
//! with the same gitignore-aware parallel `ignore` walk as
//! [`crate::workspace::file_index_impl`] and matches each file with the
//! `regex` crate; the legacy SSH-device lane runs `git grep -n -z -I` and
//! maps its output through the same matcher/preview helpers; the paired
//! Host lane goes through the daemon's `repo_search` handler (which uses
//! the same local search body). All three lanes share the DTOs below.
//!
//! Bounds (contracts.md "repo_search"):
//! - files larger than [`MAX_FILE_BYTES`] and binary files (NUL in the
//!   first [`BINARY_SNIFF_BYTES`] bytes) are skipped;
//! - at most [`MAX_MATCHES_PER_FILE`] occurrences per file and
//!   [`MAX_TOTAL_MATCHES`] occurrences per search (`truncated: true`
//!   whenever something was dropped);
//! - each line is represented by a preview of at most
//!   [`PREVIEW_MAX_UNITS`] UTF-16 units (with context around the first
//!   match), with match `ranges` relative to that preview and the first
//!   match's `column`/`length` in the full line for open-at-line.
//!
//! Cancellation: the frontend sends a fresh `search_id` per request and
//! calls `repo_search_cancel(repo_id, search_id)` when a newer request
//! supersedes it. The registry lives in this module (process-global, so
//! Tauri commands and the Host daemon share the same semantics).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::engine::types::RepoId;
use crate::repo::RepoManager;
use crate::workspace::natural_cmp;

/// Files larger than this are not read (matches the ~2 MiB preview budget).
pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Global occurrence cap per search request.
pub(crate) const MAX_TOTAL_MATCHES: usize = 5000;
/// Per-file occurrence cap (a minified/boilerplate file cannot crowd out
/// every other file).
pub(crate) const MAX_MATCHES_PER_FILE: usize = 200;
/// Preview window per matching line, in UTF-16 code units.
pub(crate) const PREVIEW_MAX_UNITS: usize = 240;
/// Context kept before the first match in a cropped preview.
const CONTEXT_BEFORE_UNITS: usize = 40;
/// How many leading bytes are sniffed for a NUL byte to skip binaries.
const BINARY_SNIFF_BYTES: usize = 8192;

// -- IPC types (contracts.md "Commands (search)") ------------------------------

/// Query for `repo_search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchQuery {
    /// Literal text (default) or Rust-regex source when `regex` is set.
    pub pattern: String,
    #[serde(default)]
    pub case_sensitive: bool,
    /// Whole-word matching (`\b` boundaries; `-w` on the remote lane).
    #[serde(default)]
    pub whole_word: bool,
    #[serde(default)]
    pub regex: bool,
    /// Whitelist globs (gitignore syntax, `*` matches any path segment when
    /// the glob has no `/`). Empty = all non-ignored files.
    #[serde(default)]
    pub include: Vec<String>,
    /// Exclude globs (same syntax as `include`); applied after includes.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Highlight span inside [`SearchLineMatch::text`] (UTF-16 code units).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchRange {
    pub start: u32,
    pub end: u32,
}

/// One matching line of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchLineMatch {
    /// 1-based line number in the file.
    pub line: u32,
    /// Cropped preview text (no trailing newline / CR).
    pub text: String,
    /// Match spans relative to `text` (UTF-16 offsets). May omit matches
    /// that fall outside the crop of a very long line.
    pub ranges: Vec<SearchRange>,
    /// 0-based UTF-16 offset of the first match in the full line.
    pub column: u32,
    /// UTF-16 length of the first match.
    pub length: u32,
}

/// All matching lines of one file (same order as lines in the file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchFileResult {
    /// Repository-relative path, forward slashes.
    pub path: String,
    pub matches: Vec<SearchLineMatch>,
    /// Occurrences included for this file (capped like
    /// [`SearchResponse::total_matches`], which is the sum over files).
    /// Counts occurrences cropped out of long-line previews too, unlike
    /// the highlight ranges. `#[serde(default)]` keeps older daemon
    /// payloads (without the field) deserializable.
    #[serde(default)]
    pub match_count: u32,
}

/// `repo_search` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SearchResponse {
    /// Files with at least one match, natural-sorted by `path`.
    pub files: Vec<SearchFileResult>,
    /// Occurrences included in `files` (capped at [`MAX_TOTAL_MATCHES`]).
    pub total_matches: u32,
    /// Text files read by the local lane (0 on the remote lane, which
    /// delegates the walk to `git grep`).
    pub scanned_files: u32,
    /// True when a cap dropped matches (per-file, global, or unread tail).
    pub truncated: bool,
    /// True when the search was cancelled before finishing (partial results).
    pub cancelled: bool,
}

pub(crate) fn empty_response() -> SearchResponse {
    SearchResponse {
        files: Vec::new(),
        total_matches: 0,
        scanned_files: 0,
        truncated: false,
        cancelled: false,
    }
}

/// Tunable limits (tests inject small values to exercise caps).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SearchLimits {
    pub max_file_bytes: u64,
    pub max_total_matches: usize,
    pub max_matches_per_file: usize,
    pub preview_units: usize,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_FILE_BYTES,
            max_total_matches: MAX_TOTAL_MATCHES,
            max_matches_per_file: MAX_MATCHES_PER_FILE,
            preview_units: PREVIEW_MAX_UNITS,
        }
    }
}

// -- Matcher -------------------------------------------------------------------

/// Compiled search pattern shared by the local and remote lanes so both
/// agree on case folding / whole-word / regex semantics when computing
/// highlight ranges.
pub(crate) struct LineMatcher {
    regex: Regex,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl LineMatcher {
    pub(crate) fn build(query: &SearchQuery) -> Result<Self, String> {
        let raw = query.pattern.as_str();
        let source = if query.regex {
            if query.whole_word {
                format!(r"\b(?:{raw})\b")
            } else {
                raw.to_string()
            }
        } else {
            let escaped = regex::escape(raw);
            if query.whole_word {
                let starts_word = raw.chars().next().map(is_word_char).unwrap_or(false);
                let ends_word = raw.chars().last().map(is_word_char).unwrap_or(false);
                match (starts_word, ends_word) {
                    (true, true) => format!(r"\b(?:{escaped})\b"),
                    (true, false) => format!(r"\b(?:{escaped})"),
                    (false, true) => format!(r"(?:{escaped})\b"),
                    (false, false) => escaped,
                }
            } else {
                escaped
            }
        };
        let regex = RegexBuilder::new(&source)
            .case_insensitive(!query.case_sensitive)
            .size_limit(10 * 1024 * 1024)
            .build()
            .map_err(|e| format!("invalid search pattern: {e}"))?;
        Ok(Self { regex })
    }

    /// Non-empty matches on one line, as byte ranges (sorted, non-overlapping).
    pub(crate) fn matches<'a>(
        &'a self,
        line: &'a str,
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        self.regex
            .find_iter(line)
            .filter(|m| !m.is_empty())
            .map(|m| (m.start(), m.end()))
    }
}

// -- Line preview + UTF-16 offsets ---------------------------------------------

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Slice `line` to the UTF-16 window `[start, end)` at char boundaries,
/// returning `(slice, actual_start_utf16, actual_end_utf16)`.
fn slice_utf16(line: &str, start: usize, end: usize) -> (&str, usize, usize) {
    if line.is_empty() {
        return ("", 0, 0);
    }
    let mut acc = 0usize;
    let mut byte_start: Option<usize> = None;
    let mut byte_end = line.len();
    let mut actual_start = 0usize;
    let mut actual_end = 0usize;
    for (b, ch) in line.char_indices() {
        let c_start = acc;
        let c_end = acc + ch.len_utf16();
        if byte_start.is_none() && c_end > start {
            byte_start = Some(b);
            actual_start = c_start;
        }
        if byte_start.is_some() && c_start < end {
            byte_end = b + ch.len_utf8();
            actual_end = c_end;
        }
        acc = c_end;
        if byte_start.is_some() && acc >= end {
            break;
        }
    }
    match byte_start {
        Some(bs) => (&line[bs..byte_end], actual_start, actual_end),
        None => ("", utf16_len(line), utf16_len(line)),
    }
}

/// Build one [`SearchLineMatch`] from a line (already stripped of `\r\n`)
/// and its byte-range matches. Returns `(record, occurrences)` where
/// `occurrences == byte_matches.len()` (zero-length matches are not
/// included in `byte_matches`).
pub(crate) fn build_line_record(
    line_no: u32,
    line: &str,
    byte_matches: &[(usize, usize)],
    preview_units: usize,
) -> (SearchLineMatch, usize) {
    let occurrences = byte_matches.len();
    let window = preview_units.max(1);
    let (start, end) = byte_matches.first().copied().unwrap_or_default();
    let first_start = utf16_len(&line[..start]);
    let match_len = utf16_len(&line[start..end]);
    let first_end = first_start + match_len;
    // A UTF-16 unit accounts for at most three UTF-8 bytes. Once we
    // know the tail exceeds a window, only the presence of a suffix
    // matters, so avoid counting the rest of a long generated line.
    // Allow one extra unit for rounding a surrogate pair outward,
    // plus one to distinguish a cropped suffix from the end of line.
    let tail = &line[end..];
    let line_len = first_end
        + if tail.len() > window.saturating_add(1).saturating_mul(3) {
            window + 2
        } else {
            utf16_len(tail)
        };

    let (win_start, win_end) = if line_len <= window {
        (0, line_len)
    } else if match_len >= window {
        (
            first_start.min(line_len),
            (first_start + window).min(line_len),
        )
    } else {
        let mut start = first_start.saturating_sub(CONTEXT_BEFORE_UNITS.min(window));
        let mut end = start + window;
        if end > line_len {
            end = line_len;
            start = end.saturating_sub(window);
        }
        if start > first_start {
            start = first_start;
        }
        if end < first_end {
            end = first_end.min(line_len);
            start = end.saturating_sub(window).min(start);
        }
        (start, end)
    };

    let (mut slice, actual_start, mut actual_end) = if line_len <= window {
        (line, 0, line_len)
    } else {
        slice_utf16(line, win_start, win_end)
    };
    let prefix = if actual_start > 0 { "…" } else { "" };
    let mut suffix = if actual_end < line_len { "…" } else { "" };
    let prefix_units = if prefix.is_empty() { 0 } else { 1 };
    let mut suffix_units = if suffix.is_empty() { 0 } else { 1 };
    // Ellipses count toward the preview budget, and `slice_utf16` rounds
    // the window outward to char boundaries, so shrink the slice from the
    // end (the window is built around the first match, which stays intact
    // unless the budget is degenerate) to keep the rendered text within
    // `window` UTF-16 units.
    if prefix_units + suffix_units > window {
        suffix = "";
        suffix_units = 0;
    }
    let budget = window.saturating_sub(prefix_units + suffix_units);
    while actual_end - actual_start > budget {
        let Some(ch) = slice.chars().next_back() else {
            break;
        };
        slice = &slice[..slice.len() - ch.len_utf8()];
        actual_end -= ch.len_utf16();
    }
    let text = [prefix, slice, suffix].concat();

    // Matches are ordered and disjoint. Convert only visible offsets,
    // counting each gap once and reusing the first match's coordinates.
    let mut ranges = Vec::with_capacity(occurrences.min(slice.len()));
    let mut prev_byte = end;
    let mut prev_units = first_end;
    for (i, &(s, e)) in byte_matches.iter().enumerate() {
        let (rs, re) = if i == 0 {
            (first_start, first_end)
        } else {
            if prev_units >= actual_end || s - prev_byte > (actual_end - prev_units) * 3 {
                break;
            }
            let rs = prev_units + utf16_len(&line[prev_byte..s]);
            if rs >= actual_end {
                break;
            }
            let re = rs + utf16_len(&line[s..e]);
            prev_byte = e;
            prev_units = re;
            (rs, re)
        };
        if re <= actual_start || rs >= actual_end {
            continue;
        }
        let s = rs.max(actual_start) - actual_start + prefix_units;
        let e = re.min(actual_end) - actual_start + prefix_units;
        if e > s {
            ranges.push(SearchRange {
                start: s as u32,
                end: e as u32,
            });
        }
    }

    (
        SearchLineMatch {
            line: line_no,
            text,
            ranges,
            column: first_start.min(u32::MAX as usize) as u32,
            length: match_len.min(u32::MAX as usize) as u32,
        },
        occurrences,
    )
}

// -- Cancellation registry -----------------------------------------------------

/// Process-global in-flight search tokens keyed by `"{repo_id}:{search_id}"`.
#[derive(Default)]
pub struct SearchRegistry {
    active: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl SearchRegistry {
    pub fn begin(self: &Arc<Self>, key: &str) -> SearchGuard {
        let token = Arc::new(AtomicBool::new(false));
        self.active.lock().insert(key.to_string(), token.clone());
        SearchGuard {
            registry: Arc::clone(self),
            key: key.to_string(),
            token,
        }
    }

    pub fn cancel(&self, key: &str) -> bool {
        match self.active.lock().get(key) {
            Some(token) => {
                token.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }
}

/// Unregisters the search token on drop (including after completion).
pub struct SearchGuard {
    registry: Arc<SearchRegistry>,
    key: String,
    token: Arc<AtomicBool>,
}

impl SearchGuard {
    pub fn token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.token)
    }
}

impl Drop for SearchGuard {
    fn drop(&mut self) {
        let mut active = self.registry.active.lock();
        if let Some(current) = active.get(&self.key) {
            if Arc::ptr_eq(current, &self.token) {
                active.remove(&self.key);
            }
        }
    }
}

pub fn global_registry() -> &'static Arc<SearchRegistry> {
    static REGISTRY: OnceLock<Arc<SearchRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(SearchRegistry::default()))
}

/// Registry key for a search id given plain repo-id text (the daemon
/// dispatch holds `&str`, not [`RepoId`]).
pub(crate) fn search_key_str(repo_id: &str, search_id: &str) -> String {
    format!("{repo_id}:{search_id}")
}

pub(crate) fn search_key(repo_id: &RepoId, search_id: &str) -> String {
    search_key_str(&repo_id.0, search_id)
}

/// Build the gitignore-style include/exclude overrides for the local walk.
/// The remote lane calls this with a dummy root only to validate globs
/// (same rejection errors the local lane surfaces); the pathspec
/// translation lives in `remote::workspace`.
pub(crate) fn build_search_overrides(
    root: &Path,
    query: &SearchQuery,
) -> Result<Option<ignore::overrides::Override>, String> {
    let include: Vec<&str> = query
        .include
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let exclude: Vec<&str> = query
        .exclude
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if include.is_empty() && exclude.is_empty() {
        return Ok(None);
    }
    let mut overrides = ignore::overrides::OverrideBuilder::new(root);
    for pat in &include {
        overrides
            .add(pat)
            .map_err(|e| format!("invalid include glob `{pat}`: {e}"))?;
    }
    for pat in &exclude {
        let negated = format!("!{pat}");
        overrides
            .add(&negated)
            .map_err(|e| format!("invalid exclude glob `{pat}`: {e}"))?;
    }
    overrides
        .build()
        .map_err(|e| format!("invalid search globs: {e}"))
        .map(Some)
}

// -- Local search --------------------------------------------------------------

struct SharedResults {
    files: Vec<SearchFileResult>,
    total_matches: usize,
    scanned_files: usize,
    truncated: bool,
}

/// Local worktree search (bounded by [`SearchLimits::default`]).
pub(crate) fn search_impl(
    root: &Path,
    query: &SearchQuery,
    cancel: &AtomicBool,
) -> Result<SearchResponse, String> {
    search_impl_with_limits(root, query, cancel, SearchLimits::default())
}

/// Cap-injectable search body (tests pass small limits).
pub(crate) fn search_impl_with_limits(
    root: &Path,
    query: &SearchQuery,
    cancel: &AtomicBool,
    limits: SearchLimits,
) -> Result<SearchResponse, String> {
    if query.pattern.is_empty() {
        return Ok(empty_response());
    }
    let matcher = Arc::new(LineMatcher::build(query)?);
    if !root.is_dir() {
        return Err("workdir is not a directory".to_string());
    }

    let mut builder = ignore::WalkBuilder::new(root);
    builder.hidden(false).require_git(false);
    builder.filter_entry(|entry| entry.file_name() != ".git");

    if let Some(overrides) = build_search_overrides(root, query)? {
        builder.overrides(overrides);
    }

    let root_arc = Arc::new(root.to_path_buf());
    let shared = Arc::new(Mutex::new(SharedResults {
        files: Vec::new(),
        total_matches: 0,
        scanned_files: 0,
        truncated: false,
    }));
    let total_claimed = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let walker = builder.build_parallel();
    {
        let matcher = Arc::clone(&matcher);
        let root_arc = Arc::clone(&root_arc);
        let shared = Arc::clone(&shared);
        let total_claimed = Arc::clone(&total_claimed);
        let stop = Arc::clone(&stop);
        walker.run(move || {
            let matcher = Arc::clone(&matcher);
            let root_arc = Arc::clone(&root_arc);
            let shared = Arc::clone(&shared);
            let total_claimed = Arc::clone(&total_claimed);
            let stop = Arc::clone(&stop);
            let mut included = Vec::new();
            Box::new(move |entry| {
                if stop.load(Ordering::Relaxed) {
                    return ignore::WalkState::Quit;
                }
                if cancel.load(Ordering::Relaxed) {
                    stop.store(true, Ordering::Relaxed);
                    return ignore::WalkState::Quit;
                }
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => {
                        // Unreadable tail: report truncation instead of
                        // silently pretending the walk was complete.
                        shared.lock().truncated = true;
                        return ignore::WalkState::Continue;
                    }
                };
                if entry.depth() == 0 {
                    return ignore::WalkState::Continue;
                }
                let Some(ft) = entry.file_type() else {
                    return ignore::WalkState::Continue;
                };
                if !ft.is_file() {
                    // Directories, symlinks (never followed) and special files.
                    return ignore::WalkState::Continue;
                }
                let rel = match entry.path().strip_prefix(root_arc.as_path()) {
                    Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
                    Err(_) => {
                        shared.lock().truncated = true;
                        return ignore::WalkState::Continue;
                    }
                };
                if rel.is_empty() {
                    return ignore::WalkState::Continue;
                }
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(_) => {
                        shared.lock().truncated = true;
                        return ignore::WalkState::Continue;
                    }
                };
                if meta.len() == 0 || meta.len() > limits.max_file_bytes {
                    return ignore::WalkState::Continue;
                }
                let bytes = match std::fs::read(entry.path()) {
                    Ok(b) => b,
                    Err(_) => {
                        shared.lock().truncated = true;
                        return ignore::WalkState::Continue;
                    }
                };
                if bytes.is_empty() || bytes.len() as u64 > limits.max_file_bytes {
                    return ignore::WalkState::Continue;
                }
                if bytes.iter().take(BINARY_SNIFF_BYTES).any(|&b| b == 0) {
                    return ignore::WalkState::Continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                shared.lock().scanned_files += 1;

                let mut file_records: Vec<SearchLineMatch> = Vec::new();
                let mut file_occurrences = 0usize;
                let mut hit_file_cap = false;
                let mut hit_total_cap = false;

                for (idx, raw_line) in text.split('\n').enumerate() {
                    if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                    if line.is_empty() {
                        continue;
                    }
                    included.clear();
                    for m in matcher.matches(line) {
                        if file_occurrences >= limits.max_matches_per_file {
                            hit_file_cap = true;
                            break;
                        }
                        let claim = total_claimed.fetch_add(1, Ordering::Relaxed);
                        if claim >= limits.max_total_matches {
                            hit_total_cap = true;
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        included.push(m);
                        file_occurrences += 1;
                    }
                    if !included.is_empty() {
                        let (record, _) = build_line_record(
                            (idx + 1) as u32,
                            line,
                            &included,
                            limits.preview_units,
                        );
                        file_records.push(record);
                    }
                    if hit_file_cap || hit_total_cap {
                        break;
                    }
                }

                if file_occurrences > 0 {
                    let mut guard = shared.lock();
                    if hit_file_cap {
                        guard.truncated = true;
                    }
                    if hit_total_cap {
                        guard.truncated = true;
                    }
                    guard.files.push(SearchFileResult {
                        path: rel,
                        matches: file_records,
                        match_count: file_occurrences.min(u32::MAX as usize) as u32,
                    });
                    guard.total_matches += file_occurrences;
                } else if hit_file_cap || hit_total_cap {
                    // Caps are only flagged when a match existed past them,
                    // so this branch is defensive (file_occurrences > 0 when
                    // hit_file_cap fired, but keep the flag honest).
                    shared.lock().truncated = true;
                }
                ignore::WalkState::Continue
            })
        });
    }

    let mut out = shared.lock();
    out.files.sort_by(|a, b| natural_cmp(&a.path, &b.path));
    let cancelled = cancel.load(Ordering::Relaxed);
    Ok(SearchResponse {
        files: std::mem::take(&mut out.files),
        total_matches: out.total_matches.min(u32::MAX as usize) as u32,
        scanned_files: out.scanned_files.min(u32::MAX as usize) as u32,
        truncated: out.truncated,
        cancelled,
    })
}

// -- Tauri commands ------------------------------------------------------------

/// Repository-wide text search (contracts.md). Returns partial results
/// with `cancelled: true` when superseded/cancelled.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_search(
    repo_id: RepoId,
    search_id: String,
    query: SearchQuery,
    state: tauri::State<'_, RepoManager>,
) -> Result<SearchResponse, String> {
    let handle = state
        .get(&repo_id)
        .ok_or_else(|| format!("repo not open: {}", repo_id.0))?;
    let guard = global_registry().begin(&search_key(&repo_id, &search_id));
    if let Some(remote) = handle.remote() {
        let ws = remote.workspace();
        let (_op_id, rx) = handle.ops().enqueue_read_lane("repo_search", move |_ctx| {
            let token = guard.token();
            ws.search(&query, &token)
        });
        return rx
            .await
            .map_err(|_| "op queue closed before completion".to_string())?;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let token = guard.token();
        search_impl(&root, &query, &token)
    })
    .await
    .map_err(|e| format!("search task failed: {e}"))?
}

/// Cancels an in-flight `repo_search` by id. Returns whether a live search
/// was found (remote/daemon lanes may have already finished — best effort).
#[tauri::command(rename_all = "snake_case")]
pub fn repo_search_cancel(repo_id: RepoId, search_id: String) -> Result<bool, String> {
    Ok(global_registry().cancel(&search_key(&repo_id, &search_id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mygitui-search-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    fn put(root: &Path, rel: &str, content: &[u8]) {
        let full = root.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }

    fn query(pattern: &str) -> SearchQuery {
        SearchQuery {
            pattern: pattern.to_string(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            include: Vec::new(),
            exclude: Vec::new(),
        }
    }

    fn run(root: &Path, q: &SearchQuery) -> SearchResponse {
        search_impl(root, q, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn empty_pattern_returns_empty_without_error() {
        let root = temp_root("empty");
        put(&root, "a.txt", b"needle\n");
        let resp = run(&root, &query(""));
        assert!(resp.files.is_empty());
        assert_eq!(resp.total_matches, 0);
        assert!(!resp.truncated);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn literal_case_insensitive_and_ranges() {
        let root = temp_root("literal");
        put(
            &root,
            "src/a.ts",
            b"const Needle = 1;\nno match\nneedle needle\n",
        );
        let resp = run(&root, &query("needle"));
        assert_eq!(resp.files.len(), 1);
        let file = &resp.files[0];
        assert_eq!(file.path, "src/a.ts");
        assert_eq!(file.matches.len(), 2);
        assert_eq!(file.matches[0].line, 1);
        assert_eq!(file.matches[0].column, 6);
        assert_eq!(file.matches[0].length, 6);
        assert_eq!(
            file.matches[0].ranges,
            vec![SearchRange { start: 6, end: 12 }]
        );
        assert_eq!(file.matches[1].line, 3);
        assert_eq!(file.matches[1].ranges.len(), 2);
        assert_eq!(resp.total_matches, 3);
        assert_eq!(resp.scanned_files, 1);
        assert!(!resp.truncated);

        let mut cs = query("Needle");
        cs.case_sensitive = true;
        let resp = run(&root, &cs);
        assert_eq!(resp.total_matches, 1);
        assert_eq!(resp.files[0].matches[0].line, 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn whole_word_and_regex_modes() {
        let root = temp_root("modes");
        put(&root, "a.txt", b"cat scatter cat2 cat\n");
        let mut q = query("cat");
        q.whole_word = true;
        let resp = run(&root, &q);
        assert_eq!(resp.total_matches, 2);
        assert_eq!(resp.files[0].matches[0].ranges.len(), 2);

        let mut q = query(r"c\w+t");
        q.regex = true;
        let resp = run(&root, &q);
        assert_eq!(resp.total_matches, 4);

        // Whole-word wrapping must not break ^/$ anchors in the pattern.
        let mut q = query("^cat");
        q.regex = true;
        q.whole_word = true;
        let resp = run(&root, &q);
        assert_eq!(resp.total_matches, 1);

        let mut q = query("cat$");
        q.regex = true;
        q.whole_word = true;
        let resp = run(&root, &q);
        assert_eq!(resp.total_matches, 1);

        let mut q = query("(unclosed");
        q.regex = true;
        let err = search_impl(&root, &q, &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("invalid search pattern"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zero_length_regex_matches_are_skipped() {
        let root = temp_root("zerolen");
        put(&root, "a.txt", b"baa b\n");
        let mut q = query("a*");
        q.regex = true;
        let resp = run(&root, &q);
        assert_eq!(resp.files.len(), 1);
        assert_eq!(resp.total_matches, 1);
        assert_eq!(
            resp.files[0].matches[0].ranges,
            vec![SearchRange { start: 1, end: 3 }]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_gitignored_binary_large_and_git_internals() {
        let root = temp_root("skip");
        put(&root, ".gitignore", b"ignored.txt\n");
        put(&root, "ignored.txt", b"needle\n");
        put(&root, "bin.dat", b"needle\0more needle\n");
        put(&root, "big.txt", b"needle\nneedle\nneedle\n");
        put(&root, ".git/config", b"needle\n");
        put(&root, "keep.txt", b"needle\n");
        let limits = SearchLimits {
            max_file_bytes: 20, // big.txt is larger; keep.txt + bin.dat fit
            ..Default::default()
        };
        let resp =
            search_impl_with_limits(&root, &query("needle"), &AtomicBool::new(false), limits)
                .unwrap();
        let paths: Vec<&str> = resp.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["keep.txt"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn include_and_exclude_globs() {
        let root = temp_root("globs");
        put(&root, "a.ts", b"needle\n");
        put(&root, "src/b.ts", b"needle\n");
        put(&root, "src/c.md", b"needle\n");
        put(&root, "docs/d.ts", b"needle\n");

        let mut q = query("needle");
        q.include = vec!["*.ts".to_string()];
        let resp = run(&root, &q);
        let paths: Vec<&str> = resp.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.ts", "docs/d.ts", "src/b.ts"]);

        q.exclude = vec!["src/**".to_string()];
        let resp = run(&root, &q);
        let paths: Vec<&str> = resp.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.ts", "docs/d.ts"]);

        let mut q = query("needle");
        q.exclude = vec!["docs/**".to_string()];
        let resp = run(&root, &q);
        let paths: Vec<&str> = resp.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.ts", "src/b.ts", "src/c.md"]);

        let mut bad = query("needle");
        bad.include = vec!["[unclosed".to_string()];
        assert!(search_impl(&root, &bad, &AtomicBool::new(false)).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn caps_per_file_global_and_natural_sort() {
        let root = temp_root("caps");
        put(
            &root,
            "f10.txt",
            b"needle\nneedle\nneedle\nneedle\nneedle\n",
        );
        put(&root, "f2.txt", b"needle needle needle\n");
        let limits = SearchLimits {
            max_file_bytes: MAX_FILE_BYTES,
            max_total_matches: 10,
            max_matches_per_file: 4,
            preview_units: PREVIEW_MAX_UNITS,
        };
        let resp =
            search_impl_with_limits(&root, &query("needle"), &AtomicBool::new(false), limits)
                .unwrap();
        let paths: Vec<&str> = resp.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["f2.txt", "f10.txt"]);
        assert_eq!(resp.total_matches, 7);
        assert!(resp.truncated);
        assert_eq!(resp.files[0].matches[0].ranges.len(), 3);
        assert_eq!(resp.files[0].match_count, 3);
        assert_eq!(resp.files[1].matches.len(), 4);
        assert_eq!(resp.files[1].match_count, 4);
        let _ = fs::remove_dir_all(&root);

        // Total cap stops further matches.
        let root = temp_root("total-cap");
        put(&root, "a.txt", b"needle needle needle\n");
        let limits = SearchLimits {
            max_file_bytes: MAX_FILE_BYTES,
            max_total_matches: 2,
            max_matches_per_file: 200,
            preview_units: PREVIEW_MAX_UNITS,
        };
        let resp =
            search_impl_with_limits(&root, &query("needle"), &AtomicBool::new(false), limits)
                .unwrap();
        assert_eq!(resp.total_matches, 2);
        assert!(resp.truncated);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dense_line_only_truncates_when_an_extra_match_exists() {
        let root = temp_root("dense");
        for n in [MAX_MATCHES_PER_FILE, MAX_FILE_BYTES as usize] {
            put(&root, "dense.txt", &vec![b'x'; n]);
            let resp = run(&root, &query("x"));
            assert_eq!(resp.truncated, n > MAX_MATCHES_PER_FILE);
            assert_eq!(resp.total_matches as usize, MAX_MATCHES_PER_FILE);
            let record = &resp.files[0].matches[0];
            assert_eq!(record.ranges.len(), MAX_MATCHES_PER_FILE);
            assert_eq!(record.text.ends_with('…'), resp.truncated);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn preview_maps_unicode_gaps_and_counts_offscreen_matches() {
        let line = format!("😀x界😀x{}x", "界".repeat(1000));
        let matcher = LineMatcher::build(&query("x")).unwrap();
        let found: Vec<_> = matcher.matches(&line).collect();
        let (record, count) = build_line_record(1, &line, &found, 9);
        assert_eq!(count, 3);
        assert_eq!(record.text, "😀x界😀x界…");
        assert_eq!(
            record.ranges,
            [
                SearchRange { start: 2, end: 3 },
                SearchRange { start: 6, end: 7 },
            ]
        );
    }

    #[test]
    fn crlf_utf16_offsets_and_preview_crop() {
        let root = temp_root("utf16");
        // Emoji is 2 UTF-16 units; match starts after it.
        put(&root, "a.txt", "x😀needle z\r\n".as_bytes());
        let resp = run(&root, &query("needle"));
        let m = &resp.files[0].matches[0];
        assert_eq!(m.line, 1);
        assert_eq!(m.text, "x😀needle z");
        assert_eq!(m.column, 3);
        assert_eq!(m.length, 6);
        assert_eq!(m.ranges, vec![SearchRange { start: 3, end: 9 }]);
        let _ = fs::remove_dir_all(&root);

        // Long line: preview crops with ellipsis and offsets stay in text.
        let root = temp_root("crop");
        let line = format!("{}needle{}", "a".repeat(300), "b".repeat(300));
        put(&root, "long.txt", format!("{line}\n").as_bytes());
        let resp = run(&root, &query("needle"));
        let m = &resp.files[0].matches[0];
        assert_eq!(m.column, 300);
        assert_eq!(m.length, 6);
        assert!(m.text.starts_with('…'));
        assert!(m.text.ends_with('…'));
        assert!(m.ranges.len() == 1);
        let r = m.ranges[0];
        let units: Vec<u16> = m.text.encode_utf16().collect();
        assert!(
            units.len() <= PREVIEW_MAX_UNITS,
            "preview is {} UTF-16 units, budget {PREVIEW_MAX_UNITS}",
            units.len()
        );
        let highlighted: String =
            String::from_utf16_lossy(&units[r.start as usize..r.end as usize]);
        assert_eq!(highlighted, "needle");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preview_budget_holds_at_surrogate_boundaries() {
        // Window edges landing inside a surrogate pair must not push the
        // preview (ellipses included) over the UTF-16 budget.
        let root = temp_root("crop-emoji");
        let line = format!("{}needle{}", "😀".repeat(150), "😀".repeat(150));
        put(&root, "emoji.txt", format!("{line}\n").as_bytes());
        let resp = run(&root, &query("needle"));
        let m = &resp.files[0].matches[0];
        assert_eq!(m.column, 300);
        let units: Vec<u16> = m.text.encode_utf16().collect();
        assert!(
            units.len() <= PREVIEW_MAX_UNITS,
            "preview is {} UTF-16 units, budget {PREVIEW_MAX_UNITS}",
            units.len()
        );
        assert_eq!(m.ranges.len(), 1);
        let r = m.ranges[0];
        let highlighted: String =
            String::from_utf16_lossy(&units[r.start as usize..r.end as usize]);
        assert_eq!(highlighted, "needle");

        // Match at the very end: prefix ellipsis only, still within budget.
        let line = format!("{}needle", "a".repeat(300));
        put(&root, "tail.txt", format!("{line}\n").as_bytes());
        let resp = run(&root, &query("needle"));
        let m = resp
            .files
            .iter()
            .find(|f| f.path == "tail.txt")
            .unwrap()
            .matches[0]
            .clone();
        assert!(m.text.starts_with('…'));
        assert!(!m.text.ends_with('…'));
        assert!(m.text.encode_utf16().count() <= PREVIEW_MAX_UNITS);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_search_overrides_validates_globs() {
        let mut q = query("needle");
        q.exclude = vec!["[unclosed".to_string()];
        let err = build_search_overrides(Path::new("."), &q).unwrap_err();
        assert!(err.contains("invalid exclude glob"), "{err}");

        q = query("needle");
        q.include = vec!["*.{ts,tsx}".to_string()];
        assert!(build_search_overrides(Path::new("."), &q).is_ok());
    }

    #[test]
    fn cancellation_returns_partial_with_flag() {
        let root = temp_root("cancel");
        put(&root, "a.txt", b"needle\n");
        let cancel = AtomicBool::new(true);
        let resp = search_impl(&root, &query("needle"), &cancel).unwrap();
        assert!(resp.cancelled);
        assert!(resp.files.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_begin_cancel_and_cleanup() {
        let registry = Arc::new(SearchRegistry::default());
        let guard = registry.begin("r1:s1");
        let token = guard.token();
        assert!(!token.load(Ordering::Relaxed));
        assert!(registry.cancel("r1:s1"));
        assert!(token.load(Ordering::Relaxed));
        assert!(!registry.cancel("r1:nope"));
        drop(guard);
        assert!(!registry.cancel("r1:s1"));
    }
}
