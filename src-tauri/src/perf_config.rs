//! Runtime performance & WebView2 memory configuration (`performance.json`
//! under the app data dir).
//!
//! Startup browser flags (`gpu_mode`, `low_memory_js`, `single_renderer_process`)
//! must be supplied when the first WebView2 environment is constructed, so
//! `lib.rs` loads [`PerfState`] before creating the `"main"` window and
//! [`crate::popout`] reuses `applied_browser_args()` so every window shares
//! one environment. Changing startup flags marks `restart_required = true`
//! until the user relaunches (`perf_relaunch`).
//!
//! Live Windows memory trimming (`low_memory_on_background` + `perf_trim_memory`)
//! uses `ICoreWebView2_19::SetMemoryUsageTargetLevel` (`LOW` when unfocused or
//! explicitly trimmed, `NORMAL` when active). On non-Windows hosts those
//! WebView2 calls compile to safe no-ops.

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use ts_rs::TS;

/// Persisted file name under `app.path().app_data_dir()`.
const CONFIG_FILE_NAME: &str = "performance.json";

/// How WebView2 (Windows) hosts GPU compositing and rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, Default)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum GpuMode {
    /// Default hardware-accelerated WebView2 GPU process.
    #[default]
    Auto,
    /// Run the GPU thread inside the WebView2 browser process (`--in-process-gpu`).
    InProcess,
    /// Disable hardware GPU compositing (`--disable-gpu --disable-gpu-compositing`)
    /// to eliminate the separate WebView2 GPU process (~70-90 MB savings on Windows).
    Software,
}

/// Persisted startup & WebView memory configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(default)]
#[ts(export)]
pub struct PerformanceConfig {
    /// WebView2 GPU process mode (Windows; requires restart to take effect).
    pub gpu_mode: GpuMode,
    /// Pass `--js-flags=--optimize-for-size` to bias V8 toward smaller heaps (restart required).
    pub low_memory_js: bool,
    /// Pass `--renderer-process-limit=1` so popouts share one renderer process (restart required).
    pub single_renderer_process: bool,
    /// Set WebView2 `MemoryUsageTargetLevel::LOW` when the window loses focus (Windows, live).
    pub low_memory_on_background: bool,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            gpu_mode: GpuMode::Auto,
            low_memory_js: false,
            single_renderer_process: false,
            low_memory_on_background: true,
        }
    }
}

/// Snapshot returned to Settings: persisted config, startup vs pending browser
/// args, whether a restart is needed, and platform trim support.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PerformanceStatePayload {
    pub config: PerformanceConfig,
    pub applied_args: String,
    pub pending_args: String,
    pub restart_required: bool,
    pub webview_trim_supported: bool,
}

