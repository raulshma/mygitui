//! Staging, committing, signing detection, hook introspection.
//!
//! Lane C1. Whole-file staging talks to the index directly (git2 `Index`
//! add/remove path); hunk/line-granular staging is delegated to
//! `crate::diffcore`, which builds minimal `git apply --cached` patches.
//!
//! ARCHITECTURE NOTE (CLI routing): git2/libgit2 cannot execute hooks or
//! produce signed commits. When either is in play the engine returns
//! `EngineError::Unsupported` and the IPC layer (lane C3) falls back to
//! running system `git commit`, which runs hooks and GPG/SSH signing natively.

use std::path::Path;

use git2::{IndexAddOption, Repository, Signature};

use super::git_engine::{EngineError, EngineResult};
use super::libgit2::Libgit2Engine;
use super::types::{CommitOptions, GitSignature, HookInfo, SigningInfo, StageRequest, StageTarget};
use crate::diffcore::{self, Selection};

/// Hook names surfaced by `hooks_impl`.
const KNOWN_HOOKS: [&str; 5] = [
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "pre-push",
    "post-commit",
];

/// Hooks that can block or alter a commit: their presence (and executability)
/// forces the CLI path for `commit` unless `no_verify` is set. `post-commit`
/// is advisory (cannot change the result) and `pre-push` belongs to the push
/// lane, so neither gates `commit`.
const COMMIT_GATING_HOOKS: [&str; 3] = ["pre-commit", "prepare-commit-msg", "commit-msg"];

