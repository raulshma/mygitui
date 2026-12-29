//! Line/hunk-granular staging core (lane C1).
//!
//! Builds a minimal unified-diff patch for a selected subset of one file's
//! hunks (or of the +/- lines inside those hunks) and applies it to the index
//! with `Repository::apply(.., ApplyLocation::Index)` — the libgit2 equivalent
//! of `git apply --cached`. The worktree is never touched.
//!
//! Directions:
//! * stage   — source diff is index→workdir (preimage = index, postimage =
//!   workdir), so applying moves the selected changes INTO the index.
//! * unstage — source diff is HEAD-tree→index (preimage = HEAD, postimage =
//!   index). The output patch lines are reversed (origins and old/new numbers
//!   swapped) so the preimage becomes the index content and applying moves
//!   the index back toward HEAD for just that subset.
//!
//! Line-selection semantics (the `git add -p` model our diff viewer follows):
//! * context lines are always kept;
//! * a `+` line is kept iff its new-side line number falls inside one of the
//!   requested ranges;
//! * a `-` line is kept iff the insertion run it is paired with (the `+` run
//!   immediately following its deletion run) has at least one kept line —
//!   this stages replacement edits as a unit;
//! * a pure deletion run (no following `+` run) is kept iff the new-side
//!   number of the line following it (or, at end of hunk, the line preceding
//!   it) falls inside a range.
//!
//! Hunk `@@` headers are recomputed from the kept lines, and
//! `\ No newline at end of file` markers are regenerated for whichever side's
//! final kept line lacks a trailing newline. Binary files are rejected.
//!
//! eol: diff line content comes out of libgit2's odb-normalized diff (the
//! workdir side runs through the TO_ODB filters, so an autocrlf=true repo
//! diffs LF even when the workdir file is CRLF). Two writes therefore need
//! explicit eol care: hunk staging of an untracked file reads RAW workdir
//! bytes (normalize toward LF for the index, `git add` clean parity), and
//! discard surgery writes recomputed workdir bytes (re-smudge restored lines
//! to the file's CRLF checkout style when the repo converts).

use std::collections::BTreeMap;

use git2::{ApplyLocation, Diff, DiffOptions, Patch, Repository};

use crate::engine::eol;
use crate::engine::git_engine::{EngineError, EngineResult};
use crate::engine::types::{DiffRenderOptions, LineRange, WhitespaceMode};

/// One selection within a file's current diff. The trailing fingerprint is
/// the render-time hunk identity (see [`hunk_fingerprint`]); `None` keeps
/// the legacy index-only resolution.
#[derive(Debug, Clone)]
pub(crate) enum Selection {
    /// Every line of the hunk with this index (0-based, in diff order).
    Hunk(u32, Option<String>),
    /// Only the selected new-side lines of the hunk with this index.
    Lines(u32, Vec<LineRange>, Option<String>),
}

/// One raw diff line of a hunk. `content` includes the trailing `\n` when
/// the source file had one; `\ No newline` marker lines are dropped here and
/// regenerated when the output patch is rendered.
#[derive(Debug, Clone)]
struct RawLine {
    origin: char,
    old_no: Option<u32>,
    new_no: Option<u32>,
    content: Vec<u8>,
    kept: bool,
}

/// A hunk's raw lines plus the source hunk header anchors.
struct RawHunk {
    old_start: u32,
    new_start: u32,
    lines: Vec<RawLine>,
}

/// One hunk rendered for the output patch.
struct RenderedHunk {
    old_count: u32,
    new_count: u32,
    body: Vec<u8>,
}

/// The subset of one hunk to apply, keyed by hunk index. Selections for the
/// same hunk merge; a `Hunk` selection makes the union cover everything.
#[derive(Default)]
struct HunkSubset {
    whole: bool,
    ranges: Vec<LineRange>,
    /// Expected render-time fingerprint for this hunk, when the caller
    /// supplied one (merged selections must agree on it).
    fingerprint: Option<String>,
}

