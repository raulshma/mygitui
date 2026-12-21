//! Workdir-relative path validation shared by the engine's filesystem
//! writers and the workspace IPC layer: every IPC-supplied path joined
//! against the repository root must be relative, must not escape the root,
//! and (on Windows) must carry no drive/UNC prefix.

use std::path::{Path, PathBuf};

use super::git_engine::{EngineError, EngineResult};

/// Validate a workdir-relative path (no absolute form, no `..`, no Windows
/// prefixes, must stay inside `root`) and return the joined absolute path.
/// Single source of truth: the workspace layer's mutating commands and the
/// engine's workdir writers both call this so the rules cannot diverge.
pub(crate) fn validate_rel_path(root: &Path, path: &str) -> Result<PathBuf, String> {
    if path.is_empty() {
        return Err("path is empty".into());
    }
    let relative = Path::new(path);
    if relative.is_absolute() || has_windows_prefix(relative) {
        return Err(format!("path must be workdir-relative: `{path}`"));
    }
    if relative
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(format!("path must not contain `..`: `{path}`"));
    }
    let full = root.join(relative);
    // Belt and braces: a drive-relative form like `C:foo` slips past the
    // absolute check but `join` replaces the base with it — the containment
    // check catches every replacement case.
    if full.strip_prefix(root).is_err() {
        return Err(format!("path escapes the repository: `{path}`"));
    }
    Ok(full)
}

/// Engine-facing wrapper for the workdir writers: same rules, mapped onto
/// [`EngineError::Invalid`].
pub(crate) fn validate_workdir_path(root: &Path, path: &str) -> EngineResult<PathBuf> {
    validate_rel_path(root, path).map_err(EngineError::Invalid)
}

/// True when `path` carries a Windows prefix (`C:\`, `\\?\C:\`, `\\server`).
pub(crate) fn has_windows_prefix(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Component;
        matches!(
            path.components().next(),
            Some(Component::Prefix(_)) | Some(Component::RootDir)
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

// -- Symlink containment (ADR 0020) -------------------------------------------
//
// Symlinks are their own File kind and are never auto-followed by a
// preview. `validate_rel_path` above is lexical, so a link *inside* the
// workdir can still point anywhere; the helpers here decide where a link
// resolves and gate every workdir read behind that answer.

/// Where the symlink at `link` points, as a path relative to `root`
/// (forward slashes): `Some` only when the whole link chain resolves
/// inside `root`, `None` when it escapes. A broken link still names its
/// would-be file: it resolves lexically against the link's real parent
/// directory, so "open target" can surface "not found" instead of
/// hiding the link (a link loop lands here too — harmless, since nothing
/// follows targets recursively). `Err` only when the link cannot be read.
pub(crate) fn symlink_target_rel(root: &Path, link: &Path) -> Result<Option<String>, String> {
    let target =
        std::fs::read_link(link).map_err(|e| format!("reading link `{}`: {e}", link.display()))?;
    // An existing target: the canonical chain decides, every link in it
    // included (a relative target is resolved from the link's directory).
    if let (Ok(root), Ok(real)) = (std::fs::canonicalize(root), std::fs::canonicalize(link)) {
        return Ok(inside_rel(&root, &real));
    }
    let Some(parent) = link.parent() else {
        return Ok(None);
    };
    let (Ok(root), Ok(parent)) = (std::fs::canonicalize(root), std::fs::canonicalize(parent))
    else {
        return Ok(None);
    };
    let joined = if target.is_absolute() {
        target
    } else {
        parent.join(&target)
    };
    Ok(inside_rel(&root, &normalize_lexically(&joined)))
}

/// Guard for workdir reads that must not follow a link out of the
/// workdir: `full` is an already validated in-root path, `path` its
/// workdir-relative form for the error. Every link in the chain — a
/// linked parent directory included — must resolve inside `root`; the
/// canonical answer decides for paths that exist, and each symlink
/// component is judged on its own for broken or missing tails.
pub(crate) fn refuse_outside_symlink(root: &Path, full: &Path, path: &str) -> Result<(), String> {
    let refuse = |why: &str| -> String {
        format!("`{path}` is a symlink to a target outside the workdir ({why})")
    };
    // Existing target: one canonicalization judges every component at
    // once, directory links included.
    if std::fs::metadata(full).is_ok() {
        if let (Ok(real_root), Ok(real)) =
            (std::fs::canonicalize(root), std::fs::canonicalize(full))
        {
            if real.strip_prefix(&real_root).is_err() {
                return Err(refuse("resolves outside"));
            }
            return Ok(());
        }
    }
    // Broken or missing tail: judge each existing symlink component
    // between `root` and `full` (a directory link escaping the root
    // refuses the whole path under it).
    let Ok(rel) = full.strip_prefix(root) else {
        return Err(refuse("not under the workdir root"));
    };
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component.as_os_str());
        let is_link = std::fs::symlink_metadata(&current)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if is_link && symlink_target_rel(root, &current)?.is_none() {
            return Err(refuse("resolves outside"));
        }
    }
    Ok(())
}

