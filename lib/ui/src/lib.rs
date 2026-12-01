//! The Atrium frame: workstream bar, canvas with conversation and Surfaces,
//! the Prompt, and the Seal strip. M0 renders the whole frame from a plain
//! model on every change; damage tracking arrives with the compositor in M1.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use gfx::font::{Font, Weight};
use gfx::{Rect, Surface};

pub mod theme {
    use gfx::Rgb;
    pub const PAPER: Rgb = Rgb(0xF3EEE6);
    pub const PAPER_DEEP: Rgb = Rgb(0xEAE3D8);
    pub const INK: Rgb = Rgb(0x2A2521);
    pub const INK_SOFT: Rgb = Rgb(0x7A7066);
    pub const RULE: Rgb = Rgb(0xDCD2C4);
    pub const ACCENT: Rgb = Rgb(0xC4673F);
    pub const CARD: Rgb = Rgb(0xFBF8F3);
    pub const PROMPT: Rgb = Rgb(0xFFFDFA);
    pub const SEAL_BG: Rgb = Rgb(0x221E1B);
    pub const SEAL_INK: Rgb = Rgb(0xE9E1D6);
    pub const SEAL_SOFT: Rgb = Rgb(0x9C9187);
    pub const SEAL_ACCENT: Rgb = Rgb(0xE0A458);
    pub const ERROR: Rgb = Rgb(0xB3261E);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Speaker {
    You,
    Claude,
    System,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub speaker: Speaker,
    pub text: String,
}

/// A Surface placed on the canvas: key/value rows, or a table.
#[derive(Clone, Debug, Default)]
pub struct Card {
    pub title: String,
    pub rows: Vec<(String, String)>,
    pub table: Option<Table>,
    /// A kept lens (drawn with a marker).
    pub pinned: bool,
    /// The editor's caret (line, column) in a one-column text card.
    pub caret: Option<(usize, usize)>,
}

#[derive(Clone, Debug, Default)]
pub struct Table {
    pub cols: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub footer: Option<String>,
}

/// One effect in the Seal's undo timeline.
#[derive(Clone, Debug, Default)]
pub struct Mark {
    pub label: String,
    pub undone: bool,
    /// It left the machine: recorded, but it can't be undone.
    pub external: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub workstreams: Vec<String>,
    pub active: usize,
    pub clock: String,
    pub messages: Vec<Message>,
    pub cards: Vec<Card>,
    pub prompt: String,
    /// Cursor position in characters.
    pub cursor: usize,
    pub prompt_focused: bool,
    pub placeholder: String,
    /// Left side of the Seal strip: what Claude may currently do.
    pub seal_grants: String,
    /// Right side of the Seal strip: tasks, network, etc.
    pub seal_status: String,
    /// True while Claude is streaming an answer (shows a live marker).
    pub streaming: bool,
    /// The Seal's timeline of effects, oldest first; `cursor` is the one
    /// being inspected (scrubbing), if any.
    pub timeline: Vec<Mark>,
    pub cursor_mark: Option<usize>,
    /// Link and network status, shown in the top bar.
    pub status: String,
}

pub struct Fonts {
    pub body: Font,
    pub bold: Font,
    pub small: Font,
    pub small_bold: Font,
}

impl Fonts {
    /// Picks font sizes for a screen: body text is about 1/36 of the height.
    pub fn for_screen(_width: i32, height: i32) -> Self {
        let body = (height / 36).clamp(16, 40) as u32;
        let small = (body * 4 / 5).max(14);
        Fonts {
            body: Font::new(body, Weight::Regular),
            bold: Font::new(body, Weight::Bold),
            small: Font::new(small, Weight::Regular),
            small_bold: Font::new(small, Weight::Bold),
        }
    }
}

/// Word-wraps `text` to at most `cols` characters per line.
pub fn wrap(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(8);
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut len = 0usize;
        for word in para.split(' ') {
            let wlen = word.chars().count();
            if len > 0 && len + 1 + wlen > cols {
                lines.push(core::mem::take(&mut line));
                len = 0;
            }
            if wlen > cols {
                // Hard-break words longer than a line.
                for c in word.chars() {
                    if len == cols {
                        lines.push(core::mem::take(&mut line));
                        len = 0;
                    }
                    line.push(c);
                    len += 1;
                }
                continue;
            }
            if len > 0 {
                line.push(' ');
                len += 1;
            }
            line.push_str(word);
            len += wlen;
        }
        lines.push(line);
    }
    lines
}

