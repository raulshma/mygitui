//! Final-path resolution for paths that may cross Windows reparse points.
//!
//! `std::fs::canonicalize` is the fast path, but Windows refuses it (like
//! any `realpath`) with `ERROR_UNTRUSTED_MOUNT_POINT` (448) when the calling
//! process has RedirectionGuard (`ProcessRedirectionTrustPolicy`) enforced
//! and the path contains a junction/symlink created by a non-admin user.
//! On Windows we therefore fall back to a component-wise walk using
//! `symlink_metadata` + `read_link` — both open the reparse point itself
//! without traversing it — so resolving still works under the mitigation.

use std::path::{Path, PathBuf};

/// Strips the `\\?\` verbatim prefix Windows `canonicalize()` adds (dunce
/// style). OpenCode's per-request directory resolution rejects both the
/// verbatim prefix and backslashes — see [`crate::opencode::normalize_directory`].
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{stripped}"));
    }
    if let Some(stripped) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(stripped.to_string());
    }
    path
}

/// Final real path of `path`, best-effort: resolves junctions/symlinks/subst
/// drives away and reattaches a non-existent tail, verbatim-stripped. When
/// nothing resolves, `path` is returned unchanged.
///
/// On Windows the canonicalize fast path is followed by a non-traversing
/// reparse-point walk (see the module docs) for RedirectionGuard contexts
/// where `canonicalize` is refused.
pub(crate) fn resolve_final_path(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return strip_verbatim(resolved);
    }
    #[cfg(windows)]
    {
        let rebuilt = resolve_windows_reparse_components(path);
        canonicalize_nearest_ancestor(&rebuilt).unwrap_or(rebuilt)
    }
    #[cfg(not(windows))]
    {
        canonicalize_nearest_ancestor(path).unwrap_or_else(|| path.to_path_buf())
    }
}

/// Canonicalizes the nearest existing ancestor and reattaches the missing
/// tail (verbatim-stripped). `None` when no ancestor canonicalizes.
fn canonicalize_nearest_ancestor(path: &Path) -> Option<PathBuf> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut ancestor = path;
    while let Some(parent) = ancestor.parent() {
        if let Some(name) = ancestor.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(resolved) = parent.canonicalize() {
            let mut out = strip_verbatim(resolved);
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        ancestor = parent;
    }
    None
}

/// Resolved form of an absolute directory env value for the child
/// environment; `None` for empty/relative values (a relative root would
/// resolve against the wrong cwd in the child).
pub(crate) fn resolve_dir_value(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if value.is_empty() || !path.is_absolute() {
        return None;
    }
    Some(resolve_final_path(path))
}