/// CANONICAL HUNK FINGERPRINT SPEC — byte-exact mirror of the FE helper in
/// `src/lib/components/diff/hunkFingerprint.ts`. Both sides MUST implement
/// exactly this:
///
/// ```text
/// canonical = "mygitui-hunk-v1\n"
///           + "old_start={old_start}\n"
///           + "new_start={new_start}\n"
///           + "lines={line_count}\n"
///           + for each line (in hunk order, origins ' ', '+' and '-' only):
///             "{origin}\t{normalized_text}\n"
/// normalized_text = text with ALL trailing '\r'/'\n' characters removed
///   (Rust `trim_end_matches(['\n', '\r'])`; TS `/[\r\n]+$/`). FE line text
///   arrives already trimmed by `file_from_delta`; backend raw line bytes
///   are lossy-UTF-8-decoded first (mirroring that same conversion), then
///   trimmed — the trim is idempotent, so both adapters agree.
/// fingerprint = FNV-1a-64 over the canonical string's UTF-8 bytes
///   (offset basis 0xcbf29ce484222325, prime 0x100000001b3, wrapping),
///   rendered as 16 lowercase zero-padded hex chars.
/// ```
///
/// All lines (not just the first few) enter the hash: a stale diff must be
/// detected even when the mutation lands deep inside the hunk.
pub(crate) fn hunk_fingerprint(old_start: u32, new_start: u32, lines: &[(char, &str)]) -> String {
    let mut canonical = format!(
        "mygitui-hunk-v1\nold_start={old_start}\nnew_start={new_start}\nlines={}\n",
        lines.len()
    );
    for (origin, text) in lines {
        canonical.push_str(&format!(
            "{origin}\t{}\n",
            text.trim_end_matches(['\n', '\r'])
        ));
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// [`hunk_fingerprint`] over a recomputed raw hunk: raw bytes are decoded
/// lossily exactly like the FE-bound `DiffLine.text` conversion, so the two
/// sides hash the same strings.
fn raw_hunk_fingerprint(hunk: &RawHunk) -> String {
    let lines: Vec<(char, String)> = hunk
        .lines
        .iter()
        .map(|line| {
            (
                line.origin,
                String::from_utf8_lossy(&line.content).into_owned(),
            )
        })
        .collect();
    let refs: Vec<(char, &str)> = lines
        .iter()
        .map(|(origin, text)| (*origin, text.as_str()))
        .collect();
    hunk_fingerprint(hunk.old_start, hunk.new_start, &refs)
}

/// Reject any fingerprinted selection whose hunk is missing from the
/// recomputed diff or whose recomputed fingerprint differs from the
/// render-time one. Unfingerprinted selections pass unchecked (legacy
/// behavior — including the historical silent no-op for out-of-range
/// indices, which fingerprinted requests deliberately do NOT keep).
fn verify_fingerprints(
    path: &str,
    hunks: &[RawHunk],
    subsets: &BTreeMap<u32, HunkSubset>,
) -> EngineResult<()> {
    for (hunk_idx, subset) in subsets {
        let Some(expected) = &subset.fingerprint else {
            continue;
        };
        let Some(hunk) = hunks.get(*hunk_idx as usize) else {
            return Err(EngineError::Invalid(format!(
                "hunk {hunk_idx} not found in the current diff for `{path}` \
                 (a fingerprint was supplied — the file changed since the \
                 diff was rendered; refresh and retry)"
            )));
        };
        let actual = raw_hunk_fingerprint(hunk);
        if actual != *expected {
            return Err(EngineError::Invalid(format!(
                "hunk fingerprint mismatch for `{path}` hunk {hunk_idx}: \
                 expected {expected}, actual {actual} — the file changed \
                 since the diff was rendered; refresh and retry"
            )));
        }
    }
    Ok(())
}

fn ranges_contain(ranges: &[LineRange], no: Option<u32>) -> bool {
    let Some(no) = no else { return false };
    // merge_subsets leaves disjoint ranges in ascending order.
    let i = ranges.partition_point(|r| r.end < no);
    ranges.get(i).is_some_and(|r| r.start <= no)
}

fn validate_ranges(ranges: &[LineRange]) -> EngineResult<()> {
    for r in ranges {
        if r.start == 0 || r.end < r.start {
            return Err(EngineError::Invalid(format!(
                "invalid line range {}..{} (1-based, inclusive)",
                r.start, r.end
            )));
        }
    }
    Ok(())
}

/// Stage (or unstage) the given selections for `path` against the index.
///
/// All selections must refer to hunks of the file's CURRENT diff in the
/// chosen direction; they are merged into one patch and applied in a single
/// `git apply --cached` so hunk indices stay stable relative to that diff.
#[allow(dead_code)] // legacy entry; used by tests only
pub(crate) fn apply_selection(
    repo: &Repository,
    path: &str,
    selections: &[Selection],
    unstage: bool,
) -> EngineResult<()> {
    apply_selection_with_options(
        repo,
        path,
        selections,
        unstage,
        DiffRenderOptions::default(),
    )
}

/// [`apply_selection`] with the render options (whitespace mode + hunk
/// context, tasks 1.8/1.9) the displayed diff was built with: the recomputed
/// source diff uses the same options, so hunk indices and fingerprints
/// resolve against exactly what the user saw.
pub(crate) fn apply_selection_with_options(
    repo: &Repository,
    path: &str,
    selections: &[Selection],
    unstage: bool,
    render: DiffRenderOptions,
) -> EngineResult<()> {
    selection_core(
        repo,
        path,
        selections,
        unstage,
        unstage,
        ApplyLocation::Index,
        render,
    )
}

/// Discard the selected worktree hunks for `path` by reconstructing the
/// working file: selected additions are dropped, selected deletions are
/// restored, everything else (including unselected hunks and index content)
/// stays byte-identical.
///
/// libgit2's `Repository::apply` cannot express this: with
/// `ApplyLocation::WorkDir` the preimage is the *index*, while the patch we
/// need to reverse has the *workdir* as its preimage. Line surgery over the
/// (index→workdir) hunks avoids patch-application entirely.
#[allow(dead_code)] // legacy entry; used by tests only
pub(crate) fn discard_selection(
    repo: &Repository,
    path: &str,
    selections: &[Selection],
) -> EngineResult<()> {
    discard_selection_with_options(repo, path, selections, DiffRenderOptions::default())
}

/// [`discard_selection`] with the render options the displayed diff was
/// built with (see [`apply_selection_with_options`]).
pub(crate) fn discard_selection_with_options(
    repo: &Repository,
    path: &str,
    selections: &[Selection],
    render: DiffRenderOptions,
) -> EngineResult<()> {
    let subsets = merge_subsets(selections)?;
    if subsets.is_empty() {
        return Ok(());
    }

    // Diff + patch live only inside this scope. libgit2 loads the workdir
    // side of the patch by mmapping the working file when no filters apply
    // (see libgit2 diff_file.c), and Windows refuses to rewrite a file with
    // a mapped section open (os error 1224). RawHunk owns its line bytes,
    // so dropping the patch before the fs::write below releases the mapping.
    let hunks = {
        let (diff, delta_idx) = source_diff(repo, path, false, render)?;
        let patch = Patch::from_diff(&diff, delta_idx)?;
        let delta = diff.get_delta(delta_idx).expect("chosen delta exists");
        if delta.flags().contains(git2::DiffFlags::BINARY) {
            return Err(EngineError::Invalid(format!(
                "binary hunk discard unsupported: {path}"
            )));
        }
        let mut hunks: Vec<RawHunk> = match &patch {
            Some(patch) => raw_hunks(patch)?,
            None => Vec::new(),
        };
        if hunks.is_empty() && delta.status() == git2::Delta::Untracked {
            hunks = untracked_hunks(repo, path)?;
        }
        // Same render-time identity check as staging, before any line is
        // marked or the workdir file is rewritten.
        verify_fingerprints(path, &hunks, &subsets)?;
        for (hunk_idx, hunk) in hunks.iter_mut().enumerate() {
            if let Some(subset) = subsets.get(&(hunk_idx as u32)) {
                mark_kept(hunk, subset);
            }
        }
        hunks
    };

    // Workdir bytes split into lines WITH their trailing newlines preserved.
    let workdir = repo
        .workdir()
        .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
    let bytes = std::fs::read(workdir.join(path))?;
    let lines: Vec<&[u8]> = split_lines(&bytes);
    // Restored/kept patch lines are odb-normalized (LF); re-smudge them when
    // the workdir file lives in CRLF under a converting repo config.
    let crlf = eol::restore_lines_as_crlf(repo, path, &bytes);

    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut consumed: usize = 0; // workdir lines already emitted/skipped
    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        // Unselected hunks keep their workdir lines exactly as they are;
        // only selected hunks walk their region.
        if !subsets.contains_key(&(hunk_idx as u32)) {
            continue;
        }
        // 1-based workdir position where this hunk's region starts.
        let region_start = (hunk.new_start.max(1)) as usize;
        let prefix_end = region_start.saturating_sub(1).min(lines.len());
        for line in &lines[consumed..prefix_end] {
            out.extend_from_slice(line);
        }
        for line in &hunk.lines {
            match (line.origin, line.kept) {
                // Context: present in the workdir region; emit.
                (' ', _) => out.extend_from_slice(&eol::smudge_line(&line.content, crlf)),
                // Selected addition: discard (drop the line).
                ('+', true) => {}
                // Unselected addition: keep.
                ('+', false) => out.extend_from_slice(&eol::smudge_line(&line.content, crlf)),
                // Selected deletion: restore the line.
                ('-', true) => out.extend_from_slice(&eol::smudge_line(&line.content, crlf)),
                // Unselected deletion: stays deleted.
                ('-', false) => {}
                _ => {}
            }
        }
        // Advance past the workdir region: context + addition lines.
        consumed = prefix_end
            + hunk
                .lines
                .iter()
                .filter(|l| matches!(l.origin, ' ' | '+'))
                .count();
    }
    for line in &lines[consumed.min(lines.len())..] {
        out.extend_from_slice(line);
    }

    std::fs::write(workdir.join(path), &out)?;
    Ok(())
}

/// Split into lines keeping the trailing `\n` on each (the last line may
/// lack one — preserved verbatim).
fn split_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        match rest.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                out.push(&rest[..=pos]);
                rest = &rest[pos + 1..];
            }
            None => {
                out.push(rest);
                break;
            }
        }
    }
    out
}

