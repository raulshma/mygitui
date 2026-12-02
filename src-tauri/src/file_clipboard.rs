//! Cross-platform OS file clipboard bridge (`clipboard_read_files`,
//! `clipboard_write_files`) for copying and pasting files and directories
//! between the user's machine (Finder, Explorer, Nautilus/Dolphin/…) and
//! mygitui's Files panel.
//!
//! - **Linux**: GTK3 clipboard (`text/uri-list` + `x-special/gnome-copied-files`)
//!   executed on the GTK main thread via `AppHandle::run_on_main_thread`.
//!   Works on both X11 and Wayland with no external CLI tools required.
//! - **macOS**: `NSPasteboard` via JXA (`osascript -l JavaScript`), reading
//!   and writing `NSURL` file objects directly.
//! - **Windows**: `System.Windows.Forms.Clipboard` (`GetFileDropList` /
//!   `SetFileDropList`) via hidden STA PowerShell (`CREATE_NO_WINDOW`).

use std::path::Path;

/// Decode a `file://` URI (as emitted by `text/uri-list` / GTK / Finder) into
/// a local filesystem path string. Returns `None` for non-`file:` URIs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    let rest = trimmed
        .strip_prefix("file://localhost/")
        .map(|s| format!("/{s}"))
        .or_else(|| trimmed.strip_prefix("file://").map(str::to_owned))?;
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(&rest)?;
    if decoded.is_empty() {
        return None;
    }
    // Windows-style `file:///C:/foo` -> `C:/foo`.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return Some(decoded[1..].to_owned());
    }
    Some(decoded)
}

/// Format an absolute filesystem path as a `file://` URI with RFC 3986
/// percent-encoding for non-unreserved bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn format_file_uri(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let mut out = String::with_capacity(normalized.len() + 16);
    if normalized.starts_with('/') {
        out.push_str("file://");
    } else {
        out.push_str("file:///");
    }
    for byte in normalized.as_bytes() {
        let b = *byte;
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0x0f));
        }
    }
    out
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Parse either `text/uri-list` or `x-special/gnome-copied-files` payload into
/// deduplicated local paths (order preserved).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_uri_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if idx == 0 && (line == "copy" || line == "cut") {
            continue;
        }
        if let Some(path) = parse_file_uri(line) {
            if seen.insert(path.clone()) {
                out.push(path);
            }
        }
    }
    out
}

/// Format local paths as `x-special/gnome-copied-files` (`copy\nfile://...`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn format_gnome_copied_files(paths: &[String]) -> String {
    let mut out = String::from("copy");
    for path in paths {
        out.push('\n');
        out.push_str(&format_file_uri(path));
    }
    out
}

/// Format local paths as RFC 2483 `text/uri-list` (`file://...\r\n`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn format_uri_list(paths: &[String]) -> String {
    let mut out = String::new();
    for path in paths {
        out.push_str(&format_file_uri(path));
        out.push_str("\r\n");
    }
    out
}

/// Keep only existing, unique paths (order preserved).
fn filter_existing(paths: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        if !path.is_empty() && Path::new(&path).exists() && seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Linux: GTK3 clipboard on the main thread
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn read_os_files_impl(app: &tauri::AppHandle) -> Result<Vec<String>, String> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<String>>();
    app.run_on_main_thread(move || {
        let mut paths = Vec::new();
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        let gnome_atom = gdk::Atom::intern("x-special/gnome-copied-files");
        if let Some(selection) = clipboard.wait_for_contents(&gnome_atom) {
            let bytes = selection.data();
            if let Ok(text) = std::str::from_utf8(&bytes) {
                paths = parse_uri_list(text);
            }
        }
        if paths.is_empty() {
            let uris = clipboard.wait_for_uris();
            for uri in uris {
                if let Some(path) = parse_file_uri(uri.as_str()) {
                    paths.push(path);
                }
            }
        }
        let _ = tx.send(paths);
    })
    .map_err(|e| format!("failed to schedule clipboard read: {e}"))?;
    let paths = rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap_or_default();
    Ok(filter_existing(paths))
}

