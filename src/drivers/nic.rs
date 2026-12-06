//! Network interfaces: the common layer over the NIC drivers.
//!
//! - `dp83815`: National Semiconductor DP83815, the net4501's three ports.
//! - `pcnet`: AMD PCnet, what QEMU emulates (so the network stack can be developed there).
//!
//! Each driver implements `Hw` over its own descriptor rings; `Nic` adds the name, MAC and
//! statistics, and is what the network stack and shell use. NICs are `eth0..` in PCI order in
//! `NICS` (a Mutex: take it in normal context only).
//!
//! Interrupts: one handler for every NIC line (lines may be shared). It only acknowledges the
//! chip and sets `PENDING`; descriptor work happens in normal context, so IRQ code never
//! touches driver state.

use super::{dp83815, pci, pcnet};
use crate::arch::{idt, pic};
use crate::mm::{PAGE_SIZE, frame, paging};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, Ordering};
use crate::sync::Mutex;

pub const BUF_SIZE: usize = 1536;
pub const MTU: usize = 1514; // Ethernet header + 1500 payload, no CRC

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub rx_packets: u32,
    pub rx_bytes: u32,
    pub rx_errors: u32,
    pub rx_missed: u32,
    pub tx_packets: u32,
    pub tx_bytes: u32,
    pub tx_errors: u32,
    pub tx_ring_full: u32,
    pub interrupts: u32,
}

/// What a driver's IRQ acknowledge found (None from `irq_ack` = not this chip's interrupt).
pub struct IrqStatus {
    pub work: bool,   // RX or TX completed: normal context should poll
    pub missed: bool, // the chip dropped frames (ring full / FIFO overrun)
}

/// One driver's view of its chip and rings.
pub trait Hw: Send {
    /// Is the next TX descriptor free (after `reclaim_tx`)?
    fn tx_free(&self) -> bool;
    /// Collect finished TX descriptors; returns how many had errors.
    fn reclaim_tx(&mut self) -> u32;
    /// The next TX buffer, `len` bytes. Only call when `tx_free()`.
    fn tx_buf(&mut self, len: usize) -> &mut [u8];
    /// Hand the TX buffer filled via `tx_buf` to the chip.
    fn tx_send(&mut self, len: usize);
    /// The next received frame without CRC: None = ring empty, Some(None) = a bad frame.
    /// Either way (except None) follow with `rx_release`.
    fn rx_peek(&mut self) -> Option<Option<&[u8]>>;
    /// Give the current RX descriptor back to the chip.
    fn rx_release(&mut self);
    /// Chip state for `nic` (link, status register, ...).
    fn describe(&mut self) -> String;
    /// Periodic housekeeping from the network thread (e.g. link changes). Rate-limits itself.
    fn service(&mut self) {}
}

/// A successfully initialized chip.
pub struct Probe {
    pub hw: Box<dyn Hw>,
    pub mac: [u8; 6],
    pub chip: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pcnet = 1,
    Dp83815 = 2,
}

pub struct Nic {
    pub name: &'static str,
    pub pci: pci::Address,
    pub io: u16,
    pub irq: u8,
    pub mac: [u8; 6],
    pub chip: &'static str,
    stats: Stats,
    hw: Box<dyn Hw>,
}

const NAMES: [&str; 4] = ["eth0", "eth1", "eth2", "eth3"];
const MAX_NICS: usize = NAMES.len();

pub static NICS: Mutex<Vec<Nic>> = Mutex::new(Vec::new());

/// IRQ-side view per NIC: I/O base (0 = unused), line, driver kind, counters.
static IRQ_IO: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0) }; MAX_NICS];
static IRQ_LINE: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0xFF) }; MAX_NICS];
static IRQ_KIND: [AtomicU8; MAX_NICS] = [const { AtomicU8::new(0) }; MAX_NICS];
static IRQ_COUNT: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0) }; MAX_NICS];
static MISSED: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0) }; MAX_NICS];
/// Set by the IRQ handler; cleared by whoever polls.
pub static PENDING: AtomicBool = AtomicBool::new(false);

/// `pages` physically contiguous, zeroed pages mapped uncached, for descriptor rings and
/// buffers: the CPU cache never needs to be coherent with the NIC's DMA.
pub fn alloc_dma(pages: usize) -> Option<u32> {
    let dma = frame::alloc_contiguous(pages, 1)?;
    for p in 0..pages as u32 {
        let va = dma + p * PAGE_SIZE;
        paging::set_flags(va, paging::WRITABLE | paging::NO_CACHE | paging::WRITE_THROUGH);
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, PAGE_SIZE as usize) };
    }
    Some(dma)
}

impl Nic {
    /// Is there a free TX descriptor?
    pub fn tx_ready(&mut self) -> bool {
        self.stats.tx_errors += self.hw.reclaim_tx();
        self.hw.tx_free()
    }