struct Layout {
    top: Rect,
    canvas: Rect,
    prompt: Rect,
    seal: Rect,
    unit: i32,
}

fn layout(s: &Surface, fonts: &Fonts) -> Layout {
    let (w, h) = (s.width(), s.height());
    let u = fonts.body.cell_height();
    let top = Rect::new(0, 0, w, u * 2);
    let seal_h = u * 17 / 10;
    let seal = Rect::new(0, h - seal_h, w, seal_h);
    let margin = (w / 24).max(u);
    let prompt_h = u * 22 / 10;
    let prompt = Rect::new(margin, seal.y - prompt_h - u * 6 / 10, w - 2 * margin, prompt_h);
    let canvas = Rect::new(margin, top.bottom() + u, w - 2 * margin, prompt.y - top.bottom() - 2 * u);
    Layout { top, canvas, prompt, seal, unit: u }
}

pub fn render(model: &Model, fonts: &mut Fonts, s: &mut Surface) {
    let l = layout(s, fonts);
    s.reset_clip();
    s.fill(theme::PAPER);
    draw_top(model, fonts, s, &l);
    draw_canvas(model, fonts, s, &l);
    draw_prompt(model, fonts, s, &l);
    draw_seal(model, fonts, s, &l);
}

fn draw_top(model: &Model, fonts: &mut Fonts, s: &mut Surface, l: &Layout) {
    let u = l.unit;
    s.fill_rect(l.top, theme::PAPER_DEEP);
    s.fill_rect(Rect::new(0, l.top.bottom() - 1, l.top.w, 1), theme::RULE);
    let mut x = l.canvas.x;
    let ty = l.top.y + (l.top.h - u) / 2;
    for (i, name) in model.workstreams.iter().enumerate() {
        let label_w = fonts.body.text_width(name) + 2 * fonts.body.advance();
        let pill = Rect::new(x - u / 2, l.top.y + u / 4, label_w + u, l.top.h - u / 2);
        if i == model.active {
            s.fill_round_rect(pill, u / 2, theme::CARD);
            s.stroke_round_rect(pill, u / 2, 1, theme::RULE);
            fonts.body.draw_char(s, x, ty, '•', theme::ACCENT);
            fonts.bold.draw_text(s, x + 2 * fonts.body.advance(), ty, name, theme::INK);
        } else {
            fonts.body.draw_char(s, x, ty, '•', theme::INK_SOFT);
            fonts.body.draw_text(s, x + 2 * fonts.body.advance(), ty, name, theme::INK_SOFT);
        }
        x = pill.right() + u;
    }
    fonts.body.draw_char(s, x, ty, '+', theme::INK_SOFT);
    let cw = fonts.body.text_width(&model.clock);
    fonts.body.draw_text(s, l.canvas.right() - cw, ty, &model.clock, theme::INK_SOFT);
    if !model.status.is_empty() {
        let sy = l.top.y + (l.top.h - fonts.small.cell_height()) / 2;
        let sw = fonts.small.text_width(&model.status);
        let sx = (l.canvas.right() - cw - u - sw).max(x + 2 * u);
        fonts.small.draw_text(s, sx, sy, &model.status, theme::INK_SOFT);
    }
}

