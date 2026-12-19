//! Android QR pairing scan plugin (Milestone 5, spec Q9/Q52).
//!
//! Thin Rust bridge over the Kotlin `QrScanPlugin` in the app module:
//! `scan_qr` opens the CameraX/ML Kit scanner activity; a decoded
//! `mygitui://pair?…` payload returns as a VIEW deep link to
//! MainActivity and the existing frontend pair router owns the
//! ceremony (fingerprint pin + Host approval still required). On
//! desktop there is no mobile handle and the command errors — the
//! frontend wrapper (`src/lib/android/qrscan.ts`) gates on Android.

#[cfg(target_os = "android")]
use serde_json::json;
use serde_json::Value;
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, State, Wry,
};

/// Mobile-plugin handle, present only on Android (registered in
/// `setup`); `None` on desktop (field reads are Android-gated).
pub struct QrScanState(#[allow(dead_code)] Option<PluginHandle<Wry>>);

#[tauri::command]
async fn scan_qr(state: State<'_, QrScanState>) -> Result<Value, String> {
    // `run_mobile_plugin` exists only on Android/mobile targets.
    #[cfg(target_os = "android")]
    {
        let Some(handle) = &state.0 else {
            return Err("qrscan plugin handle missing".to_string());
        };
        handle
            .run_mobile_plugin("scanQr", json!({}))
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = &state.0;
        Err("qrscan plugin is android-only".to_string())
    }
}

/// Registers the `qrscan` plugin (see module doc).
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("qrscan")
        .setup(|app, _api| {
            #[cfg(target_os = "android")]
            let handle =
                Some(_api.register_android_plugin("com.raulshma.mygitui.qrscan", "QrScanPlugin")?);
            #[cfg(not(target_os = "android"))]
            let handle: Option<PluginHandle<Wry>> = None;
            app.manage(QrScanState(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![scan_qr])
        .build()
}