/// Merge selections per hunk index (shared by apply and discard).
fn merge_subsets(selections: &[Selection]) -> EngineResult<BTreeMap<u32, HunkSubset>> {
    let mut subsets: BTreeMap<u32, HunkSubset> = BTreeMap::new();
    for selection in selections {
        let (hunk_idx, fingerprint) = match selection {
            Selection::Hunk(h, fingerprint) => (*h, fingerprint),
            Selection::Lines(h, ranges, fingerprint) => {
                validate_ranges(ranges)?;
                (*h, fingerprint)
            }
        };
        let subset = subsets.entry(hunk_idx).or_default();
        match (&subset.fingerprint, fingerprint) {
            (Some(existing), Some(new)) if existing != new => {
                return Err(EngineError::Invalid(format!(
                    "conflicting hunk fingerprints for hunk {hunk_idx} \
                     ({existing} vs {new})"
                )));
            }
            (None, Some(new)) => subset.fingerprint = Some(new.clone()),
            _ => {}
        }
        match selection {
            Selection::Hunk(_, _) => {
                subset.whole = true;
                subset.ranges.clear();
            }
            Selection::Lines(_, ranges, _) => {
                if !subset.whole {
                    subset.ranges.extend_from_slice(ranges);
                }
            }
        }
    }
    for subset in subsets.values_mut() {
        let ranges = &mut subset.ranges;
        ranges.sort_unstable_by_key(|r| r.start);
        ranges.dedup_by(|next, prev| {
            if next.start > prev.end.saturating_add(1) {
                return false;
            }
            prev.end = prev.end.max(next.end);
            true
        });
    }
    Ok(subsets)
}

