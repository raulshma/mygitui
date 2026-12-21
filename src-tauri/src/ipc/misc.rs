//! Odds and ends: first-launch CLI args (`cli_args_initial`), the OS accent
//! color probe, custom shell actions (`action_run`/`action_cancel`), and
//! project-type detection. None of these take the repo op queue — actions
//! and detection are process spawns; the accent color is a registry read.

use std::sync::Arc;

use tauri::State;

use crate::engine::types::RepoId;
use crate::repo::RepoManager;

use super::{enqueue_remote_read, finish_op, get_handle};

/// M12: argv captured at first launch (`mygitui <path>`); consumed once.
/// Second-launch arguments arrive via the `cli-args` event instead.
#[tauri::command(rename_all = "snake_case")]
pub async fn cli_args_initial(state: State<'_, crate::CliArgs>) -> Result<Vec<String>, String> {
    Ok(std::mem::take(&mut state.0.lock()))
}

/// M12: OS accent color for the dynamic-color pipeline (Windows DWM
/// registry read; null on other platforms). Frontend probes it once at
/// theme init.
#[tauri::command(rename_all = "snake_case")]
pub async fn os_accent_color() -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        Ok(windows_accent_color())
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

#[cfg(windows)]
fn windows_accent_color() -> Option<String> {
    // `reg query` output line: "    AccentColor    REG_DWORD    0xff9966dd"
    // The DWORD is 0xAABBGGRR — swizzle to #RRGGBB.
    let output = crate::process::command("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\DWM",
            "/v",
            "AccentColor",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().find(|l| l.contains("AccentColor"))?;
    let raw = line.split_whitespace().last()?;
    let dword = u32::from_str_radix(raw.trim_start_matches("0x"), 16).ok()?;
    let r = dword & 0xff;
    let g = (dword >> 8) & 0xff;
    let b = (dword >> 16) & 0xff;
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}

/// Remove one paste-staging directory created by the inter-host relay
/// (FilesPanel): strictly a `mygitui-paste-*` directory directly under
/// the OS temp dir — anything else is refused, so a stray frontend value
/// can never turn this into an arbitrary delete.
#[tauri::command(rename_all = "snake_case")]
pub async fn staging_cleanup_dir(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let target = std::path::PathBuf::from(&path);
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.starts_with("mygitui-paste-") {
            return Err(format!("refusing to clean non-staging path `{path}`"));
        }
        let temp = std::env::temp_dir();
        let parent = target.parent().unwrap_or_else(|| std::path::Path::new(""));
        // Compare canonical parents when both exist (symlink-safe enough
        // for a temp staging dir); fall back to lexical equality.
        let temp_canon = temp.canonicalize().unwrap_or_else(|_| temp.clone());
        let parent_canon = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        if parent_canon != temp_canon {
            return Err(format!(
                "refusing to clean path outside the temp dir: `{path}`"
            ));
        }
        if target.exists() {
            std::fs::remove_dir_all(&target)
                .map_err(|e| format!("cleaning staging dir `{path}`: {e}"))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("staging cleanup failed: {e}"))?
}

// ---------------------------------------------------------------------------
// `action_run` / `action_cancel` delegate to the `actions` runner; the
// registry is process-global managed state (see actions.rs).
// ---------------------------------------------------------------------------

use crate::actions::{ActionRegistry, ActionSpec, TauriActionSink};

/// Run a user-defined shell action with cwd = repo root, streaming its
/// output as `action-output-batch` / `action-output` events. Returns the run
/// id (cancel token). Remote repos run the action on the device over SSH exec
/// through the remote registry (same events, same Tauri sink).
///
/// Async + `spawn_blocking`: `run_action` calls `shell_env::apply_resolved`
/// (`OnceLock::get_or_init`) and spawns a child process, which must never
/// block the Tauri GUI main thread.
#[tauri::command(rename_all = "snake_case")]
pub async fn action_run(
    repo_id: RepoId,
    name: String,
    command: String,
    app: tauri::AppHandle,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        let state = app.state::<RepoManager>();
        let handle = get_handle(&state, &repo_id)?;
        if let Some(remote) = handle.remote() {
            let remote_runs = app.state::<crate::remote::actions::RemoteActionRegistry>();
            return remote_runs.run(
                &repo_id.0,
                &name,
                &command,
                Arc::new(remote.git()),
                Arc::new(TauriActionSink::new(app.clone())),
            );
        }
        let runs = app.state::<ActionRegistry>();
        let launch = crate::actions::run_action(
            &runs,
            ActionSpec {
                repo_id: repo_id.0,
                name,
                command,
                cwd: handle.root.clone(),
            },
            Arc::new(TauriActionSink::new(app.clone())),
        )?;
        Ok(launch.run_id)
    })
    .await
    .map_err(|e| format!("action_run task failed: {e}"))?
}

