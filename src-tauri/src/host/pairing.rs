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

/// Host-enforced permission preset for a paired Client (ADR 0015).
/// Serializes kebab-case: `viewer` | `developer` | `full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccessLevel {
    /// Read repository files, history and diffs only.
    Viewer,
    /// Viewer plus editing, Git mutations and AI conversations.
    Developer,
    /// Developer plus terminal execution, arbitrary Host files and
    /// machine administration (within the Host user's privileges).
    Full,
}

impl AccessLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "viewer" => Some(Self::Viewer),
            "developer" => Some(Self::Developer),
            "full" | "full-access" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Developer => "developer",
            Self::Full => "full",
        }
    }

    /// Mutating ops (editing, Git, actions, AI runs) need Developer+.
    pub fn allows_mutate(&self) -> bool {
        matches!(self, Self::Developer | Self::Full)
    }

    /// Terminal execution, arbitrary Host files and administration
    /// need Full.
    pub fn allows_full(&self) -> bool {
        matches!(self, Self::Full)
    }
}

/// Persistent Access grant for one paired Client (ADR 0015). A missing
/// grant on a `pinned` record means a legacy pairing from before grants
/// existed: remote authorization is suspended until the Host owner
/// assigns one (spec 06 migration). Same-machine `local` records are
/// exempt — trusted local desktop access is preserved automatically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessGrant {
    pub level: AccessLevel,
    /// Checkout roots this Client may access; empty = whole Host.
    /// A repository-restricted grant (non-empty) can never receive
    /// terminal/sessionless arbitrary-path access.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_paths: Vec<String>,
    /// Unix-seconds expiry; the grant is void once passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<u64>,
    /// May this Client connect while the Host computer is locked?
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unattended: bool,
}

impl AccessGrant {
    pub fn new(level: AccessLevel) -> Self {
        Self {
            level,
            repo_paths: Vec::new(),
            expires_at_unix: None,
            unattended: false,
        }
    }

    pub fn viewer() -> Self {
        Self::new(AccessLevel::Viewer)
    }

    pub fn full() -> Self {
        Self::new(AccessLevel::Full)
    }

    pub fn is_restricted_to_repos(&self) -> bool {
        !self.repo_paths.is_empty()
    }

    /// An unrestricted Full grant: Full level and no repository
    /// restriction — the gate for work that runs with the Host user's
    /// privileges beyond any one repository (ADR 0015/0019).
    pub fn is_unrestricted_full(&self) -> bool {
        self.level.allows_full() && !self.is_restricted_to_repos()
    }

    pub fn is_expired(&self, now_unix: u64) -> bool {
        self.expires_at_unix.is_some_and(|t| t <= now_unix)
    }
}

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
    /// Persistent Access grant. `None` on a `pinned` record = legacy
    /// pairing, suspended until the Host owner assigns a grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<AccessGrant>,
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

/// One-time QR pairing challenge (spec 11, Q52): minted Host-side
/// (Remote Access screen / admin), carried in the Pairing QR payload,
/// consumed by the first `pair.begin` that presents it. Voided by a
/// daemon restart, by design: the live copy is in memory, and a
/// challenge minted by another process (`host admin pair-mint`, the
/// remote-setup wizard over SSH) is handed over through
/// `qr-challenge.json` next to `pending.json` — the hash only, same
/// trust level as the pending pairing's `code_hash`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct QrChallenge {
    hash: String,
    expires_at: u64,
}

struct PairingInner {
    clients: HashMap<String, PairedClient>,
    pending: Option<PendingPair>,
    locked_until: u64,
    qr_challenge: Option<QrChallenge>,
    /// (len, mtime) of `clients.json` as last loaded/written by this
    /// store — the live-reload fingerprint (see `reload_clients`).
    clients_stamp: Option<(u64, SystemTime)>,
}

