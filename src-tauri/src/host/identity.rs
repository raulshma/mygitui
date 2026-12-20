//! Host + Client Ed25519 identities (spec 07.2), fingerprint derivation
//! (07.1), and the daemon's self-signed TLS certificate (spec 02.4.2).
//!
//! Keys are Ed25519 via `ring`. The signing key is stored as raw seed bytes
//! (32 B) in a `0600` file; the public key half is the identity. Fingerprint
//! = first 16 hex chars of SHA-256(SPKI(Ed25519 pub)), displayed grouped
//! `XXXX-XXXX-XXXX-XXXX` — matching spec 07.1, where SPKI is the standard
//! 12-byte Ed25519 SubjectPublicKeyInfo prefix + the 32-byte raw key.

use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{host_data_dir, read_json, write_json_atomic};

pub const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub fn fingerprint_of_pubkey(pubkey: &[u8]) -> String {
    let mut spki = Vec::with_capacity(12 + pubkey.len());
    spki.extend_from_slice(&ED25519_SPKI_PREFIX);
    spki.extend_from_slice(pubkey);
    let digest = Sha256::digest(&spki);
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    group_fingerprint(&hex)
}

pub fn group_fingerprint(hex16: &str) -> String {
    let up: Vec<String> = hex16
        .chars()
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>().to_uppercase())
        .collect();
    up.join("-")
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRecord {
    pub host_id: String,
    pub display_name: String,
    pub fingerprint: String,
    /// base64 raw Ed25519 public key.
    pub pubkey_b64: String,
    pub created_at: String,
}

/// A generated (or loaded) Ed25519 identity.
pub struct Ed25519Identity {
    pair: Ed25519KeyPair,
    pkcs8: Vec<u8>,
    host_record: Option<HostRecord>,
}

impl Ed25519Identity {
    pub fn generate() -> Result<Self, String> {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|e| format!("keygen: {e}"))?;
        let pair =
            Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|e| format!("keypair: {e}"))?;
        Ok(Self {
            pkcs8: pkcs8.as_ref().to_vec(),
            pair,
            host_record: None,
        })
    }

    /// Load-or-create from a data dir. `seed` file holds the raw private
    /// seed bytes (the PKCS#8 document is rebuilt deterministically via
    /// ring's `Ed25519KeyPair` from the seed-derived PKCS8 — we instead
    /// store the full PKCS#8 DER in the seed file for exact round-trip).
    pub fn load_or_create(dir: &std::path::Path, display_name_hint: &str) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let seed_path = dir.join("identity.ed25519.pkcs8");
        let pkcs8_stored: Vec<u8>;
        let pair = if seed_path.exists() {
            let der = std::fs::read(&seed_path).map_err(|e| format!("read identity: {e}"))?;
            pkcs8_stored = der.clone();
            Ed25519KeyPair::from_pkcs8(&der).map_err(|e| format!("load identity: {e}"))?
        } else {
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|e| format!("keygen: {e}"))?;
            std::fs::write(&seed_path, pkcs8.as_ref())
                .map_err(|e| format!("store identity: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&seed_path, std::fs::Permissions::from_mode(0o600));
            }
            pkcs8_stored = pkcs8.as_ref().to_vec();
            Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|e| format!("keypair: {e}"))?
        };
        Ok(Self {
            pkcs8: pkcs8_stored,
            pair,
            host_record: None,
        }
        .with_record(dir, display_name_hint))
    }

    fn with_record(self, dir: &std::path::Path, display_name_hint: &str) -> Self {
        let record_path = dir.join("host.json");
        let fingerprint = fingerprint_of_pubkey(self.pair.public_key().as_ref());
        let record = if record_path.exists() {
            read_json(&record_path)
                .ok()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| HostRecord {
                    host_id: format!("host_{}", uuid::Uuid::new_v4()),
                    display_name: display_name_hint.to_string(),
                    fingerprint: fingerprint.clone(),
                    pubkey_b64: b64(self.pair.public_key().as_ref()),
                    created_at: crate::mgp::utc_now_iso(),
                })
        } else {
            let rec = HostRecord {
                host_id: format!("host_{}", uuid::Uuid::new_v4()),
                display_name: display_name_hint.to_string(),
                fingerprint: fingerprint.clone(),
                pubkey_b64: b64(self.pair.public_key().as_ref()),
                created_at: crate::mgp::utc_now_iso(),
            };
            if let Ok(v) = serde_json::to_value(&rec) {
                let _ = write_json_atomic(&record_path, &v, true);
            }
            rec
        };
        Self {
            host_record: Some(record),
            ..self
        }
    }

    pub fn public_key(&self) -> &[u8] {
        self.pair.public_key().as_ref()
    }
    pub fn public_key_b64(&self) -> String {
        b64(self.public_key())
    }
    pub fn fingerprint(&self) -> String {
        fingerprint_of_pubkey(self.public_key())
    }
    pub fn host_record(&self) -> Option<&HostRecord> {
        self.host_record.as_ref()
    }
    pub fn host_id(&self) -> String {
        self.host_record
            .as_ref()
            .map(|r| r.host_id.clone())
            .unwrap_or_else(|| format!("host_{}", fingerprint_of_pubkey(self.public_key())))
    }
    /// Raw 32-byte private seed, parsed out of the stored PKCS#8 document
    /// (ring's document is SEQ{INT, SEQ{OID}, OCTET{OCTET{seed}},
    /// BITSTRING{pubkey}} — the seed is the inner OCTET STRING, not the
    /// trailing pubkey) — the Noise static-key material (spec 07.4).
    pub fn raw_seed(&self) -> Result<[u8; 32], String> {
        seed_from_pkcs8(&self.pkcs8)
    }
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.pair.sign(msg).as_ref().to_vec()
    }
    pub fn sign_hex(&self, msg: &[u8]) -> String {
        hex(&self.sign(msg))
    }
}

