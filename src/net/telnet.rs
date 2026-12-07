//! Network console: a telnet server on port 23. Every client gets its own tty (console.rs)
//! and shell thread, up to `console::TTYS - 1` at once; one more connection is accepted only
//! to be told that all sessions are in use. COM1 keeps its own shell and gets the kernel log.
//!
//! Character mode: we say WILL ECHO + WILL SGA (the line editor echoes, keys go through one
//! at a time) and refuse every other option. Optional password from the `telnet_password`
//! setting (sent in clear text: this is for a trusted LAN). `telnet=off` disables the server.
//! TCP keep-alive drops a client that vanished without closing, so its tty is freed.
//!
//! Ending a session: the client closes (or times out) -> the tty is hung up and the shell
//! thread returns at its next read (a running command finishes first; Ctrl-C checks see the
//! hangup as Ctrl-C). `logout` -> the shell hangs up its own tty; we send what's left of its
//! output, then close. A tty is reused once both the connection and its shell are gone.

use crate::console::{self, TTYS};
use crate::{arch, logln, sched};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::time::Duration;

pub const PORT: u16 = 23;

/// One socket per network tty, plus one to turn away an extra client (or to take the next
/// connection while an old one sits in TIME-WAIT).
const SOCKETS: usize = TTYS;
const MAX_PASSWORD_TRIES: u8 = 3;

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const IP: u8 = 244; // interrupt process: what some clients send for Ctrl-C
const SE: u8 = 240;
const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;

/// Incoming telnet protocol parser state.
#[derive(Clone, Copy)]
enum Parse {
    Data,
    Iac,
    Option(u8),
    Sub,
    SubIac,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Password { tries: u8 },
    Attached,
    /// Turned away / logged out: let the farewell drain, then close.
    Closing,
}

struct Conn {
    handle: SocketHandle,
    phase: Phase,
    parse: Parse,
    /// Protocol replies and messages for this client only (not shell output).
    reply: Vec<u8>,
    password: String,
    /// The tty this connection feeds and drains (from attach until the socket is closed).
    tty: Option<usize>,
    /// Remote endpoint, for messages and `who`.
    who: String,
}

pub struct Server {
    conns: Vec<Conn>,
    password: Option<String>,
    pub enabled: bool,
    pub sessions: u32,
}

