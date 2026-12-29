//! Optional zstd --patch-from assets. The patch and the reconstructed
//! installer each have their own Tauri signature.
use super::{download, UpdateProgress};
use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::PathBuf};
use tauri::{ipc::Channel, AppHandle, Manager};
use tauri_plugin_updater::Update;

const MAX_SIZE: u64 = 256 * 1024 * 1024;

pub(super) struct Base {
    path: PathBuf,
    installed: bool,
}

impl Base {
    pub(super) fn locate(app: &AppHandle) -> Option<Self> {
        #[cfg(target_os = "linux")]
        if let Some(path) = app.env().appimage {
            return Some(Self {
                path: path.into(),
                installed: true,
            });
        }
        Some(Self {
            path: app.path().app_cache_dir().ok()?.join("updater-base"),
            installed: false,
        })
    }

    // Windows can exit inside install(). Cache first, with a single atomic
    // replacement. A failed install simply leaves a nonmatching base.
    pub(super) fn cache(&self, bytes: &[u8]) -> std::io::Result<()> {
        if self.installed || bytes.len() as u64 > MAX_SIZE {
            return Ok(());
        }
        let dir = self.path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(bytes)?;
        file.persist(&self.path)?;
        Ok(())
    }

    pub(super) async fn try_patch(
        &self,
        app: &AppHandle,
        update: &Update,
        progress: &Channel<UpdateProgress>,
    ) -> Option<Vec<u8>> {
        let delta = update
            .raw_json
            .get("deltas")?
            .get(update.download_url.as_str())?;
        if delta.get("from")?.as_str()? != update.current_version {
            return None;
        }
        let key = app
            .config()
            .plugins
            .0
            .get("updater")?
            .get("pubkey")?
            .as_str()?;
        let mut patch = update.clone();
        // Append to the encoded path, keeping the release origin and tag.
        patch.download_url = format!("{}.zst", update.download_url).parse().ok()?;
        patch.signature = delta.get("signature")?.as_str()?.to_owned();
        if fs::metadata(&self.path).ok()?.len() > MAX_SIZE {
            return None;
        }
        let base = fs::read(&self.path).ok()?;
        if format!("{:x}", Sha256::digest(&base)) != delta.get("sha256")?.as_str()? {
            return None;
        }
        let bytes = download(&patch, progress).await.ok()?;
        let result = reconstruct(&base, &bytes)?;
        verify(&result, key, &update.signature, &update.version)?;
        Some(result)
    }
}

fn reconstruct(base: &[u8], patch: &[u8]) -> Option<Vec<u8>> {
    let size = zstd::zstd_safe::get_frame_content_size(patch).ok()??;
    if !(1..=MAX_SIZE).contains(&size) {
        return None;
    }
    let mut decoder = zstd::bulk::Decompressor::with_dictionary(base).ok()?;
    let bytes = decoder.decompress(patch, size as usize).ok()?;
    (bytes.len() as u64 == size).then_some(bytes)
}

// Update::install accepts arbitrary bytes. Require the original package's
// signature and a signed version before passing it reconstructed bytes.
fn verify(bytes: &[u8], key: &str, signature: &str, version: &str) -> Option<()> {
    let decode = |s: &str| String::from_utf8(STANDARD.decode(s).ok()?).ok();
    let key = PublicKey::decode(&decode(key)?).ok()?;
    let sig = Signature::decode(&decode(signature)?).ok()?;
    key.verify(bytes, &sig, true).ok()?;
    let signed = sig
        .trusted_comment()
        .split('\t')
        .find_map(|v| v.strip_prefix("version:"))?;
    (signed.trim_start_matches('v') == version.trim_start_matches('v')).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_signed_installer_and_version() {
        // Generated with a disposable Tauri signer key.
        let key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IERBRDk0MDY2NjFEMDkwRjMKUldUemtOQmhaa0RaMnRZdlJHT2dsUkRoU2pkVEtzTUdtakh1WlV6a3NJUUtndGFISCtvVXNNVTMK";
        let signature = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUemtOQmhaa0RaMm1qckJrS2tVTnl3Yi8wQ3JrRnozN1pDcnFEZGJ1cGYvMkNFUWU3SHBWOGVPcjVMQTJ3aFNrR2R1TEUxbWVDaHZiSzhNUTNwenJyUC84Ni9oYlN0V1EwPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk4NTM3OTg4CWZpbGU6YXBwCXZlcnNpb246MS4yLjMKdkUvaGwxZEdreW81NGo4NGVVN2NCdERKbjhjMkJRTURJYWNrd05CMTdkbWR6Mm83Q1FTYjRXOXc0RC9LL1oyS1N5aXZ5QUJIM3RwMlYvNWhlMWdhQ2c9PQo=";
        assert!(verify(b"new installer", key, signature, "1.2.3").is_some());
        assert!(verify(b"bad installer", key, signature, "1.2.3").is_none());
        assert!(verify(b"new installer", key, signature, "1.2.4").is_none());
    }

    #[test]
    fn reconstructs_package_and_rejects_truncation() {
        let base = b"previous installer contents".repeat(1024);
        let target = [base.as_slice(), b"added bytes"].concat();
        let mut encoder = zstd::bulk::Compressor::with_dictionary(3, &base).unwrap();
        let patch = encoder.compress(&target).unwrap();
        assert_eq!(reconstruct(&base, &patch).unwrap(), target);
        assert!(reconstruct(&base, &patch[..patch.len() - 1]).is_none());
    }

    #[test]
    fn only_replaces_cached_packages() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = Base {
            path: dir.path().join("base"),
            installed: false,
        };
        base.cache(b"old").unwrap();
        base.cache(b"new").unwrap();
        base.installed = true;
        base.cache(b"never overwrite installed app").unwrap();
        assert_eq!(fs::read(base.path).unwrap(), b"new");
    }
}