fn draw_canvas(model: &Model, fonts: &mut Fonts, s: &mut Surface, l: &Layout) {
    let u = l.unit;
    let adv = fonts.body.advance();
    let label_cols = 8;
    let text_x = l.canvas.x + label_cols * adv;
    let max_cols = ((l.canvas.w - label_cols * adv) / adv).clamp(20, 96) as usize;
    let line_h = u * 13 / 10;

    // State first: cards (the work) take the top of the canvas; the
    // conversation is a short control channel underneath.
    let card_h = card_block_height(model, fonts, l).min(l.canvas.h * 3 / 4);
    let msg_area = Rect::new(l.canvas.x, l.canvas.y + card_h, l.canvas.w, l.canvas.h - card_h);

    // Lay out every message, then keep only the lines that fit (newest last).
    let mut lines: Vec<(Option<Speaker>, String, Speaker)> = Vec::new();
    for (i, m) in model.messages.iter().enumerate() {
        let mut text = m.text.clone();
        let live = model.streaming && i + 1 == model.messages.len() && m.speaker == Speaker::Claude;
        if live {
            text.push_str(" ▍");
        }
        for (j, line) in wrap(&text, max_cols).into_iter().enumerate() {
            lines.push((if j == 0 { Some(m.speaker) } else { None }, line, m.speaker));
        }
        lines.push((None, String::new(), m.speaker));
    }
    let fit = (msg_area.h / line_h).max(1) as usize;
    let skip = lines.len().saturating_sub(fit);
    let mut y = msg_area.y + if card_h > 0 { u / 2 } else { 0 };
    s.set_clip(msg_area);
    for (label, text, speaker) in lines.into_iter().skip(skip) {
        if let Some(sp) = label {
            let (name, color) = match sp {
                Speaker::You => ("you", theme::INK_SOFT),
                Speaker::Claude => ("claude", theme::ACCENT),
                Speaker::System => ("atrium", theme::INK_SOFT),
            };
            fonts.small_bold.draw_text(s, l.canvas.x, y + (u - fonts.small.cell_height()) / 2, name, color);
        }
        let color = if speaker == Speaker::System { theme::INK_SOFT } else { theme::INK };
        fonts.body.draw_text(s, text_x, y, &text, color);
        y += line_h;
    }
    s.reset_clip();

    // Cards, side by side; a table card gets the room it needs.
    if model.cards.is_empty() {
        return;
    }
    let gap = u;
    let avail = l.canvas.w;
    let natural: Vec<i32> = model.cards.iter().map(|c| card_width(c, fonts, u)).collect();
    let total: i32 = natural.iter().sum::<i32>() + gap * (natural.len() as i32 - 1);
    let mut x = l.canvas.x;
    let top = l.canvas.y;
    s.set_clip(Rect::new(l.canvas.x, top, l.canvas.w, card_h));
    for (card, nat) in model.cards.iter().zip(natural) {
        let w = if total > avail { (nat * (avail - gap * (model.cards.len() as i32 - 1)) / total).max(u * 6) } else { nat };
        let h = card_height(card, fonts, l).min(card_h - u / 2);
        let r = Rect::new(x, top, w, h);
        s.fill_round_rect(r, u / 2, theme::CARD);
        s.stroke_round_rect(r, u / 2, 1, theme::RULE);
        let mut ty = r.y + u / 2;
        if card.pinned {
            s.fill_rect(Rect::new(r.x + u / 3, r.y + u / 2, 3, fonts.small.cell_height()), theme::ACCENT);
        }
        if card.caret.is_some() {
            s.stroke_round_rect(r, u / 2, 2, theme::ACCENT);
        }
        fonts.small_bold.draw_text(s, r.x + u, ty, &card.title, theme::ACCENT);
        ty += fonts.small.cell_height() * 3 / 2;
        let sh = fonts.small.cell_height() * 5 / 4;
        if let Some(t) = &card.table {
            draw_table(t, fonts, s, r, ty, u, sh, card.caret);
        } else {
            let key_w = card.rows.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0) as i32 + 2;
            for (k, v) in &card.rows {
                fonts.small.draw_text(s, r.x + u, ty, k, theme::INK_SOFT);
                let vx = r.x + u + key_w * fonts.small.advance();
                let cols = ((r.right() - u - vx) / fonts.small.advance()).max(4) as usize;
                let shown: String = v.chars().take(cols).collect();
                fonts.small.draw_text(s, vx, ty, &shown, theme::INK);
                ty += sh;
            }
        }
        x += w + gap;
    }
    s.reset_clip();
}

fn col_widths(t: &Table) -> Vec<usize> {
    // Text (one column) gets room; tables keep columns narrow.
    let cap = if t.cols.len() == 1 { 64 } else { 28 };
    t.cols
        .iter()
        .enumerate()
        .map(|(i, c)| t.rows.iter().map(|r| r.get(i).map_or(0, |v| v.chars().count())).max().unwrap_or(0).max(c.chars().count()).min(cap))
        .collect()
}

