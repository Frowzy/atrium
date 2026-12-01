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
    vault: Option<rt::vault::VaultClient>,
    workstream: String,
    turn: u32,
    media: Option<rt::Handle>,
    /// (label, files, bytes) of the attached medium.
    medium: Option<(String, u64, u64)>,
    /// Background work shown in the Seal strip, e.g. an import in progress.
    task: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Input,
    Net,
    Media,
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

    let mut c = Conductor {
        ui,
        prompt: prompt::Prompt::default(),
        net,
        link: None,
        claude,
        link_status: String::from("link: offline"),
        asked_at: 0,
        vault: boot.take("vault").map(rt::vault::VaultClient::new),
        workstream: String::from("Spark"),
        turn: 0,
        media: boot.take("media"),
        medium: None,
        task: None,
    };
    c.restore_conversation();
    c.ui.prompt(&c.prompt);
    c.update_seal();
    println!("conductor: ready");

    let mut handles = alloc::vec![input];
    let mut sources = alloc::vec![Source::Input];
    if let Some(n) = &c.net {
        handles.push(n.ch);
        sources.push(Source::Net);
    }
    if let Some(m) = c.media {
        handles.push(m);
        sources.push(Source::Media);
    }
    c.show_vault_card();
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
                Ok((data, _)) => match sources[which] {
                    Source::Input => c.on_input(&data),
                    Source::Net => {
                        if let Some(ev) = netclient::decode(&data) {
                            c.on_net(ev);
                        }
                    }
                    Source::Media => c.on_media(&data),
                },
                Err(Error::ShouldWait) => break,
                Err(e) => {
                    println!("conductor: channel {which} closed ({e:?})");
                    return;
                }
            }
        }
    }
}

/// The displayable text of an API message.
fn message_text(m: &web::json::Value) -> String {
    use web::json::Value;
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.str("type") == Some("text"))
            .filter_map(|b| b.str("text"))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

impl Conductor {
    /// Shows (and gives Claude) the conversation saved in previous sessions.
    fn restore_conversation(&mut self) {
        let welcome = "Hi, I'm Claude. This is Atrium: every pixel here was drawn by code written from scratch, \
                       from the bootloader up — and so were the network stack, the TLS that carries this conversation, \
                       and the Vault that remembers it.";
        let Some(v) = self.vault.as_mut() else {
            self.ui.add(Speaker::Claude, welcome);
            return;
        };
        let q = rt::vault::QuerySpec {
            ty: Some("message"),
            conds: alloc::vec![(b'=', "workstream", self.workstream.as_str(), None)],
            order_by: Some("seq"),
            limit: 10_000,
            ..Default::default()
        };
        let saved = match v.query(&q) {
            Ok(s) => s,
            Err(e) => {
                println!("conductor: vault query failed: {e}");
                Vec::new()
            }
        };
        if saved.is_empty() {
            self.ui.add(Speaker::Claude, welcome);
            return;
        }
        let mut history = Vec::new();
        for card in &saved {
            let Ok(obj) = v.get(card.id) else { continue };
            let Some(m) = obj.content.as_deref().and_then(|c| core::str::from_utf8(c).ok()).and_then(|t| web::json::parse(t).ok())
            else {
                continue;
            };
            let who = if m.str("role") == Some("user") { Speaker::You } else { Speaker::Claude };
            self.ui.add(who, &message_text(&m));
            history.push(m);
        }
        self.turn = (history.len() / 2) as u32;
        println!("conductor: restored {} messages ({} turns) from the Vault", history.len(), self.turn);
        self.ui.add(Speaker::System, &format!("Restored {} turn{} from the Vault.", self.turn, if self.turn == 1 { "" } else { "s" }));
        self.claude.restore(history);
    }

    /// Saves a completed turn: both API messages, verbatim, as Vault objects.
    fn save_turn(&mut self, user: &web::json::Value, assistant: &web::json::Value, reply: &str) {
        let Some(v) = self.vault.as_mut() else { return };
        self.turn += 1;
        let cause = format!("{}/turn{}", self.workstream, self.turn);
        for (i, (role, m, text)) in [("user", user, message_text(user)), ("assistant", assistant, String::from(reply))].iter().enumerate() {
            let seq = format!("{:08}", self.turn * 2 + i as u32);
            let title: String = text.chars().take(120).collect();
            let props = [("workstream", self.workstream.as_str()), ("role", *role), ("seq", seq.as_str()), ("title", title.as_str())];
            if let Err(e) = v.put(None, "message", &props, m.to_json().as_bytes(), if *role == "user" { "user" } else { "claude" }, &cause) {
                println!("conductor: could not save the turn: {e}");
                return;
            }
        }
        if let Ok((objects, _, used, _)) = v.stats() {
            println!("conductor: saved {cause} to the Vault ({objects} objects, {} KiB)", used / 1024);
        }
    }

