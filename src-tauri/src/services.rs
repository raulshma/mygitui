//! WP0 service extraction (spec 01.1): transport-free service surfaces the
//! daemon adapter, the desktop shim, and (behind the legacy fallback) the
//! SSH engine all sit behind.
//!
//! - [`EngineService`] — git read/mutation surface over an opened repo
//!   handle (wraps the existing `GitEngine`/`GitEngineM3`/`GitEngineM12`
//!   trait objects in `repo::RepoHandle`).
//! - [`WorkspaceService`] — filesystem surface over a Checkout root
//!   (wraps `workspace::*_impl`).
//! - [`ForgeService`] — `gh` surface with a Host-local [`ForgeRepo`]
//!   (wraps `forge::*_sync`); remote (SSH-device) forge stays in the
//!   legacy fallback adapter ([`LegacyFallbackAdapter`]).
//!
//! The Tauri IPC handlers remain the desktop shim for the in-process path
//! today; the daemon (`host::daemon`) dispatches MGP ops through
//! [`LocalServices`]. New code must go through these traits, not call
//! engine/workspace/forge internals directly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::forge::ForgeRepo;
use crate::repo::{RepoHandle, RepoManager};
use crate::workspace;
use crate::workspace::{DirListing, FileIndex, FileMeta, NewEntryKind};

// ---------------------------------------------------------------------------
// EngineService
// ---------------------------------------------------------------------------

/// The engine bundle for one opened repository, transport-free. Implementors
/// are the existing trait objects; this trait exists so the daemon can hold
/// `Arc<dyn EngineService>` without knowing about Tauri or SSH.
pub trait EngineService: Send + Sync {
    fn handle(&self) -> &Arc<RepoHandle>;
    fn root(&self) -> &Path;
    fn git_dir(&self) -> &Path;
}

pub struct LocalEngineService {
    handle: Arc<RepoHandle>,
}

impl LocalEngineService {
    pub fn new(handle: Arc<RepoHandle>) -> Self {
        Self { handle }
    }
}

impl EngineService for LocalEngineService {
    fn handle(&self) -> &Arc<RepoHandle> {
        &self.handle
    }
    fn root(&self) -> &Path {
        &self.handle.root
    }
    fn git_dir(&self) -> &Path {
        &self.handle.git_dir
    }
}

/// Opens repositories for the daemon (no watcher AppHandle coupling: the
/// daemon drives its own watcher broadcast off `RepoManager` generation
/// bumps is out of scope here — `open_unwatched` + explicit status calls).
pub struct EngineServiceFactory {
    manager: Arc<RepoManager>,
}

impl EngineServiceFactory {
    pub fn new(manager: Arc<RepoManager>) -> Self {
        Self { manager }
    }
    pub fn manager(&self) -> &Arc<RepoManager> {
        &self.manager
    }
    pub fn open(&self, path: &Path) -> Result<Arc<dyn EngineService>, String> {
        let info = self
            .manager
            .open_unwatched(path)
            .map_err(|e| e.to_string())?;
        let handle = self
            .manager
            .get(&info.repo_id)
            .ok_or_else(|| "repo vanished after open".to_string())?;
        Ok(Arc::new(LocalEngineService::new(handle)))
    }
    pub fn get(&self, root: &Path) -> Option<Arc<dyn EngineService>> {
        // RepoManager keys by ephemeral RepoId; the daemon keeps its own
        // root → handle map in SessionManager checkouts, so lookup by id
        // goes through `manager.get`. This helper is for callers that
        // already hold the RepoId.
        let _ = root;
        None
    }
    pub fn by_id(&self, id: &crate::engine::types::RepoId) -> Option<Arc<dyn EngineService>> {
        self.manager
            .get(id)
            .map(|h| Arc::new(LocalEngineService::new(h)) as Arc<dyn EngineService>)
    }
}

// ---------------------------------------------------------------------------
// WorkspaceService
// ---------------------------------------------------------------------------

pub trait WorkspaceService: Send + Sync {
    fn root(&self) -> &Path;
    fn list_dir(&self, path: &str, include_ignored: bool) -> Result<DirListing, String>;
    fn stat_file(&self, path: &str) -> Result<FileMeta, String>;
    fn read_file(&self, path: &str, cap_bytes: usize) -> Result<Vec<u8>, String>;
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
        let full = self.full(path)?;
        let meta = std::fs::metadata(&full).map_err(|e| format!("stat `{path}`: {e}"))?;
        if (meta.len() as usize) > cap_bytes {
            return Err(format!(
                "`{path}` is {} bytes (cap {cap_bytes})",
                meta.len()
            ));
        }
        std::fs::read(&full).map_err(|e| format!("read `{path}`: {e}"))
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
pub struct LocalServices {
    pub engine: Arc<dyn EngineService>,
    pub workspace: Arc<dyn WorkspaceService>,
    pub forge: Arc<dyn ForgeService>,
}

impl LocalServices {
    pub fn for_handle(handle: Arc<RepoHandle>) -> Self {
        let root = handle.root.clone();
        Self {
            workspace: Arc::new(LocalWorkspaceService::new(root.clone())),
            forge: Arc::new(LocalForgeService::new(root)),
            engine: Arc::new(LocalEngineService::new(handle)),
        }
    }
}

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
}