fn card_width(card: &Card, fonts: &Fonts, u: i32) -> i32 {
    let adv = fonts.small.advance();
    let chars = match &card.table {
        Some(t) => col_widths(t).iter().map(|w| w + 2).sum::<usize>().max(t.footer.as_ref().map_or(0, |f| f.chars().count().min(72))),
        None => {
            card.rows.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0) + 2 + card.rows.iter().map(|(_, v)| v.chars().count()).max().unwrap_or(8)
        }
    }
    .max(card.title.chars().count());
    chars as i32 * adv + 2 * u
}

#[allow(clippy::too_many_arguments)]
fn draw_table(t: &Table, fonts: &mut Fonts, s: &mut Surface, r: Rect, mut ty: i32, u: i32, sh: i32, caret: Option<(usize, usize)>) {
    let adv = fonts.small.advance();
    let widths = col_widths(t);
    let draw_row = |fonts: &mut Fonts, s: &mut Surface, cells: &[String], ty: i32, bold: bool| {
        let mut x = r.x + u;
        for (i, w) in widths.iter().enumerate() {
            let v: String = cells.get(i).map_or(String::new(), |c| c.chars().take(*w).collect());
            let f = if bold { &mut fonts.small_bold } else { &mut fonts.small };
            // Numbers line up on the right.
            let numeric = !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-');
            let dx = if numeric { (*w - v.chars().count()) as i32 * adv } else { 0 };
            f.draw_text(s, x + dx, ty, &v, if bold { theme::INK_SOFT } else { theme::INK });
            x += (*w as i32 + 2) * adv;
        }
    };
    draw_row(fonts, s, &t.cols, ty, true);
    ty += sh;
    s.fill_rect(Rect::new(r.x + u, ty - sh / 6, r.w - 2 * u, 1), theme::RULE);
    let room = ((r.bottom() - ty - sh * if t.footer.is_some() { 2 } else { 1 }) / sh).max(1) as usize;
    let shown = if t.rows.len() > room { room - 1 } else { t.rows.len() };
    // While editing, scroll so the caret's line is visible.
    let first = caret.map_or(0, |(row, _)| (row + 1).saturating_sub(shown));
    for (i, row) in t.rows.iter().enumerate().skip(first).take(shown) {
        draw_row(fonts, s, row, ty, false);
        if let Some((_, cc)) = caret.filter(|(cr, _)| *cr == i) {
            s.fill_rect(Rect::new(r.x + u + cc.min(widths[0]) as i32 * adv, ty + 1, 2, fonts.small.cell_height() - 2), theme::ACCENT);
        }
        ty += sh;
    }
    if shown < t.rows.len() {
        fonts.small.draw_text(s, r.x + u, ty, &alloc::format!("… {} more", t.rows.len() - shown), theme::INK_SOFT);
        ty += sh;
    }
    if let Some(f) = &t.footer {
        fonts.small_bold.draw_text(s, r.x + u, ty, f, theme::INK);
    }
}

fn card_height(card: &Card, fonts: &Fonts, l: &Layout) -> i32 {
    let sh = fonts.small.cell_height();
    // Tables: header, rows, footer, and a spare line ("… more" or the caret's).
    let lines = match &card.table {
        Some(t) => t.rows.len() as i32 + 2 + t.footer.is_some() as i32,
        None => card.rows.len() as i32,
    };
    l.unit + sh * 3 / 2 + lines * sh * 5 / 4
}

fn card_block_height(model: &Model, fonts: &Fonts, l: &Layout) -> i32 {
    model.cards.iter().map(|c| card_height(c, fonts, l)).max().map_or(0, |h| h + l.unit)
}