/// HEAD peeled to a commit object, or `None` on an unborn HEAD. libgit2
/// reports unborn HEAD as `EUNBORNBRANCH` (-9), not as "not found".
fn head_commit_object(repo: &Repository) -> EngineResult<Option<git2::Object<'_>>> {
    match repo.head() {
        Ok(head) => Ok(Some(head.peel(git2::ObjectType::Commit)?)),
        Err(e)
            if matches!(
                e.code(),
                git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Directory containing git hooks, honoring `core.hooksPath` (husky,
/// pre-commit, repos that keep hooks in the worktree). Without it, hooks live
/// in the common git dir (linked worktrees share hooks with their main repo,
/// hence `commondir`). A relative `core.hooksPath` resolves against the
/// worktree root — git chdirs there before invoking hooks, so e.g.
/// `hooksPath = hooks` means `<workdir>/hooks/<kind>`.
fn hooks_dir(repo: &Repository) -> std::path::PathBuf {
    let configured = repo
        .config()
        .ok()
        .and_then(|config| config.get_string("core.hooksPath").ok());
    if let Some(raw) = configured {
        let base = match repo.workdir() {
            Some(workdir) => workdir.to_path_buf(),
            None => repo.path().to_path_buf(),
        };
        let root = Path::new(&raw);
        return if root.is_absolute() {
            root.to_path_buf()
        } else {
            base.join(root)
        };
    }
    repo.commondir().join("hooks")
}

/// (present, executable) for one hook path.
///
/// Windows caveat: NTFS has no exec bit; Git-for-Windows runs any hook file
/// that is present via the bundled sh, so `executable == present` there.
/// Unix additionally requires any execute bit in the file mode.
fn hook_state(path: &Path) -> (bool, bool) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (false, false);
    };
    if !meta.is_file() {
        return (false, false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = meta.permissions().mode() & 0o111 != 0;
        (true, executable)
    }
    #[cfg(windows)]
    {
        (true, true)
    }
}

/// Any commit-gating hook present and runnable? (See COMMIT_GATING_HOOKS.)
fn commit_hooks_active(repo: &Repository) -> bool {
    let dir = hooks_dir(repo);
    COMMIT_GATING_HOOKS
        .iter()
        .any(|kind| matches!(hook_state(&dir.join(kind)), (true, true)))
}

/// The `git commit -s` message: one `Signed-off-by: Name <email>` trailer
/// built from the committer identity, appended after a blank line. An
/// identical trailer already present is not duplicated (git's trailer
/// dedupe); a differently formatted trailer for the same person still
/// appends, like git's own trailer handling.
fn signed_off_message(message: &str, committer: &Signature<'_>) -> String {
    let name = committer.name().unwrap_or_default().trim();
    let email = committer.email().unwrap_or_default().trim();
    let trailer = format!("Signed-off-by: {name} <{email}>");
    let body = message.trim_end();
    if body.lines().any(|line| line.trim() == trailer) {
        return body.to_string();
    }
    if body.is_empty() {
        return trailer;
    }
    format!("{body}\n\n{trailer}")
}

/// Is `kind` present and runnable? `pre-push` gating lives in the push lane
/// (netops), which cannot execute hooks through libgit2.
pub(crate) fn hook_active(repo: &Repository, kind: &str) -> bool {
    matches!(hook_state(&hooks_dir(repo).join(kind)), (true, true))
}

/// True when `eol::convert_to_workdir` might transform bytes (either a root
/// `.gitattributes` file exists or `core.autocrlf` is enabled). When false,
/// `convert_to_workdir` always returns `Cow::Borrowed`, so batch workdir
/// writers can skip per-file config/attribute reads.
pub(crate) fn eol_workdir_conversion_possible(repo: &Repository, workdir: &Path) -> bool {
    if workdir.join(".gitattributes").exists() {
        return true;
    }
    let Ok(config) = repo.config() else {
        return false;
    };
    matches!(
        config
            .get_string("core.autocrlf")
            .ok()
            .as_deref()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("true" | "1" | "yes" | "on")
    )
}

/// Batched whole-file stage/unstage: mutates `.git/index` once for all paths
/// instead of rewriting it per file.
///
/// * stage: untracked/modified -> `index.add_path`; deleted from the workdir
///   -> `index.remove_path`; single `index.write()` at the end.
/// * unstage: `git reset <paths>` via one `reset_default` against the HEAD
///   tree; on an unborn HEAD entries are removed from the index instead.
fn stage_files(repo: &Repository, paths: &[&str], unstage: bool) -> EngineResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    if unstage {
        let target = head_commit_object(repo)?;
        repo.reset_default(target.as_ref(), paths.iter().copied())?;
        return Ok(());
    }

    let workdir = repo
        .workdir()
        .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
    let mut index = repo.index()?;
    for path in paths {
        let exists_in_workdir = std::fs::symlink_metadata(workdir.join(path)).is_ok();
        if exists_in_workdir {
            index.add_path(Path::new(path))?;
        } else {
            index.remove_path(Path::new(path))?;
        }
    }
    index.write()?;
    Ok(())
}

/// Batched whole-file discard: back to HEAD when tracked there, gone when not.
/// Resolves HEAD/tree and EOL state once and performs a single `reset_default`.
fn discard_files(repo: &Repository, paths: &[&str]) -> EngineResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    // IPC-supplied paths: validate every path before mutating index or workdir
    // so a traversal or absolute target cannot escape or leave partial work.
    let workdir = repo
        .workdir()
        .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
    let mut validated: Vec<(&str, std::path::PathBuf)> = Vec::with_capacity(paths.len());
    for &path in paths {
        let file = super::paths::validate_workdir_path(workdir, path)?;
        validated.push((path, file));
    }

    let head_commit = match head_commit_object(repo)? {
        Some(obj) => Some(obj.peel_to_commit()?),
        None => None,
    };
    let head_tree = match &head_commit {
        Some(commit) => Some(commit.tree()?),
        None => None,
    };

    let mut in_head: Vec<(&str, std::path::PathBuf, git2::Oid)> = Vec::new();
    let mut not_in_head: Vec<(&str, std::path::PathBuf)> = Vec::new();
    for (path, file) in validated {
        if let Some(entry) = head_tree
            .as_ref()
            .and_then(|t| t.get_path(Path::new(path)).ok())
        {
            in_head.push((path, file, entry.id()));
        } else {
            not_in_head.push((path, file));
        }
    }

    // One index update for all discarded paths: HEAD-tracked entries return to
    // HEAD, newly-staged entries leave the index, untracked paths are no-ops.
    repo.reset_default(
        head_commit.as_ref().map(|c| c.as_object()),
        paths.iter().copied(),
    )?;

    if !in_head.is_empty() {
        let eol_active = eol_workdir_conversion_possible(repo, workdir);
        for (path, file, blob_oid) in &in_head {
            let blob = repo.find_blob(*blob_oid)?;
            write_validated_workdir_bytes(repo, path, file, blob.content(), eol_active)?;
        }
    }
    for (_path, file) in &not_in_head {
        if std::fs::symlink_metadata(file).is_ok() {
            remove_workdir_file(file)?;
        }
    }
    Ok(())
}