/// Computes the Chromium/WebView2 command-line flags for `config`.
pub fn browser_args_for(config: &PerformanceConfig) -> Option<String> {
    let mut parts: Vec<&'static str> = Vec::new();
    match config.gpu_mode {
        GpuMode::Auto => {}
        GpuMode::InProcess => parts.push("--in-process-gpu"),
        GpuMode::Software => {
            parts.push("--disable-gpu");
            parts.push("--disable-gpu-compositing");
        }
    }
    if config.low_memory_js {
        parts.push("--js-flags=--optimize-for-size");
    }
    if config.single_renderer_process {
        parts.push("--renderer-process-limit=1");
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Merges static config `additionalBrowserArgs` (if any) with derived perf flags.
pub fn merge_browser_args(base: Option<&str>, extra: Option<&str>) -> Option<String> {
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    let extra = extra.map(str::trim).filter(|s| !s.is_empty());
    match (base, extra) {
        (None, None) => None,
        (Some(a), None) | (None, Some(a)) => Some(a.to_string()),
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
    }
}

/// Loads `PerformanceConfig` from `path`, falling back to defaults on missing
/// or invalid JSON.
pub fn load_from_path(path: &Path) -> PerformanceConfig {
    let Ok(bytes) = std::fs::read(path) else {
        return PerformanceConfig::default();
    };
    serde_json::from_slice::<PerformanceConfig>(&bytes).unwrap_or_default()
}

/// Persists `PerformanceConfig` atomically-ish (`create_dir_all` + write).
pub fn save_to_path(path: &Path, config: &PerformanceConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    let json = serde_json::to_vec_pretty(config)
        .map_err(|e| format!("serialize performance config: {e}"))?;
    std::fs::write(path, json).map_err(|e| format!("write `{}`: {e}", path.display()))
}

/// Process-global managed performance config state.
pub struct PerfState {
    path: Option<PathBuf>,
    config: Mutex<PerformanceConfig>,
    base_args: Option<String>,
    applied_args: Option<String>,
}

impl PerfState {
    /// Reads `<app_data_dir>/performance.json` (if resolvable) and snapshots the
    /// browser args used when creating the main window.
    pub fn load(app: &AppHandle, base_args: Option<String>) -> Self {
        let path = app
            .path()
            .app_data_dir()
            .ok()
            .map(|dir| dir.join(CONFIG_FILE_NAME));
        let config = path.as_deref().map(load_from_path).unwrap_or_default();
        let derived = browser_args_for(&config);
        let applied_args = merge_browser_args(base_args.as_deref(), derived.as_deref());
        Self {
            path,
            config: Mutex::new(config),
            base_args,
            applied_args,
        }
    }

    /// The exact `additional_browser_args` passed when `"main"` was constructed.
    /// Popouts reuse this verbatim so every WebView2 window shares one environment.
    pub fn applied_browser_args(&self) -> Option<String> {
        self.applied_args.clone()
    }

    /// Live flag checked by `WindowEvent::Focused` handlers.
    pub fn low_memory_on_background(&self) -> bool {
        self.config.lock().low_memory_on_background
    }

    /// Snapshot for Settings UI.
    pub fn payload(&self) -> PerformanceStatePayload {
        let config = self.config.lock().clone();
        self.payload_for(config)
    }

    /// Persists `next`, updates the live guard, and returns the fresh payload.
    pub fn update(&self, next: PerformanceConfig) -> Result<PerformanceStatePayload, String> {
        if let Some(path) = &self.path {
            save_to_path(path, &next)?;
        }
        *self.config.lock() = next.clone();
        Ok(self.payload_for(next))
    }

    fn payload_for(&self, config: PerformanceConfig) -> PerformanceStatePayload {
        let pending = merge_browser_args(
            self.base_args.as_deref(),
            browser_args_for(&config).as_deref(),
        )
        .unwrap_or_default();
        let applied = self.applied_args.clone().unwrap_or_default();
        PerformanceStatePayload {
            config,
            restart_required: applied != pending,
            applied_args: applied,
            pending_args: pending,
            webview_trim_supported: cfg!(windows),
        }
    }
}

#[cfg(windows)]
fn with_core_webview_19<F>(window: &WebviewWindow, f: F)
where
    F: FnOnce(&webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_19) + Send + 'static,
{
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_19;
    use windows_core::Interface;

    let _ = window.with_webview(move |webview| unsafe {
        let controller = webview.controller();
        let Ok(core) = controller.CoreWebView2() else {
            return;
        };
        let Ok(core19) = core.cast::<ICoreWebView2_19>() else {
            return;
        };
        f(&core19);
    });
}

/// Applies WebView2 `COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL` (`LOW` when `low`
/// is true, `NORMAL` otherwise) on Windows; no-op elsewhere.
#[cfg(windows)]
pub fn apply_memory_target_level(window: &WebviewWindow, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };

    with_core_webview_19(window, move |core19| unsafe {
        let level = if low {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        };
        let _ = core19.SetMemoryUsageTargetLevel(level);
    });
}

/// Triggers an immediate memory trim on `window`: drops WebView2 to `LOW`
/// memory usage target level, then restores `NORMAL` if the window is focused.
#[cfg(windows)]
pub fn trim_window_memory(window: &WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };

    let restore_normal = window.is_focused().unwrap_or(true);
    with_core_webview_19(window, move |core19| unsafe {
        let _ = core19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        if restore_normal {
            let _ = core19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
        }
    });
}

#[cfg(not(windows))]
pub fn apply_memory_target_level(_window: &WebviewWindow, _low: bool) {}

#[cfg(not(windows))]
pub fn trim_window_memory(_window: &WebviewWindow) {}

/// Reads the persisted performance configuration and restart state.
#[tauri::command(rename_all = "snake_case")]
pub fn perf_config_get(state: State<'_, PerfState>) -> PerformanceStatePayload {
    state.payload()
}

