//! Client side of the glass protocol.

use crate::prompt::Prompt;
use alloc::string::String;
use rt::Handle;
use rt::proto::{Writer, ui as msg};

#[derive(Clone, Copy)]
pub enum Speaker {
    You,
    Claude,
    System,
}

pub struct Ui {
    ch: Handle,
}

impl Ui {
    pub fn new(ch: Handle) -> Self {
        Ui { ch }
    }

    fn send(&self, data: alloc::vec::Vec<u8>) {
        let _ = rt::send(self.ch, &data, &[]);
    }

    pub fn prompt(&self, p: &Prompt) {
        self.send(
            Writer::new(msg::SET_PROMPT)
                .str(msg::TEXT, &p.text())
                .u32(msg::CURSOR, p.cursor() as u32)
                .u8(msg::FOCUSED, 1)
                .finish(),
        );
    }

    pub fn add(&self, who: Speaker, text: &str) {
        let code = match who {
            Speaker::You => msg::SPEAKER_YOU,
            Speaker::Claude => msg::SPEAKER_CLAUDE,
            Speaker::System => msg::SPEAKER_SYSTEM,
        };
        self.send(Writer::new(msg::ADD_MESSAGE).u8(msg::SPEAKER, code).str(msg::TEXT, text).finish());
    }

    pub fn append(&self, text: &str) {
        self.send(Writer::new(msg::APPEND_TEXT).str(msg::TEXT, text).finish());
    }

    pub fn set_last(&self, text: &str) {
        self.send(Writer::new(msg::SET_LAST_TEXT).str(msg::TEXT, text).finish());
    }

    pub fn streaming(&self, on: bool) {
        self.send(Writer::new(msg::SET_STREAMING).u8(msg::FLAG, on as u8).finish());
    }

    pub fn seal(&self, grants: &str, status: &str) {
        self.send(Writer::new(msg::SET_SEAL).str(msg::TEXT, grants).str(msg::STATUS, status).finish());
    }

    pub fn card(&self, index: u32, title: &str, rows: &[(String, String)]) {
        let mut w = Writer::new(msg::SET_CARD).u32(msg::INDEX, index).str(msg::TITLE, title);
        for (k, v) in rows {
            w = w.str(msg::KEY, k).str(msg::VALUE, v);
        }
        self.send(w.finish());
    }
}

impl Ui {
    /// Removes every message: the conversation is a short control channel,
    /// and the canvas holds the state of the work.
    pub fn clear(&self) {
        self.send(Writer::new(msg::CLEAR_MESSAGES).finish());
    }

    pub fn remove_card(&self, index: u32) {
        self.send(Writer::new(msg::SET_CARD).u32(msg::INDEX, index).finish());
    }

    /// Puts a view on the canvas as a card.
    pub fn view(&self, index: u32, v: &shell::view::View) {
        use shell::view::Body;
        let mut w = Writer::new(msg::SET_CARD).u32(msg::INDEX, index);
        let table = |w: Writer, cols: &[&str], rows: &mut dyn Iterator<Item = alloc::vec::Vec<String>>, footer: Option<String>| {
            let mut w = w;
            for c in cols {
                w = w.str(msg::COLUMN, c);
            }
            for row in rows.take(200) {
                for cell in row {
                    w = w.str(msg::CELL, &cell);
                }
            }
            if let Some(f) = footer {
                w = w.str(msg::FOOTER, &f);
            }
            w
        };
        w = match &v.body {
            Body::Table { cols, rows, footer } => {
                let cols: alloc::vec::Vec<&str> = cols.iter().map(String::as_str).collect();
                let footer = footer.as_ref().map(|(k, t)| alloc::format!("total {k}: {t}"));
                table(w.str(msg::TITLE, &v.title), &cols, &mut rows.iter().cloned(), footer)
            }
            Body::List(items) | Body::Grid(items) => table(w.str(msg::TITLE, &v.title), &[""], &mut items.iter().map(|i| alloc::vec![i.clone()]), None),
            Body::Number { label, value } => w.str(msg::TITLE, &v.title).str(msg::KEY, label).str(msg::VALUE, value),
            Body::Open { title, text } => table(w.str(msg::TITLE, title), &[""], &mut text.lines().map(|l| alloc::vec![String::from(l)]), None),
        };
        self.send(w.finish());
    }

    /// The Seal's timeline of effects.
    pub fn timeline(&self, entries: &[shell::broker::Entry]) {
        let mut w = Writer::new(msg::SET_TIMELINE);
        for e in entries {
            w = w.str(msg::TEXT, &e.summary).u8(msg::FLAG, e.undone_by.is_some() as u8);
        }
        self.send(w.finish());
    }
}
