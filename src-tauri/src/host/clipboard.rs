//! Host OS text clipboard access for paired Clients (Milestone 7,
//! spec Q43): explicit read/write actions only — no background sync,
//! no polling. Backs the sessionless daemon ops
//! `host.clipboardReadText` / `host.clipboardWriteText`, which the
//! grant ladder classifies Full-access (arbitrary Host state, like
//! other sessionless ops; SESSIONLESS_HOST_OPS membership).
//!
//! A headless daemon without a graphical session (no X11/Wayland)
//! gets a clear error string instead of a panic — the Client surfaces
//! it and moves on.

/// Reads the Host's current clipboard text.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn read_text() -> Result<String, String> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|e| format!("clipboard unavailable on this Host: {e}"))?;
    clipboard
        .get_text()
        .map_err(|e| format!("could not read Host clipboard: {e}"))
}

/// Replaces the Host's clipboard text.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn write_text(text: &str) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|e| format!("clipboard unavailable on this Host: {e}"))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|e| format!("could not write Host clipboard: {e}"))
}

// Android/iOS Client builds: arboard has no backend there, and the
// Host-side clipboard ops are meaningless in a phone Client process.
// Stub with the same honest-error shape so callers surface a message.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn read_text() -> Result<String, String> {
    Err("clipboard unavailable on this platform".to_string())
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn write_text(_text: &str) -> Result<(), String> {
    Err("clipboard unavailable on this platform".to_string())
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod tests {
    use super::*;

    #[test]
    fn clipboard_roundtrip_or_unavailable() {
        // On a graphical session write+read must round-trip exactly.
        // Headless (CI / this dev shell has no DISPLAY): write fails
        // closed with an error — assert that honest branch instead of
        // pretending a clipboard exists.
        match write_text("mygitui-clipboard-test") {
            Ok(()) => {
                let read = read_text().expect("read after successful write");
                assert_eq!(read, "mygitui-clipboard-test");
            }
            Err(err) => {
                assert!(
                    err.contains("clipboard unavailable")
                        || err.contains("could not write Host clipboard"),
                    "unexpected error shape: {err}"
                );
                // Read must fail the same honest way, never panic/fabricate.
                assert!(read_text().is_err());
            }
        }
    }
}
