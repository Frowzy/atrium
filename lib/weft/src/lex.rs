//! Tokens. `//` starts a comment; strings are "double-quoted" with \n \t \" \\.

use crate::{Error, Pos};
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    /// A number literal, already scaled (see [`crate::num`]).
    Num(i64),
    Str(String),
    /// Punctuation and operators, as written: ( ) { } [ ] , : ; . = == != < <= > >= + - * / % ->
    P(&'static str),
    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub pos: Pos,
}

const PUNCT: [&str; 23] = ["->", "==", "!=", "<=", ">=", "(", ")", "{", "}", "[", "]", ",", ":", ";", ".", "=", "<", ">", "+", "-", "*", "/", "%"];

pub fn lex(src: &str) -> Result<Vec<Token>, Error> {
    let b = src.as_bytes();
    let (mut i, mut line, mut col) = (0usize, 1u32, 1u32);
    let mut out = Vec::new();
    while i < b.len() {
        let pos = Pos { line, col };
        let c = b[i];
        if c == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            col += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            col += (i - start) as u32;
            out.push(Token { tok: Tok::Ident(src[start..i].into()), pos });
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            // A fraction only if a digit follows the dot (so `xs.len` style stays apart).
            if i + 1 < b.len() && b[i] == b'.' && b[i + 1].is_ascii_digit() {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            col += (i - start) as u32;
            let v = crate::num::parse(&src[start..i]).ok_or_else(|| Error::new(pos, "number", "this number is too large or has more than 6 decimals", ""))?;
            out.push(Token { tok: Tok::Num(v), pos });
            continue;
        }
        if c == b'"' {
            i += 1;
            col += 1;
            let mut s = String::new();
            loop {
                let Some(ch) = src[i..].chars().next() else {
                    return Err(Error::new(pos, "syntax", "this text never ends", "close it with \""));
                };
                i += ch.len_utf8();
                col += 1;
                match ch {
                    '"' => break,
                    '\n' => return Err(Error::new(pos, "syntax", "text can't span lines", "use \\n for a line break")),
                    '\\' => {
                        let e = src[i..].chars().next().unwrap_or(' ');
                        i += e.len_utf8();
                        col += 1;
                        s.push(match e {
                            'n' => '\n',
                            't' => '\t',
                            '"' => '"',
                            '\\' => '\\',
                            _ => return Err(Error::new(Pos { line, col }, "syntax", "unknown escape", "use \\n, \\t, \\\" or \\\\")),
                        });
                    }
                    ch => s.push(ch),
                }
            }
            out.push(Token { tok: Tok::Str(s), pos });
            continue;
        }
        let rest = &src[i..];
        let Some(p) = PUNCT.iter().find(|p| rest.starts_with(**p)) else {
            let ch = rest.chars().next().unwrap();
            let hint = match ch {
                '&' | '|' | '!' => "write and, or, not",
                '\'' => "text uses double quotes",
                _ => "",
            };
            return Err(Error::new(pos, "syntax", &alloc::format!("unexpected character '{ch}'"), hint));
        };
        i += p.len();
        col += p.len() as u32;
        out.push(Token { tok: Tok::P(p), pos });
    }
    out.push(Token { tok: Tok::Eof, pos: Pos { line, col } });
    Ok(out)
}
