//! WP0 service extraction (spec 01.1): transport-free service surfaces the
//! daemon adapter, the desktop shim, and (behind the legacy fallback) the
//! SSH engine all sit behind.
//!
//! - [`WorkspaceService`] — filesystem surface over a Checkout root
//!   (wraps `workspace::*_impl`).
//! - [`ForgeService`] — `gh` surface with a Host-local [`ForgeRepo`]
//!   (wraps `forge::*_sync`); remote (SSH-device) forge stays in the
//!   legacy fallback adapter ([`LegacyFallbackAdapter`]).
//!
//! The Tauri IPC handlers remain the desktop shim for the in-process path
//! today; the daemon (`host::daemon`) dispatches MGP ops through the
//! `Local*Service` bundles above. New code must go through these traits,
//! not call engine/workspace/forge internals directly.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use crate::engine::types::BlobInfo;
use crate::forge::ForgeRepo;
use crate::search::{SearchQuery, SearchResponse};
use crate::workspace;
use crate::workspace::{DirListing, FileIndex, FileMeta, NewEntryKind};

// ---------------------------------------------------------------------------
// WorkspaceService
// ---------------------------------------------------------------------------

pub trait WorkspaceService: Send + Sync {
    fn root(&self) -> &Path;
    fn list_dir(&self, path: &str, include_ignored: bool) -> Result<DirListing, String>;
    fn stat_file(&self, path: &str) -> Result<FileMeta, String>;
    fn read_file(&self, path: &str, cap_bytes: usize) -> Result<Vec<u8>, String>;
    /// Missing file → empty bytes (mirrors `repo_read_file`'s documented
    /// "no preview written" behavior in the in-process engine).
    fn read_file_or_empty(&self, path: &str, cap_bytes: usize) -> Result<Vec<u8>, String>;
    /// Bounded slice of a workdir file plus its total size — the worktree
    /// side of `repo_read_range` (ADR 0020): the chunk whole-file reads
    /// are assembled from on this lane, and the hex fallback's page unit.
    fn read_range(&self, path: &str, offset: u64, length: usize) -> Result<(Vec<u8>, u64), String>;
    /// Kind, MIME and size of a workdir file from one bounded head read —
    /// the worktree side of `repo_blob_info` (ADR 0020). A symlink reports
    /// itself.
    fn blob_info(&self, path: &str) -> Result<BlobInfo, String>;
    fn write_file(
        &self,
        path: &str,
        content: &[u8],
        expected_mtime_ms: Option<u128>,
    ) -> Result<FileMeta, String>;
    fn create_entry(&self, path: &str, kind: NewEntryKind) -> Result<(), String>;
    fn rename_entry(&self, path: &str, new_path: &str) -> Result<(), String>;
    fn delete_entry(&self, path: &str) -> Result<(), String>;
    fn file_index(&self) -> Result<FileIndex, String>;
    /// Repository-wide text search (same body as the Tauri command's local
    /// lane; the daemon dispatches through this service surface).
    fn search(&self, query: &SearchQuery, cancel: &AtomicBool) -> Result<SearchResponse, String>;
    /// In-app Host path picker (spec 04.1.1): absolute-path `list_dir` for
    /// destination picking outside a Checkout (clone/worktree/archive dest).
    fn list_dir_absolute(&self, abs_path: &Path) -> Result<Vec<(String, bool)>, String>;
}

pub struct LocalWorkspaceService {
    root: PathBuf,
}

impl LocalWorkspaceService {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    fn full(&self, rel: &str) -> Result<PathBuf, String> {
        workspace::validate_rel_path(&self.root, rel)
    }
}

const PICKER_CAP: usize = 500;

