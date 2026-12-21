//! MGP/1 wire protocol (docs/spec/multi-machine/02-protocol.md).
//!
//! Framing over byte streams: `u32le payload_len ‖ u8 kind ‖ u64le id ‖
//! payload[payload_len]`. Over WebSocket each binary message is one frame
//! body (`kind‖id‖payload`, no length prefix). Max control frame 16 MiB,
//! stream data chunks ≤ 256 KiB.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_MAJOR: u32 = 1;
pub const PROTOCOL_MINOR: u32 = 0;
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const MIN_ACCEPTED_MAJOR: u32 = PROTOCOL_MAJOR.saturating_sub(1);

pub mod kind {
    pub const HELLO: u8 = 0x01;
    pub const REQUEST: u8 = 0x02;
    pub const RESPONSE: u8 = 0x03;
    pub const EVENT: u8 = 0x04;
    pub const STREAM_OPEN: u8 = 0x05;
    pub const STREAM_DATA: u8 = 0x06;
    pub const STREAM_CLOSE: u8 = 0x07;
    pub const PING: u8 = 0x08;
    pub const PONG: u8 = 0x09;
    pub const RESUME: u8 = 0x0A;
}

/// One framed MGP message (frame body, without the stream length prefix).
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub kind: u8,
    pub id: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum MgpError {
    #[error("frame too large: {0} bytes (max {MAX_FRAME_BYTES})")]
    TooLarge(usize),
    #[error("truncated frame")]
    Truncated,
    #[error("unknown frame kind: {0:#x}")]
    UnknownKind(u8),
    #[error("{0}")]
    Json(String),
}

pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, MgpError> {
    let body_len = 1 + 8 + frame.payload.len();
    if body_len > MAX_FRAME_BYTES {
        return Err(MgpError::TooLarge(body_len));
    }
    let mut out = Vec::with_capacity(4 + body_len);
    out.extend_from_slice(&(body_len as u32).to_le_bytes());
    out.push(frame.kind);
    out.extend_from_slice(&frame.id.to_le_bytes());
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

/// Encode just the frame body (WebSocket message form).
pub fn encode_body(frame: &Frame) -> Result<Vec<u8>, MgpError> {
    let body_len = 1 + 8 + frame.payload.len();
    if body_len > MAX_FRAME_BYTES {
        return Err(MgpError::TooLarge(body_len));
    }
    let mut out = Vec::with_capacity(body_len);
    out.push(frame.kind);
    out.extend_from_slice(&frame.id.to_le_bytes());
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

pub fn decode_body(body: &[u8]) -> Result<Frame, MgpError> {
    if body.len() > MAX_FRAME_BYTES {
        return Err(MgpError::TooLarge(body.len()));
    }
    if body.len() < 9 {
        return Err(MgpError::Truncated);
    }
    let kind = body[0];
    match kind {
        kind::HELLO..=kind::RESUME => {}
        other => return Err(MgpError::UnknownKind(other)),
    }
    let id = u64::from_le_bytes(body[1..9].try_into().expect("9-byte header"));
    Ok(Frame {
        kind,
        id,
        payload: body[9..].to_vec(),
    })
}

/// Incremental decoder for byte-stream transports: feed chunks, pop frames.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }
    /// Next complete frame, `None` when more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, MgpError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[0..4].try_into().expect("4 bytes")) as usize;
        if len > MAX_FRAME_BYTES {
            return Err(MgpError::TooLarge(len));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let body: Vec<u8> = self.buf.drain(..4 + len).skip(4).collect();
        Ok(Some(decode_body(&body)?))
    }
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

// ---------------------------------------------------------------------------
// Hello / negotiation (spec 02.1)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u32,
    pub minor: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: ProtocolVersion,
    pub client_id: String,
    pub client_name: String,
    /// `paired` | `pairing` | `local`
    pub auth_mode: String,
    /// Paired mode: signature over the host nonce (hex). Absent on first
    /// contact — the host issues a nonce via `auth.challenge` in HelloAck
    /// and the client retries with `signature` set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey_ed25519: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub protocol: ProtocolVersion,
    pub host_id: String,
    pub fingerprint: String,
    pub daemon_version: String,
    /// Per-build fingerprint of the daemon binary (`MYGITUI_BUILD_ID`).
    /// `daemon_version` is only the package version, which is unchanged
    /// across same-version rebuilds; a Client compares this against its
    /// own build id to detect (and restart) a stale Local Host daemon
    /// left running by an older build. Absent (`""`) in acks from
    /// daemons built before this field existed — which is itself a
    /// mismatch and triggers the same restart.
    #[serde(default)]
    pub daemon_build: String,
    pub display_name: String,
    pub capabilities: Vec<String>,
    /// Present when `auth.challenge` is required before the connection is
    /// authenticated (paired mode without a valid signature yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_challenge: Option<String>,
}

pub const CAPABILITIES: &[&str] = &[
    "streams.terminal.v1",
    "streams.progress.v1",
    "streams.logpages.v1",
    "streams.aihttp.v1",
    "editor.stream.v1",
    "editor.locks.v1",
    "ai.agentic.v1",
    "forge.v1",
    "mdns.v1",
    "relay.v1",
    "pairing.v1",
    "sessions.v1",
    "presence.v1",
    "approvals.v1",
    "host.resources.v1",
    "host.fileRelay.v1",
    "host.machineFiles.v1",
    // The content-kind contract (ADR 0020): kind + MIME on file stat,
    // `repo_blob_info` / `repo_read_range`, change metadata on diff rows.
    // A Client that meets a Host without it falls back to the plain
    // preview instead of calling ops the Host does not serve.
    "files.kinds.v1",
];

/// Acceptance window: peer major ∈ {local, local−1} (spec 02.1). Minor is
/// negotiated by capability intersection, never refused.
pub fn accepts_peer_major(peer_major: u32) -> bool {
    (MIN_ACCEPTED_MAJOR..=PROTOCOL_MAJOR).contains(&peer_major)
}

pub fn negotiate_capabilities(peer_offered: &[String]) -> Vec<String> {
    CAPABILITIES
        .iter()
        .filter(|c| peer_offered.iter().any(|p| p == *c))
        .map(|c| c.to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Request / Response / Event envelopes (spec 02.1, 02.5)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub op: String,
    // Wire name is `sessionId` in spec 02.1; Rust peers have always
    // serialized `session_id`. Accept both on read (TS browser clients
    // send the spec spelling) while keeping the established serialized
    // form, so mixed-version Rust peers keep interworking.
    #[serde(default, alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseOk {
    pub ok: bool,
    pub result: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseErr {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub ok: bool,
    pub result: Option<serde_json::Value>,
    pub error: Option<ResponseErr>,
    /// Pre-serialized result JSON (collect ops assemble one text
    /// buffer page-by-page; parsing it into a `Value` tree just to
    /// re-serialize at the frame layer cost ~10x the payload in RSS
    /// on 100k-commit walks). Serialized verbatim as `result`;
    /// deserialization always populates `result` (wire peers parse
    /// the tree), so in-process readers only ever see `result`.
    pub raw_result: Option<String>,
}

impl Response {
    pub fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
            raw_result: None,
        }
    }
    /// Ok response whose result is already-serialized JSON text
    /// (see `raw_result`). The text must be valid JSON.
    pub fn ok_raw(json: String) -> Self {
        Self {
            ok: true,
            result: None,
            error: None,
            raw_result: Some(json),
        }
    }
    pub fn err(code: &str, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(ResponseErr {
                code: code.to_string(),
                message: message.into(),
                detail: None,
            }),
            raw_result: None,
        }
    }
    pub fn err_detail(code: &str, message: impl Into<String>, detail: serde_json::Value) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(ResponseErr {
                code: code.to_string(),
                message: message.into(),
                detail: Some(detail),
            }),
            raw_result: None,
        }
    }
}

