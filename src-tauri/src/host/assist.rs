//! Remote Host setup over an SSH Device session (spec 05.4.1, extended
//! by the setup wizard): install or upgrade the multi-mode binary, turn
//! on Remote Access, make sure a daemon running that binary is up, and
//! mint a one-time pairing challenge. The orchestrating command then
//! pairs this Client with the Host over TCP using that challenge.
//!
//! Two-phase so the UI can show what will happen before anything is
//! pushed: [`probe`] → [`setup`]. Every step reports through a progress
//! callback, in order.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use ts_rs::TS;

use super::daemon::RunningDaemon;
use crate::remote::quoting::shell_quote;
use crate::remote::transport::DeviceSession;

const EXEC_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on waiting for a daemon that was just started to register.
const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// Bound on waiting for a daemon that was asked to stop to be gone.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(500);
const AUTOSTART_UNIT: &str = "mygitui-host.service";

/// `mygitui host admin status --json` on the Host (see
/// `admin::StatusJson`; camelCase on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    pub version: String,
    #[serde(default)]
    pub build: String,
    pub fingerprint: String,
    pub host_id: String,
    pub display_name: String,
    /// A daemon process is registered and alive (not merely installed).
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub autostart: String,
    pub remote_access: RemoteAccessState,
    /// Port the daemon binds with this config and environment (0 = off).
    #[serde(default)]
    pub effective_port: u16,
    /// The Host's Ed25519 public key and TLS certificate pin, as read
    /// over SSH: what pairing to this machine must be pinned to. Empty
    /// on a Host whose build predates them (the key) or that has not run
    /// a daemon yet (the certificate).
    #[serde(default)]
    pub pubkey_b64: String,
    #[serde(default)]
    pub tls_spki_pin: String,
    /// What the running daemon was started as (its build and LAN
    /// listener), as the daemon itself recorded: `None` while nothing
    /// runs, or for a daemon older than that record. The `build` and
    /// `remoteAccess` fields are this binary's and the config file's.
    #[serde(default)]
    pub running_daemon: Option<RunningDaemon>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAccessState {
    pub enabled: bool,
    pub port: u16,
    pub announce_mdns: bool,
}

impl HostStatus {
    /// True when the running daemon is this binary's build serving the
    /// listener `opts` asks for — by the record it made when it started,
    /// not by the config file (which may have changed since) or by this
    /// binary (which may have been replaced since).
    fn daemon_is_as_asked(&self, opts: &SetupOptions) -> bool {
        self.running
            && self.running_daemon.as_ref().is_some_and(|daemon| {
                daemon.build == self.build
                    && daemon.port == opts.port
                    && daemon.announce_mdns == opts.announce_mdns
            })
    }
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export)]
pub struct ProbeResult {
    pub os: String,
    pub arch: String,
    pub local_binary: String,
    pub local_sha256: String,
    /// Where this setup installs (`~/.local/bin/mygitui`, or the macOS
    /// equivalent).
    pub install_path: String,
    /// Some `mygitui` is present on the Host (on its PATH, or ours).
    pub already_installed: bool,
    pub installed_path: Option<String>,
    pub installed_sha256: Option<String>,
    /// The installed binary is byte-identical to this one.
    pub up_to_date: bool,
    /// Present but a different build; [`setup`] replaces it.
    pub needs_upgrade: bool,
    /// Outdated, but not the copy this setup installs (a package, or a
    /// manual install elsewhere): not ours to replace.
    pub unmanaged_copy: bool,
    /// `host admin status --json` from the installed binary; `None` when
    /// nothing is installed or it predates that command.
    pub status: Option<HostStatus>,
}

/// What [`setup`] should switch on for the Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupOptions {
    /// LAN listener + mDNS announcement port.
    pub port: u16,
    /// Advertise over mDNS so other devices find the Host by discovery.
    pub announce_mdns: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum SetupStep {
    Probing,
    Installing,
    Upgrading,
    RemoteAccess,
    Autostart,
    Restarting,
    Starting,
    /// Daemon registered; issuing the one-time pairing challenge.
    Pairing,
}

