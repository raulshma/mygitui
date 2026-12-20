//! `ai.http` Host stream: a Full-access Client proxies one HTTP request
//! to the daemon-managed `opencode serve` on the Host, so the assistant
//! can run on a chosen machine (ADR 0015 — an agentic server executes
//! with the Host user's privileges, so only an unrestricted Full grant
//! may reach it; the daemon re-checks the grant between body reads).
//!
//! The daemon adds the serve password itself: the Client never learns it,
//! and any `Authorization` the Client attached (attach-mode password) is
//! dropped rather than forwarded.
//!
//! Wire shape (STREAM_OPEN params): `{streamKind: "ai.http", method, path,
//! headers: [[name, value]], bodyB64?}`. STREAM_DATA payloads are JSON:
//! `{"head": {status, statusText, headers}}` first, then `{"chunk":
//! "<base64>"}` frames as the body decodes (SSE events arrive unbuffered).

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::opencode::OpenCodeServerRegistry;

/// Read timeout: the poll granularity for cancel + grant re-checks.
const READ_TIMEOUT: Duration = Duration::from_millis(200);
/// Write timeout: the same granularity while the serve drains a
/// request body slower than it is written.
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// Connect timeout for the loopback serve.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Cap on the response head (status line + headers).
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Decoded body bytes coalesced into one STREAM_DATA frame at most.
const MAX_FRAME_BODY: usize = 256 * 1024;
/// Longest chunk-size or trailer line the decoder buffers.
const MAX_LINE_BYTES: usize = 16 * 1024;
/// Trailer section tolerated after the zero chunk. Nothing in it is
/// forwarded, so an endless one is only a way to hold the exchange open.
const MAX_TRAILER_BYTES: usize = 16 * 1024;
/// Informational responses (`100 Continue`, `103 Early Hints`) skipped
/// on the way to the final head.
const MAX_INFORMATIONAL: usize = 8;

/// One proxied HTTP request, already validated.
pub struct AiHttpRequest {
    pub method: String,
    /// Origin-form path with query (`/api/...?x=1`).
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Request headers the proxy never forwards: the daemon owns the target,
/// the framing and the serve credentials, and the body must stay
/// identity-encoded for the streaming decoder.
const DROPPED_REQUEST_HEADERS: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "accept-encoding",
    "authorization",
    "cookie",
    "expect",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
];

