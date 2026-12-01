//! The system text editor: the lens every text object opens in. Sans-IO,
//! so the broker (which owns the canvas) and the simulator run the same
//! code. A save is a `Write` changeset by the person: a new revision, in the
//! journal, undoable like anything else.

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Backspace,
    Delete,
    Enter,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

#[derive(Clone, Debug)]
pub struct Editor {
    pub id: u64,
    pub version: u32,
    pub title: String,
    lines: Vec<Vec<char>>,
    row: usize,
    col: usize,
    pub dirty: bool,
}

impl Editor {
    /// Opens `text` with the caret at the very end (where notes grow).
    pub fn new(id: u64, version: u32, title: &str, text: &str) -> Self {
        let lines: Vec<Vec<char>> = text.split('\n').map(|l| l.chars().collect()).collect();
        let row = lines.len() - 1;
        let col = lines[row].len();
        Editor { id, version, title: title.into(), lines, row, col, dirty: false }
    }

    pub fn text(&self) -> String {
        self.lines.iter().map(|l| l.iter().collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    pub fn caret(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    pub fn key(&mut self, k: Key) {
        let len = |e: &Self, r: usize| e.lines[r].len();
        match k {
            Key::Char(c) => {
                self.lines[self.row].insert(self.col, c);
                self.col += 1;
                self.dirty = true;
            }
            Key::Enter => {
                let rest = self.lines[self.row].split_off(self.col);
                self.lines.insert(self.row + 1, rest);
                self.row += 1;
                self.col = 0;
                self.dirty = true;
            }
            Key::Backspace => {
                if self.col > 0 {
                    self.col -= 1;
                    self.lines[self.row].remove(self.col);
                    self.dirty = true;
                } else if self.row > 0 {
                    let line = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = len(self, self.row);
                    self.lines[self.row].extend(line);
                    self.dirty = true;
                }
            }
            Key::Delete => {
                if self.col < len(self, self.row) {
                    self.lines[self.row].remove(self.col);
                    self.dirty = true;
                } else if self.row + 1 < self.lines.len() {
                    let next = self.lines.remove(self.row + 1);
                    self.lines[self.row].extend(next);
                    self.dirty = true;
                }
            }
            Key::Left => {
                if self.col > 0 {
                    self.col -= 1;
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = len(self, self.row);
                }
            }
            Key::Right => {
                if self.col < len(self, self.row) {
                    self.col += 1;
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            Key::Up => {
                if self.row > 0 {
                    self.row -= 1;
                    self.col = self.col.min(len(self, self.row));
                }
            }
            Key::Down => {
                if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = self.col.min(len(self, self.row));
                }
            }
            Key::Home => self.col = 0,
            Key::End => self.col = len(self, self.row),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_keeps_the_text_exact() {
        let mut e = Editor::new(1, 1, "Garden 4", "# Garden 4\n\nPlanted garlic.\n");
        assert_eq!(e.caret(), (3, 0));
        for c in "Water daily.".chars() {
            e.key(Key::Char(c));
        }
        assert_eq!(e.text(), "# Garden 4\n\nPlanted garlic.\nWater daily.");
        e.key(Key::Up);
        e.key(Key::End);
        e.key(Key::Backspace);
        e.key(Key::Char('!'));
        e.key(Key::Home);
        e.key(Key::Backspace); // joins with the empty line above
        assert_eq!(e.text(), "# Garden 4\nPlanted garlic!\nWater daily.");
        e.key(Key::End);
        e.key(Key::Enter);
        e.key(Key::Char('x'));
        e.key(Key::Left);
        e.key(Key::Delete);
        assert_eq!(e.text(), "# Garden 4\nPlanted garlic!\n\nWater daily.");
        assert!(e.dirty);
    }
}
