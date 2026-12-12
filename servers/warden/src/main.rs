//! warden: the broker. It is the only process holding the Vault's channel,
//! so every change to the person's things passes through it:
//!
//! - it runs the shell core (lib/shell): programs, views, changesets, the
//!   delegation policy, taint, and the effects journal;
//! - it alone draws the Seal and the canvas (its own channel to glass; glass
//!   ignores Seal and canvas updates from anyone else);
//! - it alone receives the consent chord (Ctrl+Alt+Enter) from inputd, so a
//!   pending change can be approved only by the person's hands, never by
//!   words in the Prompt or by the model.
//!
//! The conductor (which talks to Claude) holds no Vault capability at all:
//! it asks the warden, and gets back what Claude may see.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use rt::proto::{Reader, Writer, input, power as pmsg, ui, warden as msg};
use rt::vault::{QuerySpec, VaultClient};
use rt::{Bootstrap, Error, Handle, println};
use shell::broker::Entry;
use shell::change::Changeset;
use shell::view::{Body, View};
use shell::{Outcome, Row, Store};

rt::entry!(main);

/// [`Store`] over vaultd: reads by query, changes by the atomic requests
/// vaultd runs with the same `shell::vaultstore` code as the simulator.
struct RemoteStore<'a>(&'a mut VaultClient);

impl Store for RemoteStore<'_> {
    fn rows(&mut self, ty: Option<&str>) -> Result<Vec<Row>, String> {
        let q = QuerySpec { ty, limit: 100_000, ..Default::default() };
        Ok(self
            .0
            .query(&q)?
            .into_iter()
            .filter(|o| ty.is_some() || !shell::SYSTEM_TYPES.contains(&o.ty.as_str()))
            .map(|o| Row { id: o.id, version: o.version, ty: o.ty, props: o.props, snippet: o.snippet })
            .collect())
    }
    fn content(&mut self, id: u64) -> Result<Vec<u8>, String> {
        Ok(self.0.get(id)?.content.unwrap_or_default())
    }
    fn apply(&mut self, cs: &Changeset, effect: &Entry) -> Result<usize, String> {
        self.0.apply(&shell::wire::changeset(cs), &shell::wire::entry(effect)).map(|n| n as usize)
    }
    fn revert(&mut self, target: &Entry, effect: &Entry) -> Result<(u32, u32), String> {
        self.0.undo(&shell::wire::entry(target), &shell::wire::entry(effect))
    }
    fn record(&mut self, effect: &Entry) -> Result<(), String> {
        self.0.record(&shell::wire::entry(effect))
    }
    fn journal(&mut self) -> Result<Vec<Entry>, String> {
        Ok(self.0.journal()?.iter().filter_map(|e| shell::wire::read_entry(e)).collect())
    }
    fn diff(&mut self, cause: &str) -> Result<Vec<shell::diff::Diff>, String> {
        Ok(self.0.diff(cause)?.iter().filter_map(|d| shell::wire::read_diff(d)).collect())
    }
    fn keep(&mut self, ty: &str, props: &[(String, String)]) -> Result<(), String> {
        let props: Vec<(&str, &str)> = props.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.0.put(None, ty, &props, &[], "broker", "bookkeeping").map(|_| ())
    }
}

struct Warden {
    vault: VaultClient,
    /// Every workstream's shell, the active one, and Reflex.
    desk: shell::desk::Desk,
    /// Our channel to glass: the Seal and the canvas.
    glass: Handle,
    conductor: Handle,
    cards: u32,
    /// mediad's export channel (the attached USB stick), if any.
    media: Option<Handle>,
    /// A one-off line for the Seal (shown until the next action).
    notice: Option<String>,
    /// The key system images must be signed with, and what is running.
    boot_key: Option<[u8; 32]>,
    image: String,
    /// A verified update waiting for the chord.
    update: Option<(Vec<u8>, String)>,
    power: Option<Handle>,
}

/// The launcher for weftrun, Keel's skill runner image.
static SKILLS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Runs a skill in a fresh weftrun process: it holds only the channel made
/// here, and every Vault read it makes is answered through `host`, which
/// enforces the skill's capabilities.
fn run_isolated(_skill: &shell::weft::Skill, src: &str, host: &mut dyn shell::weft::Host, limits: shell::weft::Limits) -> Result<shell::weft::Outcome, shell::weft::Error> {
    use rt::proto::skill as t;
    use shell::weft::{Error, Pos, wire};
    let fail = |m: &str| Error::new(Pos::default(), "runtime", m, "");
    let launcher = Handle(SKILLS.load(core::sync::atomic::Ordering::SeqCst));
    let (mine, theirs) = rt::channel().map_err(|_| fail("no channel for the skill"))?;
    if rt::spawn(launcher, theirs).is_err() {
        mine.close();
        return Err(fail("the skill's process could not start"));
    }
    let result = (|| {
        rt::send(mine, &wire::start(src, &host.today(), limits), &[]).map_err(|_| fail("the skill's process went away"))?;
        loop {
            // Fuel bounds every run; this only catches a runner that hangs.
            if rt::wait(&[mine], Some(30_000_000)).is_err() {
                return Err(fail("the skill took too long"));
            }
            let (m, _) = rt::recv(mine).map_err(|_| fail("the skill's process stopped"))?;
            let Some(r) = Reader::new(&m) else { return Err(fail("a malformed message from the skill")) };
            let reply = match r.kind {
                t::FIND => wire::objs(&host.find(&r.string(t::TYPE), &r.string(t::PROGRAM))),
                t::CONTENT => wire::text(&host.content(r.u64(t::ID).unwrap_or(0))),
                t::ARG => match host.arg(&r.string(t::NAME)) {
                    Some(v) => wire::text(&Ok(v)),
                    None => Writer::new(t::NONE).finish(),
                },
                _ => return wire::read_done(&m).unwrap_or_else(|| Err(fail("a malformed result from the skill"))),
            };
            rt::send(mine, &reply, &[]).map_err(|_| fail("the skill's process went away"))?;
        }
    })();
    mine.close();
    result
}