impl Server {
    pub fn new(sockets: &mut SocketSet<'static>) -> Self {
        let enabled = crate::config::get("telnet").as_deref() != Some("off");
        let password = crate::config::get("telnet_password").filter(|p| !p.is_empty());
        let conns = (0..SOCKETS)
            .map(|_| {
                let mut sock = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0; 512]),
                    tcp::SocketBuffer::new(vec![0; 8192]),
                );
                sock.set_keep_alive(Some(Duration::from_secs(30)));
                sock.set_timeout(Some(Duration::from_secs(90)));
                Conn {
                    handle: sockets.add(sock),
                    phase: Phase::Idle,
                    parse: Parse::Data,
                    reply: Vec::new(),
                    password: String::new(),
                    tty: None,
                    who: String::new(),
                }
            })
            .collect();
        Server { conns, password, enabled, sessions: 0 }
    }

    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }

    /// (tty, remote endpoint) of every attached session, for `who`.
    pub fn attached(&self) -> Vec<(usize, String)> {
        self.conns
            .iter()
            .filter(|c| c.phase == Phase::Attached)
            .filter_map(|c| c.tty.map(|t| (t, c.who.clone())))
            .collect()
    }

    /// All output for network ttys has been handed to TCP and acknowledged.
    pub fn flushed(&self, sockets: &SocketSet<'static>) -> bool {
        self.conns.iter().all(|c| match c.tty {
            None => true,
            Some(t) => {
                arch::without_interrupts(|| console::tty(t).out.lock().len()) == 0
                    && sockets.get::<tcp::Socket>(c.handle).send_queue() == 0
            }
        })
    }

    pub fn service(&mut self, sockets: &mut SocketSet<'static>) {
        if !self.enabled {
            return;
        }
        for i in 0..self.conns.len() {
            self.service_one(i, sockets);
        }
    }

    /// Stop using the connection's tty: hang it up (its shell exits) and let it be reused.
    fn release(&mut self, i: usize) {
        if let Some(t) = self.conns[i].tty.take() {
            let tty = console::tty(t);
            tty.hang_up();
            tty.open.store(false, Ordering::Release);
        }
    }

    /// Give connection `i` a tty and start a shell on it. False if none is free.
    fn attach(&mut self, i: usize) -> bool {
        let Some(t) = (1..TTYS).find(|&t| console::tty(t).is_free()) else { return false };
        let tty = console::tty(t);
        tty.reset();
        tty.open.store(true, Ordering::Release);
        tty.shell.store(true, Ordering::Release);
        let name = format!("tty{}", t);
        if let Err(e) = sched::spawn_on(t, &name, move || crate::shell::session(t)) {
            tty.shell.store(false, Ordering::Release);
            tty.open.store(false, Ordering::Release);
            logln!("telnet: can't start a shell for {}: {}", self.conns[i].who, e);
            return false;
        }
        self.sessions += 1;
        self.conns[i].tty = Some(t);
        self.conns[i].phase = Phase::Attached;
        logln!("telnet: {} logged in on tty{}", self.conns[i].who, t);
        true
    }

    fn refuse(&mut self, i: usize) {
        let c = &mut self.conns[i];
        c.reply.extend_from_slice(
            format!("AnkylosaurOS: all {} network sessions are in use, try again later.\r\n", TTYS - 1).as_bytes(),
        );
        c.phase = Phase::Closing;
        logln!("telnet: refused {} (all sessions in use)", c.who);
    }

    fn service_one(&mut self, i: usize, sockets: &mut SocketSet<'static>) {
        let password = self.password.clone();
        let sock = sockets.get_mut::<tcp::Socket>(self.conns[i].handle);

        if !sock.is_open() {
            if self.conns[i].phase == Phase::Attached {
                logln!("telnet: {} on tty{}: connection lost", self.conns[i].who, self.conns[i].tty.unwrap_or(0));
            }
            self.release(i);
            let c = &mut self.conns[i];
            c.phase = Phase::Idle;
            c.parse = Parse::Data;
            c.reply.clear();
            c.password.clear();
            let _ = sock.listen(PORT);
            return;
        }

        // A new connection is established: greet it.
        if self.conns[i].phase == Phase::Idle && sock.may_send() {
            self.conns[i].who = sock.remote_endpoint().map_or(String::from("?"), |e| format!("{}", e));
            if !(1..TTYS).any(|t| console::tty(t).is_free()) {
                self.refuse(i);
            } else {
                let c = &mut self.conns[i];
                c.reply.extend_from_slice(&[IAC, WILL, OPT_ECHO, IAC, WILL, OPT_SGA, IAC, DO, OPT_SGA]);
                c.reply.extend_from_slice(
                    format!("AnkylosaurOS {} on a Soekris net4501 ('logout' ends the session)\r\n", env!("CARGO_PKG_VERSION"))
                        .as_bytes(),
                );
                if password.is_some() {
                    c.reply.extend_from_slice(b"password: ");
                    c.phase = Phase::Password { tries: 0 };
                } else if !self.attach(i) {
                    self.refuse(i);
                }
            }
        }

        // Input. While attached, only take what fits in the tty's input ring; the rest waits
        // in the socket (TCP flow control).
        let sock = sockets.get_mut::<tcp::Socket>(self.conns[i].handle);
        if sock.can_recv() {
            let room = match (self.conns[i].phase, self.conns[i].tty) {
                (Phase::Attached, Some(t)) => arch::without_interrupts(|| console::tty(t).inp.lock().free()),
                _ => 64,
            };
            let mut bytes = [0u8; 64];
            let n = sock.recv_slice(&mut bytes[..room.min(64)]).unwrap_or(0);
            let mut login = false;
            for &b in &bytes[..n] {
                let c = &mut self.conns[i];
                let Some(data) = c.parse_byte(b) else { continue };
                match c.phase {
                    Phase::Attached => {
                        if let Some(t) = c.tty {
                            console::tty(t).push_input(data);
                        }
                    }
                    Phase::Password { tries } => match data {
                        b'\r' | b'\n' => {
                            if c.password.is_empty() && data == b'\n' {
                                continue; // the LF of a CR LF
                            }
                            if Some(&c.password) == password.as_ref() {
                                c.password.clear();
                                c.reply.extend_from_slice(b"\r\n");
                                login = true;
                                break; // the rest of the input belongs to the shell
                            }
                            c.password.clear();
                            let tries = tries + 1;
                            if tries >= MAX_PASSWORD_TRIES {
                                c.reply.extend_from_slice(b"\r\nlogin incorrect\r\n");
                                c.phase = Phase::Closing;
                                logln!("telnet: {} gave a wrong password {} times", c.who, tries);
                            } else {
                                c.reply.extend_from_slice(b"\r\nlogin incorrect\r\npassword: ");
                                c.phase = Phase::Password { tries };
                            }
                        }
                        0x03 | 0x04 => {
                            c.reply.extend_from_slice(b"\r\n");
                            c.phase = Phase::Closing;
                        }
                        0x7F | 0x08 => {
                            c.password.pop();
                        }
                        0x20..=0x7E if c.password.len() < 64 => c.password.push(data as char),
                        _ => {}
                    },
                    Phase::Idle | Phase::Closing => {}
                }
            }
            if login && !self.attach(i) {
                self.refuse(i);
            }
        }

        // The shell logged out (or its tty was hung up otherwise): send the rest, then close.
        if self.conns[i].phase == Phase::Attached {
            if let Some(t) = self.conns[i].tty {
                if console::tty(t).hangup.load(Ordering::Acquire) {
                    logln!("telnet: {} logged out of tty{}", self.conns[i].who, t);
                    self.conns[i].phase = Phase::Closing;
                }
            }
        }

        // Output: private replies first, then the tty's output.
        let sock = sockets.get_mut::<tcp::Socket>(self.conns[i].handle);
        let c = &mut self.conns[i];
        if !c.reply.is_empty() && sock.can_send() {
            if let Ok(n) = sock.send_slice(&c.reply) {
                c.reply.drain(..n);
            }
        }
        let mut out_empty = true;
        if let (true, Some(t)) = (c.reply.is_empty(), c.tty) {
            let tty = console::tty(t);
            arch::without_interrupts(|| {
                let mut out = tty.out.lock();
                while out.len() > 0 && sock.can_send() {
                    match sock.send_slice(out.front()) {
                        Ok(n) if n > 0 => out.consume(n),
                        _ => break,
                    }
                }
                if out.len() == 0 {
                    tty.stalled.store(false, Ordering::Relaxed);
                }
                let dropped = tty.dropped.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    let note = format!("\r\n[telnet: {} bytes of output dropped]\r\n", dropped);
                    for b in note.bytes() {
                        out.push(b);
                    }
                }
                out_empty = out.len() == 0;
            });
        }
        if c.phase == Phase::Closing && c.reply.is_empty() && out_empty {
            sock.close(); // FIN once the farewell is sent
            self.release(i);
        }

        // The client closed its side: finish closing ours (the next round re-listens).
        let sock = sockets.get_mut::<tcp::Socket>(self.conns[i].handle);
        if sock.state() == tcp::State::CloseWait && !sock.can_recv() {
            if self.conns[i].phase == Phase::Attached {
                logln!("telnet: {} on tty{}: session ended", self.conns[i].who, self.conns[i].tty.unwrap_or(0));
            }
            self.release(i);
            self.conns[i].phase = Phase::Closing;
            sock.close();
        }
    }
}