#[cfg(target_os = "linux")]
fn write_os_files_impl(app: &tauri::AppHandle, paths: Vec<String>) -> Result<bool, String> {
    if paths.is_empty() {
        return Ok(false);
    }
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    app.run_on_main_thread(move || {
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        let targets = [
            gtk::TargetEntry::new("x-special/gnome-copied-files", gtk::TargetFlags::empty(), 0),
            gtk::TargetEntry::new("text/uri-list", gtk::TargetFlags::empty(), 1),
            gtk::TargetEntry::new("UTF8_STRING", gtk::TargetFlags::empty(), 2),
        ];
        let gnome_payload = format_gnome_copied_files(&paths).into_bytes();
        let uri_payload = format_uri_list(&paths).into_bytes();
        let text_payload = paths.join("\n").into_bytes();
        let ok = clipboard.set_with_data(&targets, move |_cb, selection, info| match info {
            0 => selection.set(&selection.target(), 8, &gnome_payload),
            1 => selection.set(&selection.target(), 8, &uri_payload),
            _ => selection.set(&selection.target(), 8, &text_payload),
        });
        if ok {
            clipboard.store();
        }
        let _ = tx.send(ok);
    })
    .map_err(|e| format!("failed to schedule clipboard write: {e}"))?;
    Ok(rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap_or(false))
}

// ---------------------------------------------------------------------------
// macOS: NSPasteboard via JXA (`osascript -l JavaScript`)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn read_os_files_impl(_app: &tauri::AppHandle) -> Result<Vec<String>, String> {
    const SCRIPT: &str = r#"
ObjC.import("AppKit");
var pb = $.NSPasteboard.generalPasteboard;
var opts = $({ NSPasteboardURLReadingFileURLsOnlyKey: true });
var urls = pb.readObjectsForClassesOptions($([$.NSURL]), opts);
var out = [];
if (urls && !urls.isNil()) {
  for (var i = 0; i < urls.count; i++) {
    var p = ObjC.unwrap(urls.objectAtIndex(i).path);
    if (p) out.push(p);
  }
}
JSON.stringify(out);
"#;
    let output = std::process::Command::new("osascript")
        .args(["-l", "JavaScript", "-e", SCRIPT])
        .output()
        .map_err(|e| format!("clipboard read failed: {e}"))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Vec<String> = serde_json::from_str(stdout.trim()).unwrap_or_default();
    Ok(filter_existing(parsed))
}

#[cfg(target_os = "macos")]
fn write_os_files_impl(_app: &tauri::AppHandle, paths: Vec<String>) -> Result<bool, String> {
    if paths.is_empty() {
        return Ok(false);
    }
    const SCRIPT: &str = r#"
ObjC.import("AppKit");
ObjC.import("Foundation");
var raw = $.NSProcessInfo.processInfo.environment.objectForKey("MYGITUI_CLIPBOARD_PATHS");
var paths = JSON.parse(ObjC.unwrap(raw) || "[]");
var arr = $.NSMutableArray.alloc.init;
for (var i = 0; i < paths.length; i++) {
  arr.addObject($.NSURL.fileURLWithPath(paths[i]));
}
var pb = $.NSPasteboard.generalPasteboard;
pb.clearContents;
pb.writeObjects(arr);
"#;
    let encoded = serde_json::to_string(&paths).map_err(|e| format!("encode paths: {e}"))?;
    let status = std::process::Command::new("osascript")
        .args(["-l", "JavaScript", "-e", SCRIPT])
        .env("MYGITUI_CLIPBOARD_PATHS", encoded)
        .status()
        .map_err(|e| format!("clipboard write failed: {e}"))?;
    Ok(status.success())
}

// ---------------------------------------------------------------------------
// Windows: System.Windows.Forms.Clipboard via hidden STA PowerShell
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn read_os_files_impl(_app: &tauri::AppHandle) -> Result<Vec<String>, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SCRIPT: &str = concat!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); ",
        "Add-Type -AssemblyName System.Windows.Forms; ",
        "$list = [System.Windows.Forms.Clipboard]::GetFileDropList(); ",
        "if ($list -and $list.Count -gt 0) { ConvertTo-Json -Compress -InputObject @($list) } else { '[]' }"
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", SCRIPT])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("clipboard read failed: {e}"))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Vec<String> = serde_json::from_str(stdout.trim()).unwrap_or_default();
    Ok(filter_existing(parsed))
}