fn main(mut boot: Bootstrap) {
    let vault = VaultClient::new(boot.take("vault").expect("no vault channel"));
    let glass = boot.take("seal").expect("no seal channel");
    let conductor = boot.take("shell").expect("no shell channel");
    let chord = boot.take("chord");
    let media = boot.take("media");
    // Keel's ACPI thread: the power button and the lid; asking to switch off.
    let power = boot.take("power");
    // Each skill runs as native code in a process of its own.
    if let Some(l) = boot.take("skills") {
        SKILLS.store(l.0, core::sync::atomic::Ordering::SeqCst);
        shell::skill::set_runner(run_isolated);
    }
    // Only skill runners may make code executable; the broker may not.
    if rt::code_load(&[0xC3]).is_ok() {
        println!("warden: Keel let the broker load code; it should not");
    } else {
        println!("warden: loading code is refused here (only skill runners may)");
    }
    let mut vault = vault;
    if !unlock(&mut vault, glass, chord) {
        return;
    }
    let desk = match shell::desk::Desk::open(&mut RemoteStore(&mut vault)) {
        Ok(d) => d,
        Err(e) => {
            println!("warden: cannot open the desk: {e}");
            return;
        }
    };
    let boot_key = boot.config("boot.key").and_then(|k| <[u8; 32]>::try_from(k).ok()).filter(|k| *k != [0; 32]);
    let image = String::from(boot.config_str("boot.image").unwrap_or("?"));
    let mut w = Warden { vault, desk, glass, conductor, cards: 0, media, notice: None, boot_key, image, update: None, power };
    let sh = w.desk.current();
    let lenses = sh.canvas.iter().filter(|v| v.lens.is_some()).count();
    println!(
        "warden: journal has {} effects; holding the Vault; consent chord {}",
        sh.journal.entries.len(),
        if chord.is_some() { "wired" } else { "absent" }
    );
    println!("warden: {lenses} lens{} back on the canvas; Reflex knows {} phrasings", if lenses == 1 { "" } else { "es" }, w.desk.reflex.len());
    w.draw();
    // The Vault opened, the desk loaded and the Seal drew: this system
    // image works. On an A/B disk, that confirms its slot.
    match w.vault.boot_good() {
        Ok(text) => println!("warden: boot confirmed: {text}"),
        Err(e) => println!("warden: couldn't confirm the boot: {e}"),
    }

    let mut handles = alloc::vec![conductor];
    if let Some(c) = chord {
        handles.push(c);
    }
    let power_at = power.map(|p| {
        handles.push(p);
        handles.len() - 1
    });
    loop {
        // Tasks: check what is due every 30 seconds, whatever else happens.
        let which = match rt::wait(&handles, Some(30_000_000)) {
            Ok(i) => i,
            Err(Error::TimedOut) => {
                w.tick();
                continue;
            }
            Err(e) => {
                println!("warden: wait failed: {e:?}");
                return;
            }
        };
        loop {
            match rt::try_recv(handles[which]) {
                Ok((data, _)) => {
                    if Some(which) == power_at {
                        w.on_power(&data, handles[which]);
                    } else if which == 0 {
                        let reply = w.request(&data);
                        let _ = rt::send(conductor, &reply, &[]);
                    } else if Reader::new(&data).is_some_and(|r| r.kind == input::CHORD) {
                        w.on_chord();
                    } else if Reader::new(&data).is_some_and(|r| r.kind == input::CHORD_REFUSED) {
                        println!("warden: a keyboard plugged in after startup pressed the chord; not approved");
                        w.notice = Some(String::from("that keyboard was plugged in after startup and can't approve; use the one you started with"));
                        w.draw();
                    }
                }
                Err(Error::ShouldWait) => break,
                Err(e) => {
                    println!("warden: channel {which} closed ({e:?})");
                    return;
                }
            }
        }
    }
}

