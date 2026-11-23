//! A tiny HTTP/1.0 server on port 80: a live status page, plus LED control links.
//!
//!   GET /                 status page (auto-refreshes every 5 s)
//!   GET /led/on|off|heartbeat   set the error LED, then redirect to /
//!
//! Several sockets listen on the port so a new connection isn't refused while an old one sits
//! in TIME-WAIT. Each connection: read the request head, send one response, close.

use crate::arch::pit;
use crate::drivers::{nic, sc520};
use crate::mm::{frame, heap};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;

const PORT: u16 = 80;
const SOCKETS: usize = 3;
const MAX_REQUEST: usize = 2048;

struct Conn {
    handle: SocketHandle,
    request: Vec<u8>,
    response: Vec<u8>,
    sent: usize,
}

pub struct Server {
    conns: Vec<Conn>,
    pub requests: u32,
}

impl Server {
    pub fn new(sockets: &mut SocketSet<'static>) -> Self {
        let conns = (0..SOCKETS)
            .map(|_| {
                let sock = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0; 1024]),
                    tcp::SocketBuffer::new(vec![0; 8192]),
                );
                Conn { handle: sockets.add(sock), request: Vec::new(), response: Vec::new(), sent: 0 }
            })
            .collect();
        Server { conns, requests: 0 }
    }

    pub fn service(&mut self, sockets: &mut SocketSet<'static>) {
        for c in self.conns.iter_mut() {
            let sock = sockets.get_mut::<tcp::Socket>(c.handle);
            if !sock.is_open() {
                // Closed (or never opened): reset and listen again.
                c.request.clear();
                c.response.clear();
                c.sent = 0;
                let _ = sock.listen(PORT);
                continue;
            }

            if c.response.is_empty() && sock.can_recv() {
                let _ = sock.recv(|data| {
                    let n = data.len().min(MAX_REQUEST - c.request.len());
                    c.request.extend_from_slice(&data[..n]);
                    (data.len(), ())
                });
                let complete = c.request.windows(4).any(|w| w == b"\r\n\r\n")
                    || c.request.windows(2).any(|w| w == b"\n\n")
                    || c.request.len() >= MAX_REQUEST;
                if complete {
                    self.requests += 1;
                    c.response = respond(&c.request, self.requests);
                }
            }

            if !c.response.is_empty() && c.sent < c.response.len() && sock.can_send() {
                if let Ok(n) = sock.send_slice(&c.response[c.sent..]) {
                    c.sent += n;
                }
                if c.sent == c.response.len() {
                    sock.close(); // FIN after the data drains
                }
            }

            // Client finished sending (CLOSE-WAIT) without a complete request: give up.
            // (Not `!may_recv()`: that's also true during the SYN-RECEIVED handshake.)
            if sock.state() == tcp::State::CloseWait && c.response.is_empty() && !sock.can_recv() {
                sock.close();
            }
        }
    }
}

impl Server {
    /// (socket state, local endpoint, remote endpoint) for each HTTP socket.
    pub fn socket_states(&self, sockets: &SocketSet<'static>) -> Vec<String> {
        self.conns
            .iter()
            .map(|c| {
                let s = sockets.get::<tcp::Socket>(c.handle);
                format!(
                    "tcp  {:<12} local {:<21} remote {}",
                    format!("{}", s.state()),
                    s.local_endpoint().map_or(format!("*:{}", PORT), |e| format!("{}", e)),
                    s.remote_endpoint().map_or(String::from("-"), |e| format!("{}", e))
                )
            })
            .collect()
    }
}

fn respond(request: &[u8], count: u32) -> Vec<u8> {
    let head = core::str::from_utf8(request).unwrap_or("");
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));

    if method != "GET" && method != "HEAD" {
        return simple(405, "Method Not Allowed", "only GET is supported\n");
    }
    match path {
        "/" | "/index.html" => {
            let body = status_page(count);
            let mut r = format!(
                "HTTP/1.0 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            if method == "GET" {
                r.extend_from_slice(body.as_bytes());
            }
            r
        }
        "/led/on" | "/led/off" | "/led/heartbeat" => {
            match path {
                "/led/on" => {
                    sc520::set_heartbeat(false);
                    sc520::led(true);
                }
                "/led/off" => sc520::set_heartbeat(false),
                _ => sc520::set_heartbeat(true),
            }
            b"HTTP/1.0 303 See Other\r\nLocation: /\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
        _ => simple(404, "Not Found", "no such page\n"),
    }
}

fn simple(code: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.0 {} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        code,
        reason,
        body.len(),
        body
    )
    .into_bytes()
}

fn status_page(count: u32) -> String {
    let mut s = String::new();
    let ms = pit::uptime_ms();
    let secs = ms / 1000;
    let (usable, free) = frame::frame_counts_kib();
    let h = heap::stats();
    let _ = write!(
        s,
        "<!doctype html><html><head><meta charset=utf-8><meta http-equiv=refresh content=5>\
         <title>AnkylosaurOS on net4501</title>\
         <style>body{{font-family:monospace;margin:2em;background:#111;color:#ddd}}\
         a{{color:#6cf}}h1{{font-size:1.2em}}td{{padding:0 1em 0 0}}</style></head><body>\
         <h1>AnkylosaurOS {} on a Soekris net4501 ({} build)</h1>\
         <table><tr><td>uptime</td><td>{}d {:02}:{:02}:{:02}</td></tr>\
         <tr><td>memory</td><td>{} KiB free of {} KiB, heap {} bytes used</td></tr>\
         <tr><td>requests</td><td>{}</td></tr>",
        env!("CARGO_PKG_VERSION"),
        if sc520::PRESENT { "board" } else { "qemu" },
        secs / 86400,
        secs / 3600 % 24,
        secs / 60 % 60,
        secs % 60,
        free,
        usable,
        h.used,
        count
    );

    if let Some(nics) = nic::NICS.try_lock() {
        for (i, n) in nics.iter().enumerate() {
            let st = n.stats(i);
            let _ = write!(
                s,
                "<tr><td>{}</td><td>{} rx {} / tx {} packets, {} rx errors</td></tr>",
                n.name,
                nic::format_mac(&n.mac),
                st.rx_packets,
                st.tx_packets,
                st.rx_errors
            );
        }
    }

    if sc520::PRESENT {
        let led = if sc520::heartbeat_enabled() {
            "heartbeat"
        } else if sc520::led_is_on() {
            "on"
        } else {
            "off"
        };
        let _ = write!(
            s,
            "<tr><td>error LED</td><td>{} &nbsp; [<a href=/led/on>on</a>] [<a href=/led/off>off</a>] \
             [<a href=/led/heartbeat>heartbeat</a>]</td></tr>",
            led
        );
        let _ = write!(s, "<tr><td>free GPIO</td><td>");
        for n in (0..32u8).filter(|n| sc520::SAFE_PINS & (1 << n) != 0) {
            if let Some(p) = sc520::pin(n) {
                let _ = write!(s, "{}:{}/{} ", n, if p.output { "out" } else { "in" }, if p.high { "1" } else { "0" });
            }
        }
        let _ = write!(s, "</td></tr>");
        if let Some((secs, _, _)) = sc520::watchdog_status() {
            let _ = write!(
                s,
                "<tr><td>watchdog</td><td>{}</td></tr>",
                match secs {
                    Some(t) => format!("on, {} s", t),
                    None => String::from("off"),
                }
            );
        }
    } else {
        let _ = write!(s, "<tr><td>SC520</td><td>not present (QEMU)</td></tr>");
    }
    let _ = write!(s, "</table></body></html>\n");
    s
}
