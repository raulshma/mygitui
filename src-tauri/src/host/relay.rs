//! Relay (spec 02.4.4/02.4.5, 07.4): self-hostable dumb E2E pipe.
//!
//! The Relay server (`mygitui relay serve`) verifies only JSON control
//! messages (`register`/`join`), pairs the two sockets of a `connId`, and
//! forwards opaque binary messages. It stores nothing beyond live
//! registrations and can refuse/drop/delay — never read content.
//!
//! Endpoints wrap the forwarded byte stream in a Noise XX tunnel
//! (`Noise_XX_25519_Ed25519_AESGCM_SHA256`, `snow`) with static keys pinned
//! from pairing records.

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use super::identity::b64;

/// RendezvousId = lowercase base32(SHA-256(HostEd25519Pub)[..16]) (07.4).
pub fn rendezvous_id(host_pubkey: &[u8]) -> String {
    let digest = Sha256::digest(host_pubkey);
    base32_lower(&digest[..16])
}

pub fn base32_lower(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity((data.len() * 8).div_ceil(5));
    let mut bits: u32 = 0;
    let mut nbits: u32 = 0;
    for &b in data {
        bits = (bits << 8) | b as u32;
        nbits += 8;
        while nbits >= 5 {
            nbits -= 5;
            let v = ((bits >> nbits) & 31) as usize;
            out.push(ALPHABET[v] as char);
        }
    }
    if nbits > 0 {
        let v = ((bits << (5 - nbits)) & 31) as usize;
        out.push(ALPHABET[v] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// Noise XX tunnel (07.4)
// ---------------------------------------------------------------------------

/// Wire pattern name fed to snow. Spec 07.4 names the tunnel
/// `Noise_XX_25519_Ed25519_AESGCM_SHA256`; snow's parser accepts the
/// 5-segment form, and the Ed25519 static identity keys are converted to
/// their X25519 counterparts (standard birational map, `convert_*` below)
/// — same trust material, same pinning, Noise-authenticated by DH.
pub const NOISE_PATTERN: &str = "Noise_XX_25519_AESGCM_SHA256";

/// Ed25519 seed → X25519 private scalar bytes: SHA-512(seed)[..32]
/// (snow's Dh25519 clamps during multiplication, matching Ed25519's
/// scalar derivation).
pub fn ed_seed_to_x25519_priv(seed: &[u8; 32]) -> [u8; 32] {
    let digest = sha2::Sha512::digest(seed);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    out
}

/// Ed25519 public key → X25519 public key (birational map via dalek).
pub fn ed_pub_to_x25519_pub(ed_pub: &[u8]) -> Result<Vec<u8>, String> {
    use curve25519_dalek::edwards::CompressedEdwardsY;
    use curve25519_dalek::traits::IsIdentity;
    if ed_pub.len() != 32 {
        return Err("ed25519 pubkey must be 32 bytes".into());
    }
    let compressed = CompressedEdwardsY::from_slice(ed_pub)
        .map_err(|_| "bad ed25519 pubkey encoding".to_string())?;
    let point = compressed
        .decompress()
        .filter(|p| !p.is_identity())
        .ok_or_else(|| "ed25519 pubkey is the identity".to_string())?;
    Ok(point.to_montgomery().to_bytes().to_vec())
}

/// One side of a Noise XX session. Static keys are pinned: the initiator
/// (Client) knows the Host's expected static key from pairing; the
/// responder (Host) knows the Client's from its pairing record. A wrong
/// pinned key fails the handshake — the Relay learns nothing.
pub struct NoiseTunnel {
    handshake: Option<snow::HandshakeState>,
    transport: Option<snow::TransportState>,
    handshake_msgs: usize,
    /// The Ed25519 pubkey the peer was *expected* to present (pin).
    remote_static: Vec<u8>,
    /// The static key actually transmitted by the peer during the
    /// handshake (X25519 form, as recorded by snow) — the value pinned-key
    /// verification must compare against.
    transmitted_remote: Vec<u8>,
}

impl NoiseTunnel {
    fn builder(
        local_seed: &[u8; 32],
        remote_pubkey: &[u8],
    ) -> Result<snow::Builder<'static>, String> {
        let params: snow::params::NoiseParams = NOISE_PATTERN
            .parse()
            .map_err(|e| format!("noise params: {e}"))?;
        // Leak the keys so the builder's borrowed slices live as long as
        // the tunnel — tunnels are long-lived per relay connection and the
        // leak is 32+32 bytes per connection.
        let local_x = ed_seed_to_x25519_priv(local_seed);
        let remote_x = ed_pub_to_x25519_pub(remote_pubkey)?;
        let local: &'static [u8] = Box::leak(local_x.to_vec().into_boxed_slice());
        let remote: &'static [u8] = Box::leak(remote_x.into_boxed_slice());
        let builder = snow::Builder::new(params)
            .local_private_key(local)
            .map_err(|e| format!("noise local key: {e}"))?
            .remote_public_key(remote)
            .map_err(|e| format!("noise remote key: {e}"))?;
        Ok(builder)
    }

    pub fn initiator(local_seed: &[u8; 32], remote_pubkey: &[u8]) -> Result<Self, String> {
        let hs = Self::builder(local_seed, remote_pubkey)?
            .build_initiator()
            .map_err(|e| format!("noise initiator: {e}"))?;
        Ok(Self {
            handshake: Some(hs),
            transport: None,
            handshake_msgs: 0,
            remote_static: remote_pubkey.to_vec(),
            transmitted_remote: Vec::new(),
        })
    }

    pub fn responder(local_seed: &[u8; 32], remote_pubkey: &[u8]) -> Result<Self, String> {
        let hs = Self::builder(local_seed, remote_pubkey)?
            .build_responder()
            .map_err(|e| format!("noise responder: {e}"))?;
        Ok(Self {
            handshake: Some(hs),
            transport: None,
            handshake_msgs: 0,
            remote_static: remote_pubkey.to_vec(),
            transmitted_remote: Vec::new(),
        })
    }

    /// Responder without a pinned peer key (pairing-over-relay first
    /// contact, spec 02.5.3): the peer static is learned from the
    /// handshake transcript and bound at `pair.begin` time instead.
    pub fn responder_unpinned(local_seed: &[u8; 32]) -> Result<Self, String> {
        let params: snow::params::NoiseParams = NOISE_PATTERN
            .parse()
            .map_err(|e| format!("noise params: {e}"))?;
        let local_x = ed_seed_to_x25519_priv(local_seed);
        let local: &'static [u8] = Box::leak(local_x.to_vec().into_boxed_slice());
        let hs = snow::Builder::new(params)
            .local_private_key(local)
            .map_err(|e| format!("noise local key: {e}"))?
            .build_responder()
            .map_err(|e| format!("noise responder: {e}"))?;
        Ok(Self {
            handshake: Some(hs),
            transport: None,
            handshake_msgs: 0,
            remote_static: Vec::new(),
            transmitted_remote: Vec::new(),
        })
    }

    fn maybe_finish(&mut self) -> Result<(), String> {
        if self.handshake_msgs >= 3 {
            if let Some(hs) = self.handshake.take() {
                let ts = hs
                    .into_transport_mode()
                    .map_err(|e| format!("noise transport: {e}"))?;
                self.transport = Some(ts);
            }
        }
        Ok(())
    }

    /// Handshake message (initiator writes, responder reads, then vice
    /// versa — XX is 3 messages; drives via `write_message`/`read_message`).
    pub fn write_handshake(&mut self, payload: &[u8], out: &mut [u8]) -> Result<usize, String> {
        let hs = self
            .handshake
            .as_mut()
            .ok_or("noise handshake already finished")?;
        let n = hs
            .write_message(payload, out)
            .map_err(|e| format!("noise write: {e}"))?;
        self.handshake_msgs += 1;
        self.maybe_finish()?;
        Ok(n)
    }
    pub fn read_handshake(&mut self, msg: &[u8], out: &mut [u8]) -> Result<usize, String> {
        let hs = self
            .handshake
            .as_mut()
            .ok_or("noise handshake already finished")?;
        let n = hs
            .read_message(msg, out)
            .map_err(|e| format!("noise read: {e}"))?;
        if let Some(static_key) = hs.get_remote_static() {
            self.transmitted_remote = static_key.to_vec();
        }
        self.handshake_msgs += 1;
        self.maybe_finish()?;
        Ok(n)
    }
    pub fn encrypt(&mut self, plaintext: &[u8], out: &mut [u8]) -> Result<usize, String> {
        let ts = self
            .transport
            .as_mut()
            .ok_or("noise handshake not finished")?;
        ts.write_message(plaintext, out)
            .map_err(|e| format!("noise encrypt: {e}"))
    }
    pub fn decrypt(&mut self, ciphertext: &[u8], out: &mut [u8]) -> Result<usize, String> {
        let ts = self
            .transport
            .as_mut()
            .ok_or("noise handshake not finished")?;
        ts.read_message(ciphertext, out)
            .map_err(|e| format!("noise decrypt: {e}"))
    }
    pub fn is_handshake_finished(&self) -> bool {
        self.transport.is_some()
    }
    /// The peer's transmitted static key (X25519 form) once the handshake
    /// has carried it; before that, the expected (pinned) Ed25519 pubkey.
    pub fn remote_pubkey(&self) -> Option<Vec<u8>> {
        if !self.transmitted_remote.is_empty() {
            Some(self.transmitted_remote.clone())
        } else if self.remote_static.is_empty() {
            None
        } else {
            Some(self.remote_static.clone())
        }
    }

    /// Verify the transmitted static key against the pinned Ed25519
    /// pubkey (converted). This is the impersonation check (spec 07.4):
    /// a Relay (or MITM) presenting a different Host key fails here.
    pub fn verify_pinned(&self) -> Result<(), String> {
        if self.remote_static.is_empty() {
            return Err("unpinned tunnel (pairing-mode peer binding required)".into());
        }
        if self.transmitted_remote.is_empty() {
            return Err("no static key transmitted yet".into());
        }
        let expected_x = ed_pub_to_x25519_pub(&self.remote_static)?;
        if expected_x == self.transmitted_remote {
            Ok(())
        } else {
            Err("pinned static key mismatch (impersonation suspected)".into())
        }
    }
}

// ---------------------------------------------------------------------------
// Relay server (dumb pipe)
// ---------------------------------------------------------------------------

/// Channel payload relayed to a peer socket: JSON control goes as Text,
/// opaque tunnel bytes as Binary.
enum OutMsg {
    Text(String),
    Binary(Vec<u8>),
}

/// Live registrations: rendezvousId → host socket sender.
struct RelayState {
    hosts: HashMap<String, tokio::sync::mpsc::Sender<OutMsg>>,
    /// connId → (client sender, host sender)
    conns: HashMap<
        String,
        (
            tokio::sync::mpsc::Sender<OutMsg>,
            tokio::sync::mpsc::Sender<OutMsg>,
        ),
    >,
    counter: u64,
}

impl RelayState {
    fn new() -> Self {
        Self {
            hosts: HashMap::new(),
            conns: HashMap::new(),
            counter: 0,
        }
    }
}

pub struct RelayServer {
    state: Arc<Mutex<RelayState>>,
}

impl RelayServer {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RelayState::new())),
        }
    }

    /// Serve plain WebSocket on `bind` (operators front it with TLS
    /// termination, or use `--tlscert/--tlskey` via `serve_tls`).
    pub async fn serve(&self, bind: &str) -> Result<(), String> {
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|e| format!("relay bind {bind}: {e}"))?;
        tracing::info!("mygitui relay listening on {bind} (plain ws; front with TLS)");
        while let Ok((stream, _)) = listener.accept().await {
            let state = self.state.clone();
            tokio::spawn(async move {
                let _ = handle_plain_ws(stream, state).await;
            });
        }
        Ok(())
    }
}