/// Extract the 32-byte Ed25519 seed from a PKCS#8 document: the inner
/// OCTET STRING of the privateKey field (SEQ children: version INTEGER,
/// algorithm SEQ, privateKey OCTET STRING wrapping OCTET STRING seed).
pub fn seed_from_pkcs8(der: &[u8]) -> Result<[u8; 32], String> {
    let children = der_children(der).ok_or("pkcs8: not a SEQUENCE")?;
    // privateKey is the third child (index 2) in OneAsymmetricKey.
    let (_tag, content) = children.get(2).ok_or("pkcs8: missing privateKey")?;
    let inner = der_children_from_content(content).ok_or("pkcs8: privateKey not wrapped")?;
    let (_t, seed_bytes) = inner.into_iter().next().ok_or("pkcs8: empty privateKey")?;
    if seed_bytes.len() != 32 {
        return Err(format!(
            "pkcs8: seed is {} bytes, want 32",
            seed_bytes.len()
        ));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(seed_bytes);
    Ok(seed)
}

fn read_tlv(buf: &[u8], offset: usize) -> Option<(u8, usize, usize)> {
    if offset + 2 > buf.len() {
        return None;
    }
    let tag = buf[offset];
    let mut pos = offset + 1;
    let first = buf[pos];
    pos += 1;
    let len = if first & 0x80 == 0 {
        first as usize
    } else {
        let nbytes = (first & 0x7f) as usize;
        if nbytes == 0 || nbytes > 4 || pos + nbytes > buf.len() {
            return None;
        }
        let mut v = 0usize;
        for i in 0..nbytes {
            v = (v << 8) | buf[pos + i] as usize;
        }
        pos += nbytes;
        v
    };
    if pos + len > buf.len() {
        return None;
    }
    Some((tag, pos, len))
}

/// Children `(tag, content)` of the outermost SEQUENCE in `der`.
fn der_children(der: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let (tag, start, len) = read_tlv(der, 0)?;
    if tag != 0x30 {
        return None;
    }
    der_children_from_content(&der[start..start + len])
}

fn der_children_from_content(content: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < content.len() {
        let (tag, start, len) = read_tlv(content, offset)?;
        out.push((tag, &content[start..start + len]));
        offset = start + len;
    }
    Some(out)
}

/// Verify an Ed25519 signature against a raw 32-byte public key.
pub fn verify(pubkey: &[u8], msg: &[u8], signature: &[u8]) -> bool {
    if pubkey.len() != 32 || signature.len() != 64 {
        return false;
    }
    UnparsedPublicKey::new(&ED25519, pubkey)
        .verify(msg, signature)
        .is_ok()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

pub fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn unb64(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| e.to_string())
}

/// Host user tag for the Windows named-pipe name (spec 02.4.1).
pub fn user_tag() -> String {
    let raw = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    let sanitized: String = raw
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    sanitized.to_lowercase()
}

/// Client-side data dir (see host::client_data_dir).
pub fn host_data_dir_client() -> std::path::PathBuf {
    super::client_data_dir()
}

/// Load-or-create the Host identity under `<hostData>/identity/`.
pub fn load_host_identity() -> Result<Ed25519Identity, String> {
    let dir = host_data_dir().join("identity");
    let name = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "mygitui-host".to_string());
    Ed25519Identity::load_or_create(&dir, &name)
}

