//! Android background connection + notifications plugin (Milestone 5,
//! spec Q19/Q20/Q45).
//!
//! Thin Rust bridge over the Kotlin `BackgroundPlugin` in the app
//! module (`gen/android/.../background/`): `set_mode` starts/stops the
//! persistent-connection foreground service, `post_notification`
//! posts a Host-alert notification with a `mygitui://` deep-link tap
//! target, `cancel_notification` dismisses one. On desktop there is
//! no mobile plugin handle and every command errors — the frontend
//! wrapper (`src/lib/android/background.ts`) gates on Android first.

use serde_json::{json, Value};
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct BackgroundState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

#[tauri::command]
async fn set_mode(state: State<'_, BackgroundState>, mode: String) -> Result<Value, String> {
    run_mobile(&state, "setMode", json!({ "mode": mode }))
}

#[tauri::command]
async fn post_notification(
    state: State<'_, BackgroundState>,
    id: i64,
    title: String,
    body: String,
    deep_link: Option<String>,
    ongoing: Option<bool>,
) -> Result<Value, String> {
    run_mobile(
        &state,
        "postNotification",
        json!({
            "id": id,
            "title": title,
            "body": body,
            "deepLink": deep_link,
            "ongoing": ongoing.unwrap_or(false),
        }),
    )
}

#[tauri::command]
async fn cancel_notification(state: State<'_, BackgroundState>, id: i64) -> Result<Value, String> {
    run_mobile(&state, "cancelNotification", json!({ "id": id }))
}

fn run_mobile(state: &BackgroundState, command: &str, payload: Value) -> Result<Value, String> {
    // `run_mobile_plugin` exists only on Android/mobile targets.
    #[cfg(target_os = "android")]
    {
        let Some(handle) = &state.0 else {
            return Err("background plugin handle missing".to_string());
        };
        handle
            .run_mobile_plugin(command, payload)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (state, command, payload);
        Err("background plugin is android-only".to_string())
    }
}

/// Registers the `background` plugin. Android binds the Kotlin
/// `BackgroundPlugin` class in the app module; other platforms get a
/// handle-less state whose commands error (see module doc). The app
/// builder is Wry, so the plugin (and its stored handle) is too.
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("background")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle =
                Some(_api.register_android_plugin(
                    "com.raulshma.mygitui.background",
                    "BackgroundPlugin",
                )?);
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(BackgroundState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            set_mode,
            post_notification,
            cancel_notification
        ])
        .build()
}
