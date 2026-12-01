//! The Claude link: the Messages API over our own HTTPS, streamed with SSE.
//!
//! History is append-only: assistant turns are stored as the exact content
//! blocks the API streamed (thinking blocks with their signatures included),
//! which is what the current models require when a conversation is replayed.

use crate::https::{self, Https};
use crate::netclient::{Net, NetEvent};
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use web::json::{self, Value};

pub const MODEL: &str = "claude-opus-5-5";
const API_VERSION: &str = "2026-10-21";
const BETAS: &str = "server-side-fallback-2026-07-01";

const SYSTEM: &str = "You are Claude, running as the shell of Atrium, an experimental Claude-first operating system. \
Everything on screen, from the bootloader to the TLS stack carrying this conversation, was written from scratch. \
The display renders plain text in a monospace font, so answer in short plain paragraphs: no Markdown headings, \
tables or code fences. Keep replies brief unless asked for detail.";

pub enum ClaudeEvent {
    LinkReady { suite: &'static str, ms: u64 },
    Started,
    Text(String),
    /// `user` and `assistant` are the exact API messages of the turn.
    Done { stop_reason: String, output_tokens: i64, text: String, user: Value, assistant: Value },
    Error(String),
}

struct Stream {
    response: web::Response,
    sse: web::Sse,
    blocks: Vec<Value>,
    /// Streamed tool inputs (input_json_delta), by block index.
    partial: Vec<String>,
    error_body: Vec<u8>,
    stop_reason: String,
    output_tokens: i64,
    text: String,
}

pub struct Claude {
    pub https: Https,
    key: String,
    system: String,
    tools: Option<Value>,
    history: Vec<Value>,
    waiting: VecDeque<()>,
    inflight: Option<Stream>,
}

impl Claude {
    pub fn new(https: Https, key: Option<&str>) -> Claude {
        // Without a key we send a placeholder: a credential-injecting egress
        // proxy can substitute the real one, so the guest never holds it.
        let key = key.map(|k| k.trim().to_string()).unwrap_or_else(|| String::from("atrium-placeholder"));
        Claude { https, key, system: String::from(SYSTEM), tools: None, history: Vec::new(), waiting: VecDeque::new(), inflight: None }
    }

    /// Sets the system prompt and tools for the next requests.
    pub fn set_context(&mut self, system: String, tools: Option<Value>) {
        self.system = system;
        self.tools = tools;
    }

    /// Restores a conversation saved in the Vault (append-only, unchanged).
    pub fn restore(&mut self, messages: Vec<Value>) {
        self.history = messages;
    }

    pub fn has_real_key(&self) -> bool {
        self.key != "atrium-placeholder"
    }

    /// Opens the TLS connection ahead of time (the warm link).
    pub fn warm(&mut self, net: &mut Net) {
        if self.https.is_idle() {
            self.https.open(net);
        }
    }

    pub fn busy(&self) -> bool {
        self.inflight.is_some() || !self.waiting.is_empty()
    }

    pub fn ask(&mut self, net: &mut Net, text: &str) {
        self.say(net, text.into());
    }

    /// Answers tool calls: `results` are tool_result content blocks.
    pub fn continue_with(&mut self, net: &mut Net, results: Vec<Value>) {
        self.say(net, Value::Array(results));
    }

    fn say(&mut self, net: &mut Net, content: Value) {
        self.history.push(Value::obj(vec![("role", "user".into()), ("content", content)]));
        if self.https.is_ready() && self.inflight.is_none() {
            self.send(net);
        } else {
            self.waiting.push_back(());
            self.warm(net);
        }
    }

    fn send(&mut self, net: &mut Net) {
        let mut fields = vec![
            ("model", MODEL.into()),
            ("max_tokens", Value::int(8192)),
            ("stream", Value::Bool(true)),
            ("system", self.system.as_str().into()),
            ("output_config", Value::obj(vec![("effort", "low".into())])),
            ("fallbacks", "default".into()),
        ];
        if let Some(t) = &self.tools {
            fields.push(("tools", t.clone()));
        }
        fields.push(("messages", Value::Array(self.history.clone())));
        let body = Value::obj(fields).to_json();
        let host = self.https.host.clone();
        let req = web::request(
            "POST",
            &host,
            "/v1/messages",
            &[
                ("x-api-key", &self.key),
                ("anthropic-version", API_VERSION),
                ("anthropic-beta", BETAS),
                ("content-type", "application/json"),
                ("accept", "text/event-stream"),
                ("user-agent", "atrium/0.1 (M0 Spark)"),
            ],
            body.as_bytes(),
        );
        self.inflight = Some(Stream {
            response: web::Response::new(),
            sse: web::Sse::default(),
            blocks: Vec::new(),
            partial: Vec::new(),
            error_body: Vec::new(),
            stop_reason: String::new(),
            output_tokens: 0,
            text: String::new(),
        });
        if let Err(e) = self.https.send(net, &req) {
            self.inflight = None;
            self.history.pop();
            rt::println!("conductor: send failed: {e}");
        }
    }