/// Fingerprint of the clients file for live-reload change detection:
/// `None` when the file is absent/unreadable.
fn clients_stamp(path: &PathBuf) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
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
        let clients_stamp = clients_stamp(&clients_path);
        Self {
            clients_path,
            pending_path,
            inner: Mutex::new(PairingInner {
                clients,
                pending,
                locked_until: 0,
                qr_challenge: None,
                clients_stamp,
            }),
        }
    }

    pub fn with_default_dir() -> Self {
        Self::new(&host_data_dir())
    }

    fn persist(&self, inner: &mut PairingInner) {
        let list: Vec<&PairedClient> = inner.clients.values().collect();
        if let Ok(v) = serde_json::to_value(list) {
            let _ = write_json_atomic(&self.clients_path, &v, true);
        }
        // Our own write must not look like an external change on the
        // next read (live-reload fingerprint stays current).
        inner.clients_stamp = clients_stamp(&self.clients_path);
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

    /// Locks the store after folding in any external `clients.json`
    /// change (see `reload_clients`). Every public entry point goes
    /// through here so owner actions taken outside this process —
    /// `host admin grant|revoke` — apply live instead of at restart.
    fn lock_inner(&self) -> parking_lot::MutexGuard<'_, PairingInner> {
        let mut inner = self.inner.lock();
        self.reload_clients(&mut inner);
        inner
    }

    /// Re-reads `clients.json` when its fingerprint changed under us
    /// (external writer: admin CLI, or a second daemon process).
    /// Parse failures keep the in-memory map (atomic writes make torn
    /// reads impossible in practice); a deleted file mirrors as an
    /// empty map so a wiped pairing store revokes everywhere.
    /// `pending`/in-flight ceremony state is never touched.
    fn reload_clients(&self, inner: &mut PairingInner) {
        let stamp = clients_stamp(&self.clients_path);
        if stamp == inner.clients_stamp {
            return;
        }
        if stamp.is_none() {
            if inner.clients_stamp.is_some() {
                inner.clients.clear();
                inner.clients_stamp = None;
            }
            return;
        }
        let Ok(v) = read_json(&self.clients_path) else {
            return;
        };
        let Ok(list) = serde_json::from_value::<Vec<PairedClient>>(v) else {
            return;
        };
        inner.clients = list.into_iter().map(|c| (c.client_id.clone(), c)).collect();
        inner.clients_stamp = stamp;
    }

    pub fn is_paired(&self, client_id: &str) -> bool {
        self.lock_inner().clients.contains_key(client_id)
    }

    /// The effective Access grant for a Client, or `None` when remote
    /// authorization is not granted: unknown client, legacy `pinned`
    /// record without a grant (suspended pending owner review), or an
    /// expired grant. Same-machine `local` records without a stored
    /// grant keep trusted local access (Full) automatically.
    pub fn grant_for(&self, client_id: &str) -> Option<AccessGrant> {
        let inner = self.lock_inner();
        let rec = inner.clients.get(client_id)?;
        if rec.mode == "local" && rec.grant.is_none() {
            // Pre-grant local record: trusted same-machine access.
            return Some(AccessGrant::full());
        }
        let grant = rec.grant.as_ref()?;
        if grant.is_expired(now_secs()) {
            return None;
        }
        Some(grant.clone())
    }

    /// True when the Client may use remote (non-`local`) transports now.
    pub fn is_authorized_remote(&self, client_id: &str) -> bool {
        self.grant_for(client_id).is_some()
    }

    /// Assign/replace the Access grant (Host-owner action: local
    /// desktop Client or `host admin grant`). Returns false for an
    /// unknown Client.
    pub fn set_grant(&self, client_id: &str, grant: AccessGrant) -> bool {
        let mut inner = self.lock_inner();
        match inner.clients.get_mut(client_id) {
            Some(rec) => {
                rec.grant = Some(grant);
                self.persist(&mut inner);
                true
            }
            None => false,
        }
    }

    /// Revoke every remote (`pinned`) pairing, keeping same-machine
    /// `local` records. Live connections lose authorization on their
    /// next frame (the daemon re-checks `grant_for` per request).
    pub fn revoke_all_remote(&self) -> usize {
        let mut inner = self.lock_inner();
        let before = inner.clients.len();
        inner.clients.retain(|_, c| c.mode == "local");
        let removed = before - inner.clients.len();
        if removed > 0 {
            self.persist(&mut inner);
        }
        removed
    }

    pub fn get(&self, client_id: &str) -> Option<PairedClient> {
        self.lock_inner().clients.get(client_id).cloned()
    }

    pub fn list(&self) -> Vec<PairedClient> {
        self.lock_inner().clients.values().cloned().collect()
    }

    pub fn touch_seen(&self, client_id: &str) {
        let mut inner = self.lock_inner();
        if let Some(c) = inner.clients.get_mut(client_id) {
            c.last_seen_at = Some(crate::mgp::utc_now_iso());
        }
    }

    /// Auto-pair the Local Host desktop Client (spec 07.3 note c): same-user
    /// socket trust, no code.
    pub fn ensure_local(&self, client_id: &str, name: &str, pubkey_b64: &str) {
        let mut inner = self.lock_inner();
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
                // Trusted same-machine desktop: full access, preserved
                // automatically across upgrades (ADR 0015).
                grant: Some(AccessGrant::full()),
            });
        self.persist(&mut inner);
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
        let mut inner = self.lock_inner();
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
        self.persist(&mut inner);
        Ok(code_out)
    }

    /// Mint a one-time QR pairing challenge (Host-owner action only:
    /// the daemon's local `pair.mintQrChallenge` op or admin CLI).
    /// Returns the plaintext token for the QR payload; only its hash
    /// is kept, for `PAIR_CODE_TTL_SECS`. Minting replaces any
    /// outstanding challenge, and is written to `qr-challenge.json` so
    /// the daemon process sees a challenge minted by the admin CLI.
    pub fn mint_qr_challenge(&self) -> String {
        let mut buf = [0u8; 16];
        use ring::rand::SecureRandom;
        let _ = ring::rand::SystemRandom::new().fill(&mut buf);
        let token = super::identity::hex(&buf);
        let challenge = QrChallenge {
            hash: sha256_hex(token.as_bytes()),
            expires_at: now_secs() + PAIR_CODE_TTL_SECS,
        };
        let mut inner = self.lock_inner();
        inner.qr_challenge = Some(challenge.clone());
        if let Ok(v) = serde_json::to_value(&challenge) {
            let _ = write_json_atomic(&self.qr_challenge_path(), &v, true);
        }
        token
    }

    fn qr_challenge_path(&self) -> PathBuf {
        self.pending_path.with_file_name("qr-challenge.json")
    }

    /// The outstanding challenge: the newer of the live one and one
    /// another process minted (not expired). The admin CLI's file is
    /// read every time, so a challenge minted there after the daemon's
    /// own replaces it instead of being shadowed by the older one.
    fn outstanding_challenge(
        inner: &mut PairingInner,
        path: &std::path::Path,
    ) -> Option<QrChallenge> {
        let from_file = read_json(path)
            .ok()
            .and_then(|v| serde_json::from_value::<QrChallenge>(v).ok());
        let newest = match (inner.qr_challenge.clone(), from_file) {
            (Some(live), Some(minted_elsewhere)) => {
                // Mint and expiry are a fixed interval apart, so the
                // later expiry is the later mint.
                Some(if minted_elsewhere.expires_at >= live.expires_at {
                    minted_elsewhere
                } else {
                    live
                })
            }
            (live, None) => live,
            (None, minted_elsewhere) => minted_elsewhere,
        }
        .filter(|c| c.expires_at > now_secs());
        inner.qr_challenge = newest.clone();
        newest
    }

    /// `pair.begin` with a QR challenge: validates + consumes the
    /// challenge (single-use), then binds a pending pairing to this
    /// Client whose confirm code IS the challenge token — so the
    /// existing `pair.confirm` ceremony completes QR pairing with no
    /// second secret. The Host owner minted the QR in their presence,
    /// which is the approval act; the grant still defaults to Viewer.
    pub fn begin_with_challenge(
        &self,
        client_id: &str,
        client_name: &str,
        pubkey_b64: &str,
        challenge: &str,
    ) -> Result<(), PairError> {
        let mut inner = self.lock_inner();
        if inner.locked_until > now_secs() {
            return Err(PairError::Locked(inner.locked_until - now_secs()));
        }
        let presented_hash = sha256_hex(challenge.as_bytes());
        let valid = Self::outstanding_challenge(&mut inner, &self.qr_challenge_path())
            .is_some_and(|c| c.hash == presented_hash);
        // Consume on any presentation: a wrong guess burns the
        // outstanding QR too (fail closed; the owner mints a fresh one).
        // Until the file is gone the challenge is not consumed — a
        // later begin would read it back — so that outcome is refused
        // like an invalid one.
        inner.qr_challenge = None;
        let consumed = match std::fs::remove_file(self.qr_challenge_path()) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => !self.qr_challenge_path().exists(),
        };
        if !valid || !consumed {
            return Err(PairError::Expired);
        }
        inner.pending = Some(PendingPair {
            client_id: client_id.to_string(),
            client_name: client_name.to_string(),
            pubkey_b64: pubkey_b64.to_string(),
            code_hash: sha256_hex(format!("{challenge}:{client_id}").as_bytes()),
            expires_at: now_secs() + PAIR_CODE_TTL_SECS,
            attempts: 0,
        });
        self.persist(&mut inner);
        Ok(())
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
        let mut inner = self.lock_inner();
        if inner.locked_until > now_secs() {
            return Err(PairError::Locked(inner.locked_until - now_secs()));
        }
        let pending = inner.pending.clone().ok_or(PairError::Expired)?;
        if pending.expires_at <= now_secs() {
            inner.pending = None;
            self.persist(&mut inner);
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
                self.persist(&mut inner);
                return Err(PairError::Locked(PAIR_LOCKOUT_SECS));
            }
            self.persist(&mut inner);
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
            // New remote approvals default to Viewer; the Host owner
            // explicitly raises the level (ADR 0015).
            grant: Some(AccessGrant::viewer()),
        };
        inner
            .clients
            .insert(record.client_id.clone(), record.clone());
        inner.pending = None;
        self.persist(&mut inner);
        drop(inner);
        self.clear_display();
        Ok(record)
    }

    pub fn revoke(&self, client_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let removed = inner.clients.remove(client_id).is_some();
        if removed {
            self.persist(&mut inner);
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

/// Parsed contents of a Pairing QR payload (`mygitui://pair?...`).
#[derive(Debug, Clone, PartialEq)]
pub struct QrPairingPayload {
    pub address: String,
    pub port: u16,
    pub fingerprint: String,
    pub challenge: String,
    /// `pin=`: the Host's TLS certificate pin, which Clients dial pinned
    /// to. Empty for a QR from a Host that does not report it.
    pub tls_pin: String,
}

/// Encode the Pairing QR payload (spec Q52): Host address, identity
/// fingerprint and the single-use challenge — never any credential
/// beyond the short-lived challenge itself. Opening/scanning this QR
/// grants nothing by itself; the grant defaults to Viewer. `tls_pin`
/// (when the Host has a certificate) lets the Client pin its dial, so
/// the challenge reaches this Host or no one.
pub fn qr_pairing_payload(
    address: &str,
    port: u16,
    fingerprint: &str,
    challenge: &str,
    tls_pin: &str,
) -> String {
    let pin = if tls_pin.is_empty() {
        String::new()
    } else {
        format!("&pin={tls_pin}")
    };
    format!("mygitui://pair?host={address}&port={port}&fp={fingerprint}&challenge={challenge}{pin}")
}

/// Parse a payload produced by [`qr_pairing_payload`]; returns `None`
/// for anything malformed (wrong scheme, missing/blank fields, bad
/// port, a `pin` that is not a certificate pin) so Clients can reject
/// foreign QR codes safely.
pub fn parse_qr_pairing_payload(text: &str) -> Option<QrPairingPayload> {
    let rest = text.trim().strip_prefix("mygitui://pair?")?;
    let mut address = None;
    let mut port = None;
    let mut fingerprint = None;
    let mut challenge = None;
    let mut tls_pin = None;
    for pair in rest.split('&') {
        let (k, v) = pair.split_once('=')?;
        match k {
            "host" => address = Some(percent_decode(v)),
            "port" => port = v.parse::<u16>().ok().filter(|p| *p > 0),
            "fp" => fingerprint = Some(v.to_string()),
            "challenge" => challenge = Some(v.to_string()),
            "pin" => tls_pin = Some(v.to_string()),
            _ => {}
        }
    }
    let address = address?;
    let fingerprint = fingerprint?;
    let challenge = challenge?;
    if address.is_empty() || fingerprint.is_empty() || challenge.is_empty() {
        return None;
    }
    let tls_pin = tls_pin.unwrap_or_default();
    if !tls_pin.is_empty() && !is_certificate_pin(&tls_pin) {
        return None;
    }
    Some(QrPairingPayload {
        address,
        port: port.unwrap_or(crate::host::remote_access::DEFAULT_REMOTE_PORT),
        fingerprint,
        challenge,
        tls_pin,
    })
}

/// SHA-256 hex, as [`super::identity::tls_spki_fingerprint`] writes it.
fn is_certificate_pin(pin: &str) -> bool {
    pin.len() == 64 && pin.chars().all(|c| c.is_ascii_hexdigit())
}

/// Minimal percent-decoding for the `host=` field (addresses are
/// hostnames/IPs; this only needs to undo curl-style escaping).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(n) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
    fn new_pairing_defaults_to_viewer_and_authorizes_reads() {
        let (store, dir) = test_store("grant-viewer");
        let client = Ed25519Identity::generate().unwrap();
        let code = store
            .begin("phone-1", "Phone", &client.public_key_b64())
            .unwrap();
        let rec = store.confirm("phone-1", &code).unwrap();
        assert_eq!(rec.grant, Some(AccessGrant::viewer()));
        assert!(store.is_authorized_remote("phone-1"));
        assert_eq!(
            store.grant_for("phone-1").unwrap().level,
            AccessLevel::Viewer
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_pairing_without_grant_is_suspended_until_reviewed() {
        // Simulate a pre-grant clients.json record.
        let dir = std::env::temp_dir().join(format!(
            "mygitui-pair-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pairing_dir = dir.join("pairing");
        std::fs::create_dir_all(&pairing_dir).unwrap();
        std::fs::write(
            pairing_dir.join("clients.json"),
            r#"[{"client_id":"old-phone","name":"Old Phone","pubkey_b64":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=","paired_at":"2024-01-01T00:00:00Z","last_seen_at":null,"mode":"pinned"}]"#,
        )
        .unwrap();
        let store = PairingStore::new(&dir);
        assert!(store.is_paired("old-phone"));
        assert!(
            !store.is_authorized_remote("old-phone"),
            "legacy pairing must be suspended, not silently trusted"
        );
        assert!(store.grant_for("old-phone").is_none());
        // Owner assigns a grant -> authorized.
        assert!(store.set_grant("old-phone", AccessGrant::new(AccessLevel::Developer)));
        assert!(store.is_authorized_remote("old-phone"));
        assert!(!store.set_grant("nobody", AccessGrant::viewer()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_grant_and_local_trust() {
        let (store, dir) = test_store("grant-expiry");
        store.ensure_local("local-1", "This machine", &b64(&[3u8; 32]));
        // Local desktop keeps trusted access automatically.
        assert_eq!(store.grant_for("local-1").unwrap().level, AccessLevel::Full);
        let mut expired = AccessGrant::viewer();
        expired.expires_at_unix = Some(1);
        assert!(store.set_grant("local-1", expired));
        assert!(
            store.grant_for("local-1").is_none(),
            "an explicitly stored expired grant is void for any mode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_pinned_grant_is_not_authorized() {
        let (store, dir) = test_store("grant-expired-pinned");
        store.ensure_local("tmp-local", "tmp", &b64(&[4u8; 32]));
        // Turn the record pinned via a fresh confirm, then expire it.
        let code = store.begin("phone-2", "P2", &b64(&[5u8; 32])).unwrap();
        store.confirm("phone-2", &code).unwrap();
        let mut grant = AccessGrant::new(AccessLevel::Full);
        grant.expires_at_unix = Some(now_secs().saturating_sub(1));
        assert!(store.set_grant("phone-2", grant));
        assert!(!store.is_authorized_remote("phone-2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoke_all_remote_keeps_local() {
        let (store, dir) = test_store("revoke-all");
        store.ensure_local("local-1", "This machine", &b64(&[6u8; 32]));
        let code = store.begin("phone-3", "P3", &b64(&[7u8; 32])).unwrap();
        store.confirm("phone-3", &code).unwrap();
        assert_eq!(store.revoke_all_remote(), 1);
        assert!(store.is_paired("local-1"));
        assert!(!store.is_paired("phone-3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qr_challenge_pairs_via_confirm_and_is_single_use() {
        let (store, dir) = test_store("qr");
        let client = Ed25519Identity::generate().unwrap();
        let token = store.mint_qr_challenge();
        assert_eq!(token.len(), 32);
        // Wrong challenge is refused and burns the outstanding QR.
        assert_eq!(
            store.begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), "wrong"),
            Err(PairError::Expired)
        );
        assert_eq!(
            store.begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), &token),
            Err(PairError::Expired),
            "burned challenge must not pair on second use"
        );
        // Fresh challenge: begin binds pending to this Client; the
        // token itself is the confirm code.
        let token2 = store.mint_qr_challenge();
        store
            .begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), &token2)
            .unwrap();
        // Another client cannot confirm this Client's QR pending.
        assert_eq!(
            store.confirm("phone-2", &token2),
            Err(PairError::WrongClient)
        );
        let rec = store.confirm("phone-1", &token2).unwrap();
        assert_eq!(rec.mode, "pinned");
        assert_eq!(rec.grant, Some(AccessGrant::viewer()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qr_payload_roundtrip_and_rejects_foreign_text() {
        let payload = qr_pairing_payload("192.168.1.10", 9410, "AB12-CD34", "tok123", "");
        let parsed = parse_qr_pairing_payload(&payload).unwrap();
        assert_eq!(parsed.address, "192.168.1.10");
        assert_eq!(parsed.port, 9410);
        assert_eq!(parsed.fingerprint, "AB12-CD34");
        assert_eq!(parsed.challenge, "tok123");
        assert_eq!(parsed.tls_pin, "");
        assert!(!payload.contains("pin="));
        assert!(parse_qr_pairing_payload("https://example.com/?host=x").is_none());
        assert!(parse_qr_pairing_payload("mygitui://pair?host=x").is_none());
        assert!(
            parse_qr_pairing_payload("mygitui://pair?host=&port=9410&fp=AB&challenge=t").is_none()
        );
        // An unusable port falls back to the default instead of being kept.
        for bad in ["99999", "0", "9410.5", "junk"] {
            let parsed = parse_qr_pairing_payload(&format!(
                "mygitui://pair?host=h&port={bad}&fp=AB&challenge=t"
            ))
            .unwrap();
            assert_eq!(parsed.port, crate::host::remote_access::DEFAULT_REMOTE_PORT);
        }
    }

    #[test]
    fn a_qr_carries_the_hosts_certificate_pin_or_none_at_all() {
        let pin = "ab12".repeat(16);
        let payload = qr_pairing_payload("192.168.1.10", 9410, "AB12-CD34", "tok123", &pin);
        let parsed = parse_qr_pairing_payload(&payload).unwrap();
        assert_eq!(parsed.tls_pin, pin);
        // A `pin` that is not a certificate pin refuses the whole QR
        // rather than dropping it and pairing unpinned.
        assert!(
            parse_qr_pairing_payload("mygitui://pair?host=h&fp=AB&challenge=t&pin=not-a-pin")
                .is_none()
        );
        assert!(parse_qr_pairing_payload(&format!(
            "mygitui://pair?host=h&fp=AB&challenge=t&pin={}",
            &pin[..63]
        ))
        .is_none());
        assert_eq!(
            parse_qr_pairing_payload("mygitui://pair?host=h&fp=AB&challenge=t")
                .unwrap()
                .tls_pin,
            ""
        );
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

    #[test]
    fn external_grant_and_revoke_visible_without_restart() {
        // Live reload: a second store instance on the same directory
        // stands in for the `host admin` CLI process. Its grant/revoke
        // writes apply to the first (daemon) store on next read.
        let (store, dir) = test_store("live-reload");
        let client = Ed25519Identity::generate().unwrap();
        let code = store
            .begin("phone-1", "Phone", &client.public_key_b64())
            .unwrap();
        store.confirm("phone-1", &code).unwrap();
        assert_eq!(
            store.grant_for("phone-1").unwrap().level,
            AccessLevel::Viewer
        );

        let admin = PairingStore::new(&dir);
        assert!(admin.set_grant("phone-1", AccessGrant::full()));
        assert_eq!(
            store.grant_for("phone-1").unwrap().level,
            AccessLevel::Full,
            "external grant must apply live, no restart"
        );

        assert!(admin.revoke("phone-1"));
        assert!(!store.is_paired("phone-1"));
        assert!(store.grant_for("phone-1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qr_challenge_minted_by_another_process_pairs_and_is_single_use() {
        // The remote-setup wizard mints through the admin CLI while the
        // daemon (the first store) holds the pairing state.
        let (store, dir) = test_store("qr-cross-process");
        let admin = PairingStore::new(&dir);
        let client = Ed25519Identity::generate().unwrap();

        admin.mint_qr_challenge();
        let burned = store.begin_with_challenge(
            "phone-1",
            "Phone",
            &client.public_key_b64(),
            "not-the-token",
        );
        assert!(burned.is_err(), "a wrong guess is refused");
        let replay = store.begin_with_challenge(
            "phone-1",
            "Phone",
            &client.public_key_b64(),
            "not-the-token",
        );
        assert!(replay.is_err(), "and burns the challenge it guessed at");

        let token = admin.mint_qr_challenge();
        store
            .begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), &token)
            .unwrap();
        assert!(
            !dir.join("pairing/qr-challenge.json").exists(),
            "the presented challenge is consumed"
        );
        let rec = store.confirm("phone-1", &token).unwrap();
        assert_eq!(rec.grant, Some(AccessGrant::viewer()));
        assert!(
            store
                .begin_with_challenge("phone-2", "Other", &client.public_key_b64(), &token)
                .is_err(),
            "a challenge pairs exactly one Client"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_challenge_minted_by_another_process_replaces_the_daemons_own() {
        // The daemon minted one first (live, in memory); the wizard
        // mints another through the admin CLI afterwards. Minting
        // replaces any outstanding challenge, so only the newer one
        // pairs — the daemon's own must not shadow it.
        let (store, dir) = test_store("qr-newer-wins");
        let admin = PairingStore::new(&dir);
        let client = Ed25519Identity::generate().unwrap();

        let own = store.mint_qr_challenge();
        let later = admin.mint_qr_challenge();
        assert!(
            store
                .begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), &own)
                .is_err(),
            "the daemon's older challenge was replaced"
        );
        // That presentation burned the outstanding one, as any wrong
        // guess does.
        assert!(store
            .begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), &later)
            .is_err());

        let later = admin.mint_qr_challenge();
        store
            .begin_with_challenge("phone-1", "Phone", &client.public_key_b64(), &later)
            .unwrap();
        assert_eq!(
            store.confirm("phone-1", &later).unwrap().grant,
            Some(AccessGrant::viewer())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