fn draw_prompt(model: &Model, fonts: &mut Fonts, s: &mut Surface, l: &Layout) {
    let u = l.unit;
    let r = l.prompt;
    s.fill_round_rect(r, r.h / 2, theme::PROMPT);
    let border = if model.prompt_focused { theme::ACCENT } else { theme::RULE };
    s.stroke_round_rect(r, r.h / 2, if model.prompt_focused { 2 } else { 1 }, border);
    let adv = fonts.body.advance();
    let ty = r.y + (r.h - u) / 2;
    let x0 = r.x + u;
    fonts.bold.draw_char(s, x0, ty, '›', theme::ACCENT);
    let tx = x0 + 2 * adv;
    let cols = ((r.right() - u * 3 - tx) / adv).max(8) as usize;
    if model.prompt.is_empty() {
        fonts.body.draw_text(s, tx, ty, &model.placeholder, theme::INK_SOFT);
        if model.prompt_focused {
            s.fill_rect(Rect::new(tx - 1, ty + u / 8, 2, u * 3 / 4), theme::ACCENT);
        }
    } else {
        // Scroll horizontally so the cursor stays visible.
        let chars: Vec<char> = model.prompt.chars().collect();
        let start = model.cursor.saturating_sub(cols.saturating_sub(1));
        let visible: String = chars.iter().skip(start).take(cols).collect();
        fonts.body.draw_text(s, tx, ty, &visible, theme::INK);
        if model.prompt_focused {
            let cx = tx + (model.cursor - start) as i32 * adv;
            s.fill_rect(Rect::new(cx - 1, ty + u / 8, 2, u * 3 / 4), theme::ACCENT);
        }
    }
    fonts.body.draw_char(s, r.right() - u - adv, ty, '⏎', theme::INK_SOFT);
}

fn draw_seal(model: &Model, fonts: &mut Fonts, s: &mut Surface, l: &Layout) {
    let r = l.seal;
    s.fill_rect(r, theme::SEAL_BG);
    let sh = fonts.small.cell_height();
    let adv = fonts.small.advance();
    let ty = r.y + (r.h - sh) / 2;
    let x = l.canvas.x;
    fonts.small_bold.draw_text(s, x, ty, "◆ SEAL", theme::SEAL_ACCENT);
    let gx = x + 8 * adv;
    // Right side: the effects timeline (newest last), then status and undo.
    let right = alloc::format!("{}   [undo]", model.seal_status);
    let rw = fonts.small.text_width(&right);
    let mut rx = l.canvas.right() - rw;
    fonts.small.draw_text(s, rx, ty, &right, theme::SEAL_SOFT);
    // Six entries; while scrubbing, the window follows the cursor.
    let end = model.cursor_mark.map_or(model.timeline.len(), |c| (c + 2).min(model.timeline.len()));
    let first = end.saturating_sub(6);
    for (i, m) in model.timeline.iter().enumerate().take(end).skip(first).rev() {
        let selected = model.cursor_mark == Some(i);
        let max = if selected { 40 } else { 16 };
        let mut label: String = m.label.chars().take(max).collect();
        if m.label.chars().count() > max {
            label.push('…');
        }
        let text = alloc::format!("{} {label}", if m.external { '→' } else if m.undone { '←' } else { '•' });
        let w = fonts.small.text_width(&text) + 2 * adv;
        if rx - w < gx + 30 * adv {
            break;
        }
        rx -= w;
        let color = if selected {
            theme::SEAL_ACCENT
        } else if m.undone {
            theme::SEAL_SOFT
        } else {
            theme::SEAL_INK
        };
        if selected {
            s.fill_round_rect(Rect::new(rx - adv / 2, r.y + r.h / 6, w - adv, r.h * 2 / 3), r.h / 4, gfx::Rgb(0x3A332D));
        }
        fonts.small.draw_text(s, rx, ty, &text, color);
        if m.undone {
            s.fill_rect(Rect::new(rx + 2 * adv, ty + sh / 2, fonts.small.text_width(&label), 1), theme::SEAL_SOFT);
        }
    }
    s.set_clip(Rect::new(gx, r.y, (rx - gx - 2 * adv).max(0), r.h));
    fonts.small.draw_text(s, gx, ty, &model.seal_grants, theme::SEAL_INK);
    s.reset_clip();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_respects_width_and_newlines() {
        let lines = wrap("the quick brown fox jumps over the lazy dog", 10);
        assert!(lines.iter().all(|l| l.chars().count() <= 10));
        assert_eq!(lines.join(" "), "the quick brown fox jumps over the lazy dog");
        assert_eq!(wrap("a\nb", 10), ["a", "b"]);
        assert_eq!(wrap("abcdefghijklmnop", 8), ["abcdefgh", "ijklmnop"]);
    }
}
