pub mod engine;
pub mod graph;
pub mod host;
mod host_commands;
pub mod mgp;
pub mod mgp_ops;
mod plugins;
pub mod services;

use tauri::{webview::PageLoadEvent, Emitter, Manager};
// Desktop-only plugin (no window state to restore on mobile).
#[cfg(desktop)]
use tauri_plugin_window_state::StateFlags;

mod actions;
#[cfg(test)]
mod actions_tests;
mod adb;
mod auth;
mod cli;
mod credential_helper;
mod diagnostics;
mod diffcore;
mod editors;
mod file_clipboard;
mod file_transfer;
// One content-first File kind classifier for every file surface (ADR 0020).
mod filekind;
mod forge;
#[cfg(test)]
mod forge_tests;
mod ipc;
mod keyring_store;
mod machine_files;
mod maintenance;
mod mergetool;
mod opencode;
mod ops;
mod perf_config;
mod popout;
mod process;
mod projects;
#[cfg(test)]
mod prop_tests;
mod pty;
#[cfg(test)]
mod pty_tests;
mod redirection_guard;
pub mod remote;
mod reparse;
mod repo;
mod search;
mod shell_env;
mod updater;
mod watcher;
mod workspace;
#[cfg(test)]
mod workspace_tests;

/// Arguments captured at first launch (`mygitui <path>`), consumed once by
/// the frontend via `cli_args_initial`. The single-instance plugin handles
/// the *second*-launch path by emitting `cli-args` directly.
#[derive(Default)]
pub struct CliArgs(pub parking_lot::Mutex<Vec<String>>);