#[cfg(target_os = "windows")]
fn write_os_files_impl(_app: &tauri::AppHandle, paths: Vec<String>) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;
    if paths.is_empty() {
        return Ok(false);
    }
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SCRIPT: &str = concat!(
        "Add-Type -AssemblyName System.Windows.Forms; ",
        "$paths = ConvertFrom-Json $env:MYGITUI_CLIPBOARD_PATHS; ",
        "$col = New-Object System.Collections.Specialized.StringCollection; ",
        "foreach ($p in @($paths)) { [void]$col.Add([string]$p) }; ",
        "[System.Windows.Forms.Clipboard]::SetFileDropList($col)"
    );
    let encoded = serde_json::to_string(&paths).map_err(|e| format!("encode paths: {e}"))?;
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", SCRIPT])
        .env("MYGITUI_CLIPBOARD_PATHS", encoded)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("clipboard write failed: {e}"))?;
    Ok(status.success())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn read_os_files_impl(_app: &tauri::AppHandle) -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn write_os_files_impl(_app: &tauri::AppHandle, _paths: Vec<String>) -> Result<bool, String> {
    Ok(false)
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Read file/directory paths currently stored on the OS file clipboard (e.g.
/// copied in Finder, Explorer, Nautilus, or Dolphin). Returns an empty list
/// when the clipboard has no files or contains only non-existent paths.
#[tauri::command(rename_all = "snake_case")]
pub async fn clipboard_read_files(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || read_os_files_impl(&app))
        .await
        .map_err(|e| format!("clipboard read task failed: {e}"))?
}

/// Write existing local file/directory paths to the OS file clipboard so the
/// user can paste them directly into their OS file manager.
#[tauri::command(rename_all = "snake_case")]
pub async fn clipboard_write_files(
    paths: Vec<String>,
    app: tauri::AppHandle,
) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let existing = filter_existing(paths);
        if existing.is_empty() {
            return Ok(false);
        }
        write_os_files_impl(&app, existing)
    })
    .await
    .map_err(|e| format!("clipboard write task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_uris_with_spaces_utf8_and_localhost() {
        assert_eq!(
            parse_file_uri("file:///home/user/my%20file%20%C3%A9.txt").as_deref(),
            Some("/home/user/my file é.txt")
        );
        assert_eq!(
            parse_file_uri("file://localhost/tmp/test%231").as_deref(),
            Some("/tmp/test#1")
        );
        assert_eq!(
            parse_file_uri("file:///C:/Users/me/file%201.bin").as_deref(),
            Some("C:/Users/me/file 1.bin")
        );
        assert_eq!(parse_file_uri("https://example.com/a"), None);
        assert_eq!(parse_file_uri("not a uri"), None);
    }

    #[test]
    fn formats_file_uris_and_round_trips() {
        let original = "/tmp/dir with spaces/café #1%.txt";
        let uri = format_file_uri(original);
        assert!(uri.starts_with("file:///tmp/"));
        assert!(!uri.contains(' '));
        assert_eq!(parse_file_uri(&uri).as_deref(), Some(original));
    }

    #[test]
    fn parses_gnome_copied_files_and_uri_list() {
        let gnome = "copy\nfile:///a/one.txt\nfile:///a/two%20b\nfile:///a/one.txt\n";
        assert_eq!(
            parse_uri_list(gnome),
            vec!["/a/one.txt".to_string(), "/a/two b".to_string()]
        );
        let uri_list = "# comment\r\nfile:///x/y\r\n\r\nfile:///x/z\r\n";
        assert_eq!(
            parse_uri_list(uri_list),
            vec!["/x/y".to_string(), "/x/z".to_string()]
        );
    }

    #[test]
    fn formats_gnome_and_uri_list_payloads() {
        let paths = vec!["/a/one.txt".to_string(), "/a/two b".to_string()];
        assert_eq!(
            format_gnome_copied_files(&paths),
            "copy\nfile:///a/one.txt\nfile:///a/two%20b"
        );
        assert_eq!(
            format_uri_list(&paths),
            "file:///a/one.txt\r\nfile:///a/two%20b\r\n"
        );
    }
}