impl serde::Serialize for Response {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("ok", &self.ok)?;
        if let Some(raw) = &self.raw_result {
            let value = serde_json::value::RawValue::from_string(raw.clone())
                .map_err(serde::ser::Error::custom)?;
            map.serialize_entry("result", &value)?;
        } else if let Some(result) = &self.result {
            map.serialize_entry("result", result)?;
        }
        if let Some(error) = &self.error {
            map.serialize_entry("error", error)?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for Response {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Wire {
            ok: bool,
            #[serde(default)]
            result: Option<serde_json::Value>,
            #[serde(default)]
            error: Option<ResponseErr>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            ok: wire.ok,
            result: wire.result,
            error: wire.error,
            raw_result: None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    // See `Request.session_id`: accept the spec spelling on read too.
    #[serde(default, alias = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeParams {
    pub session_id: String,
    pub after_seq: u64,
}

pub fn frame_json(kind: u8, id: u64, value: &impl Serialize) -> Result<Frame, MgpError> {
    let payload = serde_json::to_vec(value).map_err(|e| MgpError::Json(e.to_string()))?;
    Ok(Frame { kind, id, payload })
}

pub fn parse_json<T: serde::de::DeserializeOwned>(frame: &Frame) -> Result<T, MgpError> {
    serde_json::from_slice(&frame.payload).map_err(|e| MgpError::Json(e.to_string()))
}

/// RFC3339-ish UTC timestamp without a chrono dependency (existing crates use
/// std time; format via civil-from-days algorithm).
pub fn utc_now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_unix(secs)
}

pub fn format_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // civil-from-days (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100 + yoe / 400);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_framing_roundtrip_split_chunks() {
        let f = Frame {
            kind: kind::REQUEST,
            id: 42,
            payload: br#"{"op":"repo_status"}"#.to_vec(),
        };
        let bytes = encode_frame(&f).unwrap();
        let mut dec = FrameDecoder::new();
        dec.feed(&bytes[..3]);
        assert!(dec.next_frame().unwrap().is_none());
        dec.feed(&bytes[3..]);
        assert_eq!(dec.next_frame().unwrap().unwrap(), f);
    }

    #[test]
    fn body_framing_roundtrip() {
        let f = Frame {
            kind: kind::EVENT,
            id: 7,
            payload: vec![1, 2, 3],
        };
        assert_eq!(decode_body(&encode_body(&f).unwrap()).unwrap(), f);
    }

    #[test]
    fn oversized_and_unknown_rejected() {
        let mut dec = FrameDecoder::new();
        dec.feed(&((MAX_FRAME_BYTES as u32 + 1).to_le_bytes()));
        assert!(matches!(dec.next_frame(), Err(MgpError::TooLarge(_))));
        assert!(matches!(
            decode_body(&[0xEE, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(MgpError::UnknownKind(0xEE))
        ));
    }

    #[test]
    fn version_window() {
        assert!(accepts_peer_major(1));
        assert!(accepts_peer_major(0), "N-1 tolerated");
        assert!(!accepts_peer_major(2));
        assert!(!accepts_peer_major(99));
    }

    #[test]
    fn capabilities_intersect() {
        let got = negotiate_capabilities(&["streams.terminal.v1".into(), "bogus.v9".into()]);
        assert_eq!(got, vec!["streams.terminal.v1".to_string()]);
    }

    #[test]
    fn utc_format_known_epoch() {
        assert_eq!(format_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn request_session_id_accepts_spec_and_legacy_spellings() {
        // Spec 02.1 spells the frame field `sessionId` (what TS browser
        // clients send); Rust peers serialize `session_id`. Both must
        // land in `session_id` or Driver-gated ops fail closed for
        // browser Clients (frame session never resolved).
        let spec: Request =
            serde_json::from_str(r#"{"op":"pty_create","sessionId":"s1","params":{}}"#).unwrap();
        assert_eq!(spec.session_id.as_deref(), Some("s1"));
        let legacy: Request =
            serde_json::from_str(r#"{"op":"pty_create","session_id":"s2","params":{}}"#).unwrap();
        assert_eq!(legacy.session_id.as_deref(), Some("s2"));
        // Serialized form stays the established Rust spelling so
        // mixed-version Rust peers keep interworking unchanged.
        let out = serde_json::to_string(&spec).unwrap();
        assert!(out.contains("\"session_id\":\"s1\""), "{out}");
        // Event frames accept the spec spelling on read as well.
        let ev: Event = serde_json::from_str(
            r#"{"seq":1,"ts":"t","kind":"git.changed","sessionId":"s3","data":{}}"#,
        )
        .unwrap();
        assert_eq!(ev.session_id.as_deref(), Some("s3"));
    }
}