impl Conn {
    /// Feed one received byte through the telnet parser; returns a data byte, if any.
    fn parse_byte(&mut self, b: u8) -> Option<u8> {
        match self.parse {
            Parse::Data => match b {
                IAC => {
                    self.parse = Parse::Iac;
                    None
                }
                0 => None, // the NUL of CR NUL
                _ => Some(b),
            },
            Parse::Iac => {
                self.parse = Parse::Data;
                match b {
                    IAC => Some(IAC),
                    WILL | WONT | DO | DONT => {
                        self.parse = Parse::Option(b);
                        None
                    }
                    SB => {
                        self.parse = Parse::Sub;
                        None
                    }
                    IP => Some(0x03),
                    _ => None, // NOP, AYT, GA, ...
                }
            }
            Parse::Option(cmd) => {
                self.parse = Parse::Data;
                // Agree with ECHO/SGA (what we asked for); refuse anything else. Never answer
                // WONT/DONT, so negotiation can't loop.
                if b != OPT_ECHO && b != OPT_SGA {
                    match cmd {
                        DO => self.reply.extend_from_slice(&[IAC, WONT, b]),
                        WILL => self.reply.extend_from_slice(&[IAC, DONT, b]),
                        _ => {}
                    }
                }
                None
            }
            Parse::Sub => {
                if b == IAC {
                    self.parse = Parse::SubIac;
                }
                None
            }
            Parse::SubIac => {
                self.parse = if b == SE { Parse::Data } else { Parse::Sub };
                None
            }
        }
    }
}

/// `logout`: end the current network session. False on COM1.
pub fn request_logout() -> bool {
    let t = console::current();
    if t == console::SERIAL {
        return false;
    }
    crate::println!("logged out");
    console::tty(t).hang_up();
    true
}
