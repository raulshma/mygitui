//! Per-user autostart registration (spec 05.3): LaunchAgent (macOS),
//! systemd --user unit (Linux), Scheduled Task at logon (Windows).
//! No admin rights, no stored passwords anywhere.

use std::path::PathBuf;

pub const SERVICE_NAME: &str = "mygitui-host";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartState {
    Enabled,
    Disabled,
    Unknown(String),
}

fn binary_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mygitui"))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn daemon_args() -> String {
    format!("\"{}\" host daemon", binary_path().display())
}

#[cfg(target_os = "macos")]
fn launch_agent_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/LaunchAgents/com.mygitui.host.plist")
}

#[cfg(target_os = "macos")]
fn launch_agent_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.mygitui.host</string>
  <key>ProgramArguments</key>
  <array><string>{bin}</string><string>host</string><string>daemon</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        bin = binary_path().display(),
        log = super::host_data_dir().join("logs/mygitui.log").display(),
    )
}

#[cfg(target_os = "linux")]
fn systemd_unit_path() -> PathBuf {
    let cfg = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".config")
        });
    cfg.join("systemd/user/mygitui-host.service")
}

#[cfg(target_os = "linux")]
fn systemd_unit_text() -> String {
    format!(
        "[Unit]\nDescription=mygitui Host daemon\nAfter=network.target\n\n[Service]\nExecStart={}\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
        daemon_args()
    )
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    // Via `process::command`: `schtasks.exe`/`systemctl`/`launchctl` are
    // console tools — a raw spawn from this GUI binary flashes a console
    // window on every launch (autostart enable + status run at boot).
    let out = crate::process::command(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("run {cmd}: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(format!("{cmd} {} failed: {}", args.join(" "), text.trim()))
    }
}

#[allow(clippy::needless_return)] // per-OS cfg blocks each return their result
pub fn enable() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let path = launch_agent_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, launch_agent_plist()).map_err(|e| e.to_string())?;
        let _ = run("launchctl", &["unload", path.to_str().unwrap_or_default()]);
        run("launchctl", &["load", path.to_str().unwrap_or_default()])?;
        return Ok(format!("LaunchAgent installed at {}", path.display()));
    }
    #[cfg(target_os = "linux")]
    {
        let path = systemd_unit_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, systemd_unit_text()).map_err(|e| e.to_string())?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run(
            "systemctl",
            &["--user", "enable", "--now", "mygitui-host.service"],
        )?;
        // Linger keeps the daemon alive after logout; needs the user's
        // session privilege — failure is labelled, not fatal (spec 05.3).
        let linger = run("loginctl", &["enable-linger"])
            .unwrap_or_else(|e| format!("linger not enabled ({e}); daemon stops at logout"));
        return Ok(format!(
            "systemd --user unit installed at {}; {linger}",
            path.display()
        ));
    }
    #[cfg(target_os = "windows")]
    {
        // Interactive-token logon task: no stored password (spec 05.3).
        // Pass argv directly (never split a formatted string on
        // whitespace: the quoted binary path itself contains spaces on
        // a typical Windows install and would be shredded into bogus
        // arguments, failing the registration).
        let task_command = daemon_args();
        run(
            "schtasks.exe",
            &[
                "/Create",
                "/F",
                "/SC",
                "ONLOGON",
                "/TN",
                SERVICE_NAME,
                "/TR",
                &task_command,
                "/RL",
                "LIMITED",
            ],
        )?;
        return Ok("Scheduled Task mygitui-host installed (at logon, interactive token)".into());
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("autostart registration is supported on Linux, macOS and Windows".into())
    }
}

#[allow(clippy::needless_return)] // per-OS cfg blocks each return their result
pub fn disable() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let path = launch_agent_path();
        let _ = run("launchctl", &["unload", path.to_str().unwrap_or_default()]);
        let _ = std::fs::remove_file(&path);
        return Ok("LaunchAgent removed".into());
    }
    #[cfg(target_os = "linux")]
    {
        let _ = run(
            "systemctl",
            &["--user", "disable", "--now", "mygitui-host.service"],
        );
        let _ = std::fs::remove_file(systemd_unit_path());
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        return Ok("systemd --user unit removed".into());
    }
    #[cfg(target_os = "windows")]
    {
        run("schtasks.exe", &["/Delete", "/F", "/TN", SERVICE_NAME])?;
        return Ok("Scheduled Task removed".into());
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("unsupported platform".into())
    }
}

#[allow(clippy::needless_return)] // per-OS cfg blocks each return their result
pub fn status() -> AutostartState {
    #[cfg(target_os = "macos")]
    {
        let path = launch_agent_path();
        if path.exists() {
            return match run("launchctl", &["list", "com.mygitui.host"]) {
                Ok(_) => AutostartState::Enabled,
                Err(e) => AutostartState::Unknown(e),
            };
        }
        return AutostartState::Disabled;
    }
    #[cfg(target_os = "linux")]
    {
        if systemd_unit_path().exists() {
            return match run(
                "systemctl",
                &["--user", "is-enabled", "mygitui-host.service"],
            ) {
                Ok(_) => AutostartState::Enabled,
                Err(e) => AutostartState::Unknown(e),
            };
        }
        return AutostartState::Disabled;
    }
    #[cfg(target_os = "windows")]
    {
        return match run("schtasks.exe", &["/Query", "/TN", SERVICE_NAME]) {
            Ok(_) => AutostartState::Enabled,
            Err(_) => AutostartState::Disabled,
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        AutostartState::Unknown("unsupported platform".into())
    }
}

/// The registration artifacts as text (for tests / dry-run display).
#[allow(clippy::needless_return)] // per-OS cfg blocks each return their result
pub fn describe() -> String {
    #[cfg(target_os = "macos")]
    {
        return launch_agent_plist();
    }
    #[cfg(target_os = "linux")]
    {
        return systemd_unit_text();
    }
    #[cfg(target_os = "windows")]
    {
        return format!(
            "schtasks /Create /SC ONLOGON /TN {SERVICE_NAME} /TR \"{}\"",
            daemon_args()
        );
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        "unsupported platform".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_mentions_daemon_mode() {
        assert!(describe().contains("host"));
        assert!(SERVICE_NAME.contains("mygitui"));
    }

    #[test]
    fn linux_unit_shape() {
        #[cfg(target_os = "linux")]
        {
            let unit = systemd_unit_text();
            assert!(unit.contains("Restart=on-failure"));
            assert!(unit.contains("host daemon"));
        }
    }
}
