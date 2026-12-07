//! TCP/IP networking with smoltcp: one interface (eth0 by default), DHCP or static config,
//! ICMP echo (answered by smoltcp itself), a `ping` client and a small HTTP status server.
//!
//! Boot-time config comes from the kernel command line (pxelinux/syslinux APPEND line), or
//! /ANKYLO.CFG on the boot disk (see config.rs):
//!   netif=eth1                         interface to use (default eth0)
//!   ip=dhcp                            (default)
//!   ip=192.168.1.50/24,192.168.1.1     static address and gateway
//!
//! Everything runs from normal context: `poll()` is called by the network thread, and commands
//! like `ping` poll the stack themselves while they wait.

mod device;
pub mod fetch;
mod http;
pub mod telnet;

use crate::arch::{self, pit};
use crate::drivers::nic;
use crate::{logln, println};
use alloc::vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use alloc::vec::Vec;
use device::NicPhy;
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::socket::{dhcpv4, icmp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr,
};
use crate::sync::Mutex;

const PING_IDENT: u16 = 0x4501;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Dhcp,
    Static,
}

pub struct Net {
    pub nic: usize,
    pub nic_name: &'static str,
    pub mode: Mode,
    pub gateway: Option<Ipv4Address>,
    pub dns: Vec<Ipv4Address>,
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp: Option<SocketHandle>,
    icmp: SocketHandle,
    http: http::Server,
    telnet: telnet::Server,
}

static NET: Mutex<Option<Net>> = Mutex::new(None);

fn now() -> Instant {
    Instant::from_millis(pit::uptime_ms() as i64)
}

/// Parse "a.b.c.d/nn".
pub fn parse_cidr(s: &str) -> Option<Ipv4Cidr> {
    let (ip, len) = s.split_once('/')?;
    let len: u8 = len.parse().ok().filter(|&l| l <= 32)?;
    Some(Ipv4Cidr::new(ip.parse().ok()?, len))
}

impl Net {
    /// Run the interface against the NIC once (ingress + egress + timers). True if a
    /// socket's state may have changed.
    fn poll_iface(&mut self) -> bool {
        let mut nics = nic::NICS.lock();
        let mut phy = NicPhy { nic: &mut nics[self.nic] };
        self.iface.poll(now(), &mut phy, &mut self.sockets) == PollResult::SocketStateChanged
    }

    /// One full round: packets in, socket services (DHCP, HTTP, telnet), packets out.
    /// Returns how soon the stack wants to be polled again (None: only on new packets).
    fn poll(&mut self) -> Option<Duration> {
        self.poll_iface();
        self.service_dhcp();
        self.http.service(&mut self.sockets);
        self.telnet.service(&mut self.sockets);
        // Send whatever the services queued. If that also took in packets that changed a
        // socket, the services haven't seen it yet: ask to run again right away.
        if self.poll_iface() {
            return Some(Duration::ZERO);
        }
        self.iface.poll_delay(now(), &self.sockets)
    }

    fn service_dhcp(&mut self) {
        let Some(h) = self.dhcp else { return };
        let event = match self.sockets.get_mut::<dhcpv4::Socket>(h).poll() {
            None => return,
            Some(dhcpv4::Event::Configured(cfg)) => Some((cfg.address, cfg.router, cfg.dns_servers.to_vec())),
            Some(dhcpv4::Event::Deconfigured) => None,
        };
        match event {
            Some((addr, router, dns)) => {
                self.set_addr(Some(addr), router);
                self.dns = dns;
                // log: this may run inside a session's command that polls the stack.
                match router {
                    Some(gw) => logln!("net: {} dhcp: {} gw {}", self.nic_name, addr, gw),
                    None => logln!("net: {} dhcp: {}", self.nic_name, addr),
                }
            }
            None => {
                // smoltcp also reports Deconfigured once at startup; only mention a real loss.
                if self.address().is_some() {
                    logln!("net: {} dhcp: lease lost", self.nic_name);
                }
                self.set_addr(None, None);
                self.dns.clear();
            }
        }
    }

    fn set_addr(&mut self, addr: Option<Ipv4Cidr>, gw: Option<Ipv4Address>) {
        self.iface.update_ip_addrs(|addrs| {
            addrs.clear();
            if let Some(a) = addr {
                let _ = addrs.push(IpCidr::Ipv4(a));
            }
        });
        self.iface.routes_mut().remove_default_ipv4_route();
        if let Some(gw) = gw {
            let _ = self.iface.routes_mut().add_default_ipv4_route(gw);
        }
        self.gateway = gw;
    }