/// Remove a worktree file, tolerating "already gone" and clearing a
/// read-only attribute first (git for Windows does the same; plain
/// `remove_file` fails on read-only files, which left discards half-done).
fn remove_workdir_file(path: &Path) -> EngineResult<()> {
    make_writable_if_readonly(path);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Windows only: a read-only attribute blocks writes/removal. Elsewhere
/// permissions are left alone (clearing them would widen the file mode).
fn make_writable_if_readonly(_path: &Path) {
    #[cfg(windows)]
    if let Ok(meta) = std::fs::metadata(_path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(_path, perms);
        }
    }
}

fn write_validated_workdir_bytes(
    repo: &Repository,
    path: &str,
    file: &Path,
    content: &[u8],
    eol_active: bool,
) -> EngineResult<()> {
    // Blob bytes are LF; the workdir gets the checkout-style conversion the
    // same way `git checkout -- <path>` smudges (autocrlf/eol attributes).
    let content = if eol_active {
        super::eol::convert_to_workdir(repo, path, content)
    } else {
        std::borrow::Cow::Borrowed(content)
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    make_writable_if_readonly(file);
    match std::fs::write(file, &content) {
        Ok(()) => Ok(()),
        // A read-only file blocks O_WRONLY even for its owner on Unix.
        // Git recreates the file instead of widening its mode; do the same.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::remove_file(file)?;
            std::fs::write(file, &content)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

impl Libgit2Engine {
    pub(crate) fn stage_impl(&self, repo: &Repository, req: &StageRequest) -> EngineResult<()> {
        // Batch all whole-file targets into one index rewrite; hunk/line
        // selections are grouped per path and applied afterwards as one
        // `git apply --cached` per path so hunk indices stay valid.
        let mut file_paths: Vec<&str> = Vec::new();
        let mut selections: std::collections::BTreeMap<String, Vec<Selection>> =
            std::collections::BTreeMap::new();
        for target in &req.targets {
            match target {
                StageTarget::File(path) => file_paths.push(path.as_str()),
                StageTarget::Hunk { path, hunk } => selections
                    .entry(path.clone())
                    .or_default()
                    .push(Selection::Hunk(*hunk)),
                StageTarget::Lines { path, hunk, ranges } => selections
                    .entry(path.clone())
                    .or_default()
                    .push(Selection::Lines(*hunk, ranges.clone())),
            }
        }
        stage_files(repo, &file_paths, req.unstage)?;
        for (path, sels) in &selections {
            diffcore::apply_selection(repo, path, sels, req.unstage)?;
        }
        Ok(())
    }

    /// Throw away local changes for the targeted paths/hunks
    /// (`git checkout --` on steroids):
    /// * whole tracked file — index entry and workdir bytes both return to
    ///   HEAD (staged + unstaged changes gone);
    /// * whole untracked/newly-added file — dropped from the index and
    ///   deleted from the workdir;
    /// * hunk/line selections — reverse-applied onto the workdir only
    ///   (the index is untouched).
    ///
    /// The IPC layer snapshots a checkpoint before calling this.
    pub(crate) fn discard_impl(
        &self,
        repo: &Repository,
        targets: &[StageTarget],
    ) -> EngineResult<()> {
        // Batch all whole-file discards into one index reset; hunk/line
        // selections are grouped per path and applied afterwards as one
        // reverse patch per path so hunk indices stay valid.
        let mut file_paths: Vec<&str> = Vec::new();
        let mut selections: std::collections::BTreeMap<String, Vec<Selection>> =
            std::collections::BTreeMap::new();
        for target in targets {
            match target {
                StageTarget::File(path) => file_paths.push(path.as_str()),
                StageTarget::Hunk { path, hunk } => selections
                    .entry(path.clone())
                    .or_default()
                    .push(Selection::Hunk(*hunk)),
                StageTarget::Lines { path, hunk, ranges } => selections
                    .entry(path.clone())
                    .or_default()
                    .push(Selection::Lines(*hunk, ranges.clone())),
            }
        }
        discard_files(repo, &file_paths)?;
        for (path, sels) in &selections {
            diffcore::discard_selection(repo, path, sels)?;
        }
        Ok(())
    }

    pub(crate) fn stage_all_impl(&self, repo: &Repository, unstage: bool) -> EngineResult<()> {
        if unstage {
            // Mixed-reset semantics: index := HEAD tree, workdir untouched.
            match head_commit_object(repo)? {
                Some(target) => repo.reset_default(Some(&target), ["*"])?,
                None => {
                    // Unborn HEAD: unstage-all empties the index.
                    let paths: Vec<String> = repo
                        .index()?
                        .iter()
                        .map(|e| String::from_utf8_lossy(&e.path).into_owned())
                        .collect();
                    if !paths.is_empty() {
                        repo.reset_default(None, paths)?;
                    }
                }
            }
            return Ok(());
        }

        repo.workdir()
            .ok_or_else(|| EngineError::Invalid("bare repository has no workdir".into()))?;
        // `git add -A`: add_all covers untracked + modified, update_all drops
        // tracked entries whose workdir file disappeared.
        let mut index = repo.index()?;
        index.add_all(["*"].iter(), IndexAddOption::DEFAULT, None)?;
        index.update_all(["*"].iter(), None)?;
        index.write()?;
        Ok(())
    }

    pub(crate) fn commit_impl(
        &self,
        repo: &Repository,
        opts: &CommitOptions,
    ) -> EngineResult<String> {
        // CLI routing (see module note): signing and commit hooks need the
        // real git binary; the IPC layer catches Unsupported and shells out.
        if self.signing_info_impl(repo)?.active {
            return Err(EngineError::Unsupported(
                "signing active: routed to CLI".into(),
            ));
        }
        if !opts.no_verify && commit_hooks_active(repo) {
            return Err(EngineError::Unsupported(
                "hooks present: routed to CLI".into(),
            ));
        }
        if opts.message.trim().is_empty() {
            return Err(EngineError::Invalid(
                "commit message is empty (git refuses empty messages)".into(),
            ));
        }

        let head = match repo.head() {
            Ok(head) => Some(head.peel_to_commit()?),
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

        // Merge-finishing commit (`git commit` during a merge): MERGE_HEAD
        // becomes the second parent and the commit consumes the merge state.
        // libgit2's commit does neither on its own.
        let merging = super::merge::merge_in_progress(repo);
        if merging && opts.amend {
            return Err(EngineError::Invalid(
                "cannot amend while a merge is in progress (commit or abort it first)".into(),
            ));
        }
        let merge_parent = if merging {
            let bytes = std::fs::read(repo.path().join("MERGE_HEAD"))
                .map_err(|e| EngineError::Invalid(format!("cannot read MERGE_HEAD: {e}")))?;
            let oid = git2::Oid::from_str(String::from_utf8_lossy(&bytes).trim())
                .map_err(|e| EngineError::Invalid(format!("corrupt MERGE_HEAD: {e}")))?;
            Some(repo.find_commit(oid)?)
        } else {
            None
        };

        let mut index = repo.index()?;
        let tree_oid = index.write_tree()?;
        let tree = repo.find_tree(tree_oid)?;

        // git refuses "nothing to commit" unless --allow-empty. Amending is
        // always meaningful (message/author change), and so is finishing a
        // merge whose resolved tree matches HEAD's (theirs was a subset of
        // ours) — the merge commit's meaning is the second parent.
        if !opts.allow_empty && !opts.amend && !merging {
            let unchanged = match &head {
                Some(head) => head.tree_id() == tree_oid,
                None => index.is_empty(),
            };
            if unchanged {
                return Err(EngineError::Invalid(
                    "nothing to commit (use allow_empty to override)".into(),
                ));
            }
        }

        let committer = repo.signature().map_err(|e| {
            EngineError::Invalid(format!(
                "committer identity not configured (set user.name / user.email): {e}"
            ))
        })?;
        // `git commit -s`: one `Signed-off-by:` trailer for the configured
        // committer, appended to the message the caller supplied (an
        // identical existing trailer is never duplicated).
        let message = if opts.signoff {
            signed_off_message(&opts.message, &committer)
        } else {
            opts.message.clone()
        };
        let override_author = opts
            .author
            .as_ref()
            .map(|a| signature_from_model(a))
            .transpose()?;
        // git amend semantics: keep the original author unless overridden.
        let author = match (&override_author, &head) {
            (Some(a), _) => a.clone(),
            (None, Some(head)) if opts.amend => Signature::new(
                head.author().name().unwrap_or_default(),
                head.author().email().unwrap_or_default(),
                &git2::Time::new(
                    head.author().when().seconds(),
                    head.author().when().offset_minutes(),
                ),
            )?,
            _ => committer.clone(),
        };

        let parents: Vec<git2::Commit<'_>> = if opts.amend {
            let head =
                head.ok_or_else(|| EngineError::Invalid("cannot amend: HEAD is unborn".into()))?;
            head.parents().collect()
        } else {
            let mut parents: Vec<git2::Commit<'_>> = head.into_iter().collect();
            if let Some(theirs) = merge_parent {
                parents.push(theirs);
            }
            parents
        };
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();

        let oid = if opts.amend {
            // `git_commit_create` refuses to move a ref onto a commit whose
            // first parent is not the current tip — and amending a ROOT
            // commit has no parents at all. So: write the object first,
            // then force-move the ref HEAD points at (the branch when
            // attached, HEAD itself when detached) — `git commit --amend`.
            let head_ref = repo.find_reference("HEAD")?;
            let oid = repo.commit(None, &author, &committer, &message, &tree, &parent_refs)?;
            let ref_name = head_ref
                .symbolic_target()
                .ok()
                .flatten()
                .unwrap_or("HEAD")
                .to_string();
            repo.reference(&ref_name, oid, true, "commit: amend")?;
            oid
        } else {
            repo.commit(
                Some("HEAD"),
                &author,
                &committer,
                &message,
                &tree,
                &parent_refs,
            )?
        };

        // `git commit` consumes the in-progress operation's state
        // (CHERRY_PICK_HEAD / REVERT_HEAD / MERGE_MSG); libgit2's commit does
        // not. A cherry-pick/revert conflict resolved through this path must
        // terminate the sequencer, or RepoStatus::sequencer stays lit
        // forever. A merge is consumed by the 2-parent commit itself
        // (MERGE_HEAD/MERGE_MSG/MERGE_MODE dropped via cleanup_state).
        if merging {
            repo.cleanup_state()?;
        }
        super::merge::clear_sequencer_files(repo);
        Ok(oid.to_string())
    }
    pub(crate) fn signing_info_impl(&self, repo: &Repository) -> EngineResult<SigningInfo> {
        let config = repo.config()?;
        let active = config.get_bool("commit.gpgsign").unwrap_or(false);
        let format = config
            .get_string("gpg.format")
            .unwrap_or_else(|_| "openpgp".to_string());
        let key_id = config.get_string("user.signingkey").ok();
        Ok(SigningInfo {
            active,
            format,
            key_id,
        })
    }

    pub(crate) fn hooks_impl(&self, repo: &Repository) -> EngineResult<Vec<HookInfo>> {
        let dir = hooks_dir(repo);
        Ok(KNOWN_HOOKS
            .iter()
            .map(|kind| {
                let (present, executable) = hook_state(&dir.join(kind));
                HookInfo {
                    kind: (*kind).to_string(),
                    present,
                    executable,
                }
            })
            .collect())
    }
}

/// Model signature -> git2 signature (author override path).
fn signature_from_model(sig: &GitSignature) -> EngineResult<Signature<'static>> {
    Signature::new(
        &sig.name,
        &sig.email,
        &git2::Time::new(sig.time, sig.offset_minutes),
    )
    .map_err(|e| {
        EngineError::Invalid(format!(
            "invalid author identity `{}` <{}>: {}",
            sig.name, sig.email, e
        ))
    })
}

#[cfg(test)]
mod signoff_tests {
    use super::signed_off_message;
    use git2::Signature;

    fn committer() -> Signature<'static> {
        Signature::new("Ada Lovelace", "ada@example.com", &git2::Time::new(0, 0)).unwrap()
    }

    #[test]
    fn appends_trailer_after_blank_line() {
        let out = signed_off_message("subject\n\nbody", &committer());
        assert_eq!(
            out,
            "subject\n\nbody\n\nSigned-off-by: Ada Lovelace <ada@example.com>"
        );
    }

    #[test]
    fn single_line_body_gets_separated_trailer() {
        let out = signed_off_message("subject", &committer());
        assert_eq!(
            out,
            "subject\n\nSigned-off-by: Ada Lovelace <ada@example.com>"
        );
    }

    #[test]
    fn identical_trailer_is_not_duplicated() {
        let msg = "subject\n\nSigned-off-by: Ada Lovelace <ada@example.com>";
        assert_eq!(signed_off_message(msg, &committer()), msg);
        // Trailing whitespace on the existing trailer still counts.
        let padded = "subject\n\nSigned-off-by: Ada Lovelace <ada@example.com>  ";
        assert_eq!(signed_off_message(padded, &committer()), padded.trim_end());
    }

    #[test]
    fn different_trailer_still_appends() {
        let out = signed_off_message(
            "subject\n\nSigned-off-by: Someone Else <else@example.com>",
            &committer(),
        );
        assert_eq!(
            out,
            "subject\n\nSigned-off-by: Someone Else <else@example.com>\n\nSigned-off-by: Ada Lovelace <ada@example.com>"
        );
    }
}

#[cfg(test)]
mod batch_and_hook_tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_repo(tag: &str) -> (PathBuf, Repository) {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-mutations-unit-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let repo = Repository::init(&dir).expect("init repo");
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Tester").unwrap();
        cfg.set_str("user.email", "tester@example.com").unwrap();
        (dir, repo)
    }

    fn commit_files(repo: &Repository, files: &[(&str, &str)], msg: &str) {
        let mut idx = repo.index().unwrap();
        for (path, body) in files {
            let full = repo.workdir().unwrap().join(path);
            if let Some(p) = full.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::write(&full, body).unwrap();
            idx.add_path(Path::new(path)).unwrap();
        }
        idx.write().unwrap();
        let tree_oid = idx.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &parents)
            .unwrap();
    }

    #[test]
    fn batched_stage_and_unstage_handles_mixed_files_and_hunks() {
        let (dir, repo) = temp_repo("batch-stage");
        commit_files(
            &repo,
            &[
                ("a.txt", "a1\n"),
                ("b.txt", "b1\n"),
                ("hunk.txt", "line1\nline2\nline3\n"),
            ],
            "init",
        );

        // Modify a.txt, delete b.txt, create c.txt, edit hunk.txt.
        std::fs::write(dir.join("a.txt"), "a2\n").unwrap();
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        std::fs::write(dir.join("c.txt"), "c1\n").unwrap();
        std::fs::write(dir.join("hunk.txt"), "line1\nchanged\nline3\n").unwrap();

        let engine = Libgit2Engine::new();
        engine
            .stage_impl(
                &repo,
                &StageRequest {
                    targets: vec![
                        StageTarget::File("a.txt".into()),
                        StageTarget::File("b.txt".into()),
                        StageTarget::File("c.txt".into()),
                        StageTarget::Hunk {
                            path: "hunk.txt".into(),
                            hunk: 0,
                        },
                    ],
                    unstage: false,
                },
            )
            .unwrap();

        {
            let idx = repo.index().unwrap();
            assert!(idx.get_path(Path::new("a.txt"), 0).is_some());
            assert!(idx.get_path(Path::new("b.txt"), 0).is_none());
            assert!(idx.get_path(Path::new("c.txt"), 0).is_some());
            let hunk_blob = repo
                .find_blob(idx.get_path(Path::new("hunk.txt"), 0).unwrap().id)
                .unwrap();
            assert_eq!(hunk_blob.content(), b"line1\nchanged\nline3\n");
        }

        // Batched unstage returns all three whole files to HEAD state in index.
        engine
            .stage_impl(
                &repo,
                &StageRequest {
                    targets: vec![
                        StageTarget::File("a.txt".into()),
                        StageTarget::File("b.txt".into()),
                        StageTarget::File("c.txt".into()),
                    ],
                    unstage: true,
                },
            )
            .unwrap();

        {
            let idx = repo.index().unwrap();
            assert!(idx.get_path(Path::new("b.txt"), 0).is_some());
            assert!(idx.get_path(Path::new("c.txt"), 0).is_none());
            let a_blob = repo
                .find_blob(idx.get_path(Path::new("a.txt"), 0).unwrap().id)
                .unwrap();
            assert_eq!(a_blob.content(), b"a1\n");
        }

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batched_discard_handles_tracked_staged_new_untracked_and_autocrlf() {
        let (dir, repo) = temp_repo("batch-discard");
        commit_files(&repo, &[("a.txt", "a1\na2\n"), ("b.txt", "b1\n")], "init");

        // Modify a.txt + b.txt (stage b.txt), stage a brand new file, and create an untracked file.
        std::fs::write(dir.join("a.txt"), "dirty a\n").unwrap();
        std::fs::write(dir.join("b.txt"), "dirty b\n").unwrap();
        std::fs::write(dir.join("staged_new.txt"), "new\n").unwrap();
        std::fs::write(dir.join("untracked.txt"), "u\n").unwrap();
        {
            let mut idx = repo.index().unwrap();
            idx.add_path(Path::new("b.txt")).unwrap();
            idx.add_path(Path::new("staged_new.txt")).unwrap();
            idx.write().unwrap();
        }

        // Invalid path in the batch must abort BEFORE modifying valid targets.
        let engine = Libgit2Engine::new();
        let err = engine.discard_impl(
            &repo,
            &[
                StageTarget::File("a.txt".into()),
                StageTarget::File("../escape.txt".into()),
            ],
        );
        assert!(err.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "dirty a\n"
        );

        // Enable core.autocrlf = true to verify preloaded EOL check preserves CRLF smudging.
        repo.config()
            .unwrap()
            .set_str("core.autocrlf", "true")
            .unwrap();

        engine
            .discard_impl(
                &repo,
                &[
                    StageTarget::File("a.txt".into()),
                    StageTarget::File("b.txt".into()),
                    StageTarget::File("staged_new.txt".into()),
                    StageTarget::File("untracked.txt".into()),
                ],
            )
            .unwrap();

        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"a1\r\na2\r\n");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"b1\r\n");
        assert!(!dir.join("staged_new.txt").exists());
        assert!(!dir.join("untracked.txt").exists());
        let idx = repo.index().unwrap();
        assert!(idx.get_path(Path::new("staged_new.txt"), 0).is_none());

        drop(idx);
        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hooks_impl_and_commit_hooks_active_honor_custom_hooks_path() {
        let (dir, repo) = temp_repo("hooks-dir");
        let custom = dir.join("my-hooks");
        std::fs::create_dir_all(&custom).unwrap();
        let pre_commit = custom.join("pre-commit");
        std::fs::write(&pre_commit, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&pre_commit, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        repo.config()
            .unwrap()
            .set_str("core.hooksPath", "my-hooks")
            .unwrap();

        let engine = Libgit2Engine::new();
        let hooks = engine.hooks_impl(&repo).unwrap();
        let pc = hooks.iter().find(|h| h.kind == "pre-commit").unwrap();
        assert!(pc.present && pc.executable);
        let post = hooks.iter().find(|h| h.kind == "post-commit").unwrap();
        assert!(!post.present && !post.executable);
        assert!(commit_hooks_active(&repo));
        assert!(!hook_active(&repo, "pre-push"));

        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