/// An encrypted Vault waits for its passphrase. The broker asks for it in
/// the Seal and puts inputd in secure mode, so every key comes here and none
/// reaches the conductor (or Claude). The passphrase goes to vaultd and is
/// wiped; it is never logged or drawn (the Seal shows dots).
fn unlock(vault: &mut VaultClient, glass: Handle, chord: Option<Handle>) -> bool {
    let state = match vault.lock_state() {
        Ok(s) => s,
        Err(e) => {
            println!("warden: cannot ask the Vault its state: {e}");
            return false;
        }
    };
    if state == 0 {
        return true;
    }
    let Some(chord) = chord else {
        println!("warden: the Vault is locked and there is no keyboard to unlock it");
        return false;
    };
    let secure = |on: bool| {
        let _ = rt::send(chord, &Writer::new(input::SECURE).u8(input::FLAG, on as u8).finish(), &[]);
    };
    let new = state == 2;
    println!("warden: {}", if new { "the Vault is new: choose a passphrase" } else { "the Vault is locked: waiting for the passphrase" });
    secure(true);
    /// What the Seal is asking for.
    #[derive(PartialEq)]
    enum Ask {
        Pass,
        PassAgain,
        Recovery,
        NewPass,
        NewPassAgain,
        ShowRecovery(String),
    }
    let mut ask = Ask::Pass;
    let mut buf: Vec<u8> = Vec::new();
    let mut first: Option<Vec<u8>> = None;
    let mut recovery: Vec<u8> = Vec::new();
    let mut reason = String::new();
    let mut note = String::new();
    let wipe = |b: &mut Vec<u8>| {
        b.iter_mut().for_each(|x| *x = 0);
        b.clear();
    };
    let done = |glass: Handle| {
        let _ = rt::send(glass, &Writer::new(ui::SET_CARD).u32(ui::INDEX, 0).finish(), &[]);
    };
    loop {
        let dots: String = core::iter::repeat_n('•', buf.len().min(40)).collect();
        let (prompt, typed, title, lines): (String, String, &str, [&str; 3]) = match &ask {
            Ask::Pass if new => ("Choose a passphrase for the Vault (8+ characters)".into(), dots, "A new, encrypted Vault", ["Your things are encrypted on this disk.", "Type the passphrase: the Seal below takes it;", "neither Claude nor the conversation ever sees it."]),
            Ask::Pass => ("The Vault is locked: type your passphrase".into(), dots, "The Vault is locked", ["Your things are encrypted on this disk.", "Type the passphrase: the Seal below takes it;", "neither Claude nor the conversation ever sees it."]),
            Ask::PassAgain | Ask::NewPassAgain => ("Type the same passphrase again".into(), dots, "Choosing a passphrase", ["Type it once more, to be sure.", "", ""]),
            Ask::Recovery => (
                format!("{reason}. Type your recovery key"),
                String::from_utf8_lossy(&buf).into_owned(),
                "The Vault needs its recovery key",
                ["The TPM keeps the Vault's key only for the startup it was sealed to.", "A firmware update, another boot loader or another computer changes that.", "The recovery key (written down when the Vault was made) opens it."],
            ),
            Ask::NewPass => ("Now choose a passphrase (8+ characters): the Vault is sealed again to this startup".into(), dots, "Sealing the Vault again", ["After a recovery, the key is sealed to the startup as it is now,", "under the passphrase you choose here.", ""]),
            Ask::ShowRecovery(key) => (
                format!("Recovery key: {key}  (write it down; press Enter when done)"),
                String::new(),
                "Write down your recovery key",
                ["If this machine's startup changes (a firmware update, another boot loader),", "the TPM won't release the Vault's key; this key opens it then.", "It is shown only now. It never reaches Claude or the conversation."],
            ),
        };
        let status = format!("{prompt}, then Enter  {typed}{note}");
        let _ = rt::send(glass, &Writer::new(ui::SET_SEAL).str(ui::TEXT, "Unlocking: keys go to the Seal, not to Claude").str(ui::STATUS, &status).finish(), &[]);
        let mut card = Writer::new(ui::SET_CARD).u32(ui::INDEX, 0).str(ui::TITLE, title).str(ui::COLUMN, "");
        for l in lines {
            card = card.str(ui::CELL, l);
        }
        let _ = rt::send(glass, &card.u8(ui::PINNED, 1).finish(), &[]);
        if rt::wait(&[chord], None).is_err() {
            return false;
        }
        while let Ok((data, _)) = rt::try_recv(chord) {
            let Some(r) = Reader::new(&data) else { continue };
            match r.kind {
                input::TEXT if !matches!(ask, Ask::ShowRecovery(_)) => buf.extend_from_slice(r.get(input::CHAR).unwrap_or(&[])),
                input::KEY if r.u32(input::PRESSED).unwrap_or(0) != 0 => match r.u32(input::CODE).map(|c| c as u16) {
                    Some(input::KEY_BACKSPACE) => {
                        while buf.pop().is_some_and(|b| b & 0xC0 == 0x80) {}
                    }
                    Some(input::KEY_ENTER) => {
                        note.clear();
                        match ask {
                            Ask::ShowRecovery(_) => {
                                secure(false);
                                done(glass);
                                println!("warden: the recovery key was shown; the Vault is open");
                                return true;
                            }
                            Ask::Pass | Ask::NewPass if (new || ask == Ask::NewPass) && buf.len() < 8 => {
                                note = String::from("  (at least 8 characters)");
                                wipe(&mut buf);
                            }
                            Ask::Pass if new => {
                                first = Some(core::mem::take(&mut buf));
                                ask = Ask::PassAgain;
                                println!("warden: type the passphrase again");
                            }
                            Ask::NewPass => {
                                first = Some(core::mem::take(&mut buf));
                                ask = Ask::NewPassAgain;
                            }
                            Ask::Recovery => {
                                recovery = core::mem::take(&mut buf);
                                ask = Ask::NewPass;
                            }
                            Ask::PassAgain | Ask::NewPassAgain => {
                                let mut f = first.take().unwrap_or_default();
                                let same = f == buf;
                                wipe(&mut f);
                                if !same {
                                    note = String::from("  (they didn't match; choose again)");
                                    println!("warden: the passphrases didn't match");
                                    wipe(&mut buf);
                                    ask = if ask == Ask::PassAgain { Ask::Pass } else { Ask::NewPass };
                                    continue;
                                }
                                if ask == Ask::NewPassAgain {
                                    let result = vault.recover(&recovery, &buf);
                                    wipe(&mut buf);
                                    match result {
                                        Ok(()) => {
                                            wipe(&mut recovery);
                                            secure(false);
                                            done(glass);
                                            println!("warden: recovered; the Vault's key is sealed again to this startup");
                                            return true;
                                        }
                                        Err(e) => {
                                            wipe(&mut recovery);
                                            println!("warden: recovery failed: {e}");
                                            note = format!("  ({e})");
                                            ask = Ask::Recovery;
                                        }
                                    }
                                    continue;
                                }
                                let result = vault.unlock(&buf);
                                wipe(&mut buf);
                                match result {
                                    Ok(key) if !key.is_empty() => {
                                        println!("warden: the Vault is encrypted with the new passphrase and sealed to the TPM; its recovery key is shown once, in the Seal");
                                        ask = Ask::ShowRecovery(key);
                                    }
                                    Ok(_) => {
                                        secure(false);
                                        done(glass);
                                        println!("warden: the Vault is encrypted with the new passphrase");
                                        return true;
                                    }
                                    Err(e) => {
                                        println!("warden: unlock failed: {e}");
                                        note = format!("  ({e}; try again)");
                                        ask = Ask::Pass;
                                    }
                                }
                            }
                            Ask::Pass => {
                                let result = vault.unlock(&buf);
                                wipe(&mut buf);
                                match result {
                                    Ok(_) => {
                                        secure(false);
                                        done(glass);
                                        println!("warden: the Vault is unlocked");
                                        return true;
                                    }
                                    Err(e) if e.starts_with("recovery needed: ") => {
                                        reason = String::from(&e["recovery needed: ".len()..]);
                                        reason = reason[..1].to_uppercase() + &reason[1..];
                                        println!("warden: the Vault needs its recovery key: {e}");
                                        ask = Ask::Recovery;
                                    }
                                    Err(e) => {
                                        println!("warden: unlock failed: {e}");
                                        note = format!("  ({e}; try again)");
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

impl Warden {
    /// The time, with the `/clock` offset (see shell::reflex::Local::Clock).
    fn now(&self) -> u64 {
        (rt::unix_time() as i64 + self.desk.clock_offset).max(0) as u64
    }

    /// Runs the tasks that are due. Their results reach the person through
    /// the canvas, the timeline and the Seal strip (or the Seal, if a run
    /// is over its budget).
    fn tick(&mut self) {
        let now = self.now();
        self.desk.active().today = shell::weft::date::iso((now / 86_400) as i64);
        let ran = self.desk.tick(&mut RemoteStore(&mut self.vault), now);
        if !ran.is_empty() {
            for out in &ran {
                println!("warden: task ran: {}", out.for_model());
            }
            self.draw();
        }
    }

    fn result(&mut self, req: u32, out: &Outcome) -> Vec<u8> {
        let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
        let line = shell::result_line(out, &rows);
        self.draw();
        Writer::new(msg::RESULT)
            .u32(msg::REQ, req)
            .str(msg::TEXT, &out.for_model())
            .str(msg::LINE, &line)
            .u8(msg::ERROR, out.is_error() as u8)
            .finish()
    }

    fn request(&mut self, data: &[u8]) -> Vec<u8> {
        let Some(r) = Reader::new(data) else { return Writer::new(msg::FAILED).str(msg::TEXT, "malformed").finish() };
        let req = r.u32(msg::REQ).unwrap_or(0);
        let now = self.now();
        // Skills and app actions see one date for the whole request.
        self.desk.active().today = shell::weft::date::iso((now / 86_400) as i64);
        let ok = Writer::new(msg::OK).u32(msg::REQ, req).finish();
        match r.kind {
            msg::RUN => {
                let agent = r.string(msg::AGENT);
                // The conductor may run programs for Reflex, but it can't
                // claim to be the person: their changes are never mediated.
                let agent = if agent == "person" { String::from("reflex") } else { agent };
                let out = self.desk.active().run(&mut RemoteStore(&mut self.vault), &r.string(msg::PROGRAM), &agent, r.str(msg::TITLE), false, now);
                self.result(req, &out)
            }
            msg::TOOL => {
                let input = web::json::parse(&r.string(msg::INPUT)).unwrap_or(web::json::Value::Null);
                let out = shell::tools::run(self.desk.active(), &mut RemoteStore(&mut self.vault), &r.string(msg::NAME), &input, now);
                if let Some(p) = input.str("program") {
                    self.desk.note_program(p, matches!(out, Outcome::Shown(_)));
                }
                self.result(req, &out)
            }
            msg::UNDO => {
                let out = self.desk.active().undo(&mut RemoteStore(&mut self.vault), None, now);
                self.result(req, &out)
            }
            msg::REJECT => {
                let out = match self.desk.active().reject() {
                    Some(what) => Outcome::Denied(format!("you declined: {what}")),
                    None => Outcome::Error(String::from("nothing is waiting for approval")),
                };
                self.result(req, &out)
            }
            msg::TURN => {
                // The previous turn is over: Reflex may learn its phrasing.
                let said = r.string(msg::TEXT);
                self.desk.begin_turn(&mut RemoteStore(&mut self.vault), &said);
                ok
            }
            msg::RECORD => {
                let count = r.u32(msg::COUNT).unwrap_or(0) as usize;
                let _ = self.desk.active().record(&mut RemoteStore(&mut self.vault), &r.string(msg::CAUSE), "person", &r.string(msg::SUMMARY), count, now);
                self.draw();
                ok
            }
            msg::LOCAL if r.string(msg::TEXT).trim().eq_ignore_ascii_case("install update") => {
                let (text, ok) = match self.prepare_update() {
                    Ok(t) => (t, true),
                    Err(e) => (e, false),
                };
                self.draw();
                Writer::new(msg::RESULT).u32(msg::REQ, req).str(msg::TEXT, &text).str(msg::LINE, if ok { "update pending" } else { "update refused" }).finish()
            }
            msg::LOCAL => {
                let text = r.string(msg::TEXT);
                let learned = matches!(self.desk.reflex.lookup(&text), Some(shell::reflex::Local::Program(_)));
                // Text arrives through the conductor, so it acts as "reflex":
                // mediated, and never able to approve.
                match self.desk.local(&mut RemoteStore(&mut self.vault), &text, "reflex", now) {
                    Some(out) => {
                        if learned {
                            println!("warden: answered locally from a learned phrasing");
                        }
                        let mut reply = self.result(req, &out);
                        if learned {
                            reply = Writer::new(msg::RESULT)
                                .u32(msg::REQ, req)
                                .str(msg::TEXT, &format!("(answered on this machine, from a phrase you used before) {}", out.for_model()))
                                .str(msg::LINE, &Reader::new(&reply).map(|r| r.string(msg::LINE)).unwrap_or_default())
                                .u8(msg::ERROR, out.is_error() as u8)
                                .finish();
                        }
                        reply
                    }
                    None => Writer::new(msg::FAILED).u32(msg::REQ, req).str(msg::TEXT, "not local").finish(),
                }
            }
            msg::EDIT => {
                let out = match self.desk.active().begin_edit(&mut RemoteStore(&mut self.vault)) {
                    Ok(title) => {
                        println!("warden: editing “{title}”");
                        Outcome::Unchanged(title)
                    }
                    Err(e) => Outcome::Error(e),
                };
                self.result(req, &out)
            }
            msg::KEY => {
                use shell::editor::Key;
                let key = match (r.str(msg::CHAR).and_then(|c| c.chars().next()), r.u32(msg::CODE).map(|c| c as u16)) {
                    (Some(c), _) => Some(Key::Char(c)),
                    (None, Some(input::KEY_BACKSPACE)) => Some(Key::Backspace),
                    (None, Some(input::KEY_DELETE)) => Some(Key::Delete),
                    (None, Some(input::KEY_ENTER)) => Some(Key::Enter),
                    (None, Some(input::KEY_LEFT)) => Some(Key::Left),
                    (None, Some(input::KEY_RIGHT)) => Some(Key::Right),
                    (None, Some(input::KEY_UP)) => Some(Key::Up),
                    (None, Some(input::KEY_DOWN)) => Some(Key::Down),
                    (None, Some(input::KEY_HOME)) => Some(Key::Home),
                    (None, Some(input::KEY_END)) => Some(Key::End),
                    _ => None,
                };
                if let Some(k) = key {
                    self.desk.active().edit_key(k);
                    self.draw();
                }
                ok
            }
            msg::STOP => {
                let out = self.desk.active().end_edit(&mut RemoteStore(&mut self.vault), now);
                self.result(req, &out)
            }
            msg::SCRUB => {
                let out = if self.desk.active().scrub_start() {
                    Outcome::Unchanged(self.scrub_text())
                } else {
                    Outcome::Error(String::from("nothing has happened yet"))
                };
                self.result(req, &out)
            }
            msg::SCRUB_KEY => {
                let out = match r.u32(msg::CODE).map(|c| c as u16) {
                    Some(input::KEY_ENTER) => self.desk.active().scrub_act(&mut RemoteStore(&mut self.vault), now),
                    Some(input::KEY_LEFT | input::KEY_UP) => {
                        self.desk.active().scrub_move(-1);
                        Outcome::Unchanged(self.scrub_text())
                    }
                    Some(input::KEY_RIGHT | input::KEY_DOWN) => {
                        self.desk.active().scrub_move(1);
                        Outcome::Unchanged(self.scrub_text())
                    }
                    _ => Outcome::Unchanged(self.scrub_text()),
                };
                self.result(req, &out)
            }
            msg::SCRUB_END => {
                self.desk.active().scrub_end();
                self.draw();
                ok
            }
            msg::SCHEMA => {
                let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
                Writer::new(msg::RESULT).u32(msg::REQ, req).str(msg::TEXT, &shell::tools::schema(&rows)).finish()
            }
            msg::SAVE => {
                // The conversation log: the conductor's own record, so not
                // mediated, but it can only ever add `message` objects.
                let props: Vec<(&str, String)> = alloc::vec![
                    ("workstream", r.string(msg::WORKSTREAM)),
                    ("role", r.string(msg::ROLE)),
                    ("seq", r.string(msg::SEQ)),
                    ("title", r.string(msg::TITLE)),
                ];
                let props: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let actor = if r.string(msg::ACTOR) == "user" { "user" } else { "claude" };
                match self.vault.put(None, "message", &props, r.get(msg::CONTENT).unwrap_or(&[]), actor, &r.string(msg::CAUSE)) {
                    Ok(_) => ok,
                    Err(e) => Writer::new(msg::FAILED).u32(msg::REQ, req).str(msg::TEXT, &e).finish(),
                }
            }
            msg::HISTORY => {
                let ws = r.string(msg::WORKSTREAM);
                let q = QuerySpec {
                    ty: Some("message"),
                    conds: alloc::vec![(b'=', "workstream", ws.as_str(), None)],
                    order_by: Some("seq"),
                    limit: 10_000,
                    ..Default::default()
                };
                let mut w = Writer::new(msg::ITEMS).u32(msg::REQ, req);
                for card in self.vault.query(&q).unwrap_or_default() {
                    if let Ok(o) = self.vault.get(card.id) {
                        w = w.bytes(msg::ITEM, o.content.as_deref().unwrap_or(&[]));
                    }
                }
                w.finish()
            }
            _ => Writer::new(msg::FAILED).u32(msg::REQ, req).str(msg::TEXT, "unknown request").finish(),
        }
    }

    /// Performs approved external effects (exports to the USB stick), then
    /// records each in the journal as external. Returns the last outcome.
    fn perform_outbox(&mut self) -> Option<Outcome> {
        use rt::proto::media as m;
        let outbox: Vec<shell::Outbound> = core::mem::take(&mut self.desk.active().outbox);
        let mut last = None;
        for out in outbox {
            let result = match self.media {
                None => Err(String::from("there is no USB stick attached")),
                Some(ch) => {
                    let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
                    let mut sent = 0;
                    for id in &out.ids {
                        let Some(row) = rows.iter().find(|r| r.id == *id) else { continue };
                        let content = RemoteStore(&mut self.vault).content(*id).unwrap_or_default();
                        let path = format!(
                            "Atrium export/{}",
                            row.prop("path").map(String::from).unwrap_or_else(|| format!("{}.txt", row.get("title").unwrap_or_default().replace('/', "-")))
                        );
                        let modified = row.prop("modified").map(String::from).or_else(|| row.get("when").map(|d| format!("{d}T12:00:00"))).unwrap_or_default();
                        let msg = Writer::new(m::EXPORT_FILE).u32(m::REQ, 1).str(m::PATH, &path).bytes(m::CONTENT, &content).str(m::MODIFIED, &modified).finish();
                        if rt::send(ch, &msg, &[]).is_ok() {
                            sent += 1;
                        }
                    }
                    let _ = rt::send(ch, &Writer::new(m::EXPORT_END).u32(m::REQ, 1).finish(), &[]);
                    // Wait for mediad's answer: how many it actually wrote.
                    loop {
                        match rt::try_recv(ch) {
                            Ok((data, _)) => {
                                let Some(r) = Reader::new(&data) else { continue };
                                if r.kind == m::EXPORT_DONE {
                                    let done = r.u64(m::DONE).unwrap_or(0) as usize;
                                    break match r.str(m::ERROR) {
                                        Some(e) => Err(format!("{e} after {done} of {sent} files")),
                                        None => Ok(done),
                                    };
                                }
                            }
                            Err(Error::ShouldWait) => {
                                if rt::wait(&[ch], Some(120_000_000)).is_err() {
                                    break Err(String::from("the stick did not answer"));
                                }
                            }
                            Err(e) => break Err(format!("{e:?}")),
                        }
                    }
                }
            };
            println!("warden: export {}: {result:?}", out.cause);
            last = Some(self.desk.active().sent(&mut RemoteStore(&mut self.vault), out, result));
        }
        last
    }

    /// The consent chord: approve whatever is waiting in the Seal.
    /// Reads atrium-update.img off the stick and checks it is signed with
    /// the key Ignition trusts; it then waits in the Seal for the chord.
    fn prepare_update(&mut self) -> Result<String, String> {
        use rt::proto::media as m;
        let key = self.boot_key.ok_or("this machine has no update key")?;
        let ch = self.media.ok_or("no USB stick is plugged in")?;
        rt::send(ch, &Writer::new(m::READ_FILE).u32(m::REQ, 77).str(m::PATH, m::UPDATE_FILE).finish(), &[]).map_err(|_| "the stick went away")?;
        let mut image = Vec::new();
        loop {
            let (data, _) = rt::recv(ch).map_err(|_| "the stick went away")?;
            let Some(r) = Reader::new(&data) else { continue };
            match r.kind {
                m::FILE_DATA => image.extend_from_slice(r.get(m::CONTENT).unwrap_or(&[])),
                m::FILE_END => {
                    if let Some(e) = r.str(m::ERROR) {
                        return Err(String::from(e));
                    }
                    break;
                }
                _ => {}
            }
        }
        let header = sysimage::image::verify_header(&image, &key).map_err(|e| match e {
            sysimage::image::Error::BadSignature => String::from("the update isn't signed with this machine's update key; refused"),
            e => alloc::format!("that isn't a valid Atrium image ({e:?})"),
        })?;
        sysimage::image::verify_payload(&header, &image[sysimage::image::HEADER..]).map_err(|_| "the update's contents don't match its signature; refused")?;
        let version = String::from(header.version_str());
        println!("warden: update {version} on the stick: signature and hash verified; waiting for the chord");
        let text = format!("Atrium {version} is on the stick, signed with this machine's update key. Press Ctrl+Alt+Enter to install it: Atrium restarts into it, and if it doesn't come up, {} comes back.", self.image);
        self.update = Some((image, version));
        Ok(text)
    }

    /// The chord approved an update: write it, then restart into it.
    fn install_update(&mut self, image: Vec<u8>, version: String) {
        self.send(Writer::new(ui::SET_SEAL).str(ui::TEXT, "Installing an update").str(ui::STATUS, &format!("writing Atrium {version}…")).finish());
        match self.vault.install(&image) {
            Ok(text) => {
                println!("warden: update {version} {text}; restarting");
                let ev = Writer::new(msg::APPROVED).u32(msg::REQ, 0).str(msg::TEXT, &format!("Atrium {version} {text}. Restarting…")).str(msg::LINE, "update installed").finish();
                let _ = rt::send(self.conductor, &ev, &[]);
                self.send(Writer::new(ui::SET_SEAL).str(ui::TEXT, "Restarting").str(ui::STATUS, &format!("into Atrium {version}")).finish());
                if let Some(p) = self.power {
                    let _ = rt::send(p, &Writer::new(pmsg::REBOOT).finish(), &[]);
                }
            }
            Err(e) => {
                println!("warden: update {version} failed to install: {e}");
                self.notice = Some(format!("the update couldn't be installed: {e}"));
                self.draw();
            }
        }
    }

    fn on_chord(&mut self) {
        if let Some((image, version)) = self.update.take() {
            self.install_update(image, version);
            return;
        }
        if self.desk.current().pending().is_none() {
            return;
        }
        let now = self.now();
        let mut out = self.desk.active().approve(&mut RemoteStore(&mut self.vault), now);
        if matches!(out, Outcome::Sending { .. }) {
            if let Some(done) = self.perform_outbox() {
                out = done;
            }
        }
        println!("warden: approved in the Seal: {}", out.for_model());
        let rows = RemoteStore(&mut self.vault).rows(None).unwrap_or_default();
        let ev = Writer::new(msg::APPROVED)
            .u32(msg::REQ, 0)
            .str(msg::TEXT, &out.for_model())
            .str(msg::LINE, &shell::result_line(&out, &rows))
            .finish();
        let _ = rt::send(self.conductor, &ev, &[]);
        self.draw();
    }

    /// The power button switches off: every change is already committed
    /// in the Vault, so there's nothing to save, only to say so.
    fn on_power(&mut self, data: &[u8], power: Handle) {
        let Some(r) = Reader::new(data) else { return };
        match r.kind {
            pmsg::READY => println!("warden: power: {}", r.string(pmsg::TEXT)),
            pmsg::BUTTON => {
                println!("warden: power button: shutting down (the Vault is up to date)");
                self.send(Writer::new(ui::SET_SEAL).str(ui::TEXT, "Shutting down").str(ui::STATUS, "everything is saved in the Vault").finish());
                let _ = rt::send(power, &Writer::new(pmsg::OFF).finish(), &[]);
            }
            pmsg::LID => {
                let open = r.u8(pmsg::FLAG).unwrap_or(1) != 0;
                println!("warden: lid {}: screen {}", if open { "open" } else { "closed" }, if open { "on" } else { "off" });
                self.send(Writer::new(ui::BLANK).u8(ui::FLAG, !open as u8).finish());
                if open {
                    self.draw();
                }
            }
            _ => {}
        }
    }

    fn send(&self, data: Vec<u8>) {
        let _ = rt::send(self.glass, &data, &[]);
    }

    /// The canvas (newest views, then the Vault card) and the Seal.
    /// One line about the selected timeline entry.
    fn scrub_text(&self) -> String {
        match (self.desk.current().scrub, self.desk.current().scrub_selected()) {
            (Some(i), Some(e)) => format!(
                "{} of {}: {} — {}",
                i + 1,
                self.desk.current().journal.entries.len(),
                e.summary,
                if e.class != shell::broker::Class::Local {
                    "left this machine: can't be undone"
                } else if e.undone_by.is_some() {
                    "undone (Enter redoes)"
                } else {
                    "Enter undoes"
                }
            ),
            _ => String::from("no history"),
        }
    }

    fn draw(&mut self) {
        let mut n = 0u32;
        // The Seal's proposal: exactly what the pending change would do.
        if let Some((summary, reason, diffs)) = self.desk.active().proposal(&mut RemoteStore(&mut self.vault)) {
            let footer = format!("{reason} · Ctrl+Alt+Enter approves · say “reject” to decline");
            self.send(text_card(n, &format!("Proposed: {summary}"), diffs.iter().map(|d| d.line()), Some(footer), true));
            n += 1;
        }
        // Scrubbing: what the selected entry did, from the Vault's history.
        if let Some(e) = self.desk.current().scrub_selected().cloned() {
            let diffs = RemoteStore(&mut self.vault).diff(&e.cause).unwrap_or_default();
            let mut lines = alloc::vec![
                format!("by {} · {}", e.agent, e.decision),
                match (&e.undone_by, e.class) {
                    (_, shell::broker::Class::External | shell::broker::Class::Financial) => {
                        format!("{} object{} left this machine: it can't be undone", e.objects, if e.objects == 1 { "" } else { "s" })
                    }
                    (Some(by), _) => format!("undone ({by}): Enter redoes it"),
                    (None, _) => format!("{} object{}: Enter undoes it", e.objects, if e.objects == 1 { "" } else { "s" }),
                },
            ];
            lines.extend(diffs.iter().map(|d| d.line()));
            self.send(text_card(n, &format!("History: {}", e.summary), lines.into_iter(), Some(String::from("←/→ move · Enter undo or redo · Esc done")), true));
            n += 1;
        }
        let views: Vec<View> = self.desk.current().canvas.iter().take(3usize.saturating_sub(n as usize)).cloned().collect();
        for v in &views {
            self.send(card(n, v));
            n += 1;
        }
        if let Ok((objects, versions, used, capacity)) = self.vault.stats() {
            let w = Writer::new(ui::SET_CARD)
                .u32(ui::INDEX, n)
                .str(ui::TITLE, "Vault")
                .str(ui::KEY, "Objects")
                .str(ui::VALUE, &format!("{objects}"))
                .str(ui::KEY, "Versions")
                .str(ui::VALUE, &format!("{versions}"))
                .str(ui::KEY, "Disk")
                .str(ui::VALUE, &format!("{} KiB of {} MiB", used / 1024, capacity >> 20));
            self.send(w.finish());
        }
        while self.cards > n + 1 {
            self.cards -= 1;
            self.send(Writer::new(ui::SET_CARD).u32(ui::INDEX, self.cards).finish());
        }
        self.cards = n + 1;

        let d = self.desk.current().delegation.clone();
        let grants = format!("Claude may: read the Vault · change up to {} things{}", d.max_objects, if d.delete { "" } else { ", no deletes" });
        let notice = self.notice.take().map(|n| format!("{n} · ")).unwrap_or_default();
        let status = match (&self.update, self.desk.current().pending()) {
            (Some((_, v)), _) => format!("{notice}approve? install Atrium {v} (signed; restarts) — Ctrl+Alt+Enter"),
            (None, Some((what, why))) => format!("{notice}approve? {what} ({why}) — Ctrl+Alt+Enter"),
            (None, None) if self.desk.current().tainted => String::from("read external content: changes need approval"),
            (None, None) => {
                let tasks = self.desk.current().tasks(&mut RemoteStore(&mut self.vault));
                let active = tasks.iter().filter(|t| t.status == "active").count();
                match tasks.iter().find(|t| t.status == "active") {
                    Some(t) if active == 1 => format!("1 task: {}, {}", t.title, t.every.describe()),
                    _ => format!("{active} task{}", if active == 1 { "" } else { "s" }),
                }
            }
        };
        self.send(Writer::new(ui::SET_SEAL).str(ui::TEXT, &grants).str(ui::STATUS, &status).finish());
        let names = self.desk.workstreams(&mut RemoteStore(&mut self.vault));
        let active = names.iter().position(|n| *n == self.desk.current().workstream).unwrap_or(0);
        let mut w = Writer::new(ui::SET_WORKSTREAMS).u32(ui::INDEX, active as u32);
        for n in &names {
            w = w.str(ui::TEXT, n);
        }
        self.send(w.finish());
        let mut w = Writer::new(ui::SET_TIMELINE);
        for e in &self.desk.current().journal.entries {
            // 0 live, 1 undone, 2 left the machine (can't be undone).
            let flag = match e.class {
                shell::broker::Class::Local | shell::broker::Class::Read => e.undone_by.is_some() as u8,
                _ => 2,
            };
            w = w.str(ui::TEXT, &e.summary).u8(ui::FLAG, flag);
        }
        if let Some(i) = self.desk.current().scrub {
            w = w.u32(ui::CURSOR, i as u32);
        }
        self.send(w.finish());
    }
}

/// A card of text lines (the Seal's proposal, a history entry).
fn text_card(index: u32, title: &str, lines: impl Iterator<Item = String>, footer: Option<String>, alert: bool) -> Vec<u8> {
    let mut w = Writer::new(ui::SET_CARD).u32(ui::INDEX, index).str(ui::TITLE, title).str(ui::COLUMN, "");
    for l in lines.take(14) {
        w = w.str(ui::CELL, &l);
    }
    if let Some(f) = footer {
        w = w.str(ui::FOOTER, &f);
    }
    if alert {
        w = w.u8(ui::PINNED, 1);
    }
    w.finish()
}

/// A view as a canvas card.
fn card(index: u32, v: &View) -> Vec<u8> {
    let mut w = Writer::new(ui::SET_CARD).u32(ui::INDEX, index);
    if v.lens.is_some() {
        w = w.u8(ui::PINNED, 1);
    }
    if let Some((row, col)) = v.caret {
        w = w.u32(ui::CARET_ROW, row as u32).u32(ui::CARET_COL, col as u32);
    }
    let table = |mut w: Writer, title: &str, cols: &[&str], rows: &mut dyn Iterator<Item = Vec<String>>, footer: Option<String>| {
        w = w.str(ui::TITLE, title);
        for c in cols {
            w = w.str(ui::COLUMN, c);
        }
        for row in rows.take(200) {
            for cell in row {
                w = w.str(ui::CELL, &cell);
            }
        }
        if let Some(f) = footer {
            w = w.str(ui::FOOTER, &f);
        }
        w
    };
    // An app's card ends with its actions: what the person can type.
    let actions = (!v.actions.is_empty()).then(|| format!("{}: {}", v.title.to_lowercase(), v.actions.join(" · ")));
    let with_actions = |f: Option<String>| match (f, actions.clone()) {
        (Some(f), Some(a)) => Some(format!("{f}   {a}")),
        (f, a) => f.or(a),
    };
    match &v.body {
        Body::Table { cols, rows, footer } => {
            let cols: Vec<&str> = cols.iter().map(String::as_str).collect();
            let footer = footer.as_ref().map(|(k, t)| {
                let missing = if v.missing > 0 { format!(" ({} without {k})", v.missing) } else { String::new() };
                format!("total {k}: {t}{missing}")
            });
            table(w, &v.title, &cols, &mut rows.iter().cloned(), with_actions(footer))
        }
        Body::List(items) | Body::Grid(items) => table(w, &v.title, &[""], &mut items.iter().map(|i| alloc::vec![i.clone()]), with_actions(None)),
        Body::Number { label, value } => w.str(ui::TITLE, &v.title).str(ui::KEY, label).str(ui::VALUE, value),
        Body::Open { title, text } => table(w, title, &[""], &mut text.lines().map(|l| alloc::vec![String::from(l)]), None),
    }
    .finish()
}
