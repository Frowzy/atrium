//! conductor: the Claude runtime. In M0 it owns the conversation, edits the
//! Prompt from keyboard events, keeps a warm TLS link to the Claude API, and
//! streams Claude's answers into the frame through glass.
#![no_std]
#![no_main]

extern crate alloc;

mod claude;
mod https;
mod netclient;
mod prompt;
mod ui;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use claude::{Claude, ClaudeEvent};
use rt::proto::{Reader, input};
use rt::{Bootstrap, Error, println};
use ui::{Speaker, Ui};

rt::entry!(main);

const API_HOST: &str = "api.anthropic.com";

struct Conductor {
    ui: Ui,
    prompt: prompt::Prompt,
    net: Option<netclient::Net>,
    link: Option<String>,
    claude: Claude,
    link_status: String,
    asked_at: u64,
}

fn parse_ip(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in out.iter_mut() {
        *o = parts.next()?.parse().ok()?;
    }
    Some(out)
}

fn main(mut boot: Bootstrap) {
    let ui = Ui::new(boot.take("ui").expect("no ui channel"));
    let input = boot.take("input").expect("no input channel");

    let labels = [("cpus", "CPUs"), ("memory", "Memory"), ("display", "Display"), ("firmware", "Firmware"), ("boot", "Boot")];
    let rows: Vec<(String, String)> = labels
        .iter()
        .filter_map(|(k, label)| Some((String::from(*label), String::from(boot.config_str(&format!("sys.{k}"))?))))
        .collect();
    ui.card(0, "Keel", &rows);

    let net = boot.take("net").map(netclient::Net::new);
    let roots = Arc::new(x509::RootStore::from_pem(boot.config_str("tls.roots").unwrap_or("")));
    let host = String::from(boot.config_str("api.host").unwrap_or(API_HOST).trim());
    // Dev builds may point the link at a mock server: "a.b.c.d:port".
    let addr = boot.config_str("api.addr").and_then(|a| a.trim().split_once(':').map(|(i, p)| (parse_ip(i), p.parse().ok())));
    let port = addr.and_then(|(_, p)| p).unwrap_or(443);
    let mut https = https::Https::new(&host, port, roots.clone());
    https.addr = addr.and_then(|(ip, _)| ip);
    let claude = Claude::new(https, boot.config_str("api.key"));
    println!(
        "conductor: {} trusted TLS roots; Claude endpoint {host}:{port}; API key {}",
        roots.len(),
        if claude.has_real_key() { "provided" } else { "not provided (placeholder)" }
    );

    ui.add(
        Speaker::Claude,
        "Hi, I'm Claude. This is Atrium M0 “Spark”: every pixel here was drawn by code written from scratch, \
         from the bootloader up — and so were the network stack and the TLS that carry this conversation.",
    );
    let mut c = Conductor {
        ui,
        prompt: prompt::Prompt::default(),
        net,
        link: None,
        claude,
        link_status: String::from("link: offline"),
        asked_at: 0,
    };
    c.ui.prompt(&c.prompt);
    c.update_seal();
    println!("conductor: ready");

    let mut handles = alloc::vec![input];
    if let Some(n) = &c.net {
        handles.push(n.ch);
    }
    loop {
        let which = match rt::wait(&handles, None) {
            Ok(i) => i,
            Err(e) => {
                println!("conductor: wait failed: {e:?}");
                return;
            }
        };
        loop {
            match rt::try_recv(handles[which]) {
                Ok((data, _)) if which == 0 => c.on_input(&data),
                Ok((data, _)) => {
                    if let Some(ev) = netclient::decode(&data) {
                        c.on_net(ev);
                    }
                }
                Err(Error::ShouldWait) => break,
                Err(e) => {
                    println!("conductor: channel {which} closed ({e:?})");
                    return;
                }
            }
        }
    }
}