/// Shared patch engine. `source_unstage` picks the source diff
/// (index→workdir vs HEAD→index), `reverse` flips the rendered patch's
/// directions, `location` is the apply target.
fn selection_core(
    repo: &Repository,
    path: &str,
    selections: &[Selection],
    source_unstage: bool,
    reverse: bool,
    location: ApplyLocation,
    render: DiffRenderOptions,
) -> EngineResult<()> {
    let subsets = merge_subsets(selections)?;
    if subsets.is_empty() {
        return Ok(());
    }

    let (diff, delta_idx) = source_diff(repo, path, source_unstage, render)?;
    // Generate the patch first: like the M1 read path, this is what
    // populates the delta's BINARY flag (checked right after).
    let patch = Patch::from_diff(&diff, delta_idx)?;
    let delta = diff.get_delta(delta_idx).expect("chosen delta exists");
    if delta.flags().contains(git2::DiffFlags::BINARY) {
        return Err(EngineError::Invalid(format!(
            "binary hunk staging unsupported: {path}"
        )));
    }

    let mut hunks: Vec<RawHunk> = match &patch {
        Some(patch) => raw_hunks(patch)?,
        None => Vec::new(),
    };
    // Untracked deltas produce an empty (or missing) patch: synthesize the
    // all-added hunk from the workdir file.
    if hunks.is_empty() && delta.status() == git2::Delta::Untracked {
        hunks = untracked_hunks(repo, path)?;
    }

    // Fingerprinted targets resolve against THIS recomputed diff: reject
    // before marking/applying anything when the rendered hunk ids no
    // longer match what is actually there.
    verify_fingerprints(path, &hunks, &subsets)?;

    // Whitespace-filtered forward staging: libgit2 emits ws-equal context
    // lines with NEW-side bytes (e.g. `"one  "`), but the patch applies to
    // the index whose line is `"one"` — plain `git apply` would reject the
    // context. Rewrite context bytes to the preimage (index) lines before
    // rendering. The reverse (unstage) direction needs no fix: its
    // preimage IS the source diff's new side, whose bytes the context
    // already carries. Runs after fingerprint verification so the check
    // above still hashes the bytes the user saw.
    if !reverse && render.whitespace != WhitespaceMode::All {
        normalize_context_to_index(repo, path, &mut hunks)?;
    }

    // Mark kept lines per selected hunk, then render each into patch bytes.
    let mut rendered: Vec<RenderedHunk> = Vec::new();
    for (hunk_idx, hunk) in hunks.iter_mut().enumerate() {
        let Some(subset) = subsets.get(&(hunk_idx as u32)) else {
            continue;
        };
        mark_kept(hunk, subset);
        if let Some(r) = render_hunk(hunk, reverse) {
            rendered.push(r);
        }
    }
    if rendered.is_empty() {
        return Ok(()); // selection matched no +/- line: nothing to stage
    }

    // File-level sides: empty preimage = new-file patch, empty postimage =
    // deleted-file patch.
    let old_total: u32 = rendered.iter().map(|r| r.old_count).sum();
    let new_total: u32 = rendered.iter().map(|r| r.new_count).sum();
    let (old_mode, new_mode) = if reverse {
        // Output old side = source new side, and vice versa.
        (
            side_mode(delta.new_file().mode()),
            side_mode(delta.old_file().mode()),
        )
    } else {
        (
            side_mode(delta.old_file().mode()),
            side_mode(delta.new_file().mode()),
        )
    };

    let mut out = Vec::new();
    out.extend_from_slice(format!("diff --git a/{path} b/{path}\n").as_bytes());
    if old_total == 0 {
        out.extend_from_slice(format!("new file mode {new_mode:o}\n").as_bytes());
    } else if new_total == 0 {
        out.extend_from_slice(format!("deleted file mode {old_mode:o}\n").as_bytes());
    } else if old_mode != new_mode && new_mode != 0 {
        out.extend_from_slice(format!("old mode {old_mode:o}\n").as_bytes());
        out.extend_from_slice(format!("new mode {new_mode:o}\n").as_bytes());
    }
    let old_label = if old_total == 0 {
        "/dev/null".to_string()
    } else {
        format!("a/{path}")
    };
    let new_label = if new_total == 0 {
        "/dev/null".to_string()
    } else {
        format!("b/{path}")
    };
    out.extend_from_slice(format!("--- {old_label}\n").as_bytes());
    out.extend_from_slice(format!("+++ {new_label}\n").as_bytes());
    for hunk in &rendered {
        out.extend_from_slice(&hunk.body);
    }

    let diff = Diff::from_buffer(&out)
        .map_err(|e| EngineError::Invalid(format!("built patch for `{path}` is invalid: {e}")))?;
    repo.apply(&diff, location, None)?;
    Ok(())
}

