//! Android system file-picker plugin (Milestone 5/7, spec Q40/Q46).
//!
//! Thin Rust bridge over the Kotlin `FilesPlugin` in the app module:
//! `pick_files` opens the SAF picker activity; picked files are
//! copied to the cache inbox Kotlin-side and forwarded as a synthetic
//! `mygitui://share?file=…` deep link, so the frontend share-import
//! (active-repo import, cut semantics) owns delivery. No broad
//! storage permission is requested — access is per-URI via the
//! system picker. On desktop there is no mobile handle and the
//! command errors — the frontend wrapper
//! (`src/lib/android/files.ts`) gates on Android.

#[cfg(target_os = "android")]
use serde_json::json;
use serde_json::Value;
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct FilesState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

#[tauri::command]
async fn pick_files(state: State<'_, FilesState>) -> Result<Value, String> {
    // `run_mobile_plugin` exists only on Android/mobile targets.
    #[cfg(target_os = "android")]
    {
        let Some(handle) = &state.0 else {
            return Err("files plugin handle missing".to_string());
        };
        handle
            .run_mobile_plugin("pickFiles", json!({}))
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state.0;
        Err("files plugin is android-only".to_string())
    }
}

/// Registers the `files` plugin (see module doc).
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("files")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle =
                Some(_api.register_android_plugin("com.raulshma.mygitui.files", "FilesPlugin")?);
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(FilesState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![pick_files])
        .build()
}