impl Conductor {
    fn update_seal(&self) {
        let network = match (&self.net, &self.link) {
            (None, _) => String::from("network: none"),
            (Some(_), None) => String::from("network: connecting…"),
            (Some(_), Some(addr)) => format!("network: {addr}"),
        };
        let grants = format!("Claude may: read this conversation · {network} · {}", self.link_status);
        let status = if self.claude.busy() { "1 request ⟳" } else { "0 tasks" };
        self.ui.seal(&grants, status);
    }

    fn on_net(&mut self, ev: netclient::NetEvent) {
        if let netclient::NetEvent::LinkUp(text) = &ev {
            println!("conductor: network up ({text})");
            self.link = Some(text.clone());
            if let Some(net) = self.net.as_mut() {
                self.claude.warm(net);
                self.link_status = String::from("link: connecting");
            }
            self.update_seal();
            return;
        }
        let Some(net) = self.net.as_mut() else { return };
        for e in self.claude.on_net(net, &ev) {
            match e {
                ClaudeEvent::LinkReady { suite, ms } => {
                    println!("conductor: Claude link ready (TLS 1.3, {suite}, handshake {ms} ms)");
                    self.link_status = String::from("link: TLS 1.3");
                    self.update_seal();
                }
                ClaudeEvent::Started => {
                    println!("conductor: response streaming ({} ms to first byte)", (rt::now_us() - self.asked_at) / 1000);
                }
                ClaudeEvent::Text(t) => self.ui.append(&t),
                ClaudeEvent::Done { stop_reason, output_tokens, text } => {
                    self.ui.streaming(false);
                    if stop_reason == "refusal" {
                        self.ui.add(Speaker::System, "Claude declined this request.");
                    }
                    let preview: String = text.chars().take(160).collect();
                    println!(
                        "conductor: claude replied ({output_tokens} tokens, {stop_reason}, {} ms): {preview}",
                        (rt::now_us() - self.asked_at) / 1000
                    );
                    self.update_seal();
                }
                ClaudeEvent::Error(msg) => {
                    println!("conductor: claude error: {msg}");
                    self.ui.streaming(false);
                    self.ui.set_last(&format!("(no answer — {msg})"));
                    self.update_seal();
                }
            }
        }
    }

    fn on_input(&mut self, data: &[u8]) {
        let Some(r) = Reader::new(data) else { return };
        match r.kind {
            input::TEXT => {
                for ch in r.str(input::CHAR).unwrap_or("").chars() {
                    self.prompt.insert(ch);
                }
                self.ui.prompt(&self.prompt);
            }
            input::KEY if r.u32(input::PRESSED).unwrap_or(0) != 0 => {
                let code = r.u32(input::CODE).unwrap_or(0) as u16;
                let changed = match code {
                    input::KEY_ENTER => {
                        self.submit();
                        true
                    }
                    input::KEY_BACKSPACE => self.prompt.backspace(),
                    input::KEY_DELETE => self.prompt.delete(),
                    input::KEY_LEFT => self.prompt.left(),
                    input::KEY_RIGHT => self.prompt.right(),
                    input::KEY_HOME => self.prompt.home(),
                    input::KEY_END => self.prompt.end(),
                    _ => false,
                };
                if changed {
                    self.ui.prompt(&self.prompt);
                }
            }
            _ => {}
        }
    }

    fn submit(&mut self) {
        if self.claude.busy() {
            return; // one question at a time in M0
        }
        let text = self.prompt.take();
        if text.trim().is_empty() {
            return;
        }
        println!("conductor: submitted {text:?}");
        self.ui.add(Speaker::You, &text);
        let Some(net) = self.net.as_mut() else {
            self.ui.add(Speaker::System, "There is no network card, so Claude is out of reach.");
            return;
        };
        self.ui.add(Speaker::Claude, "");
        self.ui.streaming(true);
        self.asked_at = rt::now_us();
        self.claude.ask(net, &text);
        self.update_seal();
    }
}