/// The pathspec-filtered source diff for `path` plus the index of its first
/// matching delta. The caller extracts the delta/patch in its own scope (a
/// `Patch` for an untracked workdir file comes back `None`; the hunks are
/// then synthesized from the file instead).
fn source_diff<'r>(
    repo: &'r Repository,
    path: &str,
    unstage: bool,
    render: DiffRenderOptions,
) -> EngineResult<(Diff<'r>, usize)> {
    let mut opts = DiffOptions::new();
    opts.pathspec(path).include_untracked(true);
    // Same whitespace/context options as the rendered diff (tasks 1.8/1.9):
    // positional hunk indices and fingerprints must resolve against the
    // diff the user actually saw, not a default-options recomputation.
    render.apply_to(&mut opts);
    let diff = if unstage {
        let head_tree = match repo.head() {
            Ok(head) => Some(head.peel_to_tree()?),
            // Unborn HEAD reports EUNBORNBRANCH; diff against the empty tree.
            Err(e)
                if matches!(
                    e.code(),
                    git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
                ) =>
            {
                None
            }
            Err(e) => return Err(e.into()),
        };
        repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut opts))?
    } else {
        repo.diff_index_to_workdir(None, Some(&mut opts))?
    };

    for idx in 0..diff.deltas().len() {
        let delta = diff.get_delta(idx).expect("delta count checked");
        let matches = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(|p| p.to_string_lossy() == path)
            .unwrap_or(false);
        if matches {
            return Ok((diff, idx));
        }
    }
    Err(EngineError::Invalid(format!(
        "no {} changes at `{path}`",
        if unstage { "staged" } else { "unstaged" }
    )))
}