pub type Progress = Arc<dyn Fn(SetupStep, Option<String>) + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
pub struct SetupResult {
    pub install_path: String,
    pub sha256: String,
    pub fingerprint: String,
    pub host_id: String,
    pub display_name: String,
    /// `installed` | `upgraded` | `up-to-date`.
    pub action: &'static str,
    /// A running daemon was stopped and started again on the new binary
    /// or listener config (its Sessions ended).
    pub restarted: bool,
    pub autostart: String,
    pub port: u16,
    pub announce_mdns: bool,
    pub version: String,
    /// The Host's public key and TLS certificate pin, read over SSH:
    /// pairing is refused for a machine that does not present them.
    pub pubkey_b64: String,
    pub tls_spki_pin: String,
    /// One-time pairing challenge (single use, five minutes). A
    /// credential while it lives: never serialized, so no
    /// serialization of this struct can hand it to a Client — the
    /// command returns the credential-free `HostSetupOutcome`
    /// (`host_commands.rs`) instead.
    #[serde(skip_serializing)]
    pub challenge: String,
}

fn local_binary_path() -> Result<PathBuf, String> {
    #[cfg(target_os = "android")]
    return Err(
        "this device has no desktop binary to install: set the Host up from a desktop mygitui, then pair it from Nearby"
            .into(),
    );
    #[cfg(not(target_os = "android"))]
    std::env::current_exe().map_err(|e| format!("current exe: {e}"))
}

fn local_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        other => other,
    }
}

async fn hash_local_binary(path: &std::path::Path) -> Result<String, String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

async fn probe_uname(session: &Arc<DeviceSession>) -> Result<(String, String), String> {
    let out = session.exec("uname -s; uname -m", EXEC_TIMEOUT).await?;
    let text = out.checked("probe host OS/arch")?.stdout_str();
    let mut lines = text.lines();
    let os = lines.next().unwrap_or("").trim().to_string();
    let arch = lines.next().unwrap_or("").trim().to_string();
    if os.is_empty() || arch.is_empty() {
        return Err(format!("unexpected uname output: {text:?}"));
    }
    Ok((os, arch))
}

fn install_dir(os: &str, home: &str) -> Result<String, String> {
    match os {
        "Linux" => Ok(format!("{home}/.local/bin")),
        "Darwin" => Ok(format!("{home}/Library/Application Support/mygitui/bin")),
        other => Err(format!(
            "remote Host setup supports Linux/macOS SSH machines (got {other})"
        )),
    }
}

/// An SSH command shell starts without the desktop session's runtime
/// dir, which is where a daemon started from that session registers
/// itself. Defaulting it keeps both on one run dir, so the lockfile is
/// found and a second daemon is refused; a no-op where the dir is absent.
fn with_session_runtime_dir(command: &str) -> String {
    format!(
        "if [ -z \"${{XDG_RUNTIME_DIR:-}}\" ] && [ -d \"/run/user/$(id -u)\" ]; \
         then XDG_RUNTIME_DIR=\"/run/user/$(id -u)\"; export XDG_RUNTIME_DIR; fi; {command}"
    )
}

/// `pgrep -f` pattern for the daemon running `bin`, written so the shell
/// that carries the pattern itself does not match it.
fn daemon_pattern(bin: &str) -> String {
    let mut chars = bin.chars();
    match chars.next() {
        Some(first) => {
            let rest: String = chars
                .flat_map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '_' | '/') {
                        vec![c]
                    } else {
                        vec!['\\', c]
                    }
                })
                .collect();
            format!("[{first}]{rest} host daemon")
        }
        None => String::new(),
    }
}

/// True while a daemon process running `bin` exists (process table, so
/// it holds whichever environment the daemon was started from).
async fn daemon_process_alive(session: &Arc<DeviceSession>, bin: &str) -> bool {
    session
        .exec(
            &format!("pgrep -f {}", shell_quote(&daemon_pattern(bin))),
            EXEC_TIMEOUT,
        )
        .await
        .map(|out| out.exit_code == 0)
        .unwrap_or(false)
}

