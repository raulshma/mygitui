//! Maintenance/health lane: `repo_health` probes, `maintenance_run` (gc /
//! prune / commit-graph / pack-refs / count-objects / fsck), archive +
//! bundle exports, sparse-checkout, and `git lfs` commands. CLI-heavy: the
//! arg guards live next to the other CLI-lane guards in `maintenance.rs`
//! (`archive_arg_ok` / `clone_args_ok` are thin aliases).

use tauri::State;

use crate::engine::git_engine::EngineError;
use crate::engine::types::{LfsLock, LfsStatus, RepoHealth, RepoId, SparseInfo};
use crate::repo::RepoManager;

use super::{
    enqueue_cli_mutation, enqueue_remote_mutation, enqueue_remote_read, finish_op, get_handle,
};

// ---------- M11: repo health / maintenance / sparse / LFS / archive ----------

/// Health snapshot (fs-only, fast; safe to poll from a panel).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_health(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<RepoHealth, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // The local probe walks the fs at `root`; remote repos probe on the
        // device through the engine instead.
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "health",
            move |git, _ws| git.repo_health(),
        ))
        .await;
    }
    let root = handle.root.clone();
    let git_dir = handle.git_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Ok(crate::maintenance::repo_health(
            std::path::Path::new(&root),
            std::path::Path::new(&git_dir),
        ))
    })
    .await
    .map_err(|e| format!("repo_health task failed: {e}"))?
}

/// Runs one maintenance op on the op queue (`gc`, `prune`, `commit_graph`,
/// `pack_refs`, `count_objects`); resolves with the command output.
#[tauri::command(rename_all = "snake_case")]
pub async fn maintenance_run(
    repo_id: RepoId,
    op: String,
    state: State<'_, RepoManager>,
) -> Result<String, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Same op set as local; the remote engine runs each one on the
        // device and returns a matching summary string.
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "maintenance",
            move |git, _ws| git.maintenance_run(&op),
        ))
        .await;
    }
    let root = handle.root.clone();
    let git_dir = handle.git_dir.clone();
    finish_op(enqueue_cli_mutation(&handle, "maintenance", move |_ctx| {
        let workdir = std::path::Path::new(&root);
        let parsed = match op.as_str() {
            "gc" => crate::maintenance::MaintenanceOp::Gc,
            "prune" => crate::maintenance::MaintenanceOp::Prune,
            "commit_graph" => crate::maintenance::MaintenanceOp::CommitGraph,
            "pack_refs" => crate::maintenance::MaintenanceOp::PackRefs,
            // Exact object counts (parses count-objects -v into a summary).
            "count_objects" => {
                return crate::maintenance::count_objects(workdir)
                    .map(|(loose, packed_kib)| {
                        format!("loose objects: {loose}, packed size: {packed_kib} KiB")
                    })
                    .map_err(EngineError::cli);
            }
            // M12: dangling-object census — needs stderr capture, so it
            // bypasses plain `git_run` and writes the fsck.json cache.
            "fsck" => {
                return crate::maintenance::fsck_run(workdir, &git_dir)
                    .map(|(dangling, samples)| {
                        format!(
                            "dangling objects: {dangling}{}",
                            if samples.is_empty() {
                                String::new()
                            } else {
                                format!(" (e.g. {})", samples.first().unwrap_or(&String::new()))
                            }
                        )
                    })
                    .map_err(EngineError::cli);
            }
            other => {
                return Err(EngineError::Invalid(format!(
                    "unknown maintenance op `{other}`"
                )));
            }
        };
        let args = parsed.args();
        crate::maintenance::git_run(workdir, args).map_err(EngineError::cli)
    }))
    .await
}

/// Arguments reach `git archive` as argv entries (never a shell), but the
/// IPC contract promises a metacharacter guard on `spec`/`destination`:
/// reject shell metacharacters, control characters, and option-shaped
/// values (a leading `-` would be parsed as a flag). Lives in
/// `maintenance` so every CLI lane guards through one home.
fn archive_arg_ok(value: &str) -> bool {
    crate::maintenance::cli_arg_ok(value)
}

