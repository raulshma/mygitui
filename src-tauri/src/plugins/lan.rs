//! Android local-network access plugin.
//!
//! Thin Rust bridge over the Kotlin `LanPlugin` in the app module
//! (`gen/android/.../lan/`). Two jobs, both about Host discovery and
//! direct-TCP pairing on the LAN:
//!
//! * **Local-network permission.** Apps targeting Android 17 (API 37)
//!   are denied LAN access — mDNS resolution and outgoing TCP to
//!   private addresses included — until the user grants the
//!   `ACCESS_LOCAL_NETWORK` runtime permission. `status` reports it,
//!   `request` shows the system dialog and resolves when it closes,
//!   `open_settings` opens the app's settings page for a denial the
//!   system will no longer prompt for.
//! * **Multicast lock.** mDNS answers are multicast, which Android
//!   screens out over Wi-Fi unless a `MulticastLock` is held; the
//!   discovery start/stop commands take and release it
//!   ([`set_multicast_lock`]).
//!
//! On desktop there is no mobile handle: every command errors and the
//! lock helper is a no-op — the frontend wrapper (`src/lib/android/lan.ts`)
//! gates on Android first.

use std::time::Duration;

use serde_json::{json, Value};
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct LanState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

/// Serializes the multicast lock's changes. Kotlin runs commands in the
/// order they are posted, but two callers racing each other post in
/// whatever order they get there — a browse stopped right after it
/// started must not end with the lock held.
#[cfg(target_os = "android")]
static MULTICAST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// How long a lock change may take to reach the Kotlin side before the
/// caller moves on. It is a quick call; this only bounds a main thread
/// that is too busy to serve it.
#[cfg(target_os = "android")]
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound on the permission dialog. The user may take their time,
/// but the frontend waiting on `request` must not wait forever when the
/// result is lost (the plugin is process-wide, the activity is not).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The Android plugin handle (`Err` when it was never registered). The
/// mobile entry points exist only on Android/mobile targets.
#[cfg(target_os = "android")]
fn handle(state: &LanState) -> Result<&PluginHandle<Wry>, String> {
    state
        .0
        .as_ref()
        .ok_or_else(|| "lan plugin handle missing".to_string())
}

/// Runs a Kotlin command. The mobile entry points exist only on
/// Android/mobile targets, and the async variant keeps the blocking
/// form off the runtime's threads — `request` resolves only once the
/// system dialog has closed.
async fn run_mobile(state: &LanState, command: &str, payload: Value) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = handle(state)?.clone();
        let command = command.to_string();
        handle
            .run_mobile_plugin_async::<Value>(command, payload)
            .await
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (state, command, payload);
        Err("lan plugin is android-only".to_string())
    }
}

#[tauri::command]
async fn status(state: State<'_, LanState>) -> Result<Value, String> {
    run_mobile(&state, "status", json!({})).await
}

#[tauri::command]
async fn request(state: State<'_, LanState>) -> Result<Value, String> {
    match tokio::time::timeout(REQUEST_TIMEOUT, run_mobile(&state, "request", json!({}))).await {
        Ok(result) => result,
        Err(_) => {
            // No answer in time: report what is true now rather than
            // leaving the caller to wait for a dialog that is not coming.
            tracing::warn!("lan: the permission request went unanswered");
            status(state).await
        }
    }
}

#[tauri::command]
async fn open_settings(state: State<'_, LanState>) -> Result<Value, String> {
    run_mobile(&state, "openSettings", json!({})).await
}

/// Takes (`acquire`) or releases the Wi-Fi multicast lock that mDNS
/// answers need on Android, and returns once that has reached the Kotlin
/// side — in order with every other change. Best-effort and Android-only:
/// nothing to do on desktop, and a failure (no Wi-Fi) only costs
/// discovery, which manual address entry still covers.
pub async fn set_multicast_lock<R: tauri::Runtime>(app: &tauri::AppHandle<R>, acquire: bool) {
    #[cfg(target_os = "android")]
    {
        let Some(state) = app.try_state::<LanState>() else {
            return;
        };
        let Ok(handle) = handle(&state).cloned() else {
            return;
        };
        let _in_order = MULTICAST_LOCK.lock().await;
        let change =
            handle.run_mobile_plugin_async::<Value>("multicastLock", json!({ "acquire": acquire }));
        match tokio::time::timeout(LOCK_TIMEOUT, change).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(acquire, error = %e, "lan: multicast lock change failed")
            }
            Err(_) => tracing::warn!(acquire, "lan: multicast lock change went unanswered"),
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, acquire);
    }
}

/// Registers the `lan` plugin. Android binds the Kotlin `LanPlugin`
/// class in the app module; other platforms get a handle-less state
/// whose commands error (see module doc). The app builder is Wry, so
/// the plugin (and its stored handle) is too.
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("lan")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle =
                Some(_api.register_android_plugin("com.raulshma.mygitui.lan", "LanPlugin")?);
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(LanState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![status, request, open_settings])
        .build()
}