    /// Build a `len`-byte frame directly in the next TX buffer with `f`, then send it.
    /// None if the ring is full or `len` is too long.
    pub fn transmit_with<R>(&mut self, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        if len > MTU {
            self.stats.tx_errors += 1;
            return None;
        }
        if !self.tx_ready() {
            self.stats.tx_ring_full += 1;
            return None;
        }
        let r = f(self.hw.tx_buf(len));
        self.hw.tx_send(len);
        self.stats.tx_packets += 1;
        self.stats.tx_bytes += len as u32;
        Some(r)
    }

    /// Queue a copy of `frame`. False if the ring is full or it's too long.
    pub fn transmit(&mut self, frame: &[u8]) -> bool {
        self.transmit_with(frame.len(), |buf| buf.copy_from_slice(frame)).is_some()
    }

    /// Hand the next received frame (without CRC) to `f`, then recycle its buffer.
    /// Returns None if nothing was waiting.
    pub fn receive<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let mut f = Some(f); // called at most once: we return right after a good frame
        loop {
            let result = match self.hw.rx_peek()? {
                Some(data) => {
                    self.stats.rx_packets += 1;
                    self.stats.rx_bytes += data.len() as u32;
                    Some((f.take().unwrap())(data))
                }
                None => {
                    self.stats.rx_errors += 1;
                    None
                }
            };
            self.hw.rx_release();
            if result.is_some() {
                return result;
            }
        }
    }

    pub fn describe(&mut self) -> String {
        self.hw.describe()
    }

    /// Statistics including counts kept by the IRQ handler.
    pub fn stats(&self, index: usize) -> Stats {
        let mut s = self.stats;
        s.interrupts = IRQ_COUNT[index].load(Ordering::Relaxed) as u32;
        s.rx_missed = MISSED[index].load(Ordering::Relaxed) as u32;
        s
    }
}

fn handle_irq(irq: u8) {
    for i in 0..MAX_NICS {
        let io = IRQ_IO[i].load(Ordering::Relaxed);
        if io == 0 || IRQ_LINE[i].load(Ordering::Relaxed) != irq as u16 {
            continue;
        }
        let status = match IRQ_KIND[i].load(Ordering::Relaxed) {
            k if k == Kind::Pcnet as u8 => pcnet::irq_ack(io),
            k if k == Kind::Dp83815 as u8 => dp83815::irq_ack(io),
            _ => None,
        };
        let Some(status) = status else { continue };
        IRQ_COUNT[i].fetch_add(1, Ordering::Relaxed);
        if status.missed {
            MISSED[i].fetch_add(1, Ordering::Relaxed);
        }
        if status.work {
            PENDING.store(true, Ordering::Relaxed);
            crate::net::WAKE.wake_all();
        }
    }
}

/// Find and initialize all supported NICs. Requires interrupts enabled (drivers sleep on
/// the timer). Failures are printed and skipped.
pub fn init() -> usize {
    let mut nics = NICS.lock();
    for dev in pci::devices() {
        let kind = if pcnet::matches(dev) {
            Kind::Pcnet
        } else if dp83815::matches(dev) {
            Kind::Dp83815
        } else {
            continue;
        };
        if nics.len() == MAX_NICS {
            break;
        }
        let name = NAMES[nics.len()];
        let Some(io) = dev.io_bar(0) else {
            crate::println!("{}: BAR0 is not an I/O BAR, skipped", name);
            continue;
        };
        dev.addr.enable(pci::CMD_IO | pci::CMD_BUS_MASTER);
        let probe = match kind {
            Kind::Pcnet => pcnet::init(io),
            Kind::Dp83815 => dp83815::init(io),
        };
        match probe {
            Ok(p) => {
                let i = nics.len();
                IRQ_IO[i].store(io, Ordering::Relaxed);
                IRQ_KIND[i].store(kind as u8, Ordering::Relaxed);
                if dev.irq_line < 16 {
                    IRQ_LINE[i].store(dev.irq_line as u16, Ordering::Relaxed);
                    idt::register_irq(dev.irq_line, handle_irq);
                    pic::unmask(dev.irq_line);
                }
                nics.push(Nic {
                    name,
                    pci: dev.addr,
                    io,
                    irq: dev.irq_line,
                    mac: p.mac,
                    chip: p.chip,
                    stats: Stats::default(),
                    hw: p.hw,
                });
            }
            Err(e) => crate::println!("{}: init failed: {}", name, e),
        }
    }
    nics.len()
}

/// Network-thread work: driver housekeeping, and draining received frames on NICs the network
/// stack doesn't own (keeps their RX rings from filling up).
pub fn idle_poll(owned_by_stack: Option<usize>) {
    let pending = PENDING.swap(false, Ordering::Relaxed);
    let Some(mut nics) = NICS.try_lock() else {
        if pending {
            PENDING.store(true, Ordering::Relaxed); // someone else has the NICs; try later
        }
        return;
    };
    for (i, nic) in nics.iter_mut().enumerate() {
        nic.hw.service();
        if pending && Some(i) != owned_by_stack {
            while nic.receive(|_| ()).is_some() {}
            nic.stats.tx_errors += nic.hw.reclaim_tx();
        }
    }
}

pub fn format_mac(mac: &[u8; 6]) -> String {
    alloc::format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}
