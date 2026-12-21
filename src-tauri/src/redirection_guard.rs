//! Windows RedirectionGuard (`ProcessRedirectionTrustPolicy`) startup guard.
//!
//! RedirectionGuard is an opt-in per-process mitigation that makes Windows
//! refuse to traverse junctions/symlinks created by a non-admin user with
//! `ERROR_UNTRUSTED_MOUNT_POINT` (448). The policy is inherited by child
//! processes — an MSI in-app update relaunch runs under `msiexec`'s
//! policy, and Windows OpenSSH sessions enable it on `sshd` — so the whole
//! app (and the `opencode` child it spawns) can silently inherit it.
//!
//! Before Tauri initializes (and before the single-instance plugin can take
//! any lock), a GUI launch that detects the enforced policy asks the desktop
//! shell to launch a fresh copy from Explorer's unrestricted context and
//! exits immediately. A short-lived stamp in the temp directory prevents a
//! relaunch loop if the new process somehow still inherits the policy.

use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const RELAUNCH_STAMP_NAME: &str = "mygitui-rg-relaunch.stamp";
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const RELAUNCH_GUARD_WINDOW: Duration = Duration::from_secs(15);
/// Set to skip the startup relaunch (tests, or emergency diagnostics).
#[cfg(windows)]
const SKIP_RELAUNCH_ENV: &str = "MYGITUI_SKIP_RG_RELAUNCH";

/// Escapes an inherited RedirectionGuard policy by relaunching through the
/// desktop shell. No-op when the policy is not enforced or on non-Windows.
pub(crate) fn maybe_relaunch_without_redirection_guard() {
    #[cfg(windows)]
    if is_redirection_trust_enforced() {
        windows_impl::maybe_relaunch();
    }
}

/// True when this process has RedirectionGuard enforced.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn is_redirection_trust_enforced() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemServices::PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY;
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetProcessMitigationPolicy, ProcessRedirectionTrustPolicy,
        };

        let mut policy = PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY::default();
        let ok = unsafe {
            GetProcessMitigationPolicy(
                GetCurrentProcess(),
                ProcessRedirectionTrustPolicy,
                &mut policy as *mut _ as *mut std::ffi::c_void,
                std::mem::size_of::<PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY>(),
            )
        };
        if ok.is_err() {
            return false;
        }
        // Bit 0 is `EnforceRedirectionTrustPolicy`.
        unsafe { (policy.Anonymous.Flags & 0x1) != 0 }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(all(windows, test))]
fn enforce_redirection_trust() -> windows::core::Result<()> {
    use windows::Win32::System::SystemServices::PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY;
    use windows::Win32::System::Threading::{
        ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy,
    };

    let mut policy = PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY::default();
    // Bit 0 is `EnforceRedirectionTrustPolicy`.
    policy.Anonymous.Flags = 0x1;
    unsafe {
        SetProcessMitigationPolicy(
            ProcessRedirectionTrustPolicy,
            &policy as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY>(),
        )
    }
}