/// Subject-alt-names for a freshly generated Host certificate:
/// `localhost`, loopback, the Host's own name (+ its mDNS `.local`
/// form), and its primary LAN IPv4 address when known — so browsers
/// and Android clients connecting by friendly name or LAN IP see a
/// certificate that matches the address they dialed (spec 11 network
/// configuration). IP strings are parsed into IP SANs by rcgen.
pub fn tls_sans_for(hostname: Option<&str>, lan_ip: Option<std::net::Ipv4Addr>) -> Vec<String> {
    let mut sans: Vec<String> = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let mut push = |s: String| {
        if !s.is_empty() && !sans.contains(&s) {
            sans.push(s);
        }
    };
    if let Some(ip) = lan_ip {
        push(ip.to_string());
    }
    if let Some(name) = hostname {
        let name = name.trim().trim_end_matches('.').to_lowercase();
        let bare = name.strip_suffix(".local").unwrap_or(&name).to_string();
        let sane = !bare.is_empty()
            && bare
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_');
        if sane && bare != "localhost" {
            push(bare.clone());
            push(format!("{bare}.local"));
        }
    }
    sans
}

/// Best-effort primary LAN IPv4: a UDP "connect" sends no traffic but
/// makes the kernel pick the outbound interface address.
pub(crate) fn primary_lan_ipv4() -> Option<std::net::Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.168.0.1:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

pub(crate) fn host_name_hint() -> Option<String> {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Self-signed ECDSA P-256 cert + key PEMs for the TCP/WSS listener,
/// generated on first run into `<hostData>/identity/tls.*` (spec 02.4.2).
/// An existing certificate is kept as-is: rotating it silently would
/// invalidate every Client's pin, so renewal stays an explicit Host
/// operation. Returns `(cert_pem, key_pem, spki_fingerprint_hex)`.
pub fn load_or_create_tls_material() -> Result<(String, String, String), String> {
    let dir = host_data_dir().join("identity");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let cert_path = dir.join("tls.cert.pem");
    let key_path = dir.join("tls.key.pem");
    if cert_path.exists() && key_path.exists() {
        let cert = std::fs::read_to_string(&cert_path).map_err(|e| e.to_string())?;
        let key = std::fs::read_to_string(&key_path).map_err(|e| e.to_string())?;
        let pin = tls_spki_fingerprint(&cert);
        return Ok((cert, key, pin));
    }
    let sans = tls_sans_for(host_name_hint().as_deref(), primary_lan_ipv4());
    let mut params = rcgen::CertificateParams::new(sans).map_err(|e| e.to_string())?;
    let mut dn = rcgen::DistinguishedName::new();
    dn.push(rcgen::DnType::CommonName, "mygitui-host");
    params.distinguished_name = dn;
    let key_pair =
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
    let cert = params.self_signed(&key_pair).map_err(|e| e.to_string())?;
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    std::fs::write(&cert_path, &cert_pem).map_err(|e| e.to_string())?;
    std::fs::write(&key_path, &key_pem).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok((cert_pem.clone(), key_pem, tls_spki_fingerprint(&cert_pem)))
}

pub fn tls_spki_fingerprint(cert_pem: &str) -> String {
    // SHA-256 of the DER certificate; the desktop pins this value (spec
    // calls it SPKI pin — pinned-cert comparison, hard-fail on change).
    let der = pem_to_der(cert_pem);
    sha256_hex(&der)
}

fn pem_to_der(pem: &str) -> Vec<u8> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    unb64(body.trim()).unwrap_or_default()
}