async fn remote_sha256(
    session: &Arc<DeviceSession>,
    path: &str,
    os: &str,
) -> Result<String, String> {
    let cmd = if os == "Darwin" {
        format!("shasum -a 256 {}", shell_quote(path))
    } else {
        format!("sha256sum {}", shell_quote(path))
    };
    let out = session.exec(&cmd, EXEC_TIMEOUT).await?;
    let text = out.checked("read the binary's checksum")?.stdout_str();
    text.split_whitespace()
        .next()
        .filter(|s| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_string)
        .ok_or_else(|| format!("unexpected checksum output: {text:?}"))
}

/// The `mygitui` the Host will run: the one its PATH resolves, else the
/// copy this setup installs (that directory is not on a non-login
/// shell's PATH).
async fn resolve_installed(
    session: &Arc<DeviceSession>,
    install_path: &str,
) -> Result<Option<String>, String> {
    let quoted = shell_quote(install_path);
    let cmd = format!(
        "p=$(command -v mygitui 2>/dev/null); if [ -n \"$p\" ]; then printf '%s' \"$p\"; \
         elif [ -x {quoted} ]; then printf '%s' {quoted}; fi"
    );
    let out = session.exec(&cmd, EXEC_TIMEOUT).await?;
    let path = out.checked("locate mygitui on the Host")?.stdout_str();
    let path = path.trim();
    Ok((!path.is_empty()).then(|| path.to_string()))
}

/// `host admin status --json` through the installed binary; `None` when
/// it is not that binary (yet) or the output is not the JSON form.
async fn admin_status(session: &Arc<DeviceSession>, bin: &str) -> Option<HostStatus> {
    let out = session
        .exec(
            &with_session_runtime_dir(&format!("{} host admin status --json", shell_quote(bin))),
            EXEC_TIMEOUT,
        )
        .await
        .ok()?;
    if out.exit_code != 0 {
        return None;
    }
    serde_json::from_str(out.stdout_str().trim()).ok()
}

pub async fn probe(session: &Arc<DeviceSession>) -> Result<ProbeResult, String> {
    let (os, arch) = probe_uname(session).await?;
    if arch != local_arch() && std::env::consts::ARCH != arch {
        return Err(format!(
            "architecture mismatch: this Client is {} but the Host reports {arch}; \
             install the matching build there manually (spec 05.4.2)",
            local_arch()
        ));
    }
    let home = session.home_dir().await?;
    let install_path = format!("{}/mygitui", install_dir(&os, &home)?);
    let installed_path = resolve_installed(session, &install_path).await?;
    let installed_sha256 = match &installed_path {
        Some(path) => Some(remote_sha256(session, path, &os).await?),
        None => None,
    };
    let binary = local_binary_path()?;
    let local_sha256 = hash_local_binary(&binary).await?;
    let up_to_date = installed_sha256.as_deref() == Some(local_sha256.as_str());
    let needs_upgrade = installed_path.is_some() && !up_to_date;
    let unmanaged_copy = needs_upgrade && installed_path.as_deref() != Some(install_path.as_str());
    let status = match &installed_path {
        Some(path) if up_to_date => admin_status(session, path).await,
        _ => None,
    };
    Ok(ProbeResult {
        local_binary: binary.display().to_string(),
        local_sha256,
        already_installed: installed_path.is_some(),
        installed_sha256,
        install_path,
        installed_path,
        needs_upgrade,
        unmanaged_copy,
        status,
        up_to_date,
        os,
        arch,
    })
}

/// Stream this binary to `dest`: temp name, checksum of what arrived,
/// then the atomic rename. What is installed stays untouched until the
/// copy on the Host is known to be byte-identical to this one, and a
/// failure at any point removes the temp file.
async fn push_binary(
    session: &Arc<DeviceSession>,
    local: &str,
    dest: &str,
    expected_sha256: &str,
    os: &str,
) -> Result<(), String> {
    let dir = dest.rsplit_once('/').map(|(d, _)| d).unwrap_or_default();
    session
        .exec(&format!("mkdir -p {}", shell_quote(dir)), EXEC_TIMEOUT)
        .await?
        .checked("create the install directory")?;

    let tmp = push_temp_name(dest);
    let pushed = push_via_temp(session, local, &tmp, dest, expected_sha256, os).await;
    if pushed.is_err() {
        discard_remote(session, &tmp).await;
    }
    pushed
}

