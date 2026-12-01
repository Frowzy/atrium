//! Client side of the glass protocol.

use crate::prompt::Prompt;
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
        self.prompt_focus(p, true);
    }

    pub fn prompt_focus(&self, p: &Prompt, focused: bool) {
        self.send(
            Writer::new(msg::SET_PROMPT)
                .str(msg::TEXT, &p.text())
                .u32(msg::CURSOR, p.cursor() as u32)
                .u8(msg::FOCUSED, focused as u8)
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


}

impl Ui {
    /// Removes every message: the conversation is a short control channel,
    /// and the canvas holds the state of the work.
    pub fn clear(&self) {
        self.send(Writer::new(msg::CLEAR_MESSAGES).finish());
    }

    /// Link and network status in the top bar.
    pub fn status(&self, text: &str) {
        self.send(Writer::new(msg::SET_STATUS).str(msg::TEXT, text).finish());
    }
}