/// Replace ws-filtered context lines' bytes with the index blob's line at
/// the same old-side number (see the call site in `selection_core`). A file
/// absent from the index (new file) has no context lines and is left alone.
fn normalize_context_to_index(
    repo: &Repository,
    path: &str,
    hunks: &mut [RawHunk],
) -> EngineResult<()> {
    let Some(entry) = repo.index()?.get_path(std::path::Path::new(path), 0) else {
        return Ok(());
    };
    let blob = repo.find_blob(entry.id)?;
    let lines = split_lines(blob.content());
    for hunk in hunks.iter_mut() {
        for line in &mut hunk.lines {
            if line.origin != ' ' {
                continue;
            }
            if let Some(no) = line.old_no {
                if let Some(bytes) = lines.get(no.saturating_sub(1) as usize) {
                    line.content = bytes.to_vec();
                }
            }
        }
    }
    Ok(())
}

fn raw_hunks(patch: &Patch<'_>) -> EngineResult<Vec<RawHunk>> {
    let mut out = Vec::new();
    for h in 0..patch.num_hunks() {
        let (header, line_count) = patch.hunk(h)?;
        let mut lines = Vec::with_capacity(line_count);
        for l in 0..line_count {
            let line = patch.line_in_hunk(h, l)?;
            let origin = line.origin();
            if !matches!(origin, ' ' | '+' | '-') {
                continue; // "\ No newline at end of file" markers
            }
            lines.push(RawLine {
                origin,
                old_no: line.old_lineno(),
                new_no: line.new_lineno(),
                content: line.content().to_vec(),
                kept: false,
            });
        }
        out.push(RawHunk {
            old_start: header.old_start(),
            new_start: header.new_start(),
            lines,
        });
    }
    Ok(out)
}

/// Untracked files carry no libgit2 patch: synthesize a single all-added
/// hunk from the workdir content. The bytes are normalized toward LF first
/// (`git add` clean parity, phase 5 item 49): the raw workdir file is CRLF
/// under autocrlf=true, while the staged blob must match what
/// `index.add_path` (which runs the same filter) stores.
fn untracked_hunks(repo: &Repository, path: &str) -> EngineResult<Vec<RawHunk>> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
    let raw = std::fs::read(workdir.join(path))?;
    // Borrowed verbatim when no conversion applies.
    let bytes = eol::convert_to_index(repo, path, &raw);
    if bytes.contains(&0) {
        return Err(EngineError::Invalid(format!(
            "binary hunk staging unsupported: {path}"
        )));
    }
    let mut lines = Vec::new();
    let mut rest: &[u8] = &bytes;
    let mut new_no = 1u32;
    while !rest.is_empty() {
        let (line, tail) = match rest.iter().position(|&b| b == b'\n') {
            Some(pos) => (&rest[..=pos], &rest[pos + 1..]),
            None => (rest, &[][..]),
        };
        lines.push(RawLine {
            origin: '+',
            old_no: None,
            new_no: Some(new_no),
            content: line.to_vec(),
            kept: false,
        });
        new_no += 1;
        rest = tail;
    }
    Ok(vec![RawHunk {
        old_start: 0,
        new_start: 1,
        lines,
    }])
}

