//! Web plumbing for the conductor: JSON, an incremental HTTP/1.1 response
//! parser (RFC 9112, including chunked transfer coding) and a Server-Sent
//! Events parser (WHATWG HTML §9.2). All sans-IO and host-tested.
#![no_std]

extern crate alloc;

pub mod json;

use alloc::string::String;
use alloc::vec::Vec;

/// Serializes an HTTP/1.1 request.
pub fn request(method: &str, host: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut r = String::with_capacity(256);
    r.push_str(method);
    r.push(' ');
    r.push_str(path);
    r.push_str(" HTTP/1.1\r\nHost: ");
    r.push_str(host);
    r.push_str("\r\n");
    for (k, v) in headers {
        r.push_str(k);
        r.push_str(": ");
        r.push_str(v);
        r.push_str("\r\n");
    }
    if !body.is_empty() || method == "POST" {
        r.push_str(&alloc::format!("Content-Length: {}\r\n", body.len()));
    }
    r.push_str("\r\n");
    let mut out = r.into_bytes();
    out.extend_from_slice(body);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Body {
    Chunked,
    Length(usize),
    UntilClose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Head,
    ChunkSize,
    ChunkData(usize),
    ChunkDataEnd,
    Trailers,
    Fixed(usize),
    UntilClose,
    Done,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HttpError {
    BadStatusLine,
    BadHeader,
    BadChunk,
    TooLarge,
}

/// Incremental HTTP/1.1 response parser. Feed it bytes; it reports the head
/// once and then streams body bytes as they arrive.
pub struct Response {
    phase: Phase,
    buf: Vec<u8>,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body_kind: Body,
}

pub enum HttpEvent {
    Head,
    Body(Vec<u8>),
    Done,
}

impl Default for Response {
    fn default() -> Self {
        Self::new()
    }
}

impl Response {
    pub fn new() -> Self {
        Response { phase: Phase::Head, buf: Vec::new(), status: 0, headers: Vec::new(), body_kind: Body::UntilClose }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// Whether the connection can carry another request afterwards.
    pub fn keep_alive(&self) -> bool {
        self.body_kind != Body::UntilClose && !self.header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"))
    }

    fn take_line(&mut self) -> Option<Vec<u8>> {
        let pos = self.buf.windows(2).position(|w| w == b"\r\n")?;
        let line = self.buf[..pos].to_vec();
        self.buf.drain(..pos + 2);
        Some(line)
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<HttpEvent>, HttpError> {
        self.buf.extend_from_slice(data);
        let mut events = Vec::new();
        loop {
            match self.phase {
                Phase::Head => {
                    let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        if self.buf.len() > 64 * 1024 {
                            return Err(HttpError::TooLarge);
                        }
                        return Ok(events);
                    };
                    let head: Vec<u8> = self.buf.drain(..end + 4).collect();
                    let text = core::str::from_utf8(&head[..end]).map_err(|_| HttpError::BadHeader)?;
                    let mut lines = text.split("\r\n");
                    let status_line = lines.next().ok_or(HttpError::BadStatusLine)?;
                    let mut parts = status_line.splitn(3, ' ');
                    if !parts.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
                        return Err(HttpError::BadStatusLine);
                    }
                    self.status = parts.next().and_then(|s| s.parse().ok()).ok_or(HttpError::BadStatusLine)?;
                    for line in lines {
                        let (k, v) = line.split_once(':').ok_or(HttpError::BadHeader)?;
                        self.headers.push((String::from(k.trim()), String::from(v.trim())));
                    }
                    self.body_kind = if self.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
                        Body::Chunked
                    } else if let Some(n) = self.header("content-length") {
                        Body::Length(n.parse().map_err(|_| HttpError::BadHeader)?)
                    } else if self.status == 204 || self.status == 304 {
                        Body::Length(0)
                    } else {
                        Body::UntilClose
                    };
                    events.push(HttpEvent::Head);
                    self.phase = match self.body_kind {
                        Body::Chunked => Phase::ChunkSize,
                        Body::Length(0) => {
                            events.push(HttpEvent::Done);
                            Phase::Done
                        }
                        Body::Length(n) => Phase::Fixed(n),
                        Body::UntilClose => Phase::UntilClose,
                    };
                }
                Phase::ChunkSize => {
                    let Some(line) = self.take_line() else { return Ok(events) };
                    let text = core::str::from_utf8(&line).map_err(|_| HttpError::BadChunk)?;
                    let hex = text.split(';').next().unwrap_or("").trim();
                    let size = usize::from_str_radix(hex, 16).map_err(|_| HttpError::BadChunk)?;
                    self.phase = if size == 0 { Phase::Trailers } else { Phase::ChunkData(size) };
                }
                Phase::ChunkData(left) => {
                    if self.buf.is_empty() {
                        return Ok(events);
                    }
                    let n = left.min(self.buf.len());
                    events.push(HttpEvent::Body(self.buf.drain(..n).collect()));
                    self.phase = if n == left { Phase::ChunkDataEnd } else { Phase::ChunkData(left - n) };
                }
                Phase::ChunkDataEnd => {
                    if self.buf.len() < 2 {
                        return Ok(events);
                    }
                    if &self.buf[..2] != b"\r\n" {
                        return Err(HttpError::BadChunk);
                    }
                    self.buf.drain(..2);
                    self.phase = Phase::ChunkSize;
                }
                Phase::Trailers => {
                    let Some(line) = self.take_line() else { return Ok(events) };
                    if line.is_empty() {
                        events.push(HttpEvent::Done);
                        self.phase = Phase::Done;
                    }
                }
                Phase::Fixed(left) => {
                    if self.buf.is_empty() {
                        return Ok(events);
                    }
                    let n = left.min(self.buf.len());
                    events.push(HttpEvent::Body(self.buf.drain(..n).collect()));
                    if n == left {
                        events.push(HttpEvent::Done);
                        self.phase = Phase::Done;
                    } else {
                        self.phase = Phase::Fixed(left - n);
                    }
                }
                Phase::UntilClose => {
                    if !self.buf.is_empty() {
                        events.push(HttpEvent::Body(core::mem::take(&mut self.buf)));
                    }
                    return Ok(events);
                }
                Phase::Done => return Ok(events),
            }
        }
    }

    /// The connection closed: finishes a read-until-close body.
    pub fn on_close(&mut self) -> bool {
        if self.phase == Phase::UntilClose {
            self.phase = Phase::Done;
            true
        } else {
            self.phase == Phase::Done
        }
    }
}

/// One Server-Sent Event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Incremental SSE parser.
#[derive(Default)]
pub struct Sse {
    buf: Vec<u8>,
    event: String,
    data: String,
    has_data: bool,
}

impl Sse {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            let Some(pos) = self.buf.iter().position(|&b| b == b'\n') else { return out };
            let mut line: Vec<u8> = self.buf.drain(..pos + 1).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if line.is_empty() {
                if self.has_data {
                    out.push(SseEvent {
                        event: if self.event.is_empty() { String::from("message") } else { core::mem::take(&mut self.event) },
                        data: core::mem::take(&mut self.data),
                    });
                }
                self.event.clear();
                self.data.clear();
                self.has_data = false;
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event = String::from(value),
                "data" => {
                    if self.has_data {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                    self.has_data = true;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use json::Value;

    #[test]
    fn json_roundtrip_and_escapes() {
        let text = r#"{"a":[1,-2.5e3,true,null,"x\"y\\z\né😀"],"b":{"c":""}}"#;
        let v = json::parse(text).unwrap();
        assert_eq!(v.path(&["b", "c"]).and_then(Value::as_str), Some(""));
        let Value::Array(a) = v.get("a").unwrap() else { panic!() };
        assert_eq!(a[0].as_i64(), Some(1));
        assert_eq!(a[4].as_str(), Some("x\"y\\z\né😀"));
        let again = json::parse(&v.to_json()).unwrap();
        assert_eq!(again, v);
        assert!(json::parse("{\"a\":}").is_err());
        assert!(json::parse("[1,]").is_err());
        assert!(json::parse("\"\u{1}\"").is_err());
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(json::parse(&deep).is_err());
    }

    #[test]
    fn chunked_streaming_response() {
        let mut r = Response::new();
        let wire = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n7;ext=1\r\n, world\r\n0\r\n\r\n";
        let mut body = Vec::new();
        let mut done = false;
        // Feed one byte at a time to exercise every partial state.
        for b in wire.iter() {
            for e in r.feed(&[*b]).unwrap() {
                match e {
                    HttpEvent::Body(d) => body.extend_from_slice(&d),
                    HttpEvent::Done => done = true,
                    HttpEvent::Head => assert_eq!(r.status, 200),
                }
            }
        }
        assert!(done);
        assert_eq!(body, b"hello, world");
        assert!(r.keep_alive());
        assert_eq!(r.header("content-type"), Some("text/event-stream"));
    }

    #[test]
    fn content_length_response() {
        let mut r = Response::new();
        let ev = r.feed(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\n\r\nnope").unwrap();
        assert_eq!(r.status, 401);
        assert!(matches!(ev.last(), Some(HttpEvent::Done)));
    }

    #[test]
    fn sse_parsing() {
        let mut s = Sse::default();
        let mut events = s.feed(b"event: message_start\ndata: {\"a\":1}\n\n: comment\nevent: ping\r\ndata: {}\r\n");
        events.extend(s.feed(b"\r\ndata: line1\ndata: line2\n\n"));
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], SseEvent { event: "message_start".into(), data: "{\"a\":1}".into() });
        assert_eq!(events[1].event, "ping");
        assert_eq!(events[2], SseEvent { event: "message".into(), data: "line1\nline2".into() });
    }
}