/// `real` relative to `root` (forward slashes), or `None` when it is not
/// under `root` at all.
fn inside_rel(root: &Path, real: &Path) -> Option<String> {
    real.strip_prefix(root)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
}

/// Resolve `.` and `..` components without touching the filesystem
/// (`..` past the anchor is kept, so a containment check rejects it).
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::validate_rel_path;

    fn root() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mygitui-paths-{}", std::process::id()))
    }

    #[test]
    fn plain_relative_path_passes() {
        let joined = validate_rel_path(&root(), "src/lib/main.rs").expect("valid");
        assert_eq!(joined, root().join("src/lib/main.rs"));
    }

    #[test]
    fn empty_path_is_rejected() {
        assert!(validate_rel_path(&root(), "").is_err());
    }

    #[test]
    fn absolute_path_is_rejected() {
        assert!(validate_rel_path(&root(), "/etc/passwd").is_err());
    }

    #[test]
    fn parent_components_are_rejected() {
        assert!(validate_rel_path(&root(), "../outside").is_err());
        assert!(validate_rel_path(&root(), "foo/../../bar").is_err());
        assert!(validate_rel_path(&root(), "foo/./bar/../baz").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_and_unc_forms_are_rejected() {
        use std::path::Path;
        let root = Path::new(r"C:\repo");
        for bad in ["C:\\evil", "C:evil", "\\\\server\\share\\x", "\\repo\\x"] {
            assert!(validate_rel_path(root, bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_targets_resolve_only_inside_the_root() {
        use super::{refuse_outside_symlink, symlink_target_rel};
        let base = std::env::temp_dir().join(format!("mygitui-paths-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("repo"), base.join("outside"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("src/real.txt"), b"hi").unwrap();
        std::fs::write(outside.join("secret.txt"), b"s3cret").unwrap();
        std::os::unix::fs::symlink("src/real.txt", root.join("in-file")).unwrap();
        std::os::unix::fs::symlink("../outside/secret.txt", root.join("escaping")).unwrap();
        std::os::unix::fs::symlink("src/missing.txt", root.join("broken-in")).unwrap();
        std::os::unix::fs::symlink("../../etc/passwd", root.join("broken-out")).unwrap();
        std::os::unix::fs::symlink("loop-b", root.join("loop-a")).unwrap();
        std::os::unix::fs::symlink("loop-a", root.join("loop-b")).unwrap();
        std::os::unix::fs::symlink("../outside", root.join("linkdir-out")).unwrap();
        std::os::unix::fs::symlink("src", root.join("linkdir-in")).unwrap();

        assert_eq!(
            symlink_target_rel(&root, &root.join("in-file")).unwrap(),
            Some("src/real.txt".into())
        );
        assert_eq!(
            symlink_target_rel(&root, &root.join("broken-in")).unwrap(),
            Some("src/missing.txt".into())
        );
        // Escape and broken-escape resolve to "not inside"; a link loop
        // cannot be canonicalized, so it lands on the lexical fallback
        // (inside — and harmless: nothing follows targets recursively).
        for name in ["escaping", "broken-out"] {
            assert_eq!(
                symlink_target_rel(&root, &root.join(name)).unwrap(),
                None,
                "{name}"
            );
        }
        assert_eq!(
            symlink_target_rel(&root, &root.join("loop-a")).unwrap(),
            Some("loop-b".into())
        );

        // The read guard follows the same verdict.
        refuse_outside_symlink(&root, &root.join("src/real.txt"), "src/real.txt").unwrap();
        refuse_outside_symlink(&root, &root.join("in-file"), "in-file").unwrap();
        let err = refuse_outside_symlink(&root, &root.join("escaping"), "escaping")
            .expect_err("outside target refused");
        assert!(err.contains("outside the workdir"), "{err}");

        // A linked parent directory cannot smuggle a read outside either:
        // existing files under it, missing tails under it, and broken
        // links reached through it all refuse; an inside directory link
        // reads through.
        for rel in [
            "linkdir-out/secret.txt",
            "linkdir-out/missing.txt",
            "linkdir-out/nope/deep.txt",
        ] {
            let err = refuse_outside_symlink(&root, &root.join(rel), rel)
                .expect_err(&format!("{rel} must be refused"));
            assert!(err.contains("outside the workdir"), "{rel}: {err}");
        }
        refuse_outside_symlink(
            &root,
            &root.join("linkdir-in/real.txt"),
            "linkdir-in/real.txt",
        )
        .unwrap();
        refuse_outside_symlink(
            &root,
            &root.join("linkdir-in/missing.txt"),
            "linkdir-in/missing.txt",
        )
        .unwrap();

        std::fs::remove_dir_all(&base).unwrap();
    }
}