/// Response headers dropped on the way out: framing is decoded here, so
/// the Client rebuilds the body as a plain byte stream.
const DROPPED_RESPONSE_HEADERS: &[&str] = &[
    "connection",
    "content-length",
    "keep-alive",
    "proxy-connection",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Validates the stream params into a request. Rejects anything that
/// could split the request line or inject headers (CR/LF/NUL, a path
/// that is not origin-form, a non-token method or header name).
pub fn parse_request(params: &Value) -> Result<AiHttpRequest, String> {
    let method = params["method"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase() || b == b'-') {
        return Err("ai.http: invalid method".into());
    }
    let path = params["path"].as_str().unwrap_or("").to_string();
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.chars().any(|c| c.is_control() || c == ' ')
    {
        return Err("ai.http: path must be absolute (/…)".into());
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    match &params["headers"] {
        Value::Array(entries) => {
            for entry in entries {
                let Some((name, value)) =
                    entry
                        .as_array()
                        .and_then(|pair| match (pair.first(), pair.get(1)) {
                            (Some(Value::String(n)), Some(Value::String(v))) => {
                                Some((n.clone(), v.clone()))
                            }
                            _ => None,
                        })
                else {
                    return Err("ai.http: headers must be [name, value] pairs".into());
                };
                let name = name.trim().to_ascii_lowercase();
                if !is_token(&name) {
                    return Err(format!("ai.http: invalid header name `{name}`"));
                }
                if value.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
                    return Err(format!("ai.http: invalid value for header `{name}`"));
                }
                if DROPPED_REQUEST_HEADERS.contains(&name.as_str()) {
                    continue;
                }
                headers.push((name, value));
            }
        }
        Value::Null => {}
        _ => return Err("ai.http: headers must be an array of [name, value]".into()),
    }
    let body = match &params["bodyB64"] {
        Value::Null => Vec::new(),
        Value::String(s) if s.is_empty() => Vec::new(),
        Value::String(s) => crate::host::identity::unb64(s)
            .map_err(|_| "ai.http: bodyB64 is not valid base64".to_string())?,
        _ => return Err("ai.http: bodyB64 must be a string".into()),
    };
    Ok(AiHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Events emitted while the response streams.
#[derive(Debug)]
pub enum AiHttpEvent {
    Head {
        status: u16,
        status_text: String,
        headers: Vec<(String, String)>,
    },
    Chunk(Vec<u8>),
}

/// Incremental body decoder state.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Body {
    /// No body (HEAD, 204, 304, 1xx, `Content-Length: 0`).
    None,
    /// Reading a chunk-size line.
    Size,
    /// `n` bytes remain in the current chunk.
    Data(u64),
    /// Current chunk consumed; expecting its trailing CRLF.
    DataEnd,
    /// Zero chunk seen; draining trailers up to the blank line.
    Trailers,
    Fixed(u64),
    /// Close-delimited: the body ends when the socket does.
    Close,
    Done,
}

/// Incremental decoder over buffered raw bytes. IO-free so the framing
/// rules are unit-testable without sockets.
struct Decoder {
    buf: Vec<u8>,
    body: Body,
    out: Vec<u8>,
    /// Trailer bytes consumed so far (see `MAX_TRAILER_BYTES`).
    trailer_bytes: usize,
}

impl Decoder {
    fn new(body: Body) -> Self {
        Self {
            buf: Vec::new(),
            body,
            out: Vec::new(),
            trailer_bytes: 0,
        }
    }

    fn finished(&self) -> bool {
        matches!(self.body, Body::None | Body::Done)
    }

    /// Drops the first `n` buffered bytes.
    fn consume(&mut self, n: usize) {
        self.buf.drain(..n);
    }

    /// Pops the next line without its terminator (and without a trailing CR).
    fn take_line(&mut self) -> Option<String> {
        let end = self.buf.iter().position(|&b| b == b'\n')?;
        let mut line = String::from_utf8_lossy(&self.buf[..end]).to_string();
        if line.ends_with('\r') {
            line.pop();
        }
        self.consume(end + 1);
        Some(line)
    }

    /// A `what` line that has not ended yet may still arrive; one longer
    /// than any line has a reason to be is refused, since the only
    /// alternative is buffering whatever the serve sends.
    fn bound_line(&self, what: &str) -> Result<(), String> {
        if self.buf.len() > MAX_LINE_BYTES {
            Err(format!("opencode sent an overlong {what} line"))
        } else {
            Ok(())
        }
    }

    fn flush(&mut self, on_event: &mut dyn FnMut(AiHttpEvent) -> bool) -> Result<(), String> {
        if self.out.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.out);
        if !on_event(AiHttpEvent::Chunk(chunk)) {
            return Err("cancelled".into());
        }
        Ok(())
    }

    /// Decodes buffered body bytes into `out`, flushing at most
    /// `MAX_FRAME_BODY` per event so a large buffered response yields
    /// several frames instead of one huge one.
    fn pump(&mut self, on_event: &mut dyn FnMut(AiHttpEvent) -> bool) -> Result<(), String> {
        loop {
            if self.out.len() >= MAX_FRAME_BODY {
                return self.flush(on_event);
            }
            let room = MAX_FRAME_BODY - self.out.len();
            match self.body {
                Body::None | Body::Done => return Ok(()),
                Body::Size => {
                    let Some(line) = self.take_line() else {
                        return self.bound_line("chunk-size");
                    };
                    let size_text = line.split(';').next().unwrap_or("").trim();
                    let Ok(size) = u64::from_str_radix(size_text, 16) else {
                        return Err(format!(
                            "opencode sent a malformed chunk size `{size_text}`"
                        ));
                    };
                    self.body = if size == 0 {
                        Body::Trailers
                    } else {
                        Body::Data(size)
                    };
                }
                Body::Data(remaining) => {
                    if self.buf.is_empty() {
                        return Ok(());
                    }
                    let take = usize::try_from(remaining)
                        .unwrap_or(usize::MAX)
                        .min(self.buf.len())
                        .min(room);
                    self.out.extend_from_slice(&self.buf[..take]);
                    self.consume(take);
                    self.body = if take as u64 == remaining {
                        Body::DataEnd
                    } else {
                        Body::Data(remaining - take as u64)
                    };
                }
                Body::DataEnd => {
                    // Tolerate a bare LF terminator.
                    match self.buf.first() {
                        None => return Ok(()),
                        Some(b'\n') => self.consume(1),
                        Some(b'\r') => {
                            if self.buf.len() < 2 {
                                return Ok(());
                            }
                            self.consume(2);
                        }
                        Some(_) => return Err("opencode sent a malformed chunk terminator".into()),
                    }
                    self.body = Body::Size;
                }
                Body::Trailers => {
                    let Some(line) = self.take_line() else {
                        return self.bound_line("trailer");
                    };
                    self.trailer_bytes += line.len() + 1;
                    if self.trailer_bytes > MAX_TRAILER_BYTES {
                        return Err("opencode sent too many trailer bytes".into());
                    }
                    if line.is_empty() {
                        self.body = Body::Done;
                    }
                }
                Body::Fixed(remaining) => {
                    if self.buf.is_empty() {
                        return Ok(());
                    }
                    let take = usize::try_from(remaining)
                        .unwrap_or(usize::MAX)
                        .min(self.buf.len())
                        .min(room);
                    self.out.extend_from_slice(&self.buf[..take]);
                    self.consume(take);
                    self.body = if take as u64 == remaining {
                        Body::Done
                    } else {
                        Body::Fixed(remaining - take as u64)
                    };
                }
                Body::Close => {
                    if self.buf.is_empty() {
                        return Ok(());
                    }
                    let take = self.buf.len().min(room);
                    self.out.extend_from_slice(&self.buf[..take]);
                    self.consume(take);
                }
            }
        }
    }
}

enum Fill {
    Data,
    Timeout,
    Eof,
}

/// Parsed response head: the `Head` event plus the framing it selects.
struct ResponseHead {
    event: AiHttpEvent,
    body: Body,
    end: usize,
}

/// Parses the response head: status line + headers up to the blank line
/// (CRLF or bare-LF line ends). `method` selects the no-body statuses.
fn parse_head(buf: &[u8], method: &str) -> Option<ResponseHead> {
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2))?;
    let text = String::from_utf8_lossy(&buf[..end]);
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let status_line = lines.next()?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return None;
    }
    let status = parts.next().and_then(|s| s.trim().parse().ok())?;
    let status_text = parts.next().unwrap_or("").trim().to_string();
    let mut chunked = false;
    let mut length: Option<u64> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        } else if name == "content-length" {
            length = value.parse().ok();
        }
        if !DROPPED_RESPONSE_HEADERS.contains(&name.as_str()) {
            headers.push((name, value.to_string()));
        }
    }
    let body = if method == "HEAD" || status == 204 || status == 304 {
        Body::None
    } else if chunked {
        Body::Size
    } else if let Some(n) = length {
        if n == 0 {
            Body::None
        } else {
            Body::Fixed(n)
        }
    } else {
        Body::Close
    };
    Some(ResponseHead {
        event: AiHttpEvent::Head {
            status,
            status_text,
            headers,
        },
        body,
        end,
    })
}

