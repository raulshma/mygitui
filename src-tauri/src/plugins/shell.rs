//! Android shell plugin for the phone UI.
//!
//! Thin Rust bridge over the Kotlin `ShellPlugin` in the app module
//! (`gen/android/.../shell/`). One command: `move_to_back` sends the
//! app's task behind the launcher — what Back does at a root screen
//! since Android 16, and what the Home button always did.
//!
//! It replaces finishing the activity (Tauri's `app` plugin `exit`) as
//! this app's root-Back behavior on purpose: finishing tears the
//! WebView down, so the next launch reloads the whole app, while a
//! backgrounded task keeps open repositories, terminals and streams
//! alive and resumes instantly.
//!
//! On desktop there is no mobile handle and the command errors — the
//! frontend wrapper (`src/lib/android/shell.ts`) gates on Android first.

#[cfg(target_os = "android")]
use serde_json::json;
use serde_json::Value;
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct ShellState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

#[tauri::command]
async fn move_to_back(state: State<'_, ShellState>) -> Result<Value, String> {
    // `run_mobile_plugin_async` exists only on Android/mobile targets;
    // the async form keeps the call off the runtime's threads.
    #[cfg(target_os = "android")]
    {
        let Some(handle) = &state.0 else {
            return Err("shell plugin handle missing".to_string());
        };
        handle
            .run_mobile_plugin_async::<Value>("moveToBack", json!({}))
            .await
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state.0;
        Err("shell plugin is android-only".to_string())
    }
}

/// Registers the `shell` plugin (see module doc).
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("shell")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle =
                Some(_api.register_android_plugin("com.raulshma.mygitui.shell", "ShellPlugin")?);
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(ShellState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![move_to_back])
        .build()
}