/// `git archive --format <zip|tar|tar.gz> <ref> -o <destination>`.
#[tauri::command(rename_all = "snake_case")]
pub async fn archive(
    repo_id: RepoId,
    spec: String,
    format: String,
    destination: String,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    if !["zip", "tar", "tar.gz"].contains(&format.as_str()) {
        return Err(format!("unsupported archive format `{format}`"));
    }
    if !archive_arg_ok(&spec) || !archive_arg_ok(&destination) {
        return Err("invalid archive arguments".into());
    }
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote archive streams the bytes over SSH and writes the same
        // local destination file on this machine.
        let destination_path = std::path::PathBuf::from(&destination);
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "archive",
            move |git, _ws| git.archive(&spec, &format, &destination_path),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "archive", move |_ctx| {
        crate::maintenance::git_run(
            std::path::Path::new(&root),
            &["archive", "--format", &format, &spec, "-o", &destination],
        )
        .map(|_| ())
        .map_err(EngineError::cli)
    }))
    .await
}

/// `git bundle create <out_path> (--all | refs...)` (Phase 5): a portable
/// packfile of the selected refs, written to a local file. Mirror of
/// [`archive`]: same arg-guard family (`archive_arg_ok` via
/// `maintenance::bundle_create`), and the remote lane streams the bundle
/// bytes over SSH into the same local destination file.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_bundle(
    repo_id: RepoId,
    out_path: String,
    refs: Vec<String>,
    all: bool,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    // Pre-queue guards mirroring `archive` (the same rules also run inside
    // maintenance::bundle_create, so direct engine callers are covered too).
    if !archive_arg_ok(&out_path) || refs.iter().any(|r| !archive_arg_ok(r)) {
        return Err("invalid bundle arguments".into());
    }
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // Remote bundle: `git bundle create -` on the device, bytes written
        // to this machine's destination (like the archive lane).
        let destination_path = std::path::PathBuf::from(&out_path);
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "bundle",
            move |git, _ws| git.bundle(&destination_path, &refs, all),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "bundle", move |_ctx| {
        crate::maintenance::bundle_create(std::path::Path::new(&root), &out_path, &refs, all)
            .map_err(EngineError::cli)
    }))
    .await
}

/// `git bundle verify <path>` in this repository: `true` when the bundle at
/// `path` (on this machine) verifies. The legacy-Device lane streams bundle
/// bytes to the Client, so the file never exists on the Device — it reports
/// `false` ("not verified here") instead of erroring, and callers record the
/// creation-only outcome.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_bundle_verify(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<bool, String> {
    if !archive_arg_ok(&path) {
        return Err("invalid bundle arguments".into());
    }
    let handle = get_handle(&state, &repo_id)?;
    if handle.remote().is_some() {
        return Ok(false);
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(
        &handle,
        "bundle_verify",
        move |_ctx| {
            crate::maintenance::bundle_verify(std::path::Path::new(&root), &path)
                .map(|_| true)
                .map_err(EngineError::cli)
        },
    ))
    .await
}

/// `git fetch <bundle_path> <refspecs...>` in this repository — the
/// receiving half of a bundle relay (Checkout alignment transport). On the
/// legacy-Device lane the bundle file must already exist on the Device at
/// `bundle_path` (the Client uploads it first).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_fetch_bundle(
    repo_id: RepoId,
    bundle_path: String,
    refspecs: Vec<String>,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    if !archive_arg_ok(&bundle_path) || refspecs.iter().any(|r| !archive_arg_ok(r)) {
        return Err("invalid bundle arguments".into());
    }
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "fetch_bundle",
            move |git, _ws| git.fetch_bundle(&bundle_path, &refspecs),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "fetch_bundle", move |_ctx| {
        crate::maintenance::fetch_bundle(std::path::Path::new(&root), &bundle_path, &refspecs)
            .map_err(EngineError::cli)
    }))
    .await
}

/// Verify a bundle FILE on this (Client) machine with no repository
/// context (throwaway empty repo — exact for complete-history `--all`
/// Safety bundles). Client-local Tauri command (never an MGP op): the
/// Device lane streams bundles to the Client, so this is how Device
/// Safety bundles get verified.
#[tauri::command(rename_all = "snake_case")]
pub async fn bundle_verify_file(path: String) -> Result<bool, String> {
    if !archive_arg_ok(&path) {
        return Err("invalid bundle arguments".into());
    }
    crate::maintenance::bundle_verify_file(&path)
}