    pub fn use_dhcp(&mut self) {
        if self.dhcp.is_none() {
            self.set_addr(None, None);
            self.dhcp = Some(self.sockets.add(dhcpv4::Socket::new()));
        }
        self.mode = Mode::Dhcp;
    }

    pub fn use_static(&mut self, addr: Ipv4Cidr, gw: Option<Ipv4Address>) {
        if let Some(h) = self.dhcp.take() {
            self.sockets.remove(h);
        }
        self.set_addr(Some(addr), gw);
        self.dns.clear();
        self.mode = Mode::Static;
    }

    pub fn address(&self) -> Option<Ipv4Cidr> {
        self.iface.ip_addrs().iter().find_map(|a| match a {
            IpCidr::Ipv4(c) => Some(*c),
        })
    }

    pub fn mac(&self) -> EthernetAddress {
        match self.iface.hardware_addr() {
            HardwareAddress::Ethernet(m) => m,
        }
    }
}

/// One line per TCP socket for `netstat`.
pub fn netstat() -> Vec<alloc::string::String> {
    use alloc::format;
    use smoltcp::socket::Socket;
    with(|n| {
        let mut v: Vec<_> = n
            .sockets
            .iter()
            .filter_map(|(_, s)| match s {
                Socket::Tcp(s) => Some(s),
                _ => None,
            })
            .map(|s| {
                let local = match s.local_endpoint() {
                    Some(e) => format!("{}", e),
                    None => format!("*:{}", s.listen_endpoint().port),
                };
                let remote = s.remote_endpoint().map_or(alloc::string::String::from("-"), |e| format!("{}", e));
                format!("tcp  {:<12} local {:<21} remote {}", format!("{}", s.state()), local, remote)
            })
            .collect();
        v.push(format!("http requests served: {}, telnet sessions: {}", n.http.requests, n.telnet.sessions));
        v
    })
    .unwrap_or_default()
}

fn telnet_note(t: &telnet::Server) -> &'static str {
    match (t.enabled, t.has_password()) {
        (false, _) => "",
        (true, true) => ", telnet on port 23",
        (true, false) => ", telnet on port 23 (no password)",
    }
}

/// All console output queued for the telnet client has been sent and acknowledged (or
/// there's no client, or the stack is busy elsewhere).
pub fn console_flushed() -> bool {
    NET.try_lock().and_then(|g| g.as_ref().map(|n| n.telnet.flushed(&n.sockets))).unwrap_or(true)
}

/// (tty, remote endpoint) of every attached telnet session.
pub fn telnet_sessions() -> Vec<(usize, alloc::string::String)> {
    with(|n| n.telnet.attached()).unwrap_or_default()
}

/// Bring up the stack on the configured NIC. Returns false if there's no such NIC.
pub fn init() -> bool {
    let netif_setting = crate::config::get("netif");
    let ip_setting = crate::config::get("ip");
    let netif = netif_setting.as_deref().unwrap_or("eth0");
    let ip_arg = ip_setting.as_deref().unwrap_or("dhcp");

    let mut nics = nic::NICS.lock();
    let Some(index) = nics.iter().position(|n| n.name == netif) else {
        println!("net: no interface {} (netif= setting)", netif);
        return false;
    };
    let nic_name = nics[index].name;
    let mac = nics[index].mac;

    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    // Seed for TCP sequence numbers / DHCP xids: not cryptographic, just varied.
    let mut seed = (crate::drivers::sc520::gp_count_or_zero() as u64) << 32 | pit::ticks() as u64;
    for b in mac {
        seed = seed.rotate_left(8) ^ b as u64;
    }
    config.random_seed = seed;
    let iface = Interface::new(config, &mut NicPhy { nic: &mut nics[index] }, now());
    drop(nics);

    let mut sockets = SocketSet::new(Vec::new());
    let icmp = sockets.add(icmp::Socket::new(
        icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]),
        icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]),
    ));
    let http = http::Server::new(&mut sockets);
    let telnet = telnet::Server::new(&mut sockets);
    let services = telnet_note(&telnet);

    let mut net = Net {
        nic: index,
        nic_name,
        mode: Mode::Dhcp,
        gateway: None,
        dns: Vec::new(),
        iface,
        sockets,
        dhcp: None,
        icmp,
        http,
        telnet,
    };

    if ip_arg == "dhcp" {
        net.use_dhcp();
        println!("net: {} up, requesting DHCP lease; http on port 80{}", nic_name, services);
    } else {
        let mut parts = ip_arg.split(',');
        match parts.next().and_then(parse_cidr) {
            Some(addr) => {
                let gw = parts.next().and_then(|g| g.parse().ok());
                net.use_static(addr, gw);
                println!("net: {} up, static {}; http on port 80{}", nic_name, addr, services);
            }
            None => {
                println!("net: bad ip= '{}', falling back to DHCP", ip_arg);
                net.use_dhcp();
            }
        }
    }
    OWNED_NIC.store(index, Ordering::Relaxed);
    *NET.lock() = Some(net);
    true
}