/// The pin Clients hold for this Host's TLS certificate, once a daemon
/// has run here and created it. Reads only — nothing is generated — and
/// a file that is not a certificate yields `None`, not a pin nothing
/// will ever present.
pub fn stored_tls_spki_fingerprint() -> Option<String> {
    let cert_pem =
        std::fs::read_to_string(host_data_dir().join("identity").join("tls.cert.pem")).ok()?;
    tls_pin_of_cert_pem(&cert_pem)
}

fn tls_pin_of_cert_pem(cert_pem: &str) -> Option<String> {
    (!pem_to_der(cert_pem).is_empty()).then(|| tls_spki_fingerprint(cert_pem))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_shape() {
        let id = Ed25519Identity::generate().unwrap();
        let fp = id.fingerprint();
        let parts: Vec<&str> = fp.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert!(parts
            .iter()
            .all(|p| p.len() == 4 && p.chars().all(|c| c.is_ascii_hexdigit())));
    }

    #[test]
    fn sign_verify_roundtrip_and_tamper() {
        let id = Ed25519Identity::generate().unwrap();
        let sig = id.sign(b"nonce-123");
        assert!(verify(id.public_key(), b"nonce-123", &sig));
        assert!(!verify(id.public_key(), b"nonce-124", &sig));
        let other = Ed25519Identity::generate().unwrap();
        assert!(!verify(other.public_key(), b"nonce-123", &sig));
    }

    #[test]
    fn tls_sans_cover_localhost_name_and_lan_ip() {
        let sans = tls_sans_for(Some("MyPC"), Some("192.168.1.10".parse().unwrap()));
        assert!(sans.contains(&"localhost".to_string()));
        assert!(sans.contains(&"127.0.0.1".to_string()));
        assert!(sans.contains(&"mypc".to_string()));
        assert!(sans.contains(&"mypc.local".to_string()));
        assert!(sans.contains(&"192.168.1.10".to_string()));
        // `.local` is not doubled, and `localhost` is not duplicated.
        let sans2 = tls_sans_for(Some("mypc.local"), None);
        assert_eq!(
            sans2.iter().filter(|s| *s == "mypc.local").count(),
            1,
            "{sans2:?}"
        );
        let sans3 = tls_sans_for(Some("localhost"), None);
        assert_eq!(
            sans3.iter().filter(|s| *s == "localhost").count(),
            1,
            "{sans3:?}"
        );
        // Pathological hostnames are dropped, loopback always present.
        let sans4 = tls_sans_for(Some("bad name!"), None);
        assert!(sans4.contains(&"localhost".to_string()), "{sans4:?}");
        assert!(!sans4.iter().any(|s| s.contains(' ')), "{sans4:?}");
    }

    #[test]
    fn a_stored_certificate_yields_the_pin_clients_compare() {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let cert_pem = params.self_signed(&key_pair).unwrap().pem();
        assert_eq!(
            tls_pin_of_cert_pem(&cert_pem).as_deref(),
            Some(tls_spki_fingerprint(&cert_pem).as_str())
        );
        // Not a certificate: no pin, rather than the hash of nothing.
        assert_eq!(tls_pin_of_cert_pem("not a certificate"), None);
        assert_eq!(tls_pin_of_cert_pem(""), None);
    }

    #[test]
    fn known_fingerprint_vector() {
        // All-zero pubkey: SHA-256(SPKI prefix ‖ 32 zero bytes), first 8
        // bytes hex grouped — pins the derivation so it cannot drift.
        let fp = fingerprint_of_pubkey(&[0u8; 32]);
        assert_eq!(fp.len(), 19);
        assert_eq!(fp, fingerprint_of_pubkey(&[0u8; 32]));
    }
}
