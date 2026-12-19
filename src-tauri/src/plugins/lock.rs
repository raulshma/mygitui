//! Android app-lock plugin (Milestone 5, spec Q64).
//!
//! Thin Rust bridge over the Kotlin `LockPlugin` in the app module:
//! `authenticate` shows the system biometric prompt (weak biometric
//! or device credential) and resolves `{authenticated, unavailable,
//! code, error}` — never rejects, so the frontend lock screen treats
//! unavailable/error uniformly. The lock pref + resume-after-
//! background gate live frontend-side (`src/lib/android/lock.ts`).
//! On desktop there is no mobile handle and the command errors.

#[cfg(target_os = "android")]
use serde_json::json;
use serde_json::Value;
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct LockState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

#[tauri::command]
async fn authenticate(state: State<'_, LockState>) -> Result<Value, String> {
    // `run_mobile_plugin` exists only on Android/mobile targets.
    #[cfg(target_os = "android")]
    {
        let Some(handle) = &state.0 else {
            return Err("lock plugin handle missing".to_string());
        };
        handle
            .run_mobile_plugin("authenticate", json!({}))
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state.0;
        Err("lock plugin is android-only".to_string())
    }
}

/// Registers the `lock` plugin (see module doc).
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("lock")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle =
                Some(_api.register_android_plugin("com.raulshma.mygitui.lock", "LockPlugin")?);
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(LockState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![authenticate])
        .build()
}