fn check(cancelled: &AtomicBool, allowed: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    if !allowed() {
        return Err("access revoked".into());
    }
    Ok(())
}

/// One step of reading the response head from what is buffered: the
/// final head once it is there, `None` when more bytes are needed.
/// Informational (1xx) responses are discarded — `100 Continue` and
/// `103 Early Hints` are never the answer, the final head follows them —
/// up to `MAX_INFORMATIONAL`, so a serve that only answers 1xx cannot
/// hold the exchange open. IO-free so the rule is unit-testable.
fn next_head(
    dec: &mut Decoder,
    method: &str,
    informational: &mut usize,
) -> Result<Option<AiHttpEvent>, String> {
    loop {
        let Some(head) = parse_head(&dec.buf, method) else {
            return if dec.buf.len() > MAX_HEAD_BYTES {
                Err("opencode response head too large".into())
            } else {
                Ok(None)
            };
        };
        dec.consume(head.end);
        let is_informational = matches!(
            head.event,
            AiHttpEvent::Head { status, .. } if (100..200).contains(&status)
        );
        if !is_informational {
            dec.body = head.body;
            return Ok(Some(head.event));
        }
        *informational += 1;
        if *informational > MAX_INFORMATIONAL {
            return Err("opencode sent only informational responses".into());
        }
    }
}

