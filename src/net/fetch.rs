//! Minimal HTTP/1.0 GET client, streaming the body to a callback (used by `install`).
//!
//! IPv4 addresses only (no DNS): `http://192.168.1.10:8000/disk.img`. Runs in the calling
//! command's context, holding the network lock and polling the stack itself, like `ping`.

use super::NET;
use crate::arch::{self, pit};
use crate::drivers::sc520;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::socket::tcp;
use smoltcp::wire::{IpAddress, Ipv4Address};

/// Give up if nothing arrives for this long.
const IDLE_TIMEOUT_MS: u64 = 10_000;
const MAX_HEADER: usize = 8192;

pub struct Url {
    pub host: Ipv4Address,
    pub port: u16,
    pub path: String,
}

pub fn parse_url(url: &str) -> Result<Url, String> {
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs are supported")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.split_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| format!("bad port '{}'", p))?),
        None => (hostport, 80),
    };
    let host = host.parse().map_err(|_| format!("'{}' is not an IPv4 address (no DNS yet)", host))?;
    Ok(Url { host, port, path: String::from(path) })
}

/// What the response headers said.
pub struct Response {
    pub length: Option<u64>,
}

/// GET `url`. `on_headers` sees the Content-Length first and may refuse (Err aborts);
/// then `on_data` receives the body in pieces. Returns the number of body bytes.
/// Ctrl-C aborts.
pub fn get(
    url: &Url,
    mut on_headers: impl FnMut(&Response) -> Result<(), String>,
    mut on_data: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<u64, String> {
    let mut guard = NET.lock();
    let net = guard.as_mut().ok_or("network is down")?;
    if net.address().is_none() {
        return Err(String::from("no IP address yet (waiting for DHCP?)"));
    }

    let handle = net.sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 32 * 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    ));
    // Ephemeral port: varies per call so a new connection never collides with an old one.
    let local_port = 49152 + (pit::ticks() % 16000) as u16;
    let request = format!(
        "GET {} HTTP/1.0\r\nHost: {}:{}\r\nUser-Agent: AnkylosaurOS\r\nConnection: close\r\n\r\n",
        url.path, url.host, url.port
    );

    let result = (|| -> Result<u64, String> {
        {
            let cx = net.iface.context();
            let sock = net.sockets.get_mut::<tcp::Socket>(handle);
            sock.connect(cx, (IpAddress::Ipv4(url.host), url.port), local_port)
                .map_err(|e| format!("connect: {:?}", e))?;
        }
        let mut sent = false;
        let mut header: Vec<u8> = Vec::new();
        let mut in_body = false;
        let mut length = None;
        let mut received = 0u64;
        let mut last_activity = pit::uptime_ms();

        loop {
            sc520::watchdog_feed();
            net.poll();
            let sock = net.sockets.get_mut::<tcp::Socket>(handle);
            let mut progressed = false;

            if !sent && sock.can_send() {
                sock.send_slice(request.as_bytes()).map_err(|e| format!("send: {:?}", e))?;
                sent = true;
            }

            while sock.can_recv() {
                let mut outcome: Result<(), String> = Ok(());
                let mut body_bytes = 0u64;
                let _ = sock.recv(|data| {
                    let n = data.len();
                    if in_body {
                        outcome = on_data(data);
                        body_bytes = n as u64;
                    } else {
                        header.extend_from_slice(data);
                    }
                    (n, ())
                });
                outcome?;
                received += body_bytes;
                progressed = true;

                if !in_body {
                    if let Some(end) = header.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = core::str::from_utf8(&header[..end]).map_err(|_| "garbled HTTP header")?;
                        let mut lines = head.split("\r\n");
                        let status = lines.next().unwrap_or("");
                        let code = status.split_whitespace().nth(1).unwrap_or("");
                        if code != "200" {
                            return Err(format!("server said: {}", status));
                        }
                        length = lines
                            .filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse::<u64>().ok());
                        on_headers(&Response { length })?;
                        in_body = true;
                        let rest = header.split_off(end + 4);
                        header.clear();
                        if !rest.is_empty() {
                            on_data(&rest)?;
                            received += rest.len() as u64;
                        }
                    } else if header.len() > MAX_HEADER {
                        return Err(String::from("HTTP header too long"));
                    }
                }
            }

            if in_body && length == Some(received) {
                return Ok(received);
            }
            match sock.state() {
                // The server closed the connection after the body (HTTP/1.0 style).
                tcp::State::CloseWait | tcp::State::Closed | tcp::State::TimeWait if !sock.can_recv() => {
                    if !sent || !in_body {
                        return Err(String::from("connection closed (is the server running?)"));
                    }
                    return match length {
                        Some(l) if l != received => Err(format!("connection closed after {} of {} bytes", received, l)),
                        _ => Ok(received),
                    };
                }
                _ => {}
            }

            if crate::console::try_read() == Some(0x03) {
                return Err(String::from("interrupted"));
            }
            if progressed {
                last_activity = pit::uptime_ms();
            } else {
                if pit::uptime_ms() - last_activity > IDLE_TIMEOUT_MS {
                    return Err(String::from(if sent { "timed out waiting for data" } else { "timed out connecting" }));
                }
                arch::enable_interrupts_and_halt(); // until a packet or the next tick
            }
        }
    })();

    net.sockets.get_mut::<tcp::Socket>(handle).abort();
    net.poll(); // send the RST
    net.sockets.remove(handle);
    result
}