/// `git update-ref refs/heads/<name> <new> [<old>]`: fast-forward a local
/// branch ref without checking it out (Checkout alignment's
/// other-branches facet). Only `refs/heads/…` refnames are accepted.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_update_ref(
    repo_id: RepoId,
    refname: String,
    new_oid: String,
    old_oid: Option<String>,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    if !archive_arg_ok(&refname) || !archive_arg_ok(&new_oid) {
        return Err("invalid update-ref arguments".into());
    }
    if let Some(old) = &old_oid {
        if !archive_arg_ok(old) {
            return Err("invalid update-ref arguments".into());
        }
    }
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "update_ref",
            move |git, _ws| git.update_ref(&refname, &new_oid, old_oid.as_deref()),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "update_ref", move |_ctx| {
        crate::maintenance::update_ref(
            std::path::Path::new(&root),
            &refname,
            &new_oid,
            old_oid.as_deref(),
        )
        .map_err(EngineError::cli)
    }))
    .await
}

/// Sparse-checkout state.
#[tauri::command(rename_all = "snake_case")]
pub async fn sparse_info(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<SparseInfo, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // The local probe reads the fs at `root`; remote repos ask the device.
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "sparse",
            move |git, _ws| git.sparse_info(),
        ))
        .await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Ok(crate::maintenance::sparse_info(std::path::Path::new(&root)))
    })
    .await
    .map_err(|e| format!("sparse_info task failed: {e}"))?
}

/// Applies sparse-checkout patterns (cone mode; empty = full checkout).
#[tauri::command(rename_all = "snake_case")]
pub async fn sparse_apply(
    repo_id: RepoId,
    patterns: Vec<String>,
    add: bool,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "sparse",
            move |git, _ws| git.sparse_apply(&patterns, add),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "sparse", move |_ctx| {
        crate::maintenance::sparse_apply(std::path::Path::new(&root), &patterns, add)
            .map_err(EngineError::cli)
    }))
    .await
}

/// `git lfs` availability + tracked patterns.
#[tauri::command(rename_all = "snake_case")]
pub async fn lfs_status(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<LfsStatus, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // The local probe reads the fs at `root`; remote repos ask the device.
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "lfs",
            move |git, _ws| git.lfs_status(),
        ))
        .await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Ok(crate::maintenance::lfs_status(std::path::Path::new(&root)))
    })
    .await
    .map_err(|e| format!("lfs_status task failed: {e}"))?
}

/// Runs `git lfs pull|push|install|fetch`.
#[tauri::command(rename_all = "snake_case")]
pub async fn lfs_run(
    repo_id: RepoId,
    subcommand: String,
    state: State<'_, RepoManager>,
) -> Result<String, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // The device's own git-lfs answers (it allows fetch/pull/push/
        // checkout; `install` fails there with the engine's unsupported
        // subcommand error).
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "lfs",
            move |git, _ws| git.lfs_run(&subcommand),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "lfs", move |_ctx| {
        crate::maintenance::lfs_run(std::path::Path::new(&root), &subcommand)
            .map_err(EngineError::cli)
    }))
    .await
}

/// `git lfs locks` — list the repo's file locks (Phase 5). Parsed from
/// `--json` (plain-text fallback); requires git-lfs, like every lfs lane.
#[tauri::command(rename_all = "snake_case")]
pub async fn lfs_locks(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<Vec<LfsLock>, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "lfs",
            move |git, _ws| git.lfs_locks(),
        ))
        .await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::maintenance::lfs_locks(std::path::Path::new(&root))
    })
    .await
    .map_err(|e| format!("lfs_locks task failed: {e}"))?
}

/// `git lfs lock <path>` — lock a file (Phase 5); resolves with git-lfs's
/// output line. The path guard lives in the maintenance lane (option-shaped
/// values would be parsed as git flags).
#[tauri::command(rename_all = "snake_case")]
pub async fn lfs_lock(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<String, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "lfs",
            move |git, _ws| git.lfs_lock(&path),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "lfs", move |_ctx| {
        crate::maintenance::lfs_lock(std::path::Path::new(&root), &path).map_err(EngineError::cli)
    }))
    .await
}

