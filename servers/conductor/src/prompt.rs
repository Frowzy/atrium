//! Line editing for the Prompt.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Default)]
pub struct Prompt {
    chars: Vec<char>,
    cursor: usize,
}

impl Prompt {
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    pub fn insert(&mut self, c: char) {
        if self.chars.len() < 4000 {
            self.chars.insert(self.cursor, c);
            self.cursor += 1;
        }
    }
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        self.chars.remove(self.cursor);
        true
    }
    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        self.chars.remove(self.cursor);
        true
    }
    pub fn left(&mut self) -> bool {
        let moved = self.cursor > 0;
        self.cursor = self.cursor.saturating_sub(1);
        moved
    }
    pub fn right(&mut self) -> bool {
        let moved = self.cursor < self.chars.len();
        self.cursor = (self.cursor + 1).min(self.chars.len());
        moved
    }
    pub fn home(&mut self) -> bool {
        core::mem::replace(&mut self.cursor, 0) != 0
    }
    pub fn end(&mut self) -> bool {
        core::mem::replace(&mut self.cursor, self.chars.len()) != self.chars.len()
    }
    /// Empties the prompt, returning what was typed.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        core::mem::take(&mut self.chars).into_iter().collect()
    }
}
