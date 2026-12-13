//! Central child-process spawn helper.
//!
//! Every child this app spawns must go through [`command`]. The release
//! binary is built with `windows_subsystem = "windows"` (no console), so a
//! plain spawn of a console program (git, cmd, ssh-keygen, …) allocates a
//! fresh console window and steals focus from the app on every spawn.
//! `CREATE_NO_WINDOW` suppresses that. In dev the parent console is
//! inherited either way, which is why the flash only shows up in release
//! builds.

use std::process::Command;

/// Windows `CREATE_NO_WINDOW`: spawning a console program from this
/// console-less GUI binary otherwise allocates a fresh visible console
/// window per spawn (the launch-time command-prompt flash).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `Command::new(program)` with `CREATE_NO_WINDOW` set on Windows (no-op
/// elsewhere).
pub(crate) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    // The `mut` is consumed only by the Windows block below.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Tokio variant of [`command`] for async spawn sites (e.g. the SSH broker
/// client in `host::client`): same no-window guarantee on Windows. (No
/// `CommandExt` import: tokio's Command exposes an inherent
/// `creation_flags` on Windows.)
pub(crate) fn tokio_command(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}