/// `git lfs unlock <path>` — release a lock (Phase 5).
#[tauri::command(rename_all = "snake_case")]
pub async fn lfs_unlock(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<String, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "lfs",
            move |git, _ws| git.lfs_unlock(&path),
        ))
        .await;
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "lfs", move |_ctx| {
        crate::maintenance::lfs_unlock(std::path::Path::new(&root), &path).map_err(EngineError::cli)
    }))
    .await
}

/// `git lfs track <pattern>…` — writes the patterns into `.gitattributes`
/// (the recovery action after a remote's large-file rejection). Local-only:
/// the device's engine has no track lane.
#[tauri::command(rename_all = "snake_case")]
pub async fn lfs_track(
    repo_id: RepoId,
    paths: Vec<String>,
    state: State<'_, RepoManager>,
) -> Result<String, String> {
    let handle = get_handle(&state, &repo_id)?;
    if handle.remote().is_some() {
        return Err("tracking LFS files is only supported for local repositories".into());
    }
    let root = handle.root.clone();
    finish_op(enqueue_cli_mutation(&handle, "lfs", move |_ctx| {
        crate::maintenance::lfs_track(std::path::Path::new(&root), &paths).map_err(EngineError::cli)
    }))
    .await
}

/// Removes a stale `*.lock` file under the repository's git dir — the
/// recovery action for `index.lock` / `HEAD.lock` / ref locks. `path` is
/// git-dir-relative and validated (normal components only, must end in
/// `.lock`, parent must resolve inside the git dir); already gone = ok, so
/// a double-click on the recovery action is harmless.
#[tauri::command(rename_all = "snake_case")]
pub async fn remove_git_lock(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    if handle.remote().is_some() {
        return Err("removing lock files is only supported for local repositories".into());
    }
    let git_dir = handle.git_dir.clone();
    tauri::async_runtime::spawn_blocking(move || remove_git_lock_at(&git_dir, &path))
        .await
        .map_err(|e| format!("remove_git_lock task failed: {e}"))?
}

/// Pure path guard for [`remove_git_lock_at`]: relative, only normal
/// components (no root/prefix/`..`/`.`), and a `*.lock` file name.
fn lock_rel_ok(relative: &str) -> bool {
    if relative.is_empty() || relative.ends_with(['/', '\\']) {
        return false;
    }
    let path = std::path::Path::new(relative);
    let mut saw_normal = false;
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".lock") && name.len() > ".lock".len())
}

pub(crate) fn remove_git_lock_at(git_dir: &std::path::Path, relative: &str) -> Result<(), String> {
    if !lock_rel_ok(relative) {
        return Err(format!("invalid lock file path `{relative}`"));
    }
    let candidate = git_dir.join(relative);
    match std::fs::symlink_metadata(&candidate) {
        Ok(meta) if meta.is_dir() => {
            return Err(format!("`{relative}` is a directory, not a lock file"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot inspect lock file `{relative}`: {e}")),
    }
    let parent = candidate
        .parent()
        .ok_or_else(|| format!("invalid lock file path `{relative}`"))?;
    let root = git_dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve git dir: {e}"))?;
    let resolved_parent = parent
        .canonicalize()
        .map_err(|e| format!("cannot resolve lock directory: {e}"))?;
    if !resolved_parent.starts_with(&root) {
        return Err(format!("lock file `{relative}` escapes the git directory"));
    }
    std::fs::remove_file(&candidate)
        .map_err(|e| format!("cannot remove lock file `{relative}`: {e}"))
}

/// Bound for one `ssh` host-key probe (connect timeout is 10s; this only
/// guards a wedged auth exchange).
const SSH_HOST_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// One non-interactive `ssh -T` probe against `destination` with the given
/// `StrictHostKeyChecking` mode; the exit status is the probe's (auth will
/// normally fail — only the host-key verdict in stderr matters here).
fn run_ssh_probe(
    destination: &str,
    port: u16,
    checking: &str,
) -> Result<std::process::Output, String> {
    let mut cmd = std::process::Command::new("ssh");
    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectionAttempts=1",
        "-o",
        "ConnectTimeout=10",
        "-T",
    ]);
    cmd.arg("-o")
        .arg(format!("StrictHostKeyChecking={checking}"));
    if port != 22 {
        cmd.arg("-p").arg(port.to_string());
    }
    cmd.arg(destination)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("failed to run ssh: {e}"))?;
    let deadline = std::time::Instant::now() + SSH_HOST_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "ssh to {destination} timed out trusting its host key"
                ));
            }
            Err(e) => {
                return Err(format!("ssh to {destination} failed while probing: {e}"));
            }
        }
    }
    child
        .wait_with_output()
        .map_err(|e| format!("ssh to {destination} failed while probing: {e}"))
}

