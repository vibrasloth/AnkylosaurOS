//! Network console: a telnet server on port 23 that attaches to the kernel console
//! (console.rs). One client at a time shares the shell with COM1; a second connection is
//! told who has it and closed.
//!
//! Character mode: we say WILL ECHO + WILL SGA (the line editor echoes, keys go through one
//! at a time) and refuse every other option. Optional password from the `telnet_password`
//! setting (sent in clear text: this is for a trusted LAN). `telnet=off` disables the server.
//! TCP keep-alive drops a client that vanished without closing, so the console isn't held.

use crate::console::{self, ATTACHED, DETACH, DROPPED, IN, OUT, REDRAW, STALLED};
use crate::{arch, println};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::time::Duration;

pub const PORT: u16 = 23;

/// A console notice from the network thread: print it, then have the line editor redraw the
/// prompt and whatever was being typed below it.
macro_rules! notice {
    ($($arg:tt)*) => {{
        println!($($arg)*);
        REDRAW.store(true, Ordering::Relaxed);
    }};
}
/// Two sockets: one session plus one to accept (and turn away) a second client, or to take
/// the next connection while the previous one sits in TIME-WAIT.
const SOCKETS: usize = 2;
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
    /// Protocol replies and messages for this client only (not console output).
    reply: Vec<u8>,
    password: String,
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
                }
            })
            .collect();
        Server { conns, password, enabled, sessions: 0 }
    }

    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }

    /// Socket of the attached session, if any.
    fn session(&self) -> Option<usize> {
        self.conns.iter().position(|c| c.phase == Phase::Attached)
    }

    /// Output for the attached client has been handed to TCP and acknowledged.
    pub fn flushed(&self, sockets: &SocketSet<'static>) -> bool {
        match self.session() {
            None => true,
            Some(i) => {
                arch::without_interrupts(|| OUT.lock().len()) == 0
                    && sockets.get::<tcp::Socket>(self.conns[i].handle).send_queue() == 0
            }
        }
    }

    pub fn service(&mut self, sockets: &mut SocketSet<'static>) {
        if !self.enabled {
            return;
        }
        if DETACH.swap(false, Ordering::Relaxed) {
            if let Some(i) = self.session() {
                let c = &mut self.conns[i];
                notice!("\ntelnet: session closed by logout");
                c.reply.extend_from_slice(b"\r\n[logged out]\r\n");
                self.detach(i);
                self.conns[i].phase = Phase::Closing;
            }
        }
        for i in 0..self.conns.len() {
            self.service_one(i, sockets);
        }
    }

    fn detach(&mut self, i: usize) {
        if self.conns[i].phase == Phase::Attached {
            ATTACHED.store(false, Ordering::Relaxed);
            arch::without_interrupts(|| {
                OUT.lock().clear();
                IN.lock().clear();
            });
        }
    }

    fn service_one(&mut self, i: usize, sockets: &mut SocketSet<'static>) {
        let busy = self.session().filter(|&s| s != i);
        let password = self.password.clone();
        let sock = sockets.get_mut::<tcp::Socket>(self.conns[i].handle);

        if !sock.is_open() {
            if self.conns[i].phase == Phase::Attached {
                notice!("\ntelnet: session ended");
            }
            self.detach(i);
            let c = &mut self.conns[i];
            c.phase = Phase::Idle;
            c.parse = Parse::Data;
            c.reply.clear();
            c.password.clear();
            let _ = sock.listen(PORT);
            return;
        }

        let remote = sock.remote_endpoint();
        let c = &mut self.conns[i];

        // A new connection is established: greet it.
        if c.phase == Phase::Idle && sock.may_send() {
            let who = remote.map_or(String::from("?"), |e| format!("{}", e));
            if busy.is_some() {
                c.reply.extend_from_slice(b"AnkylosaurOS: the network console is in use, try again later.\r\n");
                c.phase = Phase::Closing;
                notice!("\ntelnet: refused {} (console in use)", who);
            } else {
                c.reply.extend_from_slice(&[IAC, WILL, OPT_ECHO, IAC, WILL, OPT_SGA, IAC, DO, OPT_SGA]);
                c.reply.extend_from_slice(
                    format!(
                        "AnkylosaurOS {} on a Soekris net4501 (console shared with COM1; 'logout' ends the session)\r\n",
                        env!("CARGO_PKG_VERSION")
                    )
                    .as_bytes(),
                );
                if password.is_some() {
                    c.reply.extend_from_slice(b"password: ");
                    c.phase = Phase::Password { tries: 0 };
                } else {
                    c.phase = Phase::Attached;
                }
            }
            if c.phase == Phase::Attached {
                self.attach(&who);
            }
        }

        let c = &mut self.conns[i];

        // Input. While attached, only take what fits in the console's input ring; the rest
        // waits in the socket (TCP flow control).
        if sock.can_recv() {
            let room = if c.phase == Phase::Attached { arch::without_interrupts(|| IN.lock().free()) } else { 64 };
            let mut bytes = [0u8; 64];
            let n = sock.recv_slice(&mut bytes[..room.min(64)]).unwrap_or(0);
            for &b in &bytes[..n] {
                if let Some(data) = c.parse_byte(b) {
                    match c.phase {
                        Phase::Attached => {
                            arch::without_interrupts(|| IN.lock().push(data));
                        }
                        Phase::Password { tries } => match data {
                            b'\r' | b'\n' => {
                                if c.password.is_empty() && data == b'\n' {
                                    continue; // the LF of a CR LF
                                }
                                if busy.is_some() {
                                    c.password.clear();
                                    c.reply.extend_from_slice(b"\r\nthe network console is in use, try again later.\r\n");
                                    c.phase = Phase::Closing;
                                } else if Some(&c.password) == password.as_ref() {
                                    c.password.clear();
                                    c.reply.extend_from_slice(b"\r\n");
                                    c.phase = Phase::Attached;
                                } else {
                                    c.password.clear();
                                    let tries = tries + 1;
                                    if tries >= MAX_PASSWORD_TRIES {
                                        c.reply.extend_from_slice(b"\r\nlogin incorrect\r\n");
                                        c.phase = Phase::Closing;
                                        let who = remote.map_or(String::from("?"), |e| format!("{}", e));
                                        notice!("\ntelnet: {} gave a wrong password {} times", who, tries);
                                    } else {
                                        c.reply.extend_from_slice(b"\r\nlogin incorrect\r\npassword: ");
                                        c.phase = Phase::Password { tries };
                                    }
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
            }
            if c.phase == Phase::Attached && !ATTACHED.load(Ordering::Relaxed) {
                let who = remote.map_or(String::from("?"), |e| format!("{}", e));
                self.attach(&who);
            }
        }

        let c = &mut self.conns[i];

        // Output: private replies first, then console output while attached.
        if !c.reply.is_empty() && sock.can_send() {
            if let Ok(n) = sock.send_slice(&c.reply) {
                c.reply.drain(..n);
            }
        }
        if c.reply.is_empty() && c.phase == Phase::Attached {
            arch::without_interrupts(|| {
                let mut out = OUT.lock();
                while out.len() > 0 && sock.can_send() {
                    match sock.send_slice(out.front()) {
                        Ok(n) if n > 0 => out.consume(n),
                        _ => break,
                    }
                }
                if out.len() == 0 {
                    STALLED.store(false, Ordering::Relaxed);
                }
                let dropped = DROPPED.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    let note = format!("\r\n[telnet: {} bytes of output dropped]\r\n", dropped);
                    for b in note.bytes() {
                        out.push(b);
                    }
                }
            });
        }
        if c.phase == Phase::Closing && c.reply.is_empty() {
            sock.close(); // FIN once the farewell is sent
        }

        // The client closed its side: finish closing ours (the next round re-listens).
        if sock.state() == tcp::State::CloseWait && !sock.can_recv() {
            if c.phase == Phase::Attached {
                notice!("\ntelnet: session ended");
            }
            self.detach(i);
            self.conns[i].phase = Phase::Closing;
            sockets.get_mut::<tcp::Socket>(self.conns[i].handle).close();
        }
    }

    fn attach(&mut self, who: &str) {
        self.sessions += 1;
        arch::without_interrupts(|| {
            OUT.lock().clear();
            IN.lock().clear();
        });
        DROPPED.store(0, Ordering::Relaxed);
        STALLED.store(false, Ordering::Relaxed);
        DETACH.store(false, Ordering::Relaxed);
        // Announce on the serial side before mirroring starts, then mirror.
        notice!("\ntelnet: {} attached to the console", who);
        ATTACHED.store(true, Ordering::Relaxed);
        REDRAW.store(true, Ordering::Relaxed);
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

/// Ask the telnet service to end the session (`logout`). False if nobody is attached.
pub fn request_logout() -> bool {
    if !ATTACHED.load(Ordering::Relaxed) {
        return false;
    }
    console::flush(200);
    DETACH.store(true, Ordering::Relaxed);
    true
}
