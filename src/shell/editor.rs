//! Line editor for the serial console: cursor movement, history, tab completion.
//!
//! Understands VT100/xterm escape sequences (what picocom/minicom pass through) and the
//! usual emacs-style control keys:
//!   Left/Right, Ctrl-B/F    move        Home/End, Ctrl-A/E   start/end of line
//!   Up/Down, Ctrl-P/N       history     Tab                  complete command name
//!   Backspace, Delete       delete      Ctrl-U / Ctrl-K      kill to start / end
//!   Ctrl-W                  delete word Ctrl-L               clear screen
//!   Ctrl-C                  cancel line Ctrl-R               redraw line

use crate::console;
use crate::{print, println};
use alloc::string::String;
use alloc::vec::Vec;

const MAX_LINE: usize = 256;
const MAX_HISTORY: usize = 32;

enum Key {
    Char(u8),
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    Tab,
    KillStart,
    KillEnd,
    KillWord,
    Clear,
    Cancel,
    Redraw,
    Ignore,
    /// The session is over (network tty hung up).
    Hangup,
}

pub struct Editor {
    history: Vec<String>,
    last_was_cr: bool,
}

struct Line<'p> {
    prompt: &'p str,
    buf: Vec<u8>,
    cursor: usize,
}

impl Line<'_> {
    /// Redraw the whole line and put the terminal cursor at `self.cursor`.
    fn redraw(&self) {
        print!("\r{}{}\x1b[K", self.prompt, self.as_str());
        let back = self.buf.len() - self.cursor;
        if back > 0 {
            print!("\x1b[{}D", back);
        }
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf).unwrap_or("")
    }

    fn set(&mut self, s: &str) {
        self.buf.clear();
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.truncate(MAX_LINE);
        self.cursor = self.buf.len();
        self.redraw();
    }
}

impl Editor {
    pub const fn new() -> Self {
        Self { history: Vec::new(), last_was_cr: false }
    }

    fn read_key(&mut self) -> Key {
        loop {
            let b = match console::read_input() {
                console::Input::Byte(b) => b,
                console::Input::Redraw => return Key::Redraw,
                console::Input::Hangup => return Key::Hangup,
            };
            // Treat CR, LF and CRLF all as one Enter.
            let was_cr = core::mem::replace(&mut self.last_was_cr, b == b'\r');
            return match b {
                b'\r' => Key::Enter,
                b'\n' if was_cr => continue,
                b'\n' => Key::Enter,
                0x7F | 0x08 => Key::Backspace,
                0x01 => Key::Home,
                0x05 => Key::End,
                0x02 => Key::Left,
                0x06 => Key::Right,
                0x10 => Key::Up,
                0x0E => Key::Down,
                0x09 => Key::Tab,
                0x15 => Key::KillStart,
                0x0B => Key::KillEnd,
                0x17 => Key::KillWord,
                0x0C => Key::Clear,
                0x03 => Key::Cancel,
                0x12 => Key::Redraw,
                0x1B => self.read_escape(),
                0x20..=0x7E => Key::Char(b),
                _ => Key::Ignore,
            };
        }
    }

    /// Parse the rest of an escape sequence: ESC [ <params> <final> or ESC O <final>.
    fn read_escape(&mut self) -> Key {
        match console::read_byte() {
            b'[' => {
                let mut param: u32 = 0;
                loop {
                    let b = console::read_byte();
                    match b {
                        b'0'..=b'9' => param = param * 10 + (b - b'0') as u32,
                        b';' => param = 0,
                        b'A' => return Key::Up,
                        b'B' => return Key::Down,
                        b'C' => return Key::Right,
                        b'D' => return Key::Left,
                        b'H' => return Key::Home,
                        b'F' => return Key::End,
                        b'~' => {
                            return match param {
                                1 | 7 => Key::Home,
                                4 | 8 => Key::End,
                                3 => Key::Delete,
                                _ => Key::Ignore,
                            };
                        }
                        0x40..=0x7E => return Key::Ignore, // some other final byte
                        0x00..=0x1F => return Key::Ignore, // broken sequence (or a hangup)
                        _ => {}
                    }
                }
            }
            b'O' => match console::read_byte() {
                b'H' => Key::Home,
                b'F' => Key::End,
                b'A' => Key::Up,
                b'B' => Key::Down,
                b'C' => Key::Right,
                b'D' => Key::Left,
                _ => Key::Ignore,
            },
            _ => Key::Ignore,
        }
    }