/// Saves updated performance configuration and applies live settings immediately.
#[tauri::command(rename_all = "snake_case")]
pub fn perf_config_set(
    config: PerformanceConfig,
    state: State<'_, PerfState>,
    app: AppHandle,
) -> Result<PerformanceStatePayload, String> {
    let payload = state.update(config)?;
    for window in app.webview_windows().values() {
        let low = payload.config.low_memory_on_background && !window.is_focused().unwrap_or(true);
        apply_memory_target_level(window, low);
    }
    Ok(payload)
}

/// Asks WebView2 on every open window to trim memory caches (Windows only; returns
/// `true` when supported and dispatched).
#[tauri::command(rename_all = "snake_case")]
pub fn perf_trim_memory(app: AppHandle) -> Result<bool, String> {
    if !cfg!(windows) {
        return Ok(false);
    }
    for window in app.webview_windows().values() {
        trim_window_memory(window);
    }
    Ok(true)
}

/// Relaunches the app so modified WebView2 startup flags take effect.
#[tauri::command(rename_all = "snake_case")]
pub fn perf_relaunch(app: AppHandle) -> Result<(), String> {
    app.restart()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("mygitui-perf-test-{nanos}"))
            .join(name)
    }

    #[test]
    fn browser_args_for_maps_modes_and_flags() {
        assert_eq!(browser_args_for(&PerformanceConfig::default()), None);

        let in_proc = PerformanceConfig {
            gpu_mode: GpuMode::InProcess,
            low_memory_js: true,
            single_renderer_process: false,
            low_memory_on_background: true,
        };
        assert_eq!(
            browser_args_for(&in_proc).as_deref(),
            Some("--in-process-gpu --js-flags=--optimize-for-size")
        );

        let software = PerformanceConfig {
            gpu_mode: GpuMode::Software,
            low_memory_js: true,
            single_renderer_process: true,
            low_memory_on_background: false,
        };
        assert_eq!(
            browser_args_for(&software).as_deref(),
            Some(
                "--disable-gpu --disable-gpu-compositing --js-flags=--optimize-for-size --renderer-process-limit=1"
            )
        );
    }

    #[test]
    fn merge_browser_args_handles_empty_and_both() {
        assert_eq!(merge_browser_args(None, None), None);
        assert_eq!(merge_browser_args(Some("   "), None), None);
        assert_eq!(
            merge_browser_args(Some("--foo"), Some(" --bar ")).as_deref(),
            Some("--foo --bar")
        );
        assert_eq!(
            merge_browser_args(None, Some("--disable-gpu")).as_deref(),
            Some("--disable-gpu")
        );
    }

    #[test]
    fn load_and_save_roundtrip_and_fallback_on_corrupt() {
        let path = temp_file("performance.json");
        let dir = path.parent().unwrap().to_path_buf();

        // Missing file -> defaults.
        assert_eq!(load_from_path(&path), PerformanceConfig::default());

        // Roundtrip non-default config.
        let custom = PerformanceConfig {
            gpu_mode: GpuMode::Software,
            low_memory_js: true,
            single_renderer_process: true,
            low_memory_on_background: false,
        };
        save_to_path(&path, &custom).expect("save succeeds");
        assert_eq!(load_from_path(&path), custom);

        // Corrupt JSON -> defaults.
        std::fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(load_from_path(&path), PerformanceConfig::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn perf_state_detects_restart_required_only_on_startup_flag_diff() {
        let path = temp_file("performance.json");
        let dir = path.parent().unwrap().to_path_buf();
        let state = PerfState {
            path: Some(path.clone()),
            config: Mutex::new(PerformanceConfig::default()),
            base_args: None,
            applied_args: None,
        };

        // Live-only change: no restart required.
        let p1 = state
            .update(PerformanceConfig {
                low_memory_on_background: false,
                ..PerformanceConfig::default()
            })
            .unwrap();
        assert!(!p1.restart_required);

        // Startup flag change: restart required.
        let p2 = state
            .update(PerformanceConfig {
                gpu_mode: GpuMode::Software,
                low_memory_on_background: false,
                ..PerformanceConfig::default()
            })
            .unwrap();
        assert!(p2.restart_required);
        assert_eq!(p2.applied_args, "");
        assert_eq!(p2.pending_args, "--disable-gpu --disable-gpu-compositing");

        // Reverting back clears restart_required.
        let p3 = state.update(PerformanceConfig::default()).unwrap();
        assert!(!p3.restart_required);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
