//! Command shell: one on COM1 (thread 0) and one per network session (console.rs ttys).

mod commands;
mod editor;

use crate::println;
use alloc::vec::Vec;
use commands::COMMANDS;

pub type Args<'a> = core::str::SplitWhitespace<'a>;

/// Column width of "name usage" in `help`.
pub const COMMANDS_HELP_WIDTH: usize = 32;

pub struct Command {
    pub name: &'static str,
    pub usage: &'static str,
    pub help: &'static str,
    pub group: Group,
    pub run: fn(&mut Args),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Group {
    System,
    Memory,
    Hardware,
    Network,
    Storage,
    Debug,
}

impl Group {
    pub const ALL: [Group; 6] =
        [Group::System, Group::Memory, Group::Hardware, Group::Network, Group::Storage, Group::Debug];

    pub fn title(self) -> &'static str {
        match self {
            Group::System => "system",
            Group::Memory => "memory",
            Group::Hardware => "SC520 hardware (board build)",
            Group::Network => "network",
            Group::Storage => "storage (CF card)",
            Group::Debug => "debugging (careful!)",
        }
    }
}

fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name)
}

fn complete(prefix: &str) -> Vec<&'static str> {
    COMMANDS.iter().map(|c| c.name).filter(|n| n.starts_with(prefix)).collect()
}

pub fn execute(line: &str) {
    let mut args = line.split_whitespace();
    let Some(name) = args.next() else { return };
    match find(name) {
        Some(cmd) => (cmd.run)(&mut args),
        None => println!("unknown command: {} (try 'help')", name),
    }
}

const HELLO: &str = "type 'help' for commands; arrows/history/tab completion work.";

/// The COM1 shell (thread 0). Never returns.
pub fn run() -> ! {
    println!("{}", HELLO);
    let mut editor = editor::Editor::new();
    loop {
        if let Some(line) = editor.read_line("ankylo> ", complete) {
            execute(&line);
        }
    }
}

/// A network session's shell, on tty `tty` (its own thread). Returns when the session ends
/// (hangup or `logout`), dropping the editor and its history, then frees the tty's shell.
pub fn session(tty: usize) {
    println!("{}", HELLO);
    let prompt = alloc::format!("ankylo:tty{}> ", tty);
    let mut editor = editor::Editor::new();
    while let Some(line) = editor.read_line(&prompt, complete) {
        execute(&line);
        if crate::console::hung_up() {
            break;
        }
    }
    drop(editor);
    crate::console::tty(tty).shell.store(false, core::sync::atomic::Ordering::Release);
}

/// Parse a dotted-quad IPv4 address.
pub fn parse_ip(s: &str) -> Option<[u8; 4]> {
    let mut ip = [0u8; 4];
    let mut parts = s.split('.');
    for b in ip.iter_mut() {
        *b = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(ip)
}

/// Parse a number: `0x` prefix for hex, otherwise decimal.
pub fn parse_num(s: &str) -> Option<u32> {
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}
