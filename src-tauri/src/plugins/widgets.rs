//! Android home-screen widget plugin (Milestone 5, spec Q44).
//!
//! Thin Rust bridge over the Kotlin `WidgetsPlugin` in the app
//! module: `update_state` stores the frontend-published snapshot
//! (Host name / connected / pending-approval count; -1 = unknown)
//! and re-renders every placed `StatusWidget`. On desktop there is
//! no mobile handle and the command errors — the frontend wrapper
//! (`src/lib/android/widgets.ts`) gates on Android.

#[cfg(target_os = "android")]
use serde_json::json;
use serde_json::Value;
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct WidgetsState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

#[tauri::command]
async fn update_state(
    state: State<'_, WidgetsState>,
    host_name: String,
    connected: bool,
    pending_approvals: i64,
) -> Result<Value, String> {
    // `run_mobile_plugin` exists only on Android/mobile targets.
    #[cfg(target_os = "android")]
    {
        let Some(handle) = &state.0 else {
            return Err("widgets plugin handle missing".to_string());
        };
        handle
            .run_mobile_plugin(
                "updateState",
                json!({
                    "hostName": host_name,
                    "connected": connected,
                    "pendingApprovals": pending_approvals,
                }),
            )
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (&state.0, host_name, connected, pending_approvals);
        Err("widgets plugin is android-only".to_string())
    }
}

/// Registers the `widgets` plugin (see module doc).
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("widgets")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle = Some(
                _api.register_android_plugin("com.raulshma.mygitui.widgets", "WidgetsPlugin")?,
            );
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(WidgetsState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![update_state])
        .build()
}