/// The network thread sleeps here: woken by NIC interrupts and by console output for the
/// telnet client.
pub static WAKE: crate::sched::WaitQueue = crate::sched::WaitQueue::new();

/// Result of one `poll`.
pub enum Polled {
    /// The stack ran; it wants to run again within this many ms (None: only on packets).
    Ran(Option<u64>),
    /// Another poller holds the stack (a command like `ping`), or it's down.
    Busy,
}

/// Run the stack once (network thread, console drain).
pub fn poll() -> Polled {
    if let Some(mut guard) = NET.try_lock() {
        if let Some(net) = guard.as_mut() {
            return Polled::Ran(net.poll().map(|d| d.total_millis()));
        }
    }
    Polled::Busy
}

/// NIC index owned by the stack (the network thread drains the others). Kept outside NET:
/// whoever asks must get the answer even while a command (`ping`, a download) holds NET.
static OWNED_NIC: AtomicUsize = AtomicUsize::new(usize::MAX);

pub fn owned_nic() -> Option<usize> {
    Some(OWNED_NIC.load(Ordering::Relaxed)).filter(|&i| i != usize::MAX)
}

/// Run `f` with the network state, if the stack is up.
pub fn with<R>(f: impl FnOnce(&mut Net) -> R) -> Option<R> {
    NET.lock().as_mut().map(f)
}

/// Send `count` ICMP echo requests to `target`, one per second, printing replies.
/// Ctrl-C stops early.
pub fn ping(target: Ipv4Address, count: u32) {
    let mut guard = NET.lock();
    let Some(net) = guard.as_mut() else { return println!("network is down") };
    {
        let sock = net.sockets.get_mut::<icmp::Socket>(net.icmp);
        if !sock.is_open() {
            let _ = sock.bind(icmp::Endpoint::Ident(PING_IDENT));
        }
    }
    let caps = ChecksumCapabilities::default();
    let payload = *b"AnkylosaurOS ping from a Soekris net4501 ";
    let (mut sent, mut received) = (0u32, 0u32);
    println!("PING {}: {} data bytes", target, payload.len());

    'outer: for seq in 0..count as u16 {
        // Queue the request (the socket holds it while ARP resolves the next hop).
        {
            let sock = net.sockets.get_mut::<icmp::Socket>(net.icmp);
            let repr = Icmpv4Repr::EchoRequest { ident: PING_IDENT, seq_no: seq, data: &payload };
            match sock.send(repr.buffer_len(), IpAddress::Ipv4(target)) {
                Ok(buf) => repr.emit(&mut Icmpv4Packet::new_unchecked(buf), &caps),
                Err(e) => {
                    println!("send failed: {:?}", e);
                    break;
                }
            }
        }
        sent += 1;
        let start = pit::uptime_ms();
        let mut got = false;
        while pit::uptime_ms() - start < 1000 {
            net.poll();
            let sock = net.sockets.get_mut::<icmp::Socket>(net.icmp);
            while let Ok((data, from)) = sock.recv() {
                let Ok(pkt) = Icmpv4Packet::new_checked(data) else { continue };
                if let Ok(Icmpv4Repr::EchoReply { ident: PING_IDENT, seq_no, data }) = Icmpv4Repr::parse(&pkt, &caps) {
                    if seq_no == seq && !got {
                        got = true;
                        received += 1;
                        println!(
                            "{} bytes from {}: icmp_seq={} time={} ms",
                            data.len(),
                            from,
                            seq_no,
                            pit::uptime_ms() - start
                        );
                    }
                }
            }
            if crate::console::try_read() == Some(0x03) {
                println!("^C");
                break 'outer;
            }
            if got && seq + 1 < count as u16 {
                // Wait out the rest of the second before the next request.
                if pit::uptime_ms() - start >= 1000 {
                    break;
                }
            } else if got {
                break;
            }
            arch::enable_interrupts_and_halt();
        }
        if !got {
            println!("request timeout for icmp_seq={}", seq);
        }
    }
    let loss = if sent > 0 { (sent - received) * 100 / sent } else { 0 };
    println!("--- {} ping statistics: {} sent, {} received, {}% loss", target, sent, received, loss);
}