/// Reads the response head, leaving the decoder ready for its body.
fn read_head(
    stream: &mut TcpStream,
    dec: &mut Decoder,
    method: &str,
    cancelled: &AtomicBool,
    allowed: &dyn Fn() -> bool,
) -> Result<AiHttpEvent, String> {
    let mut informational = 0usize;
    loop {
        check(cancelled, allowed)?;
        if let Some(event) = next_head(dec, method, &mut informational)? {
            return Ok(event);
        }
        match fill(stream, &mut dec.buf) {
            Ok(Fill::Data) => {}
            Ok(Fill::Timeout) => {}
            Ok(Fill::Eof) => return Err("opencode closed the connection without a response".into()),
            Err(e) => return Err(format!("read opencode response: {e}")),
        }
    }
}

fn fill(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<Fill> {
    let mut chunk = [0u8; 64 * 1024];
    let n = match stream.read(&mut chunk) {
        Ok(n) => n,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Fill::Timeout),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(Fill::Timeout),
        Err(e) => return Err(e),
    };
    if n == 0 {
        return Ok(Fill::Eof);
    }
    buf.extend_from_slice(&chunk[..n]);
    Ok(Fill::Data)
}

/// Writes `data`, re-checking cancel and the grant whenever the serve
/// stops draining. A plain blocking write would hold this thread — and
/// ignore a cancel — for as long as the socket buffers stayed full.
fn write_polling(
    stream: &mut TcpStream,
    mut data: &[u8],
    cancelled: &AtomicBool,
    allowed: &dyn Fn() -> bool,
) -> Result<(), String> {
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    while !data.is_empty() {
        check(cancelled, allowed)?;
        match stream.write(data) {
            Ok(0) => return Err("opencode closed the connection mid-request".into()),
            Ok(n) => data = &data[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(format!("write opencode request: {e}")),
        }
    }
    stream
        .flush()
        .map_err(|e| format!("write opencode request: {e}"))
}

/// Performs the proxied request. Starts the managed serve when it is not
/// running, emits `Head` then `Chunk` events as the body decodes, and
/// polls `cancelled` / `allowed` between reads. `on_event` returning
/// `false` (the Client went away) stops the exchange.
pub fn serve(
    registry: &OpenCodeServerRegistry,
    req: &AiHttpRequest,
    cancelled: &AtomicBool,
    allowed: &dyn Fn() -> bool,
    on_event: &mut dyn FnMut(AiHttpEvent) -> bool,
) -> Result<(), String> {
    let state = registry.start();
    if !state.running {
        return Err(state
            .error
            .unwrap_or_else(|| "opencode server did not start".into()));
    }
    let base = state.url.clone().unwrap_or_else(|| {
        state
            .port
            .map(|p| format!("http://127.0.0.1:{p}"))
            .unwrap_or_default()
    });
    let Some(rest) = base.strip_prefix("http://") else {
        return Err(format!("unsupported opencode serve URL: {base}"));
    };
    let hostport = rest.split('/').next().unwrap_or(rest).to_string();
    let addr = hostport
        .to_socket_addrs()
        .map_err(|e| format!("resolve opencode serve: {e}"))?
        .next()
        .ok_or_else(|| format!("cannot resolve {hostport}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("connect opencode serve: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));

    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
        req.method, req.path, hostport
    );
    if let Some(password) = state.password.as_deref().filter(|p| !p.is_empty()) {
        let auth = crate::host::identity::b64(format!("opencode:{password}").as_bytes());
        head.push_str(&format!("Authorization: Basic {auth}\r\n"));
    }
    for (name, value) in &req.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !req.body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", req.body.len()));
    }
    head.push_str("\r\n");
    let mut request = head.into_bytes();
    request.extend_from_slice(&req.body);
    write_polling(&mut stream, &request, cancelled, allowed)?;

    let mut dec = Decoder::new(Body::None);
    let event = read_head(&mut stream, &mut dec, &req.method, cancelled, allowed)?;
    if !on_event(event) {
        return Err("cancelled".into());
    }
    loop {
        check(cancelled, allowed)?;
        dec.pump(on_event)?;
        // Decoded body goes out with the read that produced it. A
        // streaming response is many small events; holding them until
        // they fill a frame would deliver an SSE stream only once it
        // had ended.
        dec.flush(on_event)?;
        if dec.finished() {
            return Ok(());
        }
        match fill(&mut stream, &mut dec.buf) {
            Ok(Fill::Data) => {}
            Ok(Fill::Timeout) => {}
            Ok(Fill::Eof) => {
                // Close-delimited bodies end at EOF; a framed body cut
                // short means the serve died mid-response.
                if dec.body != Body::Close {
                    return Err("opencode connection closed mid-response".into());
                }
                dec.body = Body::Done;
            }
            Err(e) => {
                // A reset after the payload is a normal close for
                // close-delimited streams.
                if dec.body != Body::Close {
                    return Err(format!("read opencode response: {e}"));
                }
                dec.body = Body::Done;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::Arc;

    /// Feeds `raw` to the decoder in one piece and returns the decoded
    /// body. Fails when the decoder still wants input afterwards.
    fn decode(body: Body, raw: &[u8]) -> Result<Vec<u8>, String> {
        let mut dec = Decoder::new(body);
        dec.buf = raw.to_vec();
        let mut out = Vec::new();
        let mut sink = |e: AiHttpEvent| {
            if let AiHttpEvent::Chunk(c) = e {
                out.extend_from_slice(&c);
            }
            true
        };
        dec.pump(&mut sink)?;
        if !dec.finished() {
            return Err(format!("decoder wants more input (state {:?})", dec.body));
        }
        dec.flush(&mut sink)?;
        Ok(out)
    }

    #[test]
    fn chunked_body_decodes_including_extensions_and_trailers() {
        let raw = b"5;x=1\r\nhello\r\n6\r\n world\r\n0\r\nx-trailer: 1\r\n\r\n";
        assert_eq!(decode(Body::Size, raw).unwrap(), b"hello world");
    }

    #[test]
    fn chunked_body_tolerates_lf_only_framing() {
        let raw = b"5\nhello\n0\n\n";
        assert_eq!(decode(Body::Size, raw).unwrap(), b"hello");
    }

    #[test]
    fn chunked_body_rejects_a_bad_terminator() {
        let raw = b"5\r\nhelloXX0\r\n\r\n";
        assert!(decode(Body::Size, raw).is_err());
    }

    #[test]
    fn fixed_body_decodes() {
        assert_eq!(
            decode(Body::Fixed(11), b"hello world").unwrap(),
            b"hello world"
        );
    }

    #[test]
    fn fixed_body_truncated_is_not_reported_done() {
        assert!(decode(Body::Fixed(11), b"hello").is_err());
    }

    #[test]
    fn large_body_splits_into_bounded_frames() {
        let raw = vec![b'x'; MAX_FRAME_BODY * 2 + 10];
        let mut dec = Decoder::new(Body::Fixed(raw.len() as u64));
        dec.buf = raw.clone();
        let mut sizes = Vec::new();
        let mut sink = |e: AiHttpEvent| {
            if let AiHttpEvent::Chunk(c) = e {
                sizes.push(c.len());
            }
            true
        };
        while !dec.finished() {
            dec.pump(&mut sink).unwrap();
            if !dec.buf.is_empty() || dec.out.is_empty() {
                dec.flush(&mut sink).unwrap();
            }
        }
        dec.flush(&mut sink).unwrap();
        assert_eq!(sizes, vec![MAX_FRAME_BODY, MAX_FRAME_BODY, 10]);
    }

    #[test]
    fn parse_request_drops_hop_by_hop_and_credentials() {
        let params = serde_json::json!({
            "streamKind": "ai.http",
            "method": "post",
            "path": "/api/session?x=1",
            "headers": [["content-type", "application/json"], ["Authorization", "Basic x"], ["Host", "evil"], ["Accept-Encoding", "gzip"]],
            "bodyB64": crate::host::identity::b64(b"{\"a\":1}"),
        });
        let req = parse_request(&params).unwrap();
        assert_eq!(req.method, "POST");
        let names: Vec<&str> = req.headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["content-type"]);
        assert_eq!(req.body, b"{\"a\":1}");
    }

    #[test]
    fn parse_request_rejects_injection() {
        let bad_path = serde_json::json!({"method": "GET", "path": "/x HTTP/1.1\r\nHost: a"});
        assert!(parse_request(&bad_path).is_err());
        let bad_header =
            serde_json::json!({"method": "GET", "path": "/x", "headers": [["a", "b\r\nc: d"]]});
        assert!(parse_request(&bad_header).is_err());
        let relative = serde_json::json!({"method": "GET", "path": "evil.com/x"});
        assert!(parse_request(&relative).is_err());
        let bad_method = serde_json::json!({"method": "GET /x", "path": "/x"});
        assert!(parse_request(&bad_method).is_err());
    }

    #[test]
    fn parse_head_selects_chunked_over_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nContent-Length: 99\r\n\r\n";
        let head = parse_head(raw, "GET").unwrap();
        assert_eq!(head.end, raw.len());
        assert_eq!(head.body, Body::Size);
        match head.event {
            AiHttpEvent::Head {
                status,
                status_text,
                headers,
            } => {
                assert_eq!((status, status_text.as_str()), (200, "OK"));
                let names: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
                assert_eq!(names, vec!["content-type"]);
            }
            _ => panic!("expected head"),
        }
    }

    #[test]
    fn parse_head_no_body_statuses() {
        let head = parse_head(b"HTTP/1.1 204 No Content\r\n\r\n", "GET").unwrap();
        assert_eq!(head.body, Body::None);
        let head = parse_head(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n", "HEAD").unwrap();
        assert_eq!(head.body, Body::None);
        let head = parse_head(b"HTTP/1.1 200 OK\r\n\r\n", "GET").unwrap();
        assert_eq!(head.body, Body::Close);
    }

    #[test]
    fn parse_head_accepts_lf_only_servers() {
        let raw = b"HTTP/1.1 404 Not Found\nX: 1\n\nbody";
        let head = parse_head(raw, "GET").unwrap();
        assert_eq!(head.end, raw.len() - 4);
    }

    #[test]
    fn parse_head_waits_for_the_blank_line() {
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nX: 1\r\n", "GET").is_none());
    }

    #[test]
    fn informational_responses_are_skipped_before_the_final_head() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </x>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let mut dec = Decoder::new(Body::None);
        dec.buf = raw.to_vec();
        let mut informational = 0usize;
        let event = next_head(&mut dec, "POST", &mut informational)
            .unwrap()
            .expect("final head");
        match event {
            AiHttpEvent::Head { status, .. } => assert_eq!(status, 200),
            _ => panic!("expected head"),
        }
        assert_eq!(informational, 2);
        assert_eq!(dec.body, Body::Fixed(2));
        assert_eq!(dec.buf, b"ok");
    }

    #[test]
    fn a_serve_that_only_answers_1xx_ends_the_exchange() {
        let mut raw = Vec::new();
        for _ in 0..=MAX_INFORMATIONAL {
            raw.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        let mut dec = Decoder::new(Body::None);
        dec.buf = raw;
        let mut informational = 0usize;
        let err = next_head(&mut dec, "POST", &mut informational).unwrap_err();
        assert!(err.contains("informational"), "{err}");
    }

    #[test]
    fn a_chunk_size_line_is_bounded() {
        // Short and unfinished: the rest may still be coming.
        let mut dec = Decoder::new(Body::Size);
        dec.buf = vec![b'f'; MAX_LINE_BYTES];
        assert!(dec.pump(&mut |_| true).is_ok());
        // Longer than any size line has a reason to be.
        dec.buf.push(b'f');
        let err = dec.pump(&mut |_| true).unwrap_err();
        assert!(err.contains("overlong chunk-size"), "{err}");
    }

    #[test]
    fn an_endless_trailer_section_is_refused() {
        let name = "x-trailer: y";
        let mut raw = b"0\r\n".to_vec();
        raw.extend_from_slice(
            format!("{name}\r\n")
                .repeat(MAX_TRAILER_BYTES / name.len() + 2)
                .as_bytes(),
        );
        let err = decode(Body::Size, &raw).unwrap_err();
        assert!(err.contains("trailer bytes"), "{err}");
    }

    /// One connection of a stand-in opencode serve on a thread: sends
    /// `first`, then `rest` once the test signals on `go`, then closes.
    /// Returns the base URL.
    #[cfg(unix)]
    fn serve_in_two_parts(
        first: &'static [u8],
        rest: &'static [u8],
    ) -> (String, std::sync::mpsc::Sender<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = socket.read(&mut buf);
            let _ = socket.write_all(first);
            let _ = go_rx.recv_timeout(Duration::from_secs(5));
            let _ = socket.write_all(rest);
        });
        (url, go_tx)
    }

    /// A registry with a live child, so `start` reports the running
    /// state an attached server needs.
    #[cfg(unix)]
    fn attached(url: String) -> OpenCodeServerRegistry {
        let registry = OpenCodeServerRegistry::default();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        registry.attach_for_tests(child, url, None);
        registry
    }

    #[cfg(unix)]
    #[test]
    fn small_events_are_not_held_for_a_full_frame() {
        let (url, go) = serve_in_two_parts(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\nf\r\ndata: {\"n\":1}\n\n\r\n",
            b"f\r\ndata: {\"n\":2}\n\n\r\n0\r\n\r\n",
        );
        let registry = attached(url);
        let req =
            parse_request(&serde_json::json!({"method": "GET", "path": "/api/event"})).unwrap();
        let (events, seen) = std::sync::mpsc::channel();
        let exchange = std::thread::spawn(move || {
            serve(
                &registry,
                &req,
                &AtomicBool::new(false),
                &|| true,
                &mut |event| {
                    let body = match event {
                        AiHttpEvent::Chunk(bytes) => String::from_utf8(bytes).unwrap(),
                        AiHttpEvent::Head { .. } => String::new(),
                    };
                    events.send(body).unwrap();
                    true
                },
            )
        });
        assert_eq!(seen.recv_timeout(Duration::from_secs(5)).unwrap(), "");
        // The first event leaves while the serve is still holding the
        // second one back.
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(3))
                .expect("first event held back"),
            "data: {\"n\":1}\n\n"
        );
        go.send(()).unwrap();
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            "data: {\"n\":2}\n\n"
        );
        assert!(exchange.join().unwrap().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_cancel_ends_an_exchange_the_serve_is_holding_open() {
        let (url, _go) = serve_in_two_parts(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"",
        );
        let registry = attached(url);
        let req =
            parse_request(&serde_json::json!({"method": "GET", "path": "/api/event"})).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (events, seen) = std::sync::mpsc::channel();
        let token = cancelled.clone();
        let exchange = std::thread::spawn(move || {
            serve(&registry, &req, &token, &|| true, &mut |_event| {
                events.send(()).unwrap();
                true
            })
        });
        // The head arrived; the body never will.
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        cancelled.store(true, Ordering::Relaxed);
        let outcome = exchange.join().unwrap();
        assert_eq!(outcome.unwrap_err(), "cancelled");
    }
}