#[cfg(all(windows, test))]
pub(crate) fn set_enforced_for_tests() {
    enforce_redirection_trust().expect("SetProcessMitigationPolicy(ProcessRedirectionTrustPolicy)");
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn should_skip_relaunch_by_stamp(stamp: &Path, now: SystemTime, window: Duration) -> bool {
    let Ok(contents) = std::fs::read_to_string(stamp) else {
        return false;
    };
    let Ok(millis) = contents.trim().parse::<u64>() else {
        return false;
    };
    let recorded = UNIX_EPOCH + Duration::from_millis(millis);
    now.duration_since(recorded)
        .map(|elapsed| elapsed < window)
        .unwrap_or(false)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn write_relaunch_stamp(stamp: &Path, now: SystemTime) -> std::io::Result<()> {
    let millis = now
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    std::fs::write(stamp, millis.to_string())
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn build_relaunch_args_line<S: AsRef<OsStr>>(raw_args: &[S]) -> String {
    raw_args
        .iter()
        .map(|arg| quote_windows_command_arg(&arg.as_ref().to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quotes an argument following `CommandLineToArgvW` rules.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn quote_windows_command_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| ch == ' ' || ch == '\t' || ch == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::path::PathBuf;

    pub(super) fn maybe_relaunch() {
        if std::env::var_os(SKIP_RELAUNCH_ENV).is_some() {
            return;
        }
        // Resolving the temp dir first keeps the stamp write off any untrusted
        // junction under the still-active policy.
        let stamp =
            crate::reparse::resolve_final_path(&std::env::temp_dir()).join(RELAUNCH_STAMP_NAME);
        let now = SystemTime::now();
        if should_skip_relaunch_by_stamp(&stamp, now, RELAUNCH_GUARD_WINDOW) {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe = crate::reparse::strip_verbatim(exe);
        if write_relaunch_stamp(&stamp, now).is_err() {
            return;
        }
        let working_dir = std::env::current_dir()
            .ok()
            .map(crate::reparse::strip_verbatim)
            .or_else(|| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        let args_line = build_relaunch_args_line(&raw_args);

        if relaunch_via_desktop_shell(&exe, &args_line, &working_dir).is_ok() {
            std::process::exit(0);
        }
        // `explorer.exe <exe>` cannot forward arguments, so only use it when
        // none need preserving.
        if raw_args.is_empty() && relaunch_via_explorer_fallback(&exe).is_ok() {
            std::process::exit(0);
        }
        let _ = std::fs::remove_file(&stamp);
    }

    struct CoInitGuard;

    impl Drop for CoInitGuard {
        fn drop(&mut self) {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }

    /// Launch through the desktop shell's `IShellDispatch2::ShellExecute`: the
    /// running Explorer process performs the launch, so the new process does
    /// not inherit this process's RedirectionGuard policy.
    fn relaunch_via_desktop_shell(
        exe: &Path,
        args_line: &str,
        working_dir: &Path,
    ) -> Result<(), String> {
        use windows::core::{Interface, BSTR};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
            COINIT_DISABLE_OLE1DDE,
        };
        use windows::Win32::System::Variant::VARIANT;
        use windows::Win32::UI::Shell::{
            IShellDispatch2, IShellFolderViewDual, IShellWindows, IWebBrowserApp, ShellWindows,
            SWC_DESKTOP, SWFO_NEEDDISPATCH,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if !hr.is_ok() {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        }
        let _co_guard = CoInitGuard;

        let shell_windows: IShellWindows =
            unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER) }
                .map_err(|e| format!("CoCreateInstance(ShellWindows) failed: {e}"))?;

        let mut hwnd = 0i32;
        let empty = VARIANT::default();
        let desktop = unsafe {
            shell_windows.FindWindowSW(
                &VARIANT::from(0i32),
                &empty,
                SWC_DESKTOP,
                &mut hwnd,
                SWFO_NEEDDISPATCH,
            )
        }
        .map_err(|e| format!("FindWindowSW(SWC_DESKTOP) failed: {e}"))?;

        let browser: IWebBrowserApp = desktop
            .cast()
            .map_err(|e| format!("cast to IWebBrowserApp failed: {e}"))?;
        let document = unsafe { browser.Document() }
            .map_err(|e| format!("IWebBrowserApp::Document failed: {e}"))?;
        let view: IShellFolderViewDual = document
            .cast()
            .map_err(|e| format!("cast to IShellFolderViewDual failed: {e}"))?;
        let app = unsafe { view.Application() }
            .map_err(|e| format!("IShellFolderViewDual::Application failed: {e}"))?;
        let dispatch: IShellDispatch2 = app
            .cast()
            .map_err(|e| format!("cast to IShellDispatch2 failed: {e}"))?;

        let file = BSTR::from(exe.to_string_lossy().as_ref());
        let args = VARIANT::from(BSTR::from(args_line));
        let dir = VARIANT::from(BSTR::from(working_dir.to_string_lossy().as_ref()));
        let op = VARIANT::from(BSTR::from("open"));
        let show = VARIANT::from(SW_SHOWNORMAL.0);

        unsafe { dispatch.ShellExecute(&file, &args, &dir, &op, &show) }
            .map_err(|e| format!("IShellDispatch2::ShellExecute failed: {e}"))?;
        Ok(())
    }

    fn relaunch_via_explorer_fallback(exe: &Path) -> Result<(), String> {
        let root = std::env::var_os("SystemRoot")
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
        let explorer = PathBuf::from(root).join("explorer.exe");
        std::process::Command::new(explorer)
            .arg(exe)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to spawn explorer.exe: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_windows_command_arg_matches_command_line_to_argv_rules() {
        assert_eq!(quote_windows_command_arg("simple"), "simple");
        assert_eq!(quote_windows_command_arg(""), "\"\"");
        assert_eq!(quote_windows_command_arg("two words"), "\"two words\"");
        assert_eq!(quote_windows_command_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }

    #[test]
    fn build_relaunch_args_line_preserves_and_quotes_original_args_cleanly() {
        assert_eq!(build_relaunch_args_line::<&str>(&[]), "");
        let line = build_relaunch_args_line(&[
            r"C:\Program Files\Test\",
            r#"say "hi""#,
            "mygitui://open?path=x",
        ]);
        assert_eq!(
            line,
            r#""C:\Program Files\Test\\" "say \"hi\"" mygitui://open?path=x"#
        );
    }

    #[test]
    fn relaunch_stamp_prevents_loop_within_window_and_allows_later_updates() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-rg-stamp-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let stamp = dir.join(RELAUNCH_STAMP_NAME);
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        assert!(!should_skip_relaunch_by_stamp(
            &stamp,
            now,
            RELAUNCH_GUARD_WINDOW
        ));
        write_relaunch_stamp(&stamp, now).unwrap();
        assert!(should_skip_relaunch_by_stamp(
            &stamp,
            now + Duration::from_millis(50),
            RELAUNCH_GUARD_WINDOW
        ));
        assert!(should_skip_relaunch_by_stamp(
            &stamp,
            now + Duration::from_secs(5),
            RELAUNCH_GUARD_WINDOW
        ));
        assert!(!should_skip_relaunch_by_stamp(
            &stamp,
            now + Duration::from_secs(20),
            RELAUNCH_GUARD_WINDOW
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn current_process_has_no_redirection_guard_elsewhere() {
        assert!(!is_redirection_trust_enforced());
    }

    #[cfg(windows)]
    #[test]
    fn is_redirection_trust_enforced_detects_enabled_policy_in_subprocess() {
        const CHILD: &str = "MYGITUI_TEST_RG_POLICY_CHILD";
        const TEST_NAME: &str =
            "redirection_guard::tests::is_redirection_trust_enforced_detects_enabled_policy_in_subprocess";
        if std::env::var_os(CHILD).is_some() {
            enforce_redirection_trust()
                .expect("SetProcessMitigationPolicy(ProcessRedirectionTrustPolicy)");
            assert!(is_redirection_trust_enforced());
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .expect("spawn policy child test");
        assert!(
            output.status.success(),
            "child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