/// Resolves path-like CLI arguments against `cwd` so relative launches
/// (`mygitui fixtures/basic`) work even when the repo command is handled
/// by a daemon with a different working directory. Flags and URLs pass
/// through untouched.
fn resolve_cli_paths(args: &[String], cwd: &std::path::Path) -> Vec<String> {
    args.iter()
        .map(|arg| {
            if arg.contains("://") || arg.starts_with('-') {
                return arg.clone();
            }
            let path = std::path::Path::new(arg);
            if path.is_absolute() {
                return arg.clone();
            }
            let joined = cwd.join(path);
            joined
                .canonicalize()
                .unwrap_or(joined)
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// M0 bootstrap: single-instance with CLI arg forwarding, updater wiring.
/// The L1 lane adds `keyring_store` (secret storage for AI provider keys).
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Multi-machine binary modes (ADR 0008, spec 05.1): `host daemon|broker|admin`
    // and `relay serve` run headless and never open a window.
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() > 1 {
        match argv[1].as_str() {
            "host" => {
                let sub = argv.get(2).map(|s| s.as_str()).unwrap_or("daemon");
                let rest: Vec<String> = argv.iter().skip(3).cloned().collect();
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                crate::host::daemon::init_headless_logging();
                let result = rt.block_on(async move {
                    match sub {
                        "daemon" => crate::host::daemon::daemon_main(&rest).await,
                        "broker" => crate::host::daemon::broker_main().await,
                        "admin" => crate::host::admin::admin_main(&rest).await,
                        other => Err(format!(
                            "unknown host subcommand: {other} (daemon|broker|admin)"
                        )),
                    }
                });
                match result {
                    Ok(()) => return,
                    Err(e) => {
                        if e.starts_with("already-running:") {
                            eprintln!(
                                "mygitui host daemon already running (pid {})",
                                e.trim_start_matches("already-running:")
                            );
                            return;
                        }
                        eprintln!("mygitui host {sub}: {e}");
                        std::process::exit(1);
                    }
                }
            }
            "relay" if argv.get(2).map(|s| s.as_str()) == Some("serve") => {
                let rest: Vec<String> = argv.iter().skip(3).cloned().collect();
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                let result = rt.block_on(crate::host::relay::serve_cli(&rest));
                if let Err(e) = result {
                    eprintln!("mygitui relay serve: {e}");
                    std::process::exit(1);
                }
                return;
            }
            _ => {}
        }
    }
    // An in-app MSI update (relaunched by msiexec) or an OpenSSH session can
    // leave this process with Windows RedirectionGuard inherited; relaunch
    // through the desktop shell before Tauri/single-instance start so the
    // app and its children do not inherit the policy.
    redirection_guard::maybe_relaunch_without_redirection_guard();
    // M12: first-launch `mygitui <path>` — previously argv was only read on
    // the second-instance path, so the first launch silently ignored it.
    let cli_args: Vec<String> = resolve_cli_paths(
        &std::env::args().skip(1).collect::<Vec<_>>(),
        &std::env::current_dir().unwrap_or_default(),
    );
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // M12: `mygitui://open?path=...` deep links. The plugin re-fires
        // second-instance URLs through the same scheme; the frontend routes
        // them in `src/lib/entry/deeplink.ts`.
        .plugin(tauri_plugin_deep_link::init())
        // Milestone 5: Android background connection + notifications
        // (Kotlin bridge in the app module; inert on desktop).
        .plugin(crate::plugins::background::init())
        // Milestone 5: Android QR pairing scan (CameraX + ML Kit in the
        // app module; inert on desktop).
        .plugin(crate::plugins::qrscan::init())
        // Milestone 5/7: Android SAF file picker (system picker in the
        // app module; inert on desktop).
        .plugin(crate::plugins::files::init())
        // Milestone 5: Android home-screen widget state (Kotlin widget
        // provider in the app module; inert on desktop).
        .plugin(crate::plugins::widgets::init())
        // Milestone 5: Android app-lock biometric prompt (Kotlin bridge
        // in the app module; inert on desktop).
        .plugin(crate::plugins::lock::init())
        // Android 17 local-network permission + mDNS multicast lock for
        // Host discovery and direct-TCP pairing (inert on desktop).
        .plugin(crate::plugins::lan::init())
        // Phone shell: Back at a root screen backgrounds the task
        // instead of finishing the activity (inert on desktop).
        .plugin(crate::plugins::shell::init());
    // Desktop-only plugins (Milestone 5): window-state has no mobile
    // surface and single-instance has no `init` on mobile — neither
    // crate exposes its API there.
    #[cfg(desktop)]
    let builder = builder
        // Restores window position/size/maximized state across launches
        // (state file under the app config dir; saved on close). The
        // VISIBLE flag is excluded on purpose: the windows below are
        // created hidden (main: `"visible": false` in tauri.conf.json,
        // popouts: `.visible(false)` in popout.rs) so the restore's
        // position/size/maximize round-trip happens before the window is
        // ever on screen — with the default flags the plugin would call
        // `show()` mid-restore and the user would watch the webview
        // repaint twice (the "UI doesn't fill the window width" twitch).
        // The page-load hook at the bottom of this builder shows each
        // window once its document has actually loaded.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(StateFlags::all() & !StateFlags::VISIBLE)
                .build(),
        )
        // Must be the last plugin registered: it decides whether this instance
        // runs or defers to the existing one.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // A second launch (`mygitui <path>`) forwards its argv to the
            // running instance; the frontend opens it as a repo tab (M1).
            // argv[0] is this executable's own path — never a repo argument.
            // The plugin passes the second process's cwd, so relative paths
            // resolve against the directory the user actually launched from.
            let args: Vec<String> = resolve_cli_paths(
                &argv.iter().skip(1).cloned().collect::<Vec<_>>(),
                std::path::Path::new(&_cwd),
            );
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.emit("cli-args", args);
                let _ = window.set_focus();
            }
        }));
    builder
        // M2: the auth broker emits `auth-request` events through this
        // handle; must be registered before the first net op, hence before
        // `.manage` hands out the RepoManager.
        .setup(move |app| {
            // Tracing: stderr layer (`tauri dev` console; release builds
            // keep it but it is invisible without a console) + rotating
            // JSON-less line log under the app data dir
            // (`<app-data>/logs/mygitui.log`, see `diagnostics`). Both
            // layers share one env filter — RUST_LOG overrides, e.g.
            // RUST_LOG=mygitui_lib=debug to see device reconnect churn.
            // Lives in setup (not before the builder) because the log path
            // needs the app handle to resolve the app data dir.
            diagnostics::init_tracing(app.handle());
            // Android: Host/Client data dirs have no HOME/XDG to
            // resolve from; hand the shell's app-private dir to the
            // host module before any pairing/daemon write happens.
            #[cfg(target_os = "android")]
            if let Ok(dir) = app.path().app_data_dir() {
                crate::host::set_app_data_dir(dir);
            }
            auth::init(app.handle().clone());
            // Remote (SSH) devices: host-key confirms and secret asks reach
            // the frontend as events through this emitter; must be installed
            // before any device can connect.
            let remote_app = app.handle().clone();
            remote::prompts::init(move |event, payload| {
                let _ = remote_app.emit(event, payload.clone());
            });
            *app.state::<CliArgs>().0.lock() = cli_args;
            // Create the main window here (`"create": false` in tauri.conf.json)
            // so `PerfState`'s configured WebView2 browser args apply to the
            // very first WebView2 environment created by the process.
            let config_base_args = app
                .config()
                .app
                .windows
                .first()
                .and_then(|w| w.additional_browser_args.clone());
            let perf_state = perf_config::PerfState::load(app.handle(), config_base_args);
            let applied_browser_args = perf_state.applied_browser_args();
            if let Some(main_cfg) = app.config().app.windows.first().cloned() {
                let mut builder =
                    tauri::WebviewWindowBuilder::from_config(app.handle(), &main_cfg)?;
                if let Some(args) = applied_browser_args.as_deref() {
                    builder = builder.additional_browser_args(args);
                }
                builder.build()?;
            }
            app.manage(perf_state);
            // Custom title bar (TitleBar.svelte): on Windows/Linux drop the
            // native chrome entirely so the app bar owns dragging and the
            // window controls. macOS keeps a decorated window and instead
            // uses the config's `titleBarStyle: "Overlay"` + `hiddenTitle`
            // (parsed on every platform, applied on macOS only) so the
            // native traffic lights float over the app bar. Must run while
            // the window is still hidden — config windows exist by setup
            // time and nothing is on screen yet, so no flash; popouts are
            // decorated by their builder in popout.rs instead.
            #[cfg(all(not(target_os = "macos"), desktop))]
            for window in app.webview_windows().values() {
                if let Err(err) = window.set_decorations(false) {
                    tracing::warn!("failed to drop native window chrome: {err}");
                }
            }
            // Warm the login-shell environment probe in the background: a
            // GUI-launched app has no shell profile in its env (nvm & co
            // missing), and action/editor spawns overlay the resolved env —
            // better paid at boot than on the first action run (bounded by
            // shell_env's timeout).
            std::thread::spawn(crate::shell_env::warm);
            // Failsafe for the hidden-until-loaded windows: if the page
            // never fires a load event (broken asset pipeline, webview
            // error page without one), don't leave the user with an
            // invisible main window.
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(10));
                if let Some(window) = handle.get_webview_window("main") {
                    if !window.is_visible().unwrap_or(true) {
                        let _ = window.show();
                    }
                }
            });
            Ok(())
        })
        .manage(CliArgs::default())
        .manage(host_commands::HostConnections::default())
        .manage(repo::RepoManager::new())
        // M4: custom action runs (action_run/action_cancel + action-output
        // events) track their live children here.
        .manage(actions::ActionRegistry::default())
        // M5: embedded terminal sessions (pty_create/pty_write/pty_resize/
        // pty_kill + pty-output/pty-exit events) live here; the
        // RunEvent::Exit handler below kills every remaining shell (Tauri
        // does NOT drop managed state, so the registry's Drop never fires).
        .manage(pty::PtyRegistry::default())
        // AI: the managed `opencode serve` child (opencode_serve_start/
        // status/stop); killed by the RunEvent::Exit handler below.
        .manage(opencode::OpenCodeServerRegistry::default())
        // Remote (SSH) devices: live-session pool (`device_*` commands),
        // remote shell sessions (`rshell_*`), and remote action runs.
        .manage(remote::transport::DeviceRegistry::new())
        .manage(remote::term::RemoteShellRegistry::default())
        .manage(remote::actions::RemoteActionRegistry::default())
        // Self-update cycle: `updater_check` parks the plugin's `Update`
        // handle here for `updater_download_and_install` to consume (see
        // `updater.rs` for the flow).
        .manage(updater::PendingUpdate::default())
        .manage(file_transfer::FileTransferRegistry::default())
        .invoke_handler(tauri::generate_handler![
            keyring_store::secrets_get,
            keyring_store::secrets_set,
            keyring_store::secrets_delete,
            ipc::status::repo_open,
            ipc::misc::cli_args_initial,
            ipc::misc::os_accent_color,
            ipc::misc::staging_cleanup_dir,
            ipc::misc::export_text,
            ipc::misc::export_bytes,
            ipc::status::repo_close,
            ipc::status::repo_status,
            ipc::status::repo_status_counts,
            ipc::status::repo_summary,
            ipc::log::repo_commit_message,
            ipc::status::repo_refs,
            ipc::diff::repo_blame,
            ipc::diff::repo_diff,
            ipc::diff::repo_diff_stream,
            ipc::diff::repo_diff_stream_cancel,
            ipc::diff::repo_merge_base,
            ipc::diff::repo_remote_contains,
            ipc::log::repo_log_stream,
            ipc::log::repo_file_history,
            ipc::net::repo_clone,
            ipc::net::clone_cancel,
            ipc::mutations::stage,
            ipc::mutations::stage_all,
            ipc::mutations::commit,
            ipc::mutations::set_identity,
            ipc::mutations::signing_info,
            ipc::mutations::hooks_list,
            ipc::branches::branches,
            ipc::branches::branch_create,
            ipc::branches::branch_switch,
            ipc::branches::commit_checkout,
            ipc::branches::branch_is_merged,
            ipc::branches::branch_delete,
            ipc::branches::branch_rename,
            ipc::branches::tag_create,
            ipc::branches::tag_delete,
            ipc::branches::tag_list,
            ipc::branches::tag_create_signed,
            ipc::merge::mergetool_info,
            ipc::merge::mergetool_run,
            ipc::mutations::discard,
            ipc::branches::remote_branches,
            ipc::branches::branch_checkout_remote,
            ipc::branches::remotes,
            ipc::branches::remote_add,
            ipc::branches::remote_remove,
            ipc::branches::remote_set_url,
            ipc::net::fetch,
            ipc::net::pull,
            ipc::net::push,
            ipc::net::auth_respond,
            ipc::mutations::checkpoint_create,
            ipc::mutations::checkpoints,
            ipc::mutations::checkpoint_restore,
            ipc::mutations::checkpoint_gc,
            ipc::mutations::ops_preview,
            ipc::mutations::guard_checkpoint,
            ipc::merge::merge_branch,
            ipc::merge::merge_abort,
            ipc::merge::sequencer_abort,
            ipc::merge::conflicts,
            ipc::merge::conflict_resolve,
            ipc::merge::cherry_pick,
            ipc::merge::revert,
            ipc::merge::reset,
            ipc::merge::rebase_start,
            ipc::merge::rebase_state,
            ipc::merge::rebase_continue,
            ipc::merge::rebase_skip,
            ipc::merge::rebase_abort,
            ipc::merge::bisect_start,
            ipc::merge::bisect_state,
            ipc::merge::bisect_mark,
            ipc::merge::bisect_reset,
            ipc::merge::bisect_log,
            ipc::merge::describe,
            ipc::merge::autosquash_plan,
            ipc::mutations::commit_signature,
            ipc::mutations::branch_trash_list,
            ipc::mutations::branch_trash_restore,
            ipc::stash::worktree_prune,
            ipc::stash::worktree_lock,
            ipc::stash::worktree_unlock,
            ipc::mutations::op_cancel,
            ipc::health::repo_health,
            diagnostics::diagnostics_bundle,
            ipc::health::maintenance_run,
            ipc::health::archive,
            ipc::health::repo_bundle,
            ipc::health::repo_bundle_verify,
            ipc::health::bundle_verify_file,
            ipc::health::repo_update_ref,
            ipc::health::repo_fetch_bundle,
            ipc::health::sparse_info,
            ipc::health::sparse_apply,
            ipc::health::lfs_status,
            ipc::health::lfs_run,
            ipc::health::lfs_locks,
            ipc::health::lfs_lock,
            ipc::health::lfs_unlock,
            ipc::health::lfs_track,
            ipc::health::remove_git_lock,
            ipc::health::ssh_trust_host_key,
            ipc::net::clone_blobless,
            ipc::stash::stash_list,
            ipc::stash::stash_push,
            ipc::stash::stash_show,
            ipc::stash::stash_rename,
            ipc::stash::stash_apply,
            ipc::stash::stash_drop,
            ipc::stash::stash_store,
            ipc::stash::stash_branch,
            ipc::stash::worktrees,
            ipc::stash::local_worktrees,
            ipc::stash::worktree_add,
            ipc::stash::worktree_remove,
            ipc::log::reflog,
            ipc::diff::repo_read_file,
            ipc::diff::repo_blob,
            ipc::diff::repo_blob_info,
            ipc::diff::repo_read_range,
            workspace::repo_list_dir,
            workspace::repo_stat_file,
            workspace::repo_write_file,
            workspace::repo_create_entry,
            workspace::repo_rename_entry,
            workspace::repo_delete_entry,
            workspace::repo_file_index,
            search::repo_search,
            search::repo_search_cancel,
            machine_files::machine_home_dir,
            machine_files::machine_list_dir,
            machine_files::machine_stat,
            machine_files::machine_read_file,
            machine_files::machine_read_range,
            machine_files::machine_write_file,
            machine_files::machine_create_entry,
            machine_files::machine_rename_entry,
            machine_files::machine_delete_entry,
            machine_files::machine_hash_file,
            machine_files::machine_chmod,
            machine_files::machine_set_readonly,
            file_clipboard::clipboard_read_files,
            file_clipboard::clipboard_write_files,
            file_transfer::repo_check_transfer_conflicts,
            file_transfer::repo_import_entries,
            file_transfer::repo_export_entries,
            file_transfer::repo_copy_entries,
            file_transfer::file_transfer_cancel,
            file_transfer::file_transfer_set_paused,
            file_transfer::file_transfer_set_rate_limit,
            machine_files::machine_copy_local,
            machine_files::machine_upload_to_device,
            machine_files::machine_download_from_device,
            machine_files::machine_copy_device_to_device,
            machine_files::machine_archive_create,
            machine_files::machine_archive_extract,
            machine_files::machine_archive_list,
            machine_files::machine_acl_list,
            machine_files::machine_acl_apply,
            machine_files::machine_acl_remove,
            ipc::branches::submodules,
            ipc::branches::submodule_update,
            ipc::branches::submodule_checkout,
            ipc::branches::submodule_sync,
            ipc::branches::submodule_add,
            ipc::branches::submodule_deinit,
            ipc::log::commit_notes,
            ipc::log::note_add,
            ipc::log::note_remove,
            ipc::workspace::gitignore_add,
            ipc::workspace::gitignore_templates,
            ipc::workspace::gitignore_apply_template,
            ipc::mutations::repo_clean,
            ipc::misc::action_run,
            ipc::misc::action_cancel,
            pty::pty_create,
            pty::pty_write,
            pty::pty_resize,
            pty::pty_kill,
            ipc::forge::github_configure,
            ipc::forge::forge_status,
            ipc::forge::forge_hosts,
            ipc::forge::forge_context,
            ipc::forge::forge_snapshot,
            ipc::forge::forge_commit_checks,
            ipc::forge::forge_pr_files,
            ipc::forge::forge_pr_refs,
            ipc::forge::forge_pr_blob,
            ipc::forge::forge_pr_blob_range,
            ipc::forge::forge_pr_review_threads,
            ipc::forge::pr_create,
            ipc::forge::pr_list,
            ipc::forge::pr_checks,
            ipc::forge::pr_merge,
            ipc::forge::pr_close,
            ipc::forge::pr_reopen,
            ipc::forge::pr_ready,
            ipc::forge::pr_checkout,
            ipc::forge::pr_comment,
            ipc::forge::pr_review,
            ipc::forge::pr_edit,
            ipc::forge::pr_template,
            ipc::issues::issues_identity,
            ipc::issues::issues_list,
            ipc::issues::issues_detail,
            ipc::issues::issues_comments,
            ipc::issues::issues_metadata,
            ipc::issues::issues_create,
            ipc::issues::issues_update,
            ipc::issues::issues_comment,
            ipc::issues::issues_set_state,
            ipc::issues::issues_activity_since,
            ipc::forge::notifications_list,
            ipc::forge::notification_mark_read,
            ipc::forge::notifications_mark_all_read,
            ipc::forge::workflow_runs,
            ipc::forge::workflow_run_detail,
            ipc::forge::workflow_run_logs,
            ipc::forge::workflow_run_cancel,
            ipc::forge::workflow_run_rerun,
            ipc::forge::workflow_dispatch,
            ipc::forge::workflow_list,
            ipc::misc::project_detect,
            ipc::log::commit_activity,
            ipc::log::contributor_stats,
            opencode::opencode_detect,
            opencode::opencode_serve_status,
            opencode::opencode_serve_start,
            opencode::opencode_serve_stop,
            editors::detect_editors,
            editors::open_with,
            editors::open_with_custom,
            popout::open_popout,
            remote::commands::device_list,
            remote::commands::device_add,
            remote::commands::device_update,
            remote::commands::device_remove,
            remote::commands::device_connect,
            remote::commands::device_disconnect,
            remote::commands::device_status,
            remote::commands::device_test,
            remote::commands::device_hostkey_respond,
            remote::commands::device_auth_respond,
            remote::commands::device_forget_host_key,
            remote::commands::device_host_key,
            remote::commands::device_browse_dir,
            remote::commands::device_clone_checkout,
            remote::commands::device_scan_repos,
            remote::commands::device_repo_remotes,
            remote::commands::device_perf_sample,
            remote::commands::remote_repo_open,
            remote::commands::remote_poll_set_paused,
            remote::term::rshell_create,
            remote::term::rshell_write,
            remote::term::rshell_resize,
            remote::term::rshell_kill,
            host_commands::hosts_list,
            host_commands::hosts_forget,
            host_commands::host_local_status,
            host_commands::host_ensure_local,
            host_commands::host_pair_begin_tcp,
            host_commands::host_pair_confirm_tcp,
            host_commands::host_remote_access_status,
            host_commands::host_remote_access_set_enabled,
            host_commands::host_remote_access_set_adb_enabled,
            host_commands::host_discovery_start,
            host_commands::host_discovery_stop,
            host_commands::host_sessions,
            host_commands::host_open_session,
            host_commands::host_close_session,
            host_commands::protocol_request,
            host_commands::protocol_stream_open,
            host_commands::protocol_stream_close,
            host_commands::host_relay_export,
            host_commands::host_relay_import,
            host_commands::mgp_local_request,
            host_commands::mgp_editor_open_staged,
            host_commands::host_assisted_probe,
            host_commands::host_setup_remote,
            host_commands::hosts_export_public,
            host_commands::hosts_import_public,
            updater::updater_check,
            updater::updater_download_and_install,
            updater::updater_relaunch,
            perf_config::perf_config_get,
            perf_config::perf_config_set,
            perf_config::perf_trim_memory,
            perf_config::perf_relaunch,
            adb::adb_snapshot,
            adb::adb_history,
            adb::adb_daemon_start,
            adb::adb_daemon_restart,
            adb::adb_daemon_kill,
            adb::adb_connect,
            adb::adb_pair,
            adb::adb_tcpip,
            adb::adb_reboot,
            adb::adb_prompt_rsa,
            adb::adb_scrcpy_start,
            adb::adb_scrcpy_stop,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Focused(focused) = event {
                if let Some(perf) = window.app_handle().try_state::<perf_config::PerfState>() {
                    if perf.low_memory_on_background() {
                        if let Some(wv) = window.app_handle().get_webview_window(window.label()) {
                            perf_config::apply_memory_target_level(&wv, !focused);
                        }
                    }
                }
            }
        })
        // Windows are created hidden so the window-state plugin's restore
        // (position/size/maximize) lands before anything is on screen; this
        // shows each window — main and popouts alike — once its document
        // has finished loading, at its final size. The main window also
        // takes focus, replacing the focus grab the plugin's VISIBLE flag
        // used to perform on restore.
        .on_page_load(|webview, payload| {
            if payload.event() == PageLoadEvent::Finished {
                let window = webview.window();
                let _ = window.show();
                if window.label() == "main" {
                    let _ = window.set_focus();
                }
            }
        })
        // Tauri does NOT drop managed state on exit (verified live: the
        // registries' Drop impls never fire) — kill the managed opencode
        // serve tree, every remaining pty shell, and every live custom
        // action child explicitly on the graceful-exit path (otherwise a
        // local build/watch shell outlives the window that started it).
        // Track `package.json` directly in rustc dep-info so `generate_context!`
        // (which resolves `tauri.conf.json` `"version": "../package.json"`)
        // always re-evaluates on version bumps even under incremental builds.
        .build({
            const _: &str = include_str!("../../package.json");
            tauri::generate_context!()
        })
        .expect("error while building mygitui")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(registry) = app.try_state::<pty::PtyRegistry>() {
                    registry.kill_all();
                }
                if let Some(registry) = app.try_state::<actions::ActionRegistry>() {
                    registry.kill_all();
                }
                if let Some(registry) = app.try_state::<opencode::OpenCodeServerRegistry>() {
                    registry.stop();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// `package.json` read at RUNTIME — deliberately not `include_str!`, which
    /// the compiler would freeze alongside the embed under test and leave the
    /// comparison unable to notice a stale build.
    fn package_json_version() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("package.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let pkg: serde_json::Value = serde_json::from_str(&text).expect("valid package.json");
        pkg.get("version")
            .and_then(|v| v.as_str())
            .expect("package.json has a string version")
            .to_string()
    }

    /// The version compiled into the app must be the one in the root
    /// `package.json` (single source of truth via tauri.conf.json): never the
    /// `0.0.0` Cargo.toml placeholder, and never stale relative to the file.
    #[test]
    fn tauri_context_version_matches_package_json() {
        let ctx: tauri::Context = tauri::generate_context!("tauri.conf.json", test = true);
        let embedded = ctx.package_info().version.to_string();

        assert_ne!(
            embedded, "0.0.0",
            "Tauri context resolved the Cargo.toml placeholder instead of package.json"
        );
        assert_eq!(
            embedded,
            package_json_version(),
            "stale compile-time embed: this crate was not recompiled after a version bump"
        );
    }

    #[test]
    fn cli_relative_paths_resolve_against_cwd() {
        let cwd = std::env::temp_dir().join("mygitui-cli-args-test");
        std::fs::create_dir_all(&cwd).unwrap();
        // Platform-shaped absolute path: a bare "/abs/repo" is rooted but
        // NOT absolute on Windows (no drive prefix), so it would correctly
        // resolve against the cwd drive instead of passing through.
        let abs_repo = if cfg!(windows) {
            r"C:\abs\repo".to_string()
        } else {
            "/abs/repo".to_string()
        };
        let args = vec![
            "fixtures/basic".to_string(),
            abs_repo.clone(),
            "--flag".to_string(),
            "mygitui://open?path=/x".to_string(),
        ];
        let out = super::resolve_cli_paths(&args, &cwd);
        let expected = cwd
            .join("fixtures/basic")
            .canonicalize()
            .unwrap_or_else(|_| cwd.join("fixtures/basic"));
        assert_eq!(out[0], expected.to_string_lossy());
        assert_eq!(out[1], abs_repo);
        assert_eq!(out[2], "--flag");
        assert_eq!(out[3], "mygitui://open?path=/x");
    }
}