/// Kill a running action; `false` when the run is unknown or already done.
/// The command carries no repo id and run ids are disjoint (`act-` vs
/// `ract-` prefixes), so local is tried first and the remote registry
/// covers remote runs.
#[tauri::command(rename_all = "snake_case")]
pub fn action_cancel(
    run_id: String,
    runs: State<'_, ActionRegistry>,
    remote_runs: State<'_, crate::remote::actions::RemoteActionRegistry>,
) -> Result<bool, String> {
    if runs.cancel(&run_id) {
        return Ok(true);
    }
    Ok(remote_runs.cancel(&run_id))
}

/// Detected project types + runnable scripts under one repository (bounded
/// root + immediate-child scan; see `projects.rs`).
#[tauri::command(rename_all = "snake_case")]
pub async fn project_detect(
    repo_id: RepoId,
    state: State<'_, RepoManager>,
) -> Result<Vec<crate::projects::ProjectInfo>, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        // A local fs scan cannot see the device's POSIX paths; snapshot the
        // tree over SSH and run the same detectors on it.
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "projects",
            move |git, _ws| crate::remote::projects::detect(&git.session, &git.root),
        ))
        .await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || crate::projects::detect_sync(&root))
        .await
        .map_err(|e| format!("project_detect task failed: {e}"))
}

// ---------------------------------------------------------------------------
// `export_text` — the FE save-dialog + write flow for text exports (E2
// workflow-run log download; the same pickSaveFile-then-backend-write
// shape as the M11 archive export). The destination reaches this command
// straight from the native save dialog, but it gets the same
// metacharacter/option guard as every other CLI-adjacent lane (`archive`):
// never a shell arg here, yet a leading `-` or control chars still mean
// corruption, not a path. The contents ride the IPC payload as plain
// bytes.
// ---------------------------------------------------------------------------

/// Writes UTF-8 `contents` to `destination` (native save-dialog path).
#[tauri::command(rename_all = "snake_case")]
pub async fn export_text(destination: String, contents: String) -> Result<(), String> {
    if !crate::maintenance::cli_arg_ok(&destination) {
        return Err("invalid destination path".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::write(&destination, contents.as_bytes())
            .map_err(|e| format!("writing `{destination}`: {e}"))
    })
    .await
    .map_err(|e| format!("export_text task failed: {e}"))?
}

/// Writes `content_b64` (decoded) to `destination`: the save-dialog twin
/// of [`export_text`] for a file's raw bytes ("Save a copy…", ADR 0020).
/// Accepts at most a preview cap's worth of bytes — it saves what a viewer
/// loaded, it is not a copy pipeline.
#[tauri::command(rename_all = "snake_case")]
pub async fn export_bytes(destination: String, content_b64: String) -> Result<(), String> {
    if !crate::maintenance::cli_arg_ok(&destination) {
        return Err("invalid destination path".into());
    }
    let bytes = crate::host::identity::unb64(&content_b64)
        .map_err(|e| format!("content_b64 is not base64: {e}"))?;
    if bytes.len() as u64 > crate::filekind::PREVIEW_MAX_BYTES {
        return Err("content exceeds the 32 MiB preview cap".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::write(&destination, bytes).map_err(|e| format!("writing `{destination}`: {e}"))
    })
    .await
    .map_err(|e| format!("export_bytes task failed: {e}"))?
}
