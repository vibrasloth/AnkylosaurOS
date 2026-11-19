//! TCP/IP networking with smoltcp: one interface (eth0 by default), DHCP or static config,
//! ICMP echo (answered by smoltcp itself), a `ping` client and a small HTTP status server.
//!
//! Boot-time config comes from the kernel command line (pxelinux APPEND line):
//!   netif=eth1                         interface to use (default eth0)
//!   ip=dhcp                            (default)
//!   ip=192.168.1.50/24,192.168.1.1     static address and gateway
//!
//! Everything runs from normal context: `poll()` is called from the idle loop, and commands
//! like `ping` poll the stack themselves while they wait.

mod device;
mod http;

use crate::arch::{self, pit};
use crate::drivers::{pcnet, uart};
use crate::{multiboot, print, println};
use alloc::vec;
use alloc::vec::Vec;
use device::PcnetPhy;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::socket::{dhcpv4, icmp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr,
};
use spin::Mutex;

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
    /// Run the interface against the NIC once (ingress + egress + timers).
    fn poll_iface(&mut self) {
        let mut nics = pcnet::NICS.lock();
        let mut phy = PcnetPhy { nic: &mut nics[self.nic] };
        self.iface.poll(now(), &mut phy, &mut self.sockets);
    }

    /// One full round: packets in, socket services (DHCP, HTTP), packets out.
    fn poll(&mut self) {
        self.poll_iface();
        self.service_dhcp();
        self.http.service(&mut self.sockets);
        self.poll_iface(); // send whatever the services queued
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
                print!("\nnet: {} dhcp: {}", self.nic_name, addr);
                if let Some(gw) = router {
                    print!(" gw {}", gw);
                }
                println!();
            }
            None => {
                // smoltcp also reports Deconfigured once at startup; only mention a real loss.
                if self.address().is_some() {
                    println!("\nnet: {} dhcp: lease lost", self.nic_name);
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

/// One line per socket for `netstat`.
pub fn netstat() -> Vec<alloc::string::String> {
    with(|n| {
        let mut v = n.http.socket_states(&n.sockets);
        v.push(alloc::format!("http requests served: {}", n.http.requests));
        v
    })
    .unwrap_or_default()
}

/// Bring up the stack on the configured NIC. Returns false if there's no such NIC.
pub fn init() -> bool {
    let cmdline = multiboot::get().cmdline();
    let mut netif = "eth0";
    let mut ip_arg = "dhcp";
    for word in cmdline.split_whitespace() {
        if let Some(v) = word.strip_prefix("netif=") {
            netif = v;
        } else if let Some(v) = word.strip_prefix("ip=") {
            ip_arg = v;
        }
    }

    let mut nics = pcnet::NICS.lock();
    let Some(index) = nics.iter().position(|n| n.name == netif) else {
        println!("net: no interface {} (from cmdline)", netif);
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
    let iface = Interface::new(config, &mut PcnetPhy { nic: &mut nics[index] }, now());
    drop(nics);

    let mut sockets = SocketSet::new(Vec::new());
    let icmp = sockets.add(icmp::Socket::new(
        icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]),
        icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]),
    ));
    let http = http::Server::new(&mut sockets);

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
    };

    if ip_arg == "dhcp" {
        net.use_dhcp();
        println!("net: {} up, requesting DHCP lease; http on port 80", nic_name);
    } else {
        let mut parts = ip_arg.split(',');
        match parts.next().and_then(parse_cidr) {
            Some(addr) => {
                let gw = parts.next().and_then(|g| g.parse().ok());
                net.use_static(addr, gw);
                println!("net: {} up, static {}; http on port 80", nic_name, addr);
            }
            None => {
                println!("net: bad ip= '{}', falling back to DHCP", ip_arg);
                net.use_dhcp();
            }
        }
    }
    *NET.lock() = Some(net);
    true
}

/// Called from the idle loop.
pub fn poll() {
    if let Some(mut guard) = NET.try_lock() {
        if let Some(net) = guard.as_mut() {
            net.poll();
        }
    }
}

/// NIC index owned by the stack (others are drained by the idle loop).
pub fn owned_nic() -> Option<usize> {
    NET.try_lock().and_then(|g| g.as_ref().map(|n| n.nic))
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
    let payload = *b"elanOS ping from a Soekris net4501 ";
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
            if uart::try_read() == Some(0x03) {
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