/// Component-wise path rebuild that dereferences Windows reparse points
/// without traversing them, reattaching any non-existent tail. Each component
/// is probed by `symlink_metadata` on the already-resolved prefix, so the
/// only syscall crossing the reparse point is `read_link` (which opens with
/// `FILE_FLAG_OPEN_REPARSE_POINT`), never a traversal — this is what works
/// when RedirectionGuard refuses `CreateFileW`/`canonicalize`.
#[cfg(windows)]
fn resolve_windows_reparse_components(path: &Path) -> PathBuf {
    use std::os::windows::fs::MetadataExt;
    use std::path::Component;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const MAX_REPARSE_HOPS: usize = 16;

    let mut current = path.to_path_buf();
    for _ in 0..MAX_REPARSE_HOPS {
        let mut rebuilt = PathBuf::new();
        let mut redirected = false;
        let mut components = current.components();
        while let Some(comp) = components.next() {
            match comp {
                Component::Prefix(prefix) => rebuilt.push(prefix.as_os_str()),
                Component::RootDir => rebuilt.push(comp.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    rebuilt.pop();
                }
                Component::Normal(part) => {
                    rebuilt.push(part);
                    let Ok(meta) = std::fs::symlink_metadata(&rebuilt) else {
                        // Missing tail: keep the remaining components verbatim.
                        rebuilt.extend(components);
                        break;
                    };
                    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                        || meta.file_type().is_symlink()
                    {
                        if let Ok(raw_target) = std::fs::read_link(&rebuilt) {
                            if let Some(target) = normalize_windows_reparse_target(&raw_target) {
                                if target.is_absolute() {
                                    rebuilt = target;
                                } else {
                                    rebuilt.pop();
                                    rebuilt.push(target);
                                }
                                rebuilt.extend(components);
                                redirected = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if !redirected {
            return rebuilt;
        }
        current = rebuilt;
    }
    current
}

/// Normalizes the target `std::fs::read_link` returns on Windows: strips
/// `\\?\` / `\??\` verbatim device prefixes when they name a DOS path or UNC
/// share. Volume-GUID targets (`\\?\Volume{…}`) cannot be expressed as a
/// DOS path and are rejected (`None`) so the caller leaves them alone.
#[cfg(windows)]
fn normalize_windows_reparse_target(raw: &Path) -> Option<PathBuf> {
    let text = raw.to_string_lossy();
    let normalized = if let Some(unc) = text
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| text.strip_prefix(r"\??\UNC\"))
    {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(local) = text
        .strip_prefix(r"\\?\")
        .or_else(|| text.strip_prefix(r"\??\"))
    {
        let bytes = local.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            PathBuf::from(local)
        } else {
            return None;
        }
    } else {
        raw.to_path_buf()
    };
    let check = normalized.to_string_lossy();
    if check.starts_with(r"\\?\") || check.starts_with(r"\??\") {
        return None;
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-reparse-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_final_path_reattaches_missing_tail() {
        let dir = unique_dir("final-path");
        let missing = dir.join("nope").join("deep");
        let expected = strip_verbatim(dir.canonicalize().unwrap())
            .join("nope")
            .join("deep");
        assert_eq!(resolve_final_path(&missing), expected);
        assert_eq!(
            resolve_final_path(&dir),
            strip_verbatim(dir.canonicalize().unwrap())
        );
        // Nothing canonicalizes (relative nonsense): returned unchanged.
        let stray = Path::new("mygitui-no-such-dir-xyz/deep");
        assert_eq!(resolve_final_path(stray), stray);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_dir_value_resolves_absolute_dirs_only() {
        let dir = unique_dir("env-dir");
        assert_eq!(
            resolve_dir_value(&dir.display().to_string()),
            Some(strip_verbatim(dir.canonicalize().unwrap()))
        );
        assert_eq!(resolve_dir_value(""), None);
        assert_eq!(resolve_dir_value("relative/dir"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Enables RedirectionGuard in a subprocess, then verifies the
    /// component-wise resolver still dereferences a user-created junction
    /// (where `canonicalize`/`realpath` is refused with error 448).
    #[cfg(windows)]
    #[test]
    fn resolve_final_path_dereferences_junction_under_redirection_guard() {
        const CHILD_ENV: &str = "MYGITUI_TEST_RG_JUNCTION_CHILD";
        const TEST_NAME: &str =
            "reparse::tests::resolve_final_path_dereferences_junction_under_redirection_guard";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn RedirectionGuard child test");
            assert!(
                output.status.success(),
                "child failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // Create the junction before enabling the policy so the link is marked
        // untrusted by the (medium-IL) creating token, then resolve under it.
        let root = unique_dir("rg-junction");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let junction = root.join("link");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real)
            .status()
            .expect("mklink /J");
        assert!(status.success(), "mklink /J failed: {status}");
        let expected = strip_verbatim(real.canonicalize().unwrap());

        crate::redirection_guard::set_enforced_for_tests();

        let resolved = resolve_final_path(&junction);
        assert_eq!(
            resolved.to_string_lossy().to_ascii_lowercase(),
            expected.to_string_lossy().to_ascii_lowercase()
        );

        // Child paths through the junction resolve too, including a missing tail.
        let nested = resolve_final_path(&junction.join("missing").join("tail"));
        let expected_nested = expected.join("missing").join("tail");
        assert_eq!(
            nested.to_string_lossy().to_ascii_lowercase(),
            expected_nested.to_string_lossy().to_ascii_lowercase()
        );

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&real);
        let _ = std::fs::remove_dir_all(&root);
    }
}