/// Where the binary waits for its checksum to be confirmed. Random
/// beyond the pid, so the name cannot be worked out beforehand and the
/// path held by someone else on the Host.
fn push_temp_name(dest: &str) -> String {
    use ring::rand::SecureRandom;
    let mut suffix = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut suffix);
    format!(
        "{dest}.tmp-{}-{}",
        std::process::id(),
        super::identity::hex(&suffix)
    )
}

/// The transfer proper, from creating `tmp` to renaming it onto `dest`;
/// [`push_binary`] removes `tmp` when this fails.
async fn push_via_temp(
    session: &Arc<DeviceSession>,
    local: &str,
    tmp: &str,
    dest: &str,
    expected_sha256: &str,
    os: &str,
) -> Result<(), String> {
    let sftp = session.sftp().await?;
    let mut remote = sftp
        .create(tmp)
        .await
        .map_err(|e| format!("sftp create {tmp}: {e}"))?;
    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|e| format!("open {local}: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        remote
            .write_all(&buf[..n])
            .await
            .map_err(|e| format!("sftp write: {e}"))?;
    }
    remote
        .flush()
        .await
        .map_err(|e| format!("sftp flush: {e}"))?;
    drop(remote);

    // Before the rename, so a transfer that arrived damaged never
    // replaces what is installed.
    let remote_sha = remote_sha256(session, tmp, os).await?;
    if remote_sha != expected_sha256 {
        return Err(format!(
            "checksum mismatch after the push (Host read {remote_sha}, this binary is {expected_sha256}); \
             the install was not completed"
        ));
    }
    let quoted_tmp = shell_quote(tmp);
    // The mode is set outright, not added to whatever the transfer
    // created: an executable another user can write is theirs to replace.
    session
        .exec(
            &format!(
                "chmod 0755 {quoted_tmp} && mv {quoted_tmp} {}",
                shell_quote(dest)
            ),
            EXEC_TIMEOUT,
        )
        .await?
        .checked("make the pushed binary executable")?;
    Ok(())
}

/// Removes a file this setup created on the Host. Best-effort: the
/// failure that led here is the one worth reporting, and a leftover temp
/// file costs only disk space.
async fn discard_remote(session: &Arc<DeviceSession>, path: &str) {
    let _ = session
        .exec(&format!("rm -f {}", shell_quote(path)), EXEC_TIMEOUT)
        .await;
}

/// Start the daemon the way its machine expects: under the autostart
/// unit when that was registered, else detached from this SSH session
/// (no channel stays open on its stdio). Detached, its output goes to
/// the daemon log where the autostart units put it: a daemon that fails
/// at once leaves the reason there, not in a closed pipe.
async fn start_daemon(session: &Arc<DeviceSession>, bin: &str, os: &str) -> Result<(), String> {
    if os == "Linux"
        && session
            .exec(
                &format!("systemctl --user start {AUTOSTART_UNIT}"),
                EXEC_TIMEOUT,
            )
            .await
            .map(|out| out.exit_code == 0)
            .unwrap_or(false)
    {
        return Ok(());
    }
    // `host_data_dir()` on the Host: XDG data home on Linux, the
    // Application Support dir on macOS.
    let data = if os == "Darwin" {
        "\"$HOME/Library/Application Support/mygitui-host\"".to_string()
    } else {
        "\"${XDG_DATA_HOME:-$HOME/.local/share}/mygitui-host\"".to_string()
    };
    let out = session
        .exec(&with_session_runtime_dir(&format!(
            "d={data}/logs; mkdir -p \"$d\" && nohup {} host daemon </dev/null >>\"$d/mygitui.log\" 2>&1 & echo started",
            shell_quote(bin)
        )), EXEC_TIMEOUT)
        .await?;
    out.checked("start the Host daemon")?;
    Ok(())
}

/// How long a daemon asked politely (TERM) gets before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

async fn signal_daemon_by_name(session: &Arc<DeviceSession>, bin: &str, kill: bool) {
    let signal = if kill { "-9 " } else { "" };
    let _ = session
        .exec(
            &format!("pkill {signal}-f {}", shell_quote(&daemon_pattern(bin))),
            EXEC_TIMEOUT,
        )
        .await;
}

