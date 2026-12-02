//! conductor: the Claude runtime. It owns the Prompt, the conversation and
//! the warm TLS link to the Claude API, and runs Claude's tool loop. It holds
//! no Vault capability: every read and every change goes through the broker
//! (warden), which decides what Claude may see and do.
#![no_std]
#![no_main]

extern crate alloc;

mod claude;
mod https;
mod netclient;
mod prompt;
mod ui;
mod warden;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use claude::{Claude, ClaudeEvent};
use rt::proto::{Reader, input, warden as wmsg};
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
    warden: Option<warden::Warden>,
    workstream: String,
    turn: u32,
    media: Option<rt::Handle>,
    /// (label, files, bytes) of the attached medium.
    medium: Option<(String, u64, u64)>,
    /// Background work, e.g. an import in progress.
    task: Option<String>,
    /// Local answers and learned phrasings (planner-side; programs it runs
    /// still go through the warden).
    reflex: shell::reflex::Reflex,
    /// What the person said this turn, the programs Claude ran for it, and
    /// the benchmark line of the last outcome.
    said: String,
    programs: Vec<String>,
    last: Option<warden::Reply>,
    /// Keys go to the Prompt, or to the editor on the canvas (Tab switches).
    editing: bool,
    /// Keys go to the Seal timeline ("history": ←/→, Enter, Esc).
    scrubbing: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Input,
    Net,
    Media,
    Warden,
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
        warden: boot.take("warden").map(warden::Warden::new),
        workstream: String::from("Spark"),
        turn: 0,
        media: boot.take("media"),
        medium: None,
        task: None,
        reflex: shell::reflex::Reflex::default(),
        said: String::new(),
        programs: Vec::new(),
        last: None,
        editing: false,
        scrubbing: false,
    };
    c.restore_conversation();
    c.refresh_context();
    c.ui.prompt(&c.prompt);
    c.update_status();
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
    if let Some(w) = &c.warden {
        handles.push(w.ch);
        sources.push(Source::Warden);
    }
    loop {
        c.on_warden_events();
        let which = match rt::wait(&handles, None) {
            Ok(i) => i,
            Err(e) => {
                println!("conductor: wait failed: {e:?}");
                return;
            }
        };
        if sources[which] == Source::Warden {
            continue; // drained at the top of the loop
        }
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
                    Source::Warden => {}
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
        let ws = self.workstream.clone();
        let saved = match self.warden.as_mut() {
            Some(w) => w.call(wmsg::HISTORY, |m| m.str(wmsg::WORKSTREAM, &ws)).ok(),
            None => None,
        };
        let history: Vec<web::json::Value> = saved
            .as_deref()
            .and_then(Reader::new)
            .map(|r| {
                r.fields()
                    .filter(|(t, _)| *t == wmsg::ITEM)
                    .filter_map(|(_, v)| core::str::from_utf8(v).ok().and_then(|t| web::json::parse(t).ok()))
                    .collect()
            })
            .unwrap_or_default();
        if history.is_empty() {
            if self.workstream == shell::DEFAULT_WORKSTREAM {
                self.ui.add(Speaker::Claude, welcome);
            }
            return;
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

    /// Saves a completed exchange: both API messages, verbatim.
    fn save_turn(&mut self, user: &web::json::Value, assistant: &web::json::Value, reply: &str) {
        let Some(w) = self.warden.as_mut() else { return };
        self.turn += 1;
        let cause = format!("{}/turn{}", self.workstream, self.turn);
        for (i, (role, m, text)) in [("user", user, message_text(user)), ("assistant", assistant, String::from(reply))].iter().enumerate() {
            let seq = format!("{:08}", self.turn * 2 + i as u32);
            let title: String = text.chars().take(120).collect();
            let ws = self.workstream.as_str();
            let res = w.call(wmsg::SAVE, |b| {
                b.str(wmsg::WORKSTREAM, ws)
                    .str(wmsg::ROLE, role)
                    .str(wmsg::SEQ, &seq)
                    .str(wmsg::TITLE, &title)
                    .bytes(wmsg::CONTENT, m.to_json().as_bytes())
                    .str(wmsg::ACTOR, if *role == "user" { "user" } else { "claude" })
                    .str(wmsg::CAUSE, &cause)
            });
            if let Err(e) = res {
                println!("conductor: could not save the turn: {e}");
                return;
            }
        }
        println!("conductor: saved {cause} to the Vault");
    }

    /// Network and link status go to the top bar; the Seal belongs to the broker.
    fn update_status(&self) {
        let network = match (&self.net, &self.link) {
            (None, _) => String::from("offline"),
            (Some(_), None) => String::from("connecting…"),
            (Some(_), Some(addr)) => addr.clone(),
        };
        let work = match (&self.task, self.claude.busy()) {
            (Some(t), _) => format!(" · {t}"),
            (None, true) => String::from(" · asking Claude ⟳"),
            (None, false) => String::new(),
        };
        self.ui.status(&format!("{network} · {}{work}", self.link_status));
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
                    &format!("Drive “{label}” attached: {files} files, {} KiB. Say “import” to bring them into the Vault.", bytes / 1024),
                );
                if let Some(size) = r.u64(m::UPDATE) {
                    println!("conductor: the drive holds an Atrium update ({} KiB)", size / 1024);
                    self.ui.add(Speaker::System, "It also holds an Atrium update. Say “install update” to install it.");
                }
                self.medium = Some((label, files, bytes));
            }
            m::REMOVED => {
                let label = r.string(m::LABEL);
                println!("conductor: medium {label:?} removed");
                self.ui.add(Speaker::System, &format!("Drive “{label}” was removed."));
                self.medium = None;
            }
            m::PROGRESS => {
                let (done, files) = (r.u64(m::DONE).unwrap_or(0), r.u64(m::FILES).unwrap_or(0));
                if self.task.as_deref().is_some_and(|t| t.starts_with("importing 0/")) {
                    // The first batch is in the Vault (the power-cut test starts its clock here).
                    println!("conductor: importing: first {done} of {files} files stored");
                }
                self.task = Some(format!("importing {done}/{files} ⟳"));
                self.update_status();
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
                        if let Some(w) = self.warden.as_mut() {
                            let what = format!("import {done} files");
                            let _ = w.call(wmsg::RECORD, |b| b.str(wmsg::CAUSE, &cause).str(wmsg::SUMMARY, &what).u32(wmsg::COUNT, done as u32));
                        }
                        self.refresh_context();
                    }
                }
                self.update_status();
            }
            _ => {}
        }
    }

    /// The broker's events: a change the person approved with the chord.
    fn on_warden_events(&mut self) {
        let Some(w) = self.warden.as_mut() else { return };
        for data in w.events() {
            let Some(r) = Reader::new(&data) else { continue };
            if r.kind == wmsg::APPROVED {
                self.ui.add(Speaker::System, &r.string(wmsg::TEXT));
                println!("bench: result {}", r.string(wmsg::LINE));
            }
        }
    }

    /// Requests answered on the machine, without Claude (Reflex).
    fn local_intent(&mut self, text: &str) -> bool {
        use shell::reflex::Local;
        // Built-ins that need this process (the medium, the keys); anything
        // else may be the broker's (its built-ins and learned phrasings).
        let local = match self.reflex.lookup(text) {
            Some(l @ (Local::Import | Local::Approve | Local::History)) => l,
            _ => Local::Program(String::new()),
        };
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
                    self.update_status();
                }
                _ => self.ui.add(Speaker::System, "There is no drive attached to import from."),
            },
            Local::History => {
                let Some(w) = self.warden.as_mut() else { return false };
                let reply = w.ask(wmsg::SCRUB, |b| b);
                self.ui.add(Speaker::System, &reply.text);
                if !reply.error {
                    self.scrubbing = true;
                    println!("conductor: scrubbing the timeline (←/→, Enter undoes or redoes, Esc)");
                    self.ui.prompt_focus(&self.prompt, false);
                }
            }
            Local::Approve => {
                // Words can't approve: only the chord, which never reaches us.
                println!("conductor: typed approval ignored (only the consent chord approves)");
                self.ui.add(Speaker::System, "To approve, press Ctrl+Alt+Enter: typed words can't approve changes.");
            }
            // Undo, reject, keep this, open/unpin a lens, /do, workstreams and
            // learned phrasings: the broker's Reflex. Anything it doesn't
            // know (or "open X" with no lens called X) goes to Claude.
            _ => {
                let Some(w) = self.warden.as_mut() else { return false };
                let Ok(data) = w.call(wmsg::LOCAL, |b| b.str(wmsg::TEXT, text)) else { return false };
                let r = Reader::new(&data).unwrap();
                let reply = warden::Reply { text: r.string(wmsg::TEXT), line: r.string(wmsg::LINE), error: r.u8(wmsg::ERROR).unwrap_or(0) != 0 };
                if let Some(ws) = reply.line.strip_prefix("workstream ") {
                    let ws = String::from(ws.trim_end_matches(" (new)"));
                    self.switch_conversation(&ws);
                }
                // The canvas shows the result; the conversation gets one line.
                self.ui.add(Speaker::System, reply.text.lines().next().unwrap_or(""));
                self.last = Some(reply);
                self.finish_turn();
            }
        }
        true
    }

    /// Tab: start editing the opened note on the canvas, or stop (saving).
    fn toggle_editing(&mut self) {
        let Some(w) = self.warden.as_mut() else { return };
        if self.editing {
            let reply = w.ask(wmsg::STOP, |b| b);
            self.editing = false;
            println!("conductor: editing stopped: {}", reply.text);
            println!("bench: result {}", reply.line);
            self.ui.add(Speaker::System, &reply.text);
        } else {
            let reply = w.ask(wmsg::EDIT, |b| b);
            if reply.error {
                self.ui.add(Speaker::System, &reply.text);
                return;
            }
            self.editing = true;
            println!("conductor: editing “{}” (Tab or Esc saves)", reply.text);
            self.ui.add(Speaker::System, &format!("Editing “{}”. Tab or Esc saves and returns to the Prompt.", reply.text));
        }
        self.ui.prompt_focus(&self.prompt, !self.editing);
    }

    /// While scrubbing, arrows move through the timeline and Enter acts.
    fn scrub_input(&mut self, r: &Reader) {
        let Some(w) = self.warden.as_mut() else { return };
        if r.kind != input::KEY || r.u32(input::PRESSED).unwrap_or(0) == 0 {
            return;
        }
        let code = r.u32(input::CODE).unwrap_or(0) as u16;
        if code == input::KEY_ESC || code == input::KEY_TAB {
            let _ = w.call(wmsg::SCRUB_END, |b| b);
            self.scrubbing = false;
            println!("conductor: scrubbing done");
            self.ui.prompt_focus(&self.prompt, true);
            return;
        }
        let reply = w.ask(wmsg::SCRUB_KEY, |b| b.u32(wmsg::CODE, code as u32));
        self.ui.clear();
        self.ui.add(Speaker::System, reply.text.lines().next().unwrap_or(""));
        if code == input::KEY_ENTER {
            println!("bench: result {}", reply.line);
        }
    }

    /// While editing, keys go to the broker's editor, not the Prompt.
    fn editor_input(&mut self, r: &Reader) {
        let Some(w) = self.warden.as_mut() else { return };
        match r.kind {
            input::TEXT => {
                let text = r.string(input::CHAR);
                let _ = w.call(wmsg::KEY, |b| b.str(wmsg::CHAR, &text));
            }
            input::KEY if r.u32(input::PRESSED).unwrap_or(0) != 0 => {
                let code = r.u32(input::CODE).unwrap_or(0) as u16;
                if code == input::KEY_TAB || code == input::KEY_ESC {
                    self.toggle_editing();
                } else {
                    let _ = w.call(wmsg::KEY, |b| b.u32(wmsg::CODE, code as u32));
                }
            }
            _ => {}
        }
    }

    /// Gives Claude the current schema and the two Vault tools.
    fn refresh_context(&mut self) {
        let Some(w) = self.warden.as_mut() else { return };
        let schema = w.ask(wmsg::SCHEMA, |b| b).text;
        let prompt = format!("{}\nYou are working in the workstream “{}”.", shell::tools::system_prompt(&schema, &today()), self.workstream);
        self.claude.set_context(prompt, Some(shell::tools::tool_defs()));
    }

    /// The broker switched workstreams: bring that workstream's conversation.
    fn switch_conversation(&mut self, ws: &str) {
        if ws == self.workstream {
            return;
        }
        println!("conductor: now in workstream “{ws}”");
        self.workstream = String::from(ws);
        self.turn = 0;
        self.claude.restore(Vec::new());
        self.ui.clear();
        self.restore_conversation();
        self.refresh_context();
    }

    /// Ends a turn: Reflex learning and the benchmark marker.
    fn finish_turn(&mut self) {
        let line = self.last.as_ref().map_or(String::from("text"), |r| r.line.clone());
        println!("bench: result {line}");
        self.programs.clear();
        self.last = None;
        self.update_status();
    }

    /// Runs the tools Claude asked for (through the broker) and returns the
    /// results Claude may see.
    fn run_tools(&mut self, assistant: &web::json::Value) -> Vec<web::json::Value> {
        use web::json::Value;
        let Some(Value::Array(blocks)) = assistant.get("content") else { return Vec::new() };
        let mut results = Vec::new();
        for b in blocks.iter().filter(|b| b.str("type") == Some("tool_use")) {
            let (id, name) = (b.str("id").unwrap_or(""), b.str("name").unwrap_or(""));
            let input = b.get("input").cloned().unwrap_or(Value::Null);
            let reply = match self.warden.as_mut() {
                Some(w) => w.ask(wmsg::TOOL, |m| m.str(wmsg::NAME, name).str(wmsg::INPUT, &input.to_json())),
                None => warden::Reply { text: String::from("Error: there is no Vault"), line: String::from("error"), error: true },
            };
            if let Some(p) = input.str("program") {
                self.programs.push(String::from(p));
                println!("conductor: {name}: {p}");
            }
            let mut r = alloc::vec![("type", "tool_result".into()), ("tool_use_id", id.into()), ("content", reply.text.as_str().into())];
            if reply.error {
                r.push(("is_error", Value::Bool(true)));
            }
            results.push(Value::obj(r));
            self.last = Some(reply);
        }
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
            self.update_status();
            return;
        }
        let Some(net) = self.net.as_mut() else { return };
        for e in self.claude.on_net(net, &ev) {
            match e {
                ClaudeEvent::LinkReady { suite, ms } => {
                    println!("conductor: Claude link ready (TLS 1.3, {suite}, handshake {ms} ms)");
                    self.link_status = String::from("link: TLS 1.3");
                    self.update_status();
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
                            // Continue in the same line if Claude said nothing yet.
                            if !text.trim().is_empty() {
                                self.ui.add(Speaker::Claude, "");
                            }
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
                    self.last = Some(warden::Reply { text: msg, line: String::from("error"), error: true });
                    self.finish_turn();
                }
            }
        }
    }

    fn on_input(&mut self, data: &[u8]) {
        let Some(r) = Reader::new(data) else { return };
        if self.editing {
            self.editor_input(&r);
            return;
        }
        if self.scrubbing {
            self.scrub_input(&r);
            return;
        }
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
                    input::KEY_TAB => {
                        self.toggle_editing();
                        false
                    }
                    _ => false,
                };
                if changed {
                    self.ui.prompt_focus(&self.prompt, !self.editing && !self.scrubbing);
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
        if let Some(w) = self.warden.as_mut() {
            // A new request from the person: taint resets, and the broker's
            // Reflex may learn from the turn that just ended.
            let _ = w.call(wmsg::TURN, |b| b.str(wmsg::TEXT, &text));
        }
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
        self.update_status();
    }
}
