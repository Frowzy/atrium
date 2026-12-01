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
mod store;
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
    /// The shell core (same code as the host simulator): canvas, journal, Reflex.
    shell: shell::Shell,
    /// What the person said this turn, and the programs Claude ran for it.
    said: String,
    programs: Vec<String>,
    last: Option<shell::Outcome>,
    cards: u32,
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
        shell: shell::Shell::new("Spark"),
        said: String::new(),
        programs: Vec::new(),
        last: None,
        cards: 2,
    };
    c.restore_conversation();
    c.refresh_context();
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

/// Today's date, "YYYY-MM-DD", from the RTC.
fn today() -> String {
    let days = (rt::unix_time() / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + (m <= 2) as i64)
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
            history.push(m);
        }
        // The canvas shows state; the conversation is a short control
        // channel, so only the last exchange comes back on screen.
        for m in history.iter().rev().take(2).rev() {
            let who = if m.str("role") == Some("user") { Speaker::You } else { Speaker::Claude };
            let text = message_text(m);
            if !text.is_empty() {
                self.ui.add(who, &text);
            }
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
        let d = &self.shell.delegation;
        let grants = format!(
            "Claude may: read the Vault · change ≤{} things{} · {network} · {}",
            d.max_objects,
            if d.delete { "" } else { ", no deletes" },
            self.link_status
        );
        let status = match (&self.task, self.claude.busy()) {
            (Some(t), _) => t.clone(),
            (None, true) => String::from("1 request ⟳"),
            (None, false) => match self.shell.pending() {
                Some((what, _)) => format!("approve? {what}"),
                None => String::from("0 tasks"),
            },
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
        self.ui.card(self.shell.canvas.len().clamp(1, 2) as u32, "Vault", &rows);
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
                        let cause = r.string(m::CAUSE);
                        println!("conductor: imported {done} files ({summary}) as {cause}");
                        self.ui.add(Speaker::System, &format!("Imported {done} files into the Vault: {summary}."));
                        self.shell.record(&cause, "person", &format!("import {done} files"), done as usize, rt::unix_time());
                        self.ui.timeline(&self.shell.journal.entries);
                        self.refresh_context();
                    }
                }
                self.show_vault_card();
                self.update_seal();
            }
            _ => {}
        }
    }

    /// Requests answered on the machine, without Claude (Reflex).
    fn local_intent(&mut self, text: &str) -> bool {
        use shell::reflex::Local;
        let Some(local) = self.shell.reflex.lookup(text) else { return false };
        match local {
            Local::Import => match (self.media, &self.medium) {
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
            },
            Local::Undo | Local::Approve | Local::Reject | Local::Program(_) => {
                let Some(v) = self.vault.as_mut() else { return false };
                let mut st = store::VaultStore(v);
                let now = rt::unix_time();
                let out = match local {
                    Local::Undo => self.shell.undo(&mut st, None, now),
                    Local::Approve => self.shell.approve(&mut st, now),
                    Local::Program(p) => self.shell.run(&mut st, &p, "reflex", None, false, now),
                    _ => match self.shell.reject() {
                        Some(what) => shell::Outcome::Denied(format!("you declined: {what}")),
                        None => shell::Outcome::Error(String::from("nothing is waiting for approval")),
                    },
                };
                self.ui.add(Speaker::System, &out.for_model());
                self.last = Some(out);
                self.finish_turn();
            }
        }
        true
    }

    /// Gives Claude the current schema and the two Vault tools.
    fn refresh_context(&mut self) {
        let Some(v) = self.vault.as_mut() else { return };
        let rows = shell::Store::rows(&mut store::VaultStore(v), None).unwrap_or_default();
        let schema = shell::tools::schema(&rows);
        self.claude.set_context(shell::tools::system_prompt(&schema, &today()), Some(shell::tools::tool_defs()));
    }

    /// Puts the canvas (newest views first, then the Vault card) and the
    /// Seal timeline on screen.
    fn show_canvas(&mut self) {
        let views: Vec<shell::view::View> = self.shell.canvas.iter().take(2).cloned().collect();
        for (i, v) in views.iter().enumerate() {
            self.ui.view(i as u32, v);
        }
        self.show_vault_card();
        let used = views.len().max(1) as u32 + 1;
        while self.cards > used {
            self.cards -= 1;
            self.ui.remove_card(self.cards);
        }
        self.cards = used;
        self.ui.timeline(&self.shell.journal.entries);
    }

    /// Ends a turn: canvas, Seal, Reflex learning and the benchmark marker.
    fn finish_turn(&mut self) {
        if let [only] = self.programs.as_slice() {
            if matches!(self.last, Some(shell::Outcome::Shown(_))) {
                self.shell.reflex.learn(&self.said, only);
            }
        }
        self.show_canvas();
        let line = match (&self.last, self.vault.as_mut()) {
            (Some(out), Some(v)) => {
                let rows = shell::Store::rows(&mut store::VaultStore(v), None).unwrap_or_default();
                shell::result_line(out, &rows)
            }
            _ => String::from("text"),
        };
        println!("bench: result {line}");
        self.programs.clear();
        self.last = None;
        self.update_seal();
    }

    /// Runs the tools Claude asked for and sends the results back.
    fn run_tools(&mut self, assistant: &web::json::Value) -> Vec<web::json::Value> {
        use web::json::Value;
        let Some(Value::Array(blocks)) = assistant.get("content") else { return Vec::new() };
        let mut results = Vec::new();
        for b in blocks.iter().filter(|b| b.str("type") == Some("tool_use")) {
            let (id, name) = (b.str("id").unwrap_or(""), b.str("name").unwrap_or(""));
            let input = b.get("input").cloned().unwrap_or(Value::Null);
            let out = match self.vault.as_mut() {
                Some(v) => shell::tools::run(&mut self.shell, &mut store::VaultStore(v), name, &input, rt::unix_time()),
                None => shell::Outcome::Error(String::from("there is no Vault")),
            };
            if let Some(p) = input.str("program") {
                self.programs.push(String::from(p));
                println!("conductor: {name}: {p}");
            }
            let mut r = alloc::vec![
                ("type", "tool_result".into()),
                ("tool_use_id", id.into()),
                ("content", out.for_model().as_str().into()),
            ];
            if out.is_error() {
                r.push(("is_error", Value::Bool(true)));
            }
            results.push(Value::obj(r));
            self.last = Some(out);
        }
        self.show_canvas();
        results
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
                    if stop_reason == "tool_use" {
                        let results = self.run_tools(&assistant);
                        if let Some(net) = self.net.as_mut() {
                            self.ui.add(Speaker::Claude, "");
                            self.ui.streaming(true);
                            self.claude.continue_with(net, results);
                        }
                        continue;
                    }
                    if stop_reason == "refusal" {
                        self.ui.add(Speaker::System, "Claude declined this request.");
                    }
                    let preview: String = text.chars().take(160).collect();
                    println!(
                        "conductor: claude replied ({output_tokens} tokens, {stop_reason}, {} ms): {preview}",
                        (rt::now_us() - self.asked_at) / 1000
                    );
                    self.finish_turn();
                }
                ClaudeEvent::Error(msg) => {
                    println!("conductor: claude error: {msg}");
                    self.ui.streaming(false);
                    self.ui.set_last(&format!("(no answer — {msg})"));
                    self.last = Some(shell::Outcome::Error(msg));
                    self.finish_turn();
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
        self.ui.clear();
        self.ui.add(Speaker::You, &text);
        self.said = text.clone();
        self.programs.clear();
        self.last = None;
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
