//! Popout windows (M4 F1, M9): runtime-created windows rendering a single
//! panel (`diff` / `history` / `filehistory` / `commitdetail`). The frontend
//! (`src/lib/layout/popout.ts`) passes the label, query string and title; the
//! window itself is built here instead of through the core
//! `create-webview-window` command for one Windows-specific reason:
//!
//! WebView2 refuses a controller whose environment options differ from the
//! environment already running on the same user data folder
//! (0x8007139F ERROR_INVALID_STATE, "The group or resource is not in the
//! correct state"). The main window is configured with
//! `additionalBrowserArgs` in tauri.conf.json, and the JS API cannot set
//! browser args — so a JS-created popout would build a second environment
//! with wry's default args and fail. Copying the configured args here keeps
//! every webview on one shared environment (and one browser process).

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

/// Opens the popout `label`, or focuses it when it already exists.
///
/// `query` is the window's own URL query (`?panel=...&repo=...`), joined
/// onto the app origin by `WebviewUrl::App`.
#[tauri::command]
pub async fn open_popout(
    app: tauri::AppHandle,
    label: String,
    query: String,
    title: String,
) -> Result<(), String> {
    if let Some(existing) = app.get_webview_window(&label) {
        existing.set_focus().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let config_args = app
        .config()
        .app
        .windows
        .iter()
        .find_map(|w| w.additional_browser_args.clone());
    let browser_args = app
        .try_state::<crate::perf_config::PerfState>()
        .map(|s| s.applied_browser_args())
        .unwrap_or(config_args);
    let mut builder = WebviewWindowBuilder::new(&app, label, WebviewUrl::App(query.into()))
        .title(title)
        .inner_size(960.0, 680.0)
        .min_inner_size(420.0, 300.0)
        // Created hidden: the window-state plugin restores this window's
        // saved size (1440×1020 in the state file vs 960×680 here) right
        // after creation, and showing it before that restore lands lets
        // the user watch the webview re-layout. lib.rs's page-load hook
        // shows the popout once its document has loaded, at final size.
        .visible(false)
        // Matches the main window + the index.html splash: the popout
        // opens on the dark splash instead of flashing white while its
        // webview is still loading.
        .background_color(SPLASH_BACKGROUND)
        // Matches the main window's `dragDropEnabled: false` in
        // tauri.conf.json: Tauri's native drag-drop handler replaces the
        // webview's own and HTML5 drag events (tab reordering in the strip,
        // file-drop repo opening) never reach the page. File drops are
        // handled in-page instead (see `$lib/entry/dragdrop.ts`).
        .disable_drag_drop_handler();
    // Custom title bar (TitleBar.svelte), matching the main window: on
    // Windows/Linux the popout is undecorated and the app bar owns the
    // controls; on macOS the overlay style keeps the native traffic
    // lights over the app bar (the main window's half of this split lives
    // in tauri.conf.json's `titleBarStyle`/`hiddenTitle` + lib.rs's
    // setup-time `set_decorations(false)`).
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true);
    }
    // `decorations` is a desktop window-chrome API; mobile webviews
    // have no title bar to drop (Milestone 5).
    #[cfg(all(not(target_os = "macos"), desktop))]
    {
        builder = builder.decorations(false);
    }
    if let Some(args) = browser_args {
        builder = builder.additional_browser_args(&args);
    }
    builder.build().map_err(|e| e.to_string())?;
    Ok(())
}

/// Native window/webview background for popouts — keep in sync with the
/// main window's `backgroundColor` in tauri.conf.json and the dark
/// `#app-splash` in index.html (#000000, the T3-matching dark canvas).
const SPLASH_BACKGROUND: tauri::utils::config::Color =
    tauri::utils::config::Color(0x00, 0x00, 0x00, 0xff);