/// Stop a running daemon: through its lockfile (TERM, then KILL), then
/// by process name when it registered under an environment this session
/// cannot see — TERM first, KILL once the grace period is up. Waits
/// until it is gone.
async fn stop_daemon(session: &Arc<DeviceSession>, bin: &str) -> Result<(), String> {
    let _ = session
        .exec(
            &with_session_runtime_dir(&format!("{} host admin stop", shell_quote(bin))),
            EXEC_TIMEOUT,
        )
        .await;
    if daemon_process_alive(session, bin).await {
        signal_daemon_by_name(session, bin, false).await;
    }
    let started = tokio::time::Instant::now();
    let deadline = started + STOP_TIMEOUT;
    let mut killed = false;
    while daemon_process_alive(session, bin).await {
        if tokio::time::Instant::now() >= deadline {
            return Err(
                "the running daemon did not stop within the grace period; it was not replaced"
                    .into(),
            );
        }
        if !killed && tokio::time::Instant::now() >= started + STOP_GRACE {
            killed = true;
            signal_daemon_by_name(session, bin, true).await;
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// Poll until the daemon registers, then hand back its status. Ready
/// means reachable for pairing, so it also waits for the TLS certificate
/// the LAN listener serves (created as it comes up, after the daemon
/// registers): pairing is pinned to it.
async fn wait_ready(session: &Arc<DeviceSession>, bin: &str) -> Result<HostStatus, String> {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        if let Some(status) = admin_status(session, bin).await {
            if status.running {
                if status.tls_spki_pin.is_empty() {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(format!(
                            "the Host daemon registered, but its LAN listener did not come up; \
                             run `{} host daemon` there to see why",
                            bin
                        ));
                    }
                } else {
                    return Ok(status);
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the Host daemon did not come up within {} s; run `{} host daemon` there to see why",
                READY_TIMEOUT.as_secs(),
                bin
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Install or upgrade the Host, switch on Remote Access, make sure a
/// daemon running the new binary is registered, and mint a pairing
/// challenge for this Client. `expected_sha256` is what [`probe`]
/// reported and the user approved.
pub async fn setup(
    session: &Arc<DeviceSession>,
    expected_sha256: &str,
    opts: &SetupOptions,
    progress: &Progress,
) -> Result<SetupResult, String> {
    progress(SetupStep::Probing, None);
    let probe = probe(session).await?;
    if probe.local_sha256 != expected_sha256 {
        return Err(format!(
            "this app's binary changed since it was checked (is {}, was {expected_sha256}); check again",
            probe.local_sha256
        ));
    }
    if let Some(path) = probe
        .installed_path
        .as_deref()
        .filter(|_| probe.unmanaged_copy)
    {
        return Err(format!(
            "mygitui is installed at {path} on the Host with a different build. \
             Update or remove that copy and check again — this setup only replaces the one it installed."
        ));
    }

    let bin = probe
        .installed_path
        .clone()
        .unwrap_or_else(|| probe.install_path.clone());
    let was_present = probe.already_installed;
    let replace = probe.needs_upgrade;
    if !was_present || replace {
        progress(
            if replace {
                SetupStep::Upgrading
            } else {
                SetupStep::Installing
            },
            Some(bin.clone()),
        );
        push_binary(
            session,
            &probe.local_binary,
            &bin,
            expected_sha256,
            &probe.os,
        )
        .await?;
    }
    let action = if !was_present {
        "installed"
    } else if replace {
        "upgraded"
    } else {
        "up-to-date"
    };

    progress(SetupStep::RemoteAccess, Some(format!("port {}", opts.port)));
    let mut command = format!(
        "{} host admin remote-access enable --port {}",
        shell_quote(&bin),
        opts.port
    );
    if !opts.announce_mdns {
        command.push_str(" --no-mdns");
    }
    session
        .exec(&command, EXEC_TIMEOUT)
        .await?
        .checked("turn on Remote Access")?;

    progress(SetupStep::Autostart, None);
    // Best-effort: labelled, never fatal (spec 05.4.1).
    let autostart = session
        .exec(
            &with_session_runtime_dir(&format!(
                "{} host admin autostart enable",
                shell_quote(&bin)
            )),
            EXEC_TIMEOUT,
        )
        .await
        .map(|o| {
            let text = format!("{}{}", o.stdout_str(), o.stderr_str());
            if o.exit_code == 0 && text.trim().is_empty() {
                "registered".to_string()
            } else {
                text.trim().to_string()
            }
        })
        .unwrap_or_else(|e| {
            format!("autostart registration failed ({e}); start the daemon manually")
        });

    // `autostart enable` may already have started the daemon (systemd
    // `--now`). The daemon has to end up on the binary just installed,
    // serving the listener asked for: `replace` covers the upgrade this
    // setup made; the daemon's own record covers the upgrade an
    // interrupted earlier setup made (binary replaced, daemon never
    // restarted) and a listener config changed since it started.
    let current = admin_status(session, &bin).await;
    let mut restarted = false;
    match current.as_ref().filter(|s| s.running) {
        Some(status) if !replace && status.daemon_is_as_asked(opts) => {}
        Some(_) => {
            progress(SetupStep::Restarting, None);
            stop_daemon(session, &bin).await?;
            start_daemon(session, &bin, &probe.os).await?;
            restarted = true;
        }
        None => {
            progress(SetupStep::Starting, None);
            start_daemon(session, &bin, &probe.os).await?;
        }
    }
    let status = wait_ready(session, &bin).await?;
    if status.effective_port != opts.port {
        return Err(format!(
            "the daemon is up but listens on port {} instead of {}; \
             MYGITUI_HOST_TCP_PORT on the Host overrides the setting",
            status.effective_port, opts.port
        ));
    }
    if !status.daemon_is_as_asked(opts) {
        return Err(format!(
            "the daemon running on the Host is not this build serving port {}; \
             another copy of mygitui starts it there — stop that one and set the Host up again",
            opts.port
        ));
    }

    progress(SetupStep::Pairing, None);
    let minted = session
        .exec(
            &with_session_runtime_dir(&format!("{} host admin pair-mint", shell_quote(&bin))),
            EXEC_TIMEOUT,
        )
        .await?
        .checked("mint a pairing challenge")?
        .stdout_str();
    let challenge = minted.trim().to_string();
    if challenge.len() != 32 || !challenge.chars().all(|c| c.is_ascii_hexdigit()) {
        // The output is not repeated: whatever the Host printed may be
        // a challenge, which is a credential while it lives.
        return Err(format!(
            "the Host's answer to the pairing-challenge request is not a challenge \
             ({} bytes); update mygitui on the Host and set it up again",
            challenge.len()
        ));
    }

    Ok(SetupResult {
        install_path: bin,
        sha256: expected_sha256.to_string(),
        fingerprint: status.fingerprint,
        host_id: status.host_id,
        display_name: status.display_name,
        action,
        restarted,
        autostart,
        port: opts.port,
        announce_mdns: opts.announce_mdns,
        version: status.version,
        pubkey_b64: status.pubkey_b64,
        tls_spki_pin: status.tls_spki_pin,
        challenge,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_dir_per_os() {
        assert_eq!(
            install_dir("Linux", "/home/u").unwrap(),
            "/home/u/.local/bin"
        );
        assert!(install_dir("Darwin", "/Users/u")
            .unwrap()
            .contains("Application Support"));
        assert!(install_dir("Windows_NT", "C:/Users/u").is_err());
    }

    #[test]
    fn arch_names() {
        assert!(!local_arch().is_empty());
    }

    #[test]
    fn host_status_reads_the_admin_json_shape() {
        // The reader and the CLI's writer must agree on the wire; feed it
        // the real `host admin status --json` remote-access object.
        let remote_access = serde_json::to_value(super::super::admin::RemoteAccessJson {
            enabled: true,
            port: 9410,
            announce_mdns: true,
        })
        .unwrap();
        assert_eq!(
            remote_access,
            serde_json::json!({"enabled": true, "port": 9410, "announceMdns": true})
        );
        let status: HostStatus = serde_json::from_value(serde_json::json!({
            "version": "1.2.3",
            "build": "abc",
            "fingerprint": "AB12-CD34",
            "hostId": "h1",
            "displayName": "Studio",
            "running": true,
            "autostart": "enabled",
            "remoteAccess": remote_access,
            "effectivePort": 9410,
            "pubkeyB64": "AAEC",
            "tlsSpkiPin": "ab12",
            "clients": []
        }))
        .unwrap();
        assert!(status.running);
        assert_eq!(status.display_name, "Studio");
        assert_eq!(status.pubkey_b64, "AAEC");
        assert_eq!(status.tls_spki_pin, "ab12");
        assert_eq!(status.running_daemon, None);
    }

    #[test]
    fn a_daemon_is_current_by_its_own_record_not_the_config() {
        let opts = SetupOptions {
            port: 9410,
            announce_mdns: true,
        };
        let mut status: HostStatus = serde_json::from_value(serde_json::json!({
            "version": "1.2.3",
            "build": "abc",
            "fingerprint": "AB12-CD34",
            "hostId": "h1",
            "displayName": "Studio",
            "running": true,
            "remoteAccess": {"enabled": true, "port": 9410, "announceMdns": true},
            "runningDaemon": {"build": "abc", "port": 9410, "announceMdns": true}
        }))
        .unwrap();
        assert!(status.daemon_is_as_asked(&opts));

        // The config says what is asked for, but the daemon was started
        // on another listener.
        status.running_daemon = Some(RunningDaemon {
            build: "abc".into(),
            port: 9411,
            announce_mdns: true,
        });
        assert!(!status.daemon_is_as_asked(&opts));
        status.running_daemon = Some(RunningDaemon {
            build: "abc".into(),
            port: 9410,
            announce_mdns: false,
        });
        assert!(!status.daemon_is_as_asked(&opts));

        // The binary on disk is newer than the daemon: an upgrade that
        // never restarted it.
        status.running_daemon = Some(RunningDaemon {
            build: "old".into(),
            port: 9410,
            announce_mdns: true,
        });
        assert!(!status.daemon_is_as_asked(&opts));

        // A daemon older than the record, or none at all.
        status.running_daemon = None;
        assert!(!status.daemon_is_as_asked(&opts));
        status.running_daemon = Some(RunningDaemon {
            build: "abc".into(),
            port: 9410,
            announce_mdns: true,
        });
        status.running = false;
        assert!(!status.daemon_is_as_asked(&opts));
    }

    #[test]
    fn a_pushed_binary_waits_under_an_unpredictable_name() {
        let first = push_temp_name("/home/u/.local/bin/mygitui");
        let second = push_temp_name("/home/u/.local/bin/mygitui");
        assert!(
            first.starts_with("/home/u/.local/bin/mygitui.tmp-"),
            "{first}"
        );
        // Random beyond the pid: two pushes from this process differ.
        assert_ne!(first, second);
    }

    #[test]
    fn a_host_build_without_the_pairing_identity_reads_as_empty() {
        // Older builds do not report the key and certificate: empty, so
        // the wizard refuses to send them a challenge rather than
        // failing to read the status.
        let status: HostStatus = serde_json::from_value(serde_json::json!({
            "version": "1.2.3",
            "fingerprint": "AB12-CD34",
            "hostId": "h1",
            "displayName": "Studio",
            "remoteAccess": {"enabled": false, "port": 9410, "announceMdns": true}
        }))
        .unwrap();
        assert_eq!(status.pubkey_b64, "");
        assert_eq!(status.tls_spki_pin, "");
    }

    #[test]
    fn daemon_pattern_does_not_match_its_own_command_line() {
        let pattern = daemon_pattern("/home/u/.local/bin/mygitui");
        // Matches the daemon's cmdline…
        assert!(regex::Regex::new(&pattern)
            .unwrap()
            .is_match("/home/u/.local/bin/mygitui host daemon"));
        // …and not the shell carrying the pattern.
        assert!(!regex::Regex::new(&pattern)
            .unwrap()
            .is_match(&format!("sh -c pgrep -f '{pattern}'")));
    }

    #[test]
    fn runtime_dir_prefix_only_fills_in_a_missing_value() {
        let command = with_session_runtime_dir("echo ok");
        assert!(command.ends_with("; echo ok"));
        assert!(command.contains("XDG_RUNTIME_DIR"));
    }
}