    pub fn on_net(&mut self, net: &mut Net, ev: &NetEvent) -> Vec<ClaudeEvent> {
        let mut out = Vec::new();
        for e in self.https.on_net(net, ev) {
            match e {
                https::Event::Ready => {
                    out.push(ClaudeEvent::LinkReady {
                        suite: self.https.suite.unwrap_or("?"),
                        ms: self.https.handshake_ms,
                    });
                    if self.waiting.pop_front().is_some() && self.inflight.is_none() {
                        self.send(net);
                    }
                }
                https::Event::Data(d) => self.on_data(net, &d, &mut out),
                https::Event::Closed(err) => {
                    if self.inflight.take().is_some() || !self.waiting.is_empty() {
                        self.waiting.clear();
                        self.history.pop();
                        let why = err.unwrap_or_else(|| String::from("the connection closed"));
                        out.push(ClaudeEvent::Error(alloc::format!("Lost the link to Claude: {why}")));
                    }
                }
            }
        }
        out
    }

    fn on_data(&mut self, net: &mut Net, data: &[u8], out: &mut Vec<ClaudeEvent>) {
        let Some(stream) = self.inflight.as_mut() else { return };
        let events = match stream.response.feed(data) {
            Ok(ev) => ev,
            Err(e) => {
                self.inflight = None;
                self.history.pop();
                self.https.close(net);
                out.push(ClaudeEvent::Error(alloc::format!("Bad HTTP response: {e:?}")));
                return;
            }
        };
        for ev in events {
            let stream = self.inflight.as_mut().unwrap();
            match ev {
                web::HttpEvent::Head => {
                    if stream.response.status == 200 {
                        out.push(ClaudeEvent::Started);
                    }
                }
                web::HttpEvent::Body(b) if stream.response.status == 200 => {
                    for sse in stream.sse.feed(&b) {
                        if let Some(e) = handle_sse(stream, &sse) {
                            out.push(e);
                        }
                    }
                }
                web::HttpEvent::Body(b) => stream.error_body.extend_from_slice(&b),
                web::HttpEvent::Done => {
                    let stream = self.inflight.take().unwrap();
                    let keep = stream.response.keep_alive();
                    if stream.response.status == 200 {
                        let assistant = Value::obj(vec![("role", "assistant".into()), ("content", Value::Array(stream.blocks))]);
                        let user = self.history.last().cloned().unwrap_or(Value::Null);
                        self.history.push(assistant.clone());
                        out.push(ClaudeEvent::Done {
                            stop_reason: stream.stop_reason,
                            output_tokens: stream.output_tokens,
                            text: stream.text,
                            user,
                            assistant,
                        });
                    } else {
                        self.history.pop();
                        let body = String::from_utf8_lossy(&stream.error_body).into_owned();
                        let msg = json::parse(&body)
                            .ok()
                            .and_then(|v| v.path(&["error", "message"]).and_then(Value::as_str).map(String::from))
                            .unwrap_or(body);
                        out.push(ClaudeEvent::Error(alloc::format!("API error {}: {msg}", stream.response.status)));
                    }
                    if !keep {
                        self.https.close(net);
                    }
                    if self.waiting.pop_front().is_some() {
                        if self.https.is_ready() {
                            self.send(net);
                        } else {
                            self.waiting.push_front(());
                            self.warm(net);
                        }
                    }
                    return;
                }
            }
        }
    }
}

fn handle_sse(s: &mut Stream, ev: &web::SseEvent) -> Option<ClaudeEvent> {
    let data = json::parse(&ev.data).ok()?;
    match data.str("type")? {
        "content_block_start" => {
            let index = data.get("index")?.as_i64()? as usize;
            let block = data.get("content_block")?.clone();
            if s.blocks.len() <= index {
                s.blocks.resize(index + 1, Value::Null);
                s.partial.resize(index + 1, String::new());
            }
            s.blocks[index] = block;
            None
        }
        "content_block_stop" => {
            let index = data.get("index")?.as_i64()? as usize;
            let block = s.blocks.get_mut(index)?;
            if block.str("type") == Some("tool_use") {
                let raw = s.partial.get(index).map(String::as_str).unwrap_or("");
                let input = if raw.trim().is_empty() { Value::Object(Vec::new()) } else { json::parse(raw).unwrap_or(Value::Object(Vec::new())) };
                block.set("input", input);
            }
            None
        }
        "content_block_delta" => {
            let index = data.get("index")?.as_i64()? as usize;
            let delta = data.get("delta")?;
            let block = s.blocks.get_mut(index)?;
            match delta.str("type")? {
                "text_delta" => {
                    let t = delta.str("text")?;
                    block.append_str("text", t);
                    s.text.push_str(t);
                    Some(ClaudeEvent::Text(t.to_string()))
                }
                "thinking_delta" => {
                    block.append_str("thinking", delta.str("thinking")?);
                    None
                }
                "signature_delta" => {
                    block.append_str("signature", delta.str("signature")?);
                    None
                }
                "input_json_delta" => {
                    s.partial.get_mut(index)?.push_str(delta.str("partial_json")?);
                    None
                }
                _ => None,
            }
        }
        "message_delta" => {
            if let Some(r) = data.path(&["delta", "stop_reason"]).and_then(Value::as_str) {
                s.stop_reason = r.to_string();
            }
            if let Some(n) = data.path(&["usage", "output_tokens"]).and_then(Value::as_i64) {
                s.output_tokens = n;
            }
            None
        }
        "error" => Some(ClaudeEvent::Error(
            data.path(&["error", "message"]).and_then(Value::as_str).unwrap_or("stream error").to_string(),
        )),
        _ => None,
    }
}