/// Record `host`'s presented SSH host key in this user's `known_hosts`
/// (first use only) — the recovery action for an unknown-host-key remote
/// failure, i.e. what answering ssh's first-contact prompt by hand does.
/// `accept-new` still refuses a *changed* key, and the follow-up strict
/// probe verifies the key landed before reporting success.
pub(crate) fn trust_ssh_host_key_at(
    host: &str,
    port: u16,
    user: Option<&str>,
) -> Result<(), String> {
    let destination = crate::remote::quoting::ssh_destination(host, port, user)?;
    let _ = run_ssh_probe(&destination, port, "accept-new")?;
    let probe = run_ssh_probe(&destination, port, "yes")?;
    let stderr = String::from_utf8_lossy(&probe.stderr);
    if crate::engine::failure::is_host_key_error(&stderr) {
        let first = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("host key verification failed");
        return Err(format!(
            "ssh still does not trust the host key for {destination}: {first}"
        ));
    }
    Ok(())
}

/// Trusts (records) the SSH host key presented by `host:port` in the
/// `known_hosts` of the account git runs as — locally, or on the device
/// for a remote repository — so the next fetch/pull/push passes host-key
/// verification. First use only: a changed key is refused, never
/// overwritten (the recovery plan only offers this for unknown keys).
#[tauri::command(rename_all = "snake_case")]
pub async fn ssh_trust_host_key(
    repo_id: RepoId,
    host: String,
    port: u16,
    user: Option<String>,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    // Validate before either lane spawns anything (the device lane
    // validates again on the far side; shell quoting is per-lane there).
    crate::remote::quoting::ssh_destination(&host, port, user.as_deref())?;
    if let Some(remote) = handle.remote() {
        let remote = std::sync::Arc::clone(remote);
        return tauri::async_runtime::spawn_blocking(move || {
            remote
                .git()
                .trust_ssh_host_key(&host, port, user.as_deref())
        })
        .await
        .map_err(|e| format!("ssh_trust_host_key task failed: {e}"))?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        trust_ssh_host_key_at(&host, port, user.as_deref())
    })
    .await
    .map_err(|e| format!("ssh_trust_host_key task failed: {e}"))?
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn lock_path_guard_only_accepts_relative_lock_files() {
        assert!(lock_rel_ok("index.lock"));
        assert!(lock_rel_ok("refs/heads/main.lock"));
        assert!(!lock_rel_ok(""));
        assert!(!lock_rel_ok("index"));
        assert!(!lock_rel_ok(".lock"));
        assert!(!lock_rel_ok("/etc/index.lock"));
        assert!(!lock_rel_ok("../index.lock"));
        assert!(!lock_rel_ok("refs/../../index.lock"));
        assert!(!lock_rel_ok("./index.lock"));
        assert!(!lock_rel_ok("refs/"));
    }

    #[test]
    fn remove_lock_is_bounded_to_the_git_dir_and_idempotent() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let git_dir = dir.join(".git");
        std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        let lock = git_dir.join("index.lock");
        std::fs::write(&lock, b"lock").unwrap();

        remove_git_lock_at(&git_dir, "index.lock").expect("removes existing lock");
        assert!(!lock.exists());
        remove_git_lock_at(&git_dir, "index.lock").expect("already gone is ok");

        let nested = git_dir.join("refs/heads/main.lock");
        std::fs::write(&nested, b"lock").unwrap();
        remove_git_lock_at(&git_dir, "refs/heads/main.lock").expect("nested lock removed");
        assert!(!nested.exists());

        // A directory (even one named *.lock) is never removed.
        std::fs::create_dir_all(git_dir.join("weird.lock")).unwrap();
        assert!(remove_git_lock_at(&git_dir, "weird.lock").is_err());
        // Escapes are rejected before touching the filesystem.
        let outside = dir.join("outside.lock");
        std::fs::write(&outside, b"keep").unwrap();
        assert!(remove_git_lock_at(&git_dir, "../outside.lock").is_err());
        assert!(outside.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