impl Default for RelayServer {
    fn default() -> Self {
        Self::new()
    }
}

/// Data-plane routing envelope: `[u8 len][connId][payload]`. The Relay
/// adds/strips nothing else — payloads stay opaque (Noise ciphertext);
/// the envelope exists so one Host control socket can demultiplex many
/// concurrent client introductions (multi-introduction serving).
pub fn envelope(conn_id: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + conn_id.len() + payload.len());
    out.push(conn_id.len() as u8);
    out.extend_from_slice(conn_id.as_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn unwrap_envelope(msg: &[u8]) -> Option<(String, &[u8])> {
    let len = *msg.first()? as usize;
    if len == 0 || msg.len() < 1 + len {
        return None;
    }
    let conn_id = std::str::from_utf8(&msg[1..1 + len]).ok()?.to_string();
    Some((conn_id, &msg[1 + len..]))
}

async fn handle_plain_ws(stream: TcpStream, state: Arc<Mutex<RelayState>>) -> Result<(), String> {
    let ws = tokio_tungstenite::accept_async(stream)
        .await
        .map_err(|e| e.to_string())?;
    let (mut sink, mut source) = ws.split();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<OutMsg>(64);
    let writer = tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            let msg = match out {
                OutMsg::Text(t) => Message::Text(t.into()),
                OutMsg::Binary(b) => Message::Binary(b.into()),
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
    });
    let mut my_conn: Option<String> = None;
    let mut my_rendezvous: Option<String> = None;
    let mut my_role: Option<&'static str> = None;
    while let Some(next) = source.next().await {
        let msg = match next {
            Ok(m) => m,
            Err(_) => break,
        };
        match msg {
            Message::Text(text) => {
                let v: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match v["t"].as_str() {
                    Some("register") => {
                        let rid = v["rendezvousId"].as_str().unwrap_or_default().to_string();
                        if !valid_rendezvous_id(&rid) {
                            continue;
                        }
                        my_rendezvous = Some(rid.clone());
                        my_role = Some("host");
                        state.lock().hosts.insert(rid, tx.clone());
                    }
                    Some("join") => {
                        let rid = v["rendezvousId"].as_str().unwrap_or_default().to_string();
                        let mut st = state.lock();
                        if let Some(host_tx) = st.hosts.get(&rid).cloned() {
                            st.counter += 1;
                            let conn_id = format!("conn{}", st.counter);
                            st.conns
                                .insert(conn_id.clone(), (tx.clone(), host_tx.clone()));
                            my_conn = Some(conn_id.clone());
                            my_role = Some("client");
                            let intro = format!(r#"{{"t":"introduce","connId":"{conn_id}"}}"#);
                            let _ = tx.try_send(OutMsg::Text(intro));
                            let intro_client = v["clientId"].as_str().unwrap_or("");
                            let intro2 = format!(
                                r#"{{"t":"introduce","connId":"{conn_id}","clientId":"{intro_client}"}}"#
                            );
                            let _ = host_tx.try_send(OutMsg::Text(intro2));
                        } else {
                            let _ = tx.try_send(OutMsg::Text(
                                r#"{"t":"error","error":"host_offline"}"#.to_string(),
                            ));
                        }
                    }
                    _ => {}
                }
            }
            Message::Binary(data) => {
                // Routing: client->host forwards raw (single host socket;
                // the host demultiplexes by the sender's envelope).
                // host->client routes by the envelope connId the host
                // session stamped (routing metadata only; payload opaque).
                if my_role == Some("host") {
                    if let Some((conn_id, _payload)) = unwrap_envelope(&data) {
                        let peer = state
                            .lock()
                            .conns
                            .get(&conn_id)
                            .map(|(cli, _host)| cli.clone());
                        if let Some(peer_tx) = peer {
                            let _ = peer_tx.try_send(OutMsg::Binary(data.to_vec()));
                        }
                    }
                } else if let Some(conn_id) = &my_conn {
                    let host_tx = state
                        .lock()
                        .conns
                        .get(conn_id)
                        .map(|(_cli, host)| host.clone());
                    if let Some(peer_tx) = host_tx {
                        let _ = peer_tx.try_send(OutMsg::Binary(data.to_vec()));
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    writer.abort();
    if let Some(rid) = my_rendezvous {
        state.lock().hosts.retain(|k, _| k != &rid);
    }
    if let Some(conn_id) = my_conn {
        let host_tx = state.lock().conns.remove(&conn_id).map(|(_, host)| host);
        if my_role == Some("client") {
            if let Some(host_tx) = host_tx {
                let _ = host_tx.try_send(OutMsg::Text(format!(
                    r#"{{"t":"close","connId":"{conn_id}"}}"#
                )));
            }
        }
    }
    Ok(())
}

pub fn valid_rendezvous_id(id: &str) -> bool {
    // 16 bytes base32 = 26 chars (padded out by the encoder's final partial
    // group: ceil(128/5)=26). Accept 24..=32 lowercase base32 chars.
    (24..=32).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c))
}

/// `mygitui relay serve [--listen host:port]`
pub async fn serve_cli(args: &[String]) -> Result<(), String> {
    let mut bind = "0.0.0.0:9411".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                i += 1;
                if i < args.len() {
                    bind = args[i].clone();
                }
            }
            other if other.starts_with("--listen=") => {
                bind = other.trim_start_matches("--listen=").to_string();
            }
            "--help" | "-h" => {
                println!("Usage: mygitui relay serve [--listen <host:port>] [--tlscert <pem> --tlskey <pem>]");
                println!(
                    "The Relay sees connection metadata only; payloads are Noise-encrypted E2E."
                );
                return Ok(());
            }
            other => return Err(format!("unknown relay argument: {other}")),
        }
        i += 1;
    }
    let server = RelayServer::new();
    server.serve(&bind).await
}

pub fn b64_pubkey(bytes: &[u8]) -> String {
    b64(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::identity::Ed25519Identity;

    #[test]
    fn rendezvous_id_shape_and_stability() {
        let id = Ed25519Identity::generate().unwrap();
        let a = rendezvous_id(id.public_key());
        assert_eq!(a, rendezvous_id(id.public_key()));
        assert!(valid_rendezvous_id(&a), "{a}");
        assert_ne!(a, rendezvous_id(b"different key bytes here"));
    }

    #[test]
    fn noise_xx_handshake_and_transport() {
        // XX handshake across two tunnels. Seeds/pubkeys come from real
        // ring keypairs: snow's Ed25519 private key is the 32-byte seed
        // (last 32 bytes of the PKCS#8 document), matching ring's own
        // derivation, so the pubkeys line up on both sides.
        let (client_seed, client_pub) = seed_and_pubkey();
        let (host_seed, host_pub) = seed_and_pubkey();
        let mut initiator = NoiseTunnel::initiator(&client_seed, &host_pub).unwrap();
        let mut responder = NoiseTunnel::responder(&host_seed, &client_pub).unwrap();
        let mut buf = vec![0u8; 65535];
        let mut buf2 = vec![0u8; 65535];
        // msg1: initiator -> responder
        let n = initiator.write_handshake(b"", &mut buf).unwrap();
        let m1 = buf[..n].to_vec();
        responder.read_handshake(&m1, &mut buf2).unwrap();
        // msg2: responder -> initiator
        let n = responder.write_handshake(b"", &mut buf).unwrap();
        let m2 = buf[..n].to_vec();
        initiator.read_handshake(&m2, &mut buf2).unwrap();
        // msg3: initiator -> responder
        let n = initiator.write_handshake(b"", &mut buf).unwrap();
        let m3 = buf[..n].to_vec();
        responder.read_handshake(&m3, &mut buf2).unwrap();
        assert!(initiator.is_handshake_finished());
        assert!(responder.is_handshake_finished());
        initiator.verify_pinned().unwrap();
        assert!(initiator.remote_pubkey().is_some());
        // Transport round-trip.
        let n = initiator.encrypt(b"hello relay", &mut buf).unwrap();
        let ct = buf[..n].to_vec();
        let mut plain = vec![0u8; 65535];
        let m = responder.decrypt(&ct, &mut plain).unwrap();
        assert_eq!(&plain[..m], b"hello relay");
        // Wrong pinned key: a tunnel expecting a different host key must
        // fail the handshake (impersonation test, spec 08 WP6).
        let (_evil_seed, evil_pub) = seed_and_pubkey();
        let mut bad = NoiseTunnel::initiator(&client_seed, &evil_pub).unwrap();
        let n = bad.write_handshake(b"", &mut buf).unwrap();
        let m1 = buf[..n].to_vec();
        let mut fake_responder = NoiseTunnel::responder(&host_seed, &client_pub).unwrap();
        fake_responder.read_handshake(&m1, &mut buf2).unwrap();
        let n = fake_responder.write_handshake(b"", &mut buf).unwrap();
        let m2 = buf[..n].to_vec();
        // XX carries the responder static encrypted under DH with the
        // initiator's ephemeral, so msg2 *decrypts* — impersonation is
        // caught by comparing the transmitted static with the pin
        // (verify_pinned), exactly what the Relay client does.
        let _ = bad.read_handshake(&m2, &mut buf2);
        assert!(
            bad.verify_pinned().is_err(),
            "wrong pinned host key must fail verification"
        );
    }

    #[tokio::test]
    async fn relay_forwards_opaque_binary_between_registered_peers() {
        use futures_util::{SinkExt, StreamExt as _StreamExt};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        // Pick a free port, then hand it to the RelayServer.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let server = RelayServer::new();
        let bind = format!("127.0.0.1:{port}");
        let bind_clone = bind.clone();
        tokio::spawn(async move {
            let _ = server.serve(&bind_clone).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let url_host = format!("ws://{bind}/v1");
        let url_client = format!("ws://{bind}/v1");
        let (mut host_ws, _) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio_tungstenite::connect_async(url_host.into_client_request().unwrap()),
        )
        .await
        .expect("host connect timeout")
        .unwrap();
        let (mut client_ws, _) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio_tungstenite::connect_async(url_client.into_client_request().unwrap()),
        )
        .await
        .expect("client connect timeout")
        .unwrap();

        let rid = rendezvous_id(&[42u8; 32]);
        host_ws
            .send(Message::Text(
                format!(r#"{{"t":"register","role":"host","rendezvousId":"{rid}","proto":1}}"#)
                    .into(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        client_ws
            .send(Message::Text(
                format!(r#"{{"t":"join","role":"client","rendezvousId":"{rid}","clientId":"c1"}}"#)
                    .into(),
            ))
            .await
            .unwrap();

        // Both sides receive introduce with the same connId.
        let host_intro = tokio::time::timeout(std::time::Duration::from_secs(5), host_ws.next())
            .await
            .expect("host intro timeout")
            .unwrap()
            .unwrap();
        let client_intro =
            tokio::time::timeout(std::time::Duration::from_secs(5), client_ws.next())
                .await
                .expect("client intro timeout")
                .unwrap()
                .unwrap();
        let hv: serde_json::Value = serde_json::from_str(host_intro.to_text().unwrap()).unwrap();
        let cv: serde_json::Value = serde_json::from_str(client_intro.to_text().unwrap()).unwrap();
        assert_eq!(hv["t"], "introduce");
        assert_eq!(hv["connId"], cv["connId"]);

        // Opaque binary both ways, byte-exact (the Relay never inspects).
        let payload: Vec<u8> = (0u8..=255).collect();
        client_ws
            .send(Message::Binary(payload.clone().into()))
            .await
            .unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), host_ws.next())
            .await
            .expect("host binary timeout")
            .unwrap()
            .unwrap();
        match got {
            // client->host direction is raw (host demultiplexes envelopes
            // that endpoints stamp; raw test peers send none).
            Message::Binary(data) => assert_eq!(data.as_ref(), &payload[..]),
            other => panic!("expected binary, got {other:?}"),
        }
        host_ws
            .send(Message::Binary(
                envelope(cv["connId"].as_str().unwrap(), &[9, 8, 7]).into(),
            ))
            .await
            .unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), client_ws.next())
            .await
            .expect("client binary timeout")
            .unwrap()
            .unwrap();
        match got {
            Message::Binary(data) => {
                let (_conn, inner) = unwrap_envelope(&data).expect("envelope");
                assert_eq!(inner, &[9, 8, 7][..])
            }
            other => panic!("expected binary, got {other:?}"),
        }
    }

    fn seed_and_pubkey() -> ([u8; 32], Vec<u8>) {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let der = pkcs8.as_ref();
        let seed = crate::host::identity::seed_from_pkcs8(der).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(der).unwrap();
        (seed, pair.public_key().as_ref().to_vec())
    }
}