/// Mark `kept` on the hunk's lines according to the selection semantics
/// documented at the top of this module.
fn mark_kept(hunk: &mut RawHunk, subset: &HunkSubset) {
    if subset.whole {
        for line in &mut hunk.lines {
            line.kept = true;
        }
        return;
    }
    let ranges = &subset.ranges;
    // Pass 1: context always kept, '+' lines by new-side number.
    for line in &mut hunk.lines {
        line.kept = match line.origin {
            ' ' => true,
            '+' => ranges_contain(ranges, line.new_no),
            _ => false,
        };
    }
    // Pass 2: '-' runs. A deletion run paired with a following '+' run is
    // kept iff any of those '+' lines is kept; a pure deletion run is kept
    // iff the nearest new-side number around it is selected.
    let n = hunk.lines.len();
    let mut i = 0;
    while i < n {
        if hunk.lines[i].origin != '-' {
            i += 1;
            continue;
        }
        let del_start = i;
        while i < n && hunk.lines[i].origin == '-' {
            i += 1;
        }
        let del_end = i; // exclusive
        let paired_plus = i < n && hunk.lines[i].origin == '+';
        let keep_run = if paired_plus {
            let mut any = false;
            while i < n && hunk.lines[i].origin == '+' {
                any |= hunk.lines[i].kept;
                i += 1;
            }
            any
        } else {
            // Pure deletion run: nearest new-side number, forward first.
            let near = hunk.lines[del_end..]
                .iter()
                .find_map(|l| l.new_no)
                .or_else(|| hunk.lines[..del_start].iter().rev().find_map(|l| l.new_no));
            ranges_contain(ranges, near)
        };
        for line in &mut hunk.lines[del_start..del_end] {
            line.kept = keep_run;
        }
    }
}

/// Render the kept subset of one hunk as output-patch bytes (recomputed `@@`
/// header + body), reversing line directions for the unstage flow. `None`
/// when no +/- line is kept (nothing to apply for this hunk).
fn render_hunk(hunk: &RawHunk, unstage: bool) -> Option<RenderedHunk> {
    // Lines borrow their content from the source hunk: no per-line copy.
    struct OutLine<'a> {
        origin: char,
        old_no: Option<u32>,
        new_no: Option<u32>,
        content: &'a [u8],
    }
    let out_lines: Vec<OutLine<'_>> = hunk
        .lines
        .iter()
        .filter(|l| l.kept)
        .map(|l| OutLine {
            // Unstage renders the reversed patch: directions and numbers
            // swap.
            origin: match (unstage, l.origin) {
                (true, '+') => '-',
                (true, '-') => '+',
                (_, other) => other,
            },
            old_no: if unstage { l.new_no } else { l.old_no },
            new_no: if unstage { l.old_no } else { l.new_no },
            content: &l.content,
        })
        .collect();
    if !out_lines.iter().any(|l| matches!(l.origin, '+' | '-')) {
        return None;
    }

    let old_count = out_lines
        .iter()
        .filter(|l| matches!(l.origin, ' ' | '-'))
        .count() as u32;
    let new_count = out_lines
        .iter()
        .filter(|l| matches!(l.origin, ' ' | '+'))
        .count() as u32;

    // Header anchors. A non-empty output side starts at its first line's
    // number; an empty side uses git's `start,0` convention — the position
    // AFTER which the change hangs (0 = top of file). In the unstage flow
    // the sides swap: output old tracks the source's new side.
    let old_start = if old_count > 0 {
        out_lines
            .iter()
            .find(|l| matches!(l.origin, ' ' | '-'))
            .and_then(|l| l.old_no)
            .unwrap_or(1)
    } else {
        empty_side_start(hunk, unstage, false)
    };
    let new_start = if new_count > 0 {
        out_lines
            .iter()
            .find(|l| matches!(l.origin, ' ' | '+'))
            .and_then(|l| l.new_no)
            .unwrap_or(1)
    } else {
        empty_side_start(hunk, unstage, true)
    };

    let mut body = Vec::new();
    body.extend_from_slice(
        format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n").as_bytes(),
    );
    for line in &out_lines {
        body.push(line.origin as u8);
        body.extend_from_slice(line.content);
        // A line without a trailing newline is by definition the last line
        // of its side; git marks it immediately after the line itself.
        if !line.content.ends_with(b"\n") {
            body.extend_from_slice(b"\\ No newline at end of file\n");
        }
    }
    Some(RenderedHunk {
        old_count,
        new_count,
        body,
    })
}

