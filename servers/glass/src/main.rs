//! glass: owns the framebuffer and renders the Atrium frame from model
//! updates sent by the conductor. The only process that can draw.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use rt::proto::{Reader, ui as msg};
use rt::{Bootstrap, Error, println};
use ui::{Card, Message, Model, Speaker};

rt::entry!(main);

struct Screen {
    fb: *mut u32,
    width: usize,
    height: usize,
    stride: usize,
    swap_rb: bool,
    back: Vec<u32>,
}

impl Screen {
    fn present(&self) {
        for y in 0..self.height {
            let src = &self.back[y * self.width..(y + 1) * self.width];
            let dst = unsafe { self.fb.add(y * self.stride) };
            if self.swap_rb {
                for (x, &p) in src.iter().enumerate() {
                    let q = (p & 0xFF) << 16 | (p & 0xFF00) | (p >> 16) & 0xFF;
                    unsafe { dst.add(x).write_volatile(q) };
                }
            } else {
                unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), dst, self.width) };
            }
        }
    }
}

fn cfg_num(boot: &Bootstrap, key: &str) -> usize {
    boot.config_str(key).and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn clock() -> String {
    let t = rt::unix_time();
    let (h, m) = ((t / 3600) % 24, (t / 60) % 60);
    alloc::format!("{h:02}:{m:02} UTC")
}

fn main(mut boot: Bootstrap) {
    let fb_handle = boot.take("fb").expect("no framebuffer capability");
    let ui_channel = boot.take("ui").expect("no ui channel");
    // The broker's channel: only it may draw the Seal and the canvas.
    let seal_channel = boot.take("seal");
    let (width, height, stride) = (cfg_num(&boot, "width"), cfg_num(&boot, "height"), cfg_num(&boot, "stride"));
    let swap_rb = boot.config_str("format") == Some("rgbx");
    let (fb, _) = rt::mem_map(fb_handle).expect("cannot map framebuffer");
    let mut screen = Screen { fb: fb as *mut u32, width, height, stride, swap_rb, back: vec![0; width * height] };
    let mut fonts = ui::Fonts::for_screen(width as i32, height as i32);
    let mut model = Model {
        workstreams: vec!["Spark".to_string()],
        clock: clock(),
        placeholder: "ask anything, or type @ to reference something…".to_string(),
        seal_grants: "Claude may: nothing yet".to_string(),
        seal_status: "starting".to_string(),
        ..Default::default()
    };
    println!("glass: {width}x{height} framebuffer mapped; rendering");

    let mut frames = 0u64;
    let mut dirty = true;
    let mut blank = false;
    loop {
        if dirty && blank {
            // The lid is closed: one black frame, then nothing until it opens.
            screen.back.fill(0);
            screen.present();
            dirty = false;
        }
        if dirty {
            model.clock = clock();
            let t0 = rt::now_us();
            let mut surface = gfx::Surface::new(&mut screen.back, width, height, width);
            ui::render(&model, &mut fonts, &mut surface);
            screen.present();
            frames += 1;
            if frames == 1 {
                println!("glass: first frame in {} ms", (rt::now_us() - t0) / 1000);
            }
            dirty = false;
        }
        // Wake at least every 15 s so the clock stays current.
        let channels: Vec<rt::Handle> = core::iter::once(ui_channel).chain(seal_channel).collect();
        match rt::wait(&channels, Some(15_000_000)) {
            Err(Error::TimedOut) => {
                dirty = true;
                continue;
            }
            Err(e) => {
                println!("glass: wait failed: {e:?}");
                return;
            }
            Ok(_) => {}
        }
        // Apply every queued update before drawing once.
        for (i, ch) in channels.iter().enumerate() {
            loop {
                match rt::try_recv(*ch) {
                    Ok((data, _)) => {
                        if i == 1 && Reader::new(&data).is_some_and(|r| r.kind == msg::BLANK) {
                            blank = Reader::new(&data).and_then(|r| r.u8(msg::FLAG)).unwrap_or(0) != 0;
                            println!("glass: screen {}", if blank { "off" } else { "on" });
                        } else {
                            apply(&mut model, &data, i == 1);
                        }
                        dirty = true;
                    }
                    Err(Error::ShouldWait) => break,
                    Err(e) => {
                        println!("glass: a client went away ({e:?})");
                        return;
                    }
                }
            }
        }
    }
}

fn speaker(code: u8) -> Speaker {
    match code {
        msg::SPEAKER_YOU => Speaker::You,
        msg::SPEAKER_CLAUDE => Speaker::Claude,
        _ => Speaker::System,
    }
}

/// Applies one update. `trusted` is the broker's channel: the Seal, its
/// timeline and the canvas are accepted only from there, so nothing the
/// conductor (or Claude through it) sends can fake a consent prompt.
fn apply(model: &mut Model, data: &[u8], trusted: bool) {
    let Some(r) = Reader::new(data) else { return };
    if matches!(r.kind, msg::SET_SEAL | msg::SET_TIMELINE | msg::SET_CARD) && !trusted {
        return;
    }
    match r.kind {
        msg::SET_PROMPT => {
            model.prompt = r.string(msg::TEXT);
            model.cursor = r.u32(msg::CURSOR).unwrap_or(0) as usize;
            model.prompt_focused = r.u8(msg::FOCUSED).unwrap_or(1) != 0;
        }
        msg::ADD_MESSAGE => model
            .messages
            .push(Message { speaker: speaker(r.u8(msg::SPEAKER).unwrap_or(2)), text: r.string(msg::TEXT) }),
        msg::APPEND_TEXT => {
            if let Some(m) = model.messages.last_mut() {
                m.text.push_str(r.str(msg::TEXT).unwrap_or(""));
            }
        }
        msg::SET_LAST_TEXT => {
            if let Some(m) = model.messages.last_mut() {
                m.text = r.string(msg::TEXT);
            }
        }
        msg::SET_STREAMING => model.streaming = r.u8(msg::FLAG).unwrap_or(0) != 0,
        msg::SET_SEAL => {
            model.seal_grants = r.string(msg::TEXT);
            model.seal_status = r.string(msg::STATUS);
        }
        msg::SET_CARD => {
            let index = r.u32(msg::INDEX).unwrap_or(0) as usize;
            let mut card = Card { title: r.string(msg::TITLE), ..Default::default() };
            let mut key = None;
            let mut table = ui::Table::default();
            let mut cells = Vec::new();
            for (tag, v) in r.fields() {
                let s = String::from_utf8_lossy(v).into_owned();
                match tag {
                    msg::KEY => key = Some(s),
                    msg::VALUE => {
                        if let Some(k) = key.take() {
                            card.rows.push((k, s));
                        }
                    }
                    msg::COLUMN => table.cols.push(s),
                    msg::CELL => cells.push(s),
                    msg::FOOTER => table.footer = Some(s),
                    _ => {}
                }
            }
            if !table.cols.is_empty() {
                table.rows = cells.chunks(table.cols.len()).map(<[String]>::to_vec).collect();
                card.table = Some(table);
            }
            card.pinned = r.u8(msg::PINNED).unwrap_or(0) != 0;
            card.caret = r.u32(msg::CARET_ROW).zip(r.u32(msg::CARET_COL)).map(|(a, b)| (a as usize, b as usize));
            if card.rows.is_empty() && card.table.is_none() && card.title.is_empty() {
                if index < model.cards.len() {
                    model.cards.remove(index);
                }
            } else if index < model.cards.len() {
                model.cards[index] = card;
            } else {
                model.cards.push(card);
            }
        }
        msg::SET_TIMELINE => {
            model.timeline.clear();
            for (tag, v) in r.fields() {
                match tag {
                    msg::TEXT => model.timeline.push(ui::Mark { label: String::from_utf8_lossy(v).into_owned(), ..Default::default() }),
                    msg::FLAG => {
                        if let Some(m) = model.timeline.last_mut() {
                            let f = v.first().copied().unwrap_or(0);
                            m.undone = f == 1;
                            m.external = f == 2;
                        }
                    }
                    _ => {}
                }
            }
            model.cursor_mark = r.u32(msg::CURSOR).map(|c| c as usize);
        }
        msg::CLEAR_MESSAGES => model.messages.clear(),
        msg::SET_STATUS => model.status = r.string(msg::TEXT),
        msg::SET_WORKSTREAMS => {
            model.workstreams = r.fields().filter(|(t, _)| *t == msg::TEXT).map(|(_, v)| String::from_utf8_lossy(v).into_owned()).collect();
            model.active = r.u32(msg::INDEX).unwrap_or(0) as usize;
        }
        _ => {}
    }
}