    /// Read one line. `complete(prefix)` returns the command names starting with `prefix`.
    /// None when the session is over.
    pub fn read_line(&mut self, prompt: &str, complete: impl Fn(&str) -> Vec<&'static str>) -> Option<String> {
        let mut line = Line { prompt, buf: Vec::new(), cursor: 0 };
        // Position in history while browsing (== len when editing a fresh line).
        let mut hist_pos = self.history.len();
        let mut draft = String::new();
        print!("{}", prompt);

        loop {
            match self.read_key() {
                Key::Char(c) => {
                    if line.buf.len() < MAX_LINE {
                        line.buf.insert(line.cursor, c);
                        line.cursor += 1;
                        if line.cursor == line.buf.len() {
                            print!("{}", c as char); // fast path: typing at the end
                        } else {
                            line.redraw();
                        }
                    }
                }
                Key::Enter => {
                    println!();
                    let s = String::from(line.as_str().trim());
                    if !s.is_empty() && self.history.last() != Some(&s) {
                        if self.history.len() == MAX_HISTORY {
                            self.history.remove(0);
                        }
                        self.history.push(s.clone());
                    }
                    return Some(s);
                }
                Key::Backspace if line.cursor > 0 => {
                    line.cursor -= 1;
                    line.buf.remove(line.cursor);
                    line.redraw();
                }
                Key::Delete if line.cursor < line.buf.len() => {
                    line.buf.remove(line.cursor);
                    line.redraw();
                }
                Key::Left if line.cursor > 0 => {
                    line.cursor -= 1;
                    print!("\x1b[D");
                }
                Key::Right if line.cursor < line.buf.len() => {
                    line.cursor += 1;
                    print!("\x1b[C");
                }
                Key::Home => {
                    line.cursor = 0;
                    line.redraw();
                }
                Key::End => {
                    line.cursor = line.buf.len();
                    line.redraw();
                }
                Key::Up if hist_pos > 0 => {
                    if hist_pos == self.history.len() {
                        draft = String::from(line.as_str());
                    }
                    hist_pos -= 1;
                    line.set(&self.history[hist_pos]);
                }
                Key::Down if hist_pos < self.history.len() => {
                    hist_pos += 1;
                    if hist_pos == self.history.len() {
                        line.set(&draft);
                    } else {
                        line.set(&self.history[hist_pos]);
                    }
                }
                Key::KillStart => {
                    line.buf.drain(..line.cursor);
                    line.cursor = 0;
                    line.redraw();
                }
                Key::KillEnd => {
                    line.buf.truncate(line.cursor);
                    line.redraw();
                }
                Key::KillWord => {
                    let mut start = line.cursor;
                    while start > 0 && line.buf[start - 1] == b' ' {
                        start -= 1;
                    }
                    while start > 0 && line.buf[start - 1] != b' ' {
                        start -= 1;
                    }
                    line.buf.drain(start..line.cursor);
                    line.cursor = start;
                    line.redraw();
                }
                Key::Clear => {
                    print!("\x1b[2J\x1b[H");
                    line.redraw();
                }
                Key::Cancel => {
                    println!("^C");
                    return Some(String::new());
                }
                Key::Hangup => return None,
                Key::Redraw => line.redraw(),
                Key::Tab => self.complete(&mut line, &complete),
                _ => {}
            }
        }
    }

    /// Complete the command name (first word) under the cursor.
    fn complete(&self, line: &mut Line, complete: &impl Fn(&str) -> Vec<&'static str>) {
        let before = &line.buf[..line.cursor];
        if before.contains(&b' ') {
            return; // only the command name is completed
        }
        let prefix = core::str::from_utf8(before).unwrap_or("");
        let matches = complete(prefix);
        match matches.len() {
            0 => {}
            1 => {
                let rest = &line.buf[line.cursor..];
                let mut s = String::from(matches[0]);
                s.push(' ');
                let cursor = s.len();
                s.push_str(core::str::from_utf8(rest).unwrap_or("").trim_start());
                line.set(&s);
                line.cursor = cursor.min(line.buf.len());
                line.redraw();
            }
            _ => {
                // Extend to the longest common prefix; if that adds nothing, list them.
                let common = matches.iter().skip(1).fold(matches[0], |acc, m| {
                    let n = acc.bytes().zip(m.bytes()).take_while(|(a, b)| a == b).count();
                    &acc[..n]
                });
                if common.len() > prefix.len() {
                    let rest = String::from(core::str::from_utf8(&line.buf[line.cursor..]).unwrap_or(""));
                    let mut s = String::from(common);
                    let cursor = s.len();
                    s.push_str(&rest);
                    line.set(&s);
                    line.cursor = cursor;
                    line.redraw();
                } else {
                    println!();
                    for m in &matches {
                        print!("{}  ", m);
                    }
                    println!();
                    line.redraw();
                }
            }
        }
    }
}