/// Start position for an output side that kept no lines of its own (`n,0`
/// in the `@@` header): the last tracked source line before the first kept
/// line; if the change hangs before the hunk's first tracked line, that
/// line's number minus one; if the source hunk tracks no line at all (pure
/// insertion hunks), git's own header anchor already IS the after-position.
///
/// `side_new` picks the output side; the tracked source side is the same
/// side when staging and the opposite side when unstaging.
fn empty_side_start(hunk: &RawHunk, unstage: bool, side_new: bool) -> u32 {
    let tracked_old = side_new == unstage; // output side -> tracked source side
    let tracked_no = |l: &RawLine| if tracked_old { l.old_no } else { l.new_no };
    let is_tracked = |l: &RawLine| match l.origin {
        ' ' => true,
        '+' => !tracked_old,
        '-' => tracked_old,
        _ => false,
    };
    let anchor = if tracked_old {
        hunk.old_start
    } else {
        hunk.new_start
    };

    let mut before_first_kept: Option<u32> = None;
    let mut first_tracked: Option<u32> = None;
    let mut seen_kept = false;
    for line in &hunk.lines {
        if line.kept {
            seen_kept = true;
        }
        if is_tracked(line) {
            let no = tracked_no(line).unwrap_or(anchor);
            if first_tracked.is_none() {
                first_tracked = Some(no);
            }
            if !seen_kept {
                before_first_kept = Some(no);
            }
        }
    }
    if let Some(prev) = before_first_kept {
        return prev;
    }
    match first_tracked {
        // Change hangs immediately before the hunk's first tracked line.
        Some(first) => first.saturating_sub(1),
        // Pure insertion hunk: the anchor is git's after-position.
        None => anchor,
    }
}

/// File mode as an octal-printable u32 (`0o100644` etc.).
fn side_mode(mode: git2::FileMode) -> u32 {
    i32::from(mode) as u32
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn merged_ranges_preserve_nested_overlapping_and_disjoint_selections() {
        let range = |start, end| LineRange { start, end };
        let subsets = merge_subsets(&[
            Selection::Lines(0, vec![range(12, 14), range(2, 7), range(3, 4)], None),
            Selection::Lines(0, vec![range(6, 8), range(9, 9), range(14, u32::MAX)], None),
        ])
        .unwrap();
        let ranges = &subsets[&0].ranges;
        assert_eq!(ranges.len(), 2);
        for n in 1..=16 {
            assert_eq!(
                ranges_contain(ranges, Some(n)),
                (2..=9).contains(&n) || n >= 12
            );
        }
        assert!(ranges_contain(ranges, Some(u32::MAX)));
        assert!(!ranges_contain(ranges, None));
    }

    #[test]
    fn whole_hunk_still_validates_later_line_selections() {
        assert!(merge_subsets(&[
            Selection::Hunk(0, None),
            Selection::Lines(0, vec![LineRange { start: 0, end: 1 }], None),
        ])
        .is_err());
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::hunk_fingerprint;

    /// The pinned vectors are shared with the FE suite
    /// (`hunkFingerprint.test.ts`) — the same literals must appear on both
    /// sides, or the byte-exact agreement has drifted.
    #[test]
    fn known_vectors_match_the_fe_helper() {
        let fixture: [(char, &str); 5] = [
            (' ', "keep"),
            ('-', "old"),
            ('+', "new"),
            ('+', "new2"),
            (' ', "tail"),
        ];
        assert_eq!(hunk_fingerprint(1, 1, &fixture), "e601e3266c754f02");

        let added: [(char, &str); 2] = [('+', "first"), ('+', "second")];
        assert_eq!(hunk_fingerprint(0, 1, &added), "1be522e86d5d2622");

        assert_eq!(hunk_fingerprint(5, 7, &[]), "7a5817fee8ab30f5");
    }

    #[test]
    fn trailing_cr_lf_is_normalized_away() {
        // Backend raw content carries the line terminator; FE text does
        // not. Both must fingerprint identically.
        let raw: [(char, &str); 1] = [(' ', "keep\r\n")];
        let trimmed: [(char, &str); 1] = [(' ', "keep")];
        assert_eq!(
            hunk_fingerprint(1, 1, &raw),
            hunk_fingerprint(1, 1, &trimmed)
        );
        assert_eq!(hunk_fingerprint(1, 1, &trimmed), "7fd32183c36819f2");
    }

    #[test]
    fn starts_origin_and_text_all_matter() {
        let base: [(char, &str); 1] = [(' ', "keep")];
        let fp = hunk_fingerprint(1, 1, &base);
        assert_ne!(fp, hunk_fingerprint(2, 1, &base), "old_start");
        assert_ne!(fp, hunk_fingerprint(1, 2, &base), "new_start");
        assert_ne!(fp, hunk_fingerprint(1, 1, &[('+', "keep")]), "origin");
        assert_ne!(fp, hunk_fingerprint(1, 1, &[(' ', "keep!")]), "text");
        assert_ne!(fp, hunk_fingerprint(1, 1, &[]), "line count");
    }
}
