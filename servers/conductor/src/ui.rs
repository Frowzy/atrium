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