impl WorkspaceService for LocalWorkspaceService {
    fn root(&self) -> &Path {
        &self.root
    }
    fn list_dir(&self, path: &str, include_ignored: bool) -> Result<DirListing, String> {
        workspace::list_dir_impl(&self.root, path, include_ignored, &[], PICKER_CAP)
    }
    fn stat_file(&self, path: &str) -> Result<FileMeta, String> {
        workspace::stat_file_impl(&self.root, path)
    }
    fn read_file(&self, path: &str, cap_bytes: usize) -> Result<Vec<u8>, String> {
        // The same guarded read as the in-process `repo_read_file`: path
        // validation, the workdir symlink guard, the cap.
        workspace::read_file_impl(&self.root, path, cap_bytes as u64)?
            .ok_or_else(|| format!("`{path}` not found in the working tree"))
    }
    fn read_file_or_empty(&self, path: &str, cap_bytes: usize) -> Result<Vec<u8>, String> {
        workspace::read_file_impl(&self.root, path, cap_bytes as u64).map(Option::unwrap_or_default)
    }
    fn read_range(&self, path: &str, offset: u64, length: usize) -> Result<(Vec<u8>, u64), String> {
        workspace::read_range_impl(&self.root, path, offset, length)
    }
    fn blob_info(&self, path: &str) -> Result<BlobInfo, String> {
        workspace::worktree_blob_info(&self.root, path)
    }
    fn write_file(
        &self,
        path: &str,
        content: &[u8],
        expected_mtime_ms: Option<u128>,
    ) -> Result<FileMeta, String> {
        workspace::write_file_impl(&self.root, path, content, expected_mtime_ms)
    }
    fn create_entry(&self, path: &str, kind: NewEntryKind) -> Result<(), String> {
        workspace::create_entry_impl(&self.root, path, kind)
    }
    fn rename_entry(&self, path: &str, new_path: &str) -> Result<(), String> {
        workspace::rename_entry_impl(&self.root, path, new_path)
    }
    fn delete_entry(&self, path: &str) -> Result<(), String> {
        // `workspace::delete_entry_impl` is test-only (the production path
        // checkpoints first); the daemon service refuses `.git` internals
        // and submodule checkouts, then removes without a checkpoint —
        // callers that need undo snapshot via checkpoint_create first.
        if path.split('/').any(|c| c == ".git") {
            return Err(format!("refusing to delete inside `.git`: `{path}`"));
        }
        let full = self.full(path)?;
        if full.join(".git").exists() && full.is_dir() {
            return Err(format!(
                "`{path}` is a submodule checkout; open it as its own repo"
            ));
        }
        if full.is_dir() {
            std::fs::remove_dir_all(&full).map_err(|e| format!("deleting `{path}`: {e}"))
        } else {
            std::fs::remove_file(&full).map_err(|e| format!("deleting `{path}`: {e}"))
        }
    }
    fn file_index(&self) -> Result<FileIndex, String> {
        workspace::file_index_impl(&self.root)
    }
    fn search(&self, query: &SearchQuery, cancel: &AtomicBool) -> Result<SearchResponse, String> {
        crate::search::search_impl(&self.root, query, cancel)
    }
    fn list_dir_absolute(&self, abs_path: &Path) -> Result<Vec<(String, bool)>, String> {
        // Picker is Host-filesystem-global (not Checkout-relative): read the
        // absolute path directly, never following `.git` internals. Callers
        // (daemon) additionally restrict writes; listing is read-only.
        let meta =
            std::fs::metadata(abs_path).map_err(|e| format!("stat {}: {e}", abs_path.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} is not a directory", abs_path.display()));
        }
        let mut out = Vec::new();
        let rd =
            std::fs::read_dir(abs_path).map_err(|e| format!("list {}: {e}", abs_path.display()))?;
        for entry in rd.flatten() {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            out.push((entry.path().to_string_lossy().into_owned(), is_dir));
            if out.len() >= PICKER_CAP {
                break;
            }
        }
        out.sort();
        // Ascending, directories first for picker UX.
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// ForgeService
// ---------------------------------------------------------------------------

pub trait ForgeService: Send + Sync {
    fn status(&self) -> Result<serde_json::Value, String>;
    fn hosts(&self) -> Result<Vec<String>, String>;
    fn context(&self) -> Result<serde_json::Value, String>;
    fn pr_list(&self, state: &str) -> Result<serde_json::Value, String>;
}

pub struct LocalForgeService {
    repo: ForgeRepo,
}

impl LocalForgeService {
    pub fn new(root: PathBuf) -> Self {
        Self {
            repo: ForgeRepo { root, remote: None },
        }
    }
    pub fn repo(&self) -> &ForgeRepo {
        &self.repo
    }
}

impl ForgeService for LocalForgeService {
    fn status(&self) -> Result<serde_json::Value, String> {
        serde_json::to_value(crate::forge::status_sync()).map_err(|e| e.to_string())
    }
    fn hosts(&self) -> Result<Vec<String>, String> {
        Ok(crate::forge::hosts_sync())
    }
    fn context(&self) -> Result<serde_json::Value, String> {
        serde_json::to_value(crate::forge::context_sync(&self.repo, None))
            .map_err(|e| e.to_string())
    }
    fn pr_list(&self, state: &str) -> Result<serde_json::Value, String> {
        let list = crate::forge::pr_list_sync(&self.repo, state).map_err(|e| e.to_string())?;
        serde_json::to_value(list).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Legacy fallback adapter (spec 06.4): the SSH RemoteGitEngine surface is
// frozen; daemon code never touches it. Device rows keep using the existing
// remote::commands path labelled "SSH fallback (legacy)".
// ---------------------------------------------------------------------------

pub struct LegacyFallbackAdapter;

impl LegacyFallbackAdapter {
    pub const LABEL: &'static str = "SSH fallback (legacy)";
    pub fn is_legacy_root(root: &str) -> bool {
        root.starts_with("ssh://")
    }
}

/// The bundle the daemon adapter holds per Checkout.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_root_detection() {
        assert!(LegacyFallbackAdapter::is_legacy_root(
            "ssh://abc-123/home/u/repo"
        ));
        assert!(!LegacyFallbackAdapter::is_legacy_root("/home/u/repo"));
    }

    #[test]
    fn workspace_service_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-svc-ws-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        git2::Repository::init(&dir).unwrap();
        std::fs::write(dir.join("sub/hello.txt"), b"hi").unwrap();
        let svc = LocalWorkspaceService::new(dir.clone());
        let listing = svc.list_dir("sub", false).unwrap();
        assert!(listing
            .entries
            .iter()
            .any(|e| e.path == "sub/hello.txt" || e.name == "hello.txt"));
        let picked = svc.list_dir_absolute(&dir).unwrap();
        assert!(picked
            .iter()
            .any(|(p, is_dir)| p.ends_with("sub") && *is_dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_service_reads_share_the_in_process_guards() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-svc-read-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let body: Vec<u8> = (0u8..=99).collect();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/blob.bin"), &body).unwrap();
        let svc = LocalWorkspaceService::new(dir.clone());

        assert_eq!(svc.read_file("sub/blob.bin", 1 << 20).unwrap(), body);
        // The cap is the caller's, as on the in-process `repo_read_file`.
        assert!(svc.read_file("sub/blob.bin", 10).is_err());
        // Missing: an error for `read_file`, the documented empty content
        // for the conflict-editor read.
        assert!(svc.read_file("nope.txt", 1 << 20).is_err());
        assert!(svc
            .read_file_or_empty("nope.txt", 1 << 20)
            .unwrap()
            .is_empty());

        let (tail, size) = svc.read_range("sub/blob.bin", 90, 1 << 20).unwrap();
        assert_eq!((tail, size), (body[90..].to_vec(), 100));
        // A zero-length range is the metadata-only size probe the daemon
        // uses before a one-shot read.
        assert_eq!(
            svc.read_range("sub/blob.bin", 0, 0).unwrap(),
            (Vec::new(), 100)
        );
        assert_eq!(svc.blob_info("sub/blob.bin").unwrap().size, 100);

        // Path discipline holds on every read.
        assert!(svc.read_file("../outside.txt", 1 << 20).is_err());
        assert!(svc.read_range("../outside.txt", 0, 16).is_err());
        assert!(svc.blob_info("../outside.txt").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../outside.txt", dir.join("escape")).unwrap();
            assert!(svc.read_file("escape", 1 << 20).is_err());
            assert!(svc.read_range("escape", 0, 16).is_err());
            // The link itself is reported as a symlink, never followed.
            assert_eq!(
                svc.blob_info("escape").unwrap().kind,
                crate::filekind::FileKind::Symlink
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
