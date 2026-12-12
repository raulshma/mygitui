//! Assisted install (spec 05.4.1): push the multi-mode binary to a Host
//! over the existing SSH Device session (russh + SFTP), verify its
//! SHA-256, register autostart, start the daemon. Two-phase so the UI can
//! show the checksum for confirmation before anything is pushed:
//! [`probe`] → [`install`].

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::remote::quoting::shell_quote;
use crate::remote::transport::DeviceSession;

const EXEC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub os: String,
    pub arch: String,
    pub local_binary: String,
    pub local_sha256: String,
    pub already_installed: bool,
    pub install_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallResult {
    pub broker_path: String,
    pub fingerprint: String,
    pub sha256: String,
    pub autostart: String,
    pub os: String,
    pub arch: String,
}

fn local_binary_path() -> Result<std::path::PathBuf, String> {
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
            "assisted install supports Linux/macOS SSH hosts (got {other}); \
             for Windows use the manual install (spec 05.4.2)"
        )),
    }
}

pub async fn probe(session: &Arc<DeviceSession>) -> Result<ProbeResult, String> {
    let (os, arch) = probe_uname(session).await?;
    if arch != local_arch() && std::env::consts::ARCH != arch {
        return Err(format!(
            "architecture mismatch: this Client is {} but the Host reports {arch}; \
             download the matching artifact manually (spec 05.4.2)",
            local_arch()
        ));
    }
    let home = session.home_dir().await?;
    let dir = install_dir(&os, &home)?;
    let already = session
        .exec("command -v mygitui >/dev/null 2>&1 && mygitui host admin status >/dev/null 2>&1 && echo yes || echo no", EXEC_TIMEOUT)
        .await
        .map(|o| o.stdout_str().trim().ends_with("yes"))
        .unwrap_or(false);
    let binary = local_binary_path()?;
    let sha = hash_local_binary(&binary).await?;
    Ok(ProbeResult {
        os,
        arch,
        local_binary: binary.display().to_string(),
        local_sha256: sha,
        already_installed: already,
        install_path: format!("{dir}/mygitui"),
    })
}

pub async fn install(
    session: &Arc<DeviceSession>,
    expected_sha256: &str,
) -> Result<InstallResult, String> {
    let probe = probe(session).await?;
    if probe.local_sha256 != expected_sha256 {
        return Err(format!(
            "checksum changed since confirmation (probe {}, expected {})",
            probe.local_sha256, expected_sha256
        ));
    }
    let binary = local_binary_path()?;
    let dest = probe.install_path.clone();
    let dir = dest
        .rsplit_once('/')
        .map(|(d, _)| d.to_string())
        .unwrap_or_default();
    session
        .exec(&format!("mkdir -p {}", shell_quote(&dir)), EXEC_TIMEOUT)
        .await?
        .checked("create install dir")?;

    if !probe.already_installed {
        // Stream the binary to a temp name, then atomically rename.
        let tmp = format!("{dest}.tmp-{}", std::process::id());
        let sftp = session.sftp().await?;
        let mut remote = sftp
            .create(&tmp)
            .await
            .map_err(|e| format!("sftp create {tmp}: {e}"))?;
        let mut local = tokio::fs::File::open(&binary)
            .await
            .map_err(|e| format!("open {}: {e}", binary.display()))?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = local.read(&mut buf).await.map_err(|e| e.to_string())?;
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
        session
            .exec(
                &format!(
                    "chmod +x {} && mv {} {}",
                    shell_quote(&tmp),
                    shell_quote(&tmp),
                    shell_quote(&dest)
                ),
                EXEC_TIMEOUT,
            )
            .await?
            .checked("chmod+rename installed binary")?;
        // Verify remote checksum.
        let verify_cmd = if probe.os == "Darwin" {
            format!("shasum -a 256 {}", shell_quote(&dest))
        } else {
            format!("sha256sum {}", shell_quote(&dest))
        };
        let out = session.exec(&verify_cmd, EXEC_TIMEOUT).await?;
        let text = out.checked("verify remote checksum")?.stdout_str();
        let remote_sha = text.split_whitespace().next().unwrap_or("");
        if remote_sha != expected_sha256 {
            return Err(format!(
                "remote checksum mismatch after push (got {remote_sha}, want {expected_sha256}); refusing to proceed"
            ));
        }
    }

    // Register autostart (best-effort: labelled, never fatal — spec 05.4.1).
    let autostart = session
        .exec(
            &format!("{} host admin autostart enable", shell_quote(&dest)),
            EXEC_TIMEOUT,
        )
        .await
        .map(|o| {
            let t = format!("{}{}", o.stdout_str(), o.stderr_str());
            if t.trim().is_empty() {
                "registered".to_string()
            } else {
                t.trim().to_string()
            }
        })
        .unwrap_or_else(|e| {
            format!("autostart registration failed ({e}); start the daemon manually")
        });

    // Start the daemon detached so it survives the SSH session.
    let _ = session
        .exec(
            &format!(
                "nohup {} host daemon </dev/null >/dev/null 2>&1 & echo started",
                shell_quote(&dest)
            ),
            EXEC_TIMEOUT,
        )
        .await;

    let fingerprint = session
        .exec(
            &format!("{} host admin fingerprint", shell_quote(&dest)),
            EXEC_TIMEOUT,
        )
        .await
        .map(|o| o.stdout_str().trim().to_string())
        .unwrap_or_default();

    Ok(InstallResult {
        broker_path: dest,
        fingerprint,
        sha256: expected_sha256.to_string(),
        autostart,
        os: probe.os,
        arch: probe.arch,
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
}