    fn update_seal(&self) {
        let network = match (&self.net, &self.link) {
            (None, _) => String::from("network: none"),
            (Some(_), None) => String::from("network: connecting…"),
            (Some(_), Some(addr)) => format!("network: {addr}"),
        };
        let grants = format!("Claude may: read this conversation · {network} · {}", self.link_status);
        let status = match (&self.task, self.claude.busy()) {
            (Some(t), _) => t.clone(),
            (None, true) => String::from("1 request ⟳"),
            (None, false) => String::from("0 tasks"),
        };
        self.ui.seal(&grants, &status);
    }

    fn show_vault_card(&mut self) {
        let Some(v) = self.vault.as_mut() else { return };
        let Ok((objects, versions, used, capacity)) = v.stats() else { return };
        let rows = alloc::vec![
            (String::from("Objects"), format!("{objects}")),
            (String::from("Versions"), format!("{versions}")),
            (String::from("Disk"), format!("{} KiB of {} MiB", used / 1024, capacity >> 20)),
        ];
        self.ui.card(1, "Vault", &rows);
    }

    fn on_media(&mut self, data: &[u8]) {
        use rt::proto::media as m;
        let Some(r) = Reader::new(data) else { return };
        match r.kind {
            m::MEDIUM => {
                if let Some(e) = r.str(m::ERROR) {
                    self.ui.add(Speaker::System, &format!("A drive was attached, but it can't be read ({e})."));
                    return;
                }
                let (label, files, bytes) = (r.string(m::LABEL), r.u64(m::FILES).unwrap_or(0), r.u64(m::BYTES).unwrap_or(0));
                println!("conductor: medium {label:?} attached ({files} files)");
                self.ui.add(
                    Speaker::System,
                    &format!(
                        "Drive “{label}” attached: {files} files, {} KiB. Say “import” to bring them into the Vault.",
                        bytes / 1024
                    ),
                );
                self.medium = Some((label, files, bytes));
            }
            m::PROGRESS => {
                self.task = Some(format!("importing {}/{} ⟳", r.u64(m::DONE).unwrap_or(0), r.u64(m::FILES).unwrap_or(0)));
                self.update_seal();
            }
            m::IMPORTED => {
                self.task = None;
                match r.str(m::ERROR) {
                    Some(e) => self.ui.add(Speaker::System, &format!("Import stopped: {e}")),
                    None => {
                        let (done, summary) = (r.u64(m::DONE).unwrap_or(0), r.string(m::SUMMARY));
                        println!("conductor: imported {done} files ({summary}) as {}", r.string(m::CAUSE));
                        self.ui.add(Speaker::System, &format!("Imported {done} files into the Vault: {summary}."));
                    }
                }
                self.show_vault_card();
                self.update_seal();
            }
            _ => {}
        }
    }

    /// Local intents answered without Claude (the seed of Reflex).
    fn local_intent(&mut self, text: &str) -> bool {
        let t = text.trim().trim_start_matches('/').to_lowercase();
        if t == "import" || t == "import the files" || t == "import these files" {
            match (self.media, &self.medium) {
                (Some(ch), Some((label, files, _))) => {
                    let cause = format!("import/{}/{}", label, rt::unix_time());
                    let msg = rt::proto::Writer::new(rt::proto::media::IMPORT)
                        .u32(rt::proto::media::REQ, 1)
                        .str(rt::proto::media::CAUSE, &cause)
                        .finish();
                    let _ = rt::send(ch, &msg, &[]);
                    self.task = Some(format!("importing 0/{files} ⟳"));
                    self.ui.add(Speaker::System, &format!("Importing {files} files from “{label}”…"));
                    self.update_seal();
                }
                _ => self.ui.add(Speaker::System, "There is no drive attached to import from."),
            }
            return true;
        }
        false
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
                ClaudeEvent::Done { stop_reason, output_tokens, text, user, assistant } => {
                    self.ui.streaming(false);
                    self.save_turn(&user, &assistant, &text);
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
        if self.local_intent(&text) {
            return;
        }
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
