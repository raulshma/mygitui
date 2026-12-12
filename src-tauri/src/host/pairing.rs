//! Pairing records + the 6-digit code ceremony (spec 07.2–07.3).
//!
//! Host store: `<hostData>/pairing/clients.json` (public keys only).
//! Pending codes: hash(code+clientId) with 300 s expiry; ≥5 failed confirms
//! ⇒ 15 min lock. Codes are bound to the requesting ClientId.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::identity::{b64, sha256_hex, unb64, verify};
use super::{host_data_dir, read_json, write_json_atomic};

pub const PAIR_CODE_TTL_SECS: u64 = 300;
pub const PAIR_LOCKOUT_SECS: u64 = 15 * 60;
pub const MAX_FAILED_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedClient {
    pub client_id: String,
    pub name: String,
    pub pubkey_b64: String,
    pub paired_at: String,
    #[serde(default)]
    pub last_seen_at: Option<String>,
    /// `pinned` | `local`
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_alias: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingPair {
    client_id: String,
    client_name: String,
    pubkey_b64: String,
    code_hash: String,
    expires_at: u64,
    attempts: u32,
}

/// In-memory + on-disk pairing state for one daemon.
pub struct PairingStore {
    clients_path: PathBuf,
    pending_path: PathBuf,
    inner: Mutex<PairingInner>,
}

struct PairingInner {
    clients: HashMap<String, PairedClient>,
    pending: Option<PendingPair>,
    locked_until: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl PairingStore {
    pub fn new(data_dir: &std::path::Path) -> Self {
        let dir = data_dir.join("pairing");
        let clients_path = dir.join("clients.json");
        let pending_path = dir.join("pending.json");
        let mut clients = HashMap::new();
        if let Ok(v) = read_json(&clients_path) {
            if let Ok(list) = serde_json::from_value::<Vec<PairedClient>>(v) {
                for c in list {
                    clients.insert(c.client_id.clone(), c);
                }
            }
        }
        let pending = read_json(&pending_path)
            .ok()
            .and_then(|v| serde_json::from_value::<PendingPair>(v).ok())
            .filter(|p| p.expires_at > now_secs());
        Self {
            clients_path,
            pending_path,
            inner: Mutex::new(PairingInner {
                clients,
                pending,
                locked_until: 0,
            }),
        }
    }

    pub fn with_default_dir() -> Self {
        Self::new(&host_data_dir())
    }

    fn persist(&self, inner: &PairingInner) {
        let list: Vec<&PairedClient> = inner.clients.values().collect();
        if let Ok(v) = serde_json::to_value(list) {
            let _ = write_json_atomic(&self.clients_path, &v, true);
        }
        match &inner.pending {
            Some(p) => {
                if let Ok(v) = serde_json::to_value(p) {
                    let _ = write_json_atomic(&self.pending_path, &v, true);
                }
            }
            None => {
                let _ = std::fs::remove_file(&self.pending_path);
            }
        }
    }

    pub fn is_paired(&self, client_id: &str) -> bool {
        self.inner.lock().clients.contains_key(client_id)
    }

    pub fn get(&self, client_id: &str) -> Option<PairedClient> {
        self.inner.lock().clients.get(client_id).cloned()
    }

    pub fn list(&self) -> Vec<PairedClient> {
        self.inner.lock().clients.values().cloned().collect()
    }

    pub fn touch_seen(&self, client_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(c) = inner.clients.get_mut(client_id) {
            c.last_seen_at = Some(crate::mgp::utc_now_iso());
        }
    }

    /// Auto-pair the Local Host desktop Client (spec 07.3 note c): same-user
    /// socket trust, no code.
    pub fn ensure_local(&self, client_id: &str, name: &str, pubkey_b64: &str) {
        let mut inner = self.inner.lock();
        inner
            .clients
            .entry(client_id.to_string())
            .or_insert(PairedClient {
                client_id: client_id.to_string(),
                name: name.to_string(),
                pubkey_b64: pubkey_b64.to_string(),
                paired_at: crate::mgp::utc_now_iso(),
                last_seen_at: Some(crate::mgp::utc_now_iso()),
                mode: "local".to_string(),
                ssh_alias: None,
            });
        self.persist(&inner);
    }

    /// `pair.begin`: mint a code bound to this ClientId. Returns the code
    /// (the daemon displays it via admin CLI / log / GUI — never over the
    /// wire back to the requesting client).
    pub fn begin(
        &self,
        client_id: &str,
        client_name: &str,
        pubkey_b64: &str,
    ) -> Result<String, PairError> {
        let mut inner = self.inner.lock();
        if inner.locked_until > now_secs() {
            return Err(PairError::Locked(inner.locked_until - now_secs()));
        }
        let code = mint_code();
        inner.pending = Some(PendingPair {
            client_id: client_id.to_string(),
            client_name: client_name.to_string(),
            pubkey_b64: pubkey_b64.to_string(),
            code_hash: sha256_hex(format!("{code}:{client_id}").as_bytes()),
            expires_at: now_secs() + PAIR_CODE_TTL_SECS,
            attempts: 0,
        });
        let code_out = code;
        self.persist(&inner);
        Ok(code_out)
    }

    /// The pending code for Host-side display (`host admin pair-code`).
    /// Returns `(clientName, code)` only while a pending begin exists and
    /// the code itself was persisted in-memory by the daemon process —
    /// cross-process the daemon writes the plaintext code to a `0600`
    /// display file so the admin CLI on the same machine can show it.
    pub fn pending_display(&self) -> Option<(String, String)> {
        let display_path = self.pending_path.with_extension("display");
        let text = std::fs::read_to_string(&display_path).ok()?;
        let mut parts = text.splitn(2, ':');
        let name = parts.next()?.to_string();
        let code = parts.next()?.trim().to_string();
        if code.is_empty() {
            return None;
        }
        Some((name, code))
    }

    pub fn write_display(&self, client_name: &str, code: &str) {
        let display_path = self.pending_path.with_extension("display");
        if let Some(parent) = display_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&display_path, format!("{client_name}:{code}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&display_path, std::fs::Permissions::from_mode(0o600));
        }
    }

    pub fn clear_display(&self) {
        let _ = std::fs::remove_file(self.pending_path.with_extension("display"));
    }

    /// `pair.confirm`: verify hash/expiry/attempts, write the record.
    pub fn confirm(&self, client_id: &str, code: &str) -> Result<PairedClient, PairError> {
        let mut inner = self.inner.lock();
        if inner.locked_until > now_secs() {
            return Err(PairError::Locked(inner.locked_until - now_secs()));
        }
        let pending = inner.pending.clone().ok_or(PairError::Expired)?;
        if pending.expires_at <= now_secs() {
            inner.pending = None;
            self.persist(&inner);
            return Err(PairError::Expired);
        }
        if pending.client_id != client_id {
            // A code cannot pair a different key (spec 07.3 step 2).
            return Err(PairError::WrongClient);
        }
        let expected = sha256_hex(format!("{code}:{client_id}").as_bytes());
        if expected != pending.code_hash {
            inner.pending.as_mut().expect("pending").attempts += 1;
            let attempts = inner.pending.as_ref().expect("pending").attempts;
            if attempts >= MAX_FAILED_ATTEMPTS {
                inner.locked_until = now_secs() + PAIR_LOCKOUT_SECS;
                inner.pending = None;
                self.persist(&inner);
                return Err(PairError::Locked(PAIR_LOCKOUT_SECS));
            }
            self.persist(&inner);
            return Err(PairError::InvalidCode {
                attempts_left: MAX_FAILED_ATTEMPTS - attempts,
            });
        }
        let record = PairedClient {
            client_id: pending.client_id.clone(),
            name: pending.client_name.clone(),
            pubkey_b64: pending.pubkey_b64.clone(),
            paired_at: crate::mgp::utc_now_iso(),
            last_seen_at: Some(crate::mgp::utc_now_iso()),
            mode: "pinned".to_string(),
            ssh_alias: None,
        };
        inner
            .clients
            .insert(record.client_id.clone(), record.clone());
        inner.pending = None;
        self.persist(&inner);
        drop(inner);
        self.clear_display();
        Ok(record)
    }

    pub fn revoke(&self, client_id: &str) -> bool {
        let mut inner = self.inner.lock();
        let removed = inner.clients.remove(client_id).is_some();
        if removed {
            self.persist(&inner);
        }
        removed
    }

    /// Verify the paired-mode challenge response: signature (hex) over the
    /// host-issued nonce by the client's pinned Ed25519 key.
    pub fn verify_challenge(&self, client_id: &str, nonce: &[u8], signature_hex: &str) -> bool {
        let Some(record) = self.get(client_id) else {
            return false;
        };
        let Ok(pubkey) = unb64(&record.pubkey_b64) else {
            return false;
        };
        let Ok(sig) = super::identity::unhex(signature_hex) else {
            return false;
        };
        verify(&pubkey, nonce, &sig)
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PairError {
    #[error("pairing code expired")]
    Expired,
    #[error("invalid pairing code ({attempts_left} attempts left)")]
    InvalidCode { attempts_left: u32 },
    #[error("pairing locked for {0}s after failed attempts")]
    Locked(u64),
    #[error("pairing code is bound to a different client")]
    WrongClient,
}

impl PairError {
    pub fn code(&self) -> &'static str {
        match self {
            PairError::Expired => "pairing_expired",
            PairError::InvalidCode { .. } => "pairing_invalid",
            PairError::Locked(_) => "pairing_locked",
            PairError::WrongClient => "pairing_wrong_client",
        }
    }
}

fn mint_code() -> String {
    let rng = ring::rand::SystemRandom::new();
    let mut buf = [0u8; 4];
    use ring::rand::SecureRandom;
    let _ = rng.fill(&mut buf);
    let n = u32::from_le_bytes(buf) % 1_000_000;
    format!("{n:06}")
}

pub fn pubkey_is_valid_b64(s: &str) -> bool {
    unb64(s).map(|b| b.len() == 32).unwrap_or(false)
}

pub fn b64_of(bytes: &[u8]) -> String {
    b64(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::identity::Ed25519Identity;

    fn test_store(tag: &str) -> (PairingStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-pair-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = PairingStore::new(&dir);
        (store, dir)
    }

    #[test]
    fn ceremony_happy_path_and_challenge() {
        let (store, dir) = test_store("happy");
        let client = Ed25519Identity::generate().unwrap();
        let cid = "client-1";
        let code = store
            .begin(cid, "Laptop", &client.public_key_b64())
            .unwrap();
        assert_eq!(code.len(), 6);
        let rec = store.confirm(cid, &code).unwrap();
        assert_eq!(rec.client_id, cid);
        assert!(store.is_paired(cid));
        // Challenge-response with the pinned key.
        let nonce = b"host-nonce-42";
        let sig = client.sign_hex(nonce);
        assert!(store.verify_challenge(cid, nonce, &sig));
        assert!(!store.verify_challenge(cid, b"other-nonce", &sig));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_client_cannot_use_code() {
        let (store, dir) = test_store("wrongclient");
        let code = store.begin("client-a", "A", &b64(&[1u8; 32])).unwrap();
        assert_eq!(
            store.confirm("client-b", &code),
            Err(PairError::WrongClient)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn five_failures_lock_out() {
        let (store, dir) = test_store("lockout");
        let _code = store.begin("client-a", "A", &b64(&[2u8; 32])).unwrap();
        for i in 0..MAX_FAILED_ATTEMPTS {
            let err = store.confirm("client-a", "000000").unwrap_err();
            if i + 1 < MAX_FAILED_ATTEMPTS {
                assert!(matches!(err, PairError::InvalidCode { .. }), "{err:?}");
            } else {
                assert!(matches!(err, PairError::Locked(_)), "{err:?}");
            }
        }
        // Even the right code now fails while locked (pending was dropped).
        assert!(matches!(
            store.confirm("client-a", &_code),
            Err(PairError::Locked(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoke_removes_record() {
        let (store, dir) = test_store("revoke");
        store.ensure_local("local-1", "This machine", &b64(&[3u8; 32]));
        assert!(store.is_paired("local-1"));
        assert!(store.revoke("local-1"));
        assert!(!store.is_paired("local-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
