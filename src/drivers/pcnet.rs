//! AMD PCnet driver: Am79C973 "PCnet-FAST III" (the net4501's three ports); also the
//! Am79C970A that QEMU emulates (same programming model).
//!
//! - 32-bit I/O (DWIO) and 32-bit descriptors/init block (SWSTYLE 2).
//! - 16 RX / 8 TX descriptors with 1536-byte buffers, in one physically contiguous block of
//!   identity-mapped frames, mapped uncached so the CPU cache never needs to be coherent with
//!   the NIC's DMA.
//! - The IRQ handler only acknowledges the chip and records that work is pending; descriptors
//!   are processed from normal context (`poll`), so IRQ code never touches driver state.
//! - Every RAP/RDP (register address/data) pair runs with interrupts disabled, since the IRQ
//!   handler uses the same ports.

use super::pci;
use crate::arch::{self, idt, pic, pit, port};
use crate::mm::{PAGE_SIZE, frame, paging};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use spin::Mutex;

const VENDOR_AMD: u16 = 0x1022;
const DEVICE_PCNET: u16 = 0x2000;

// DWIO register offsets.
const APROM: u16 = 0x00;
const RDP: u16 = 0x10;
const RAP: u16 = 0x14;
const RESET: u16 = 0x18;
const BDP: u16 = 0x1C;
const RESET_WIO: u16 = 0x14; // RESET in 16-bit mode (before switching to DWIO)

// CSR0 bits
const INIT: u32 = 1 << 0;
const STRT: u32 = 1 << 1;
const STOP: u32 = 1 << 2;
const TDMD: u32 = 1 << 3;
const IENA: u32 = 1 << 6;
const INTR: u32 = 1 << 7;
const IDON: u32 = 1 << 8;
const TINT: u32 = 1 << 9;
const RINT: u32 = 1 << 10;
const MERR: u32 = 1 << 11;
const MISS: u32 = 1 << 12;
const BABL: u32 = 1 << 14;
/// Interrupt-cause bits (write 1 to clear).
const CSR0_CAUSES: u32 = 0x7F00;

const CSR4_APAD_XMT: u32 = 1 << 11; // pad short frames to 64 bytes

// Descriptor dword-1 bits (SWSTYLE 2)
const OWN: u32 = 1 << 31;
const ERR: u32 = 1 << 30;
const STP: u32 = 1 << 25;
const ENP: u32 = 1 << 24;
const ONES: u32 = 0xF000;

const RX_LOG2: u32 = 4;
const TX_LOG2: u32 = 3;
const RX_COUNT: usize = 1 << RX_LOG2;
const TX_COUNT: usize = 1 << TX_LOG2;
pub const BUF_SIZE: usize = 1536;
pub const MTU: usize = 1514; // Ethernet header + 1500 payload, no CRC

// Layout of the DMA block: page 0 holds the init block and both rings, then the buffers.
const INIT_OFF: u32 = 0x000;
const RX_RING_OFF: u32 = 0x100;
const TX_RING_OFF: u32 = 0x200;
const BUFS_OFF: u32 = PAGE_SIZE;
const DMA_PAGES: usize = 1 + ((RX_COUNT + TX_COUNT) * BUF_SIZE).div_ceil(PAGE_SIZE as usize);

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

pub struct Nic {
    pub name: &'static str,
    pub pci: pci::Address,
    pub io: u16,
    pub irq: u8,
    pub mac: [u8; 6],
    pub chip_id: u16,
    dma: u32,
    rx_next: usize,
    tx_next: usize,
    tx_clean: usize,
    pub stats: Stats,
}

const NAMES: [&str; 4] = ["eth0", "eth1", "eth2", "eth3"];
const MAX_NICS: usize = NAMES.len();

pub static NICS: Mutex<Vec<Nic>> = Mutex::new(Vec::new());

/// IRQ-side view: I/O base per NIC (0 = unused) and its IRQ line.
static IRQ_IO: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0) }; MAX_NICS];
static IRQ_LINE: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0xFF) }; MAX_NICS];
static IRQ_COUNT: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0) }; MAX_NICS];
static MISSED: [AtomicU16; MAX_NICS] = [const { AtomicU16::new(0) }; MAX_NICS];
/// Set by the IRQ handler; cleared by whoever polls.
pub static PENDING: AtomicBool = AtomicBool::new(false);

// ---- raw register access (callers hold interrupts off across RAP+RDP) ---------------------

unsafe fn csr_read_raw(io: u16, n: u32) -> u32 {
    unsafe {
        port::outl(io + RAP, n);
        port::inl(io + RDP) & 0xFFFF
    }
}

unsafe fn csr_write_raw(io: u16, n: u32, v: u32) {
    unsafe {
        port::outl(io + RAP, n);
        port::outl(io + RDP, v);
    }
}

fn csr_read(io: u16, n: u32) -> u32 {
    arch::without_interrupts(|| unsafe { csr_read_raw(io, n) })
}

fn csr_write(io: u16, n: u32, v: u32) {
    arch::without_interrupts(|| unsafe { csr_write_raw(io, n, v) })
}

fn bcr_read(io: u16, n: u32) -> u32 {
    arch::without_interrupts(|| unsafe {
        port::outl(io + RAP, n);
        port::inl(io + BDP) & 0xFFFF
    })
}

fn bcr_write(io: u16, n: u32, v: u32) {
    arch::without_interrupts(|| unsafe {
        port::outl(io + RAP, n);
        port::outl(io + BDP, v);
    })
}

pub fn chip_name(id: u16) -> &'static str {
    match id {
        0x2420 => "Am79C970 PCnet-PCI",
        0x2621 => "Am79C970A PCnet-PCI II",
        0x2623 => "Am79C971 PCnet-FAST",
        0x2624 => "Am79C972 PCnet-FAST+",
        0x2625 => "Am79C973 PCnet-FAST III",
        0x2626 => "Am79C978 PCnet-Home",
        0x2627 => "Am79C975 PCnet-FAST III",
        _ => "unknown PCnet",
    }
}

// ---- descriptors ------------------------------------------------------------------------

fn desc(base: u32, ring_off: u32, i: usize) -> *mut u32 {
    (base + ring_off + 16 * i as u32) as *mut u32
}

fn rd(p: *mut u32, word: usize) -> u32 {
    unsafe { p.add(word).read_volatile() }
}

fn wr(p: *mut u32, word: usize, v: u32) {
    unsafe { p.add(word).write_volatile(v) }
}

fn bcnt(len: usize) -> u32 {
    ONES | ((len as u32).wrapping_neg() & 0x0FFF)
}

impl Nic {
    fn rx_buf(&self, i: usize) -> u32 {
        self.dma + BUFS_OFF + (i * BUF_SIZE) as u32
    }

    fn tx_buf(&self, i: usize) -> u32 {
        self.dma + BUFS_OFF + ((RX_COUNT + i) * BUF_SIZE) as u32
    }

    /// Reset and bring up the controller. Requires interrupts enabled (sleeps on the timer).
    fn init(name: &'static str, dev: &pci::Device) -> Result<Nic, &'static str> {
        let io = dev.io_bar(0).ok_or("BAR0 is not an I/O BAR")?;
        dev.addr.enable(pci::CMD_IO | pci::CMD_BUS_MASTER);

        unsafe {
            // Reset by reading RESET in both modes (we don't know which one the chip is in).
            port::inl(io + RESET);
            port::inw(io + RESET_WIO);
        }
        pit::sleep_ms(10);

        // MAC address from the address PROM (byte reads, still in 16-bit mode).
        let mut mac = [0u8; 6];
        for (i, b) in mac.iter_mut().enumerate() {
            *b = unsafe { port::inb(io + APROM + i as u16) };
        }

        // A 32-bit write to RDP switches the chip to DWIO mode.
        unsafe { port::outl(io + RDP, 0) };
        if csr_read(io, 0) != STOP {
            return Err("CSR0 != STOP after reset (no PCnet here?)");
        }
        let chip_id = ((csr_read(io, 89) << 16 | csr_read(io, 88)) >> 12) as u16;

        // SWSTYLE 2: 32-bit init block and descriptors (also sets SSIZE32).
        bcr_write(io, 20, (bcr_read(io, 20) & !0xFF) | 0x0002);
        csr_write(io, 4, csr_read(io, 4) | CSR4_APAD_XMT);

        // DMA memory: contiguous, zeroed, uncached.
        let dma = frame::alloc_contiguous(DMA_PAGES, 1).ok_or("out of memory for DMA rings")?;
        for p in 0..DMA_PAGES as u32 {
            let va = dma + p * PAGE_SIZE;
            paging::set_flags(va, paging::WRITABLE | paging::NO_CACHE | paging::WRITE_THROUGH);
            unsafe { core::ptr::write_bytes(va as *mut u8, 0, PAGE_SIZE as usize) };
        }

        let nic = Nic {
            name,
            pci: dev.addr,
            io,
            irq: dev.irq_line,
            mac,
            chip_id,
            dma,
            rx_next: 0,
            tx_next: 0,
            tx_clean: 0,
            stats: Stats::default(),
        };

        for i in 0..RX_COUNT {
            let d = desc(dma, RX_RING_OFF, i);
            wr(d, 0, nic.rx_buf(i));
            wr(d, 2, 0);
            wr(d, 1, OWN | bcnt(BUF_SIZE)); // hand to the NIC
        }
        for i in 0..TX_COUNT {
            let d = desc(dma, TX_RING_OFF, i);
            wr(d, 0, nic.tx_buf(i));
            wr(d, 1, ONES);
            wr(d, 2, 0);
        }

        // Init block.
        let ib = (dma + INIT_OFF) as *mut u32;
        wr(ib, 0, (TX_LOG2 << 28) | (RX_LOG2 << 20)); // MODE 0: normal, broadcast on
        wr(ib, 1, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
        wr(ib, 2, u16::from_le_bytes([mac[4], mac[5]]) as u32);
        wr(ib, 3, 0); // logical address filter: no multicast
        wr(ib, 4, 0);
        wr(ib, 5, dma + RX_RING_OFF);
        wr(ib, 6, dma + TX_RING_OFF);

        let ib_addr = dma + INIT_OFF;
        csr_write(io, 1, ib_addr & 0xFFFF);
        csr_write(io, 2, ib_addr >> 16);
        csr_write(io, 0, INIT);
        let deadline = pit::ticks() + pit::TICK_HZ / 10;
        while csr_read(io, 0) & IDON == 0 {
            if pit::ticks() > deadline {
                return Err("timed out waiting for IDON");
            }
        }
        csr_write(io, 0, IDON | STRT | IENA);
        Ok(nic)
    }

    /// Is there a free TX descriptor?
    pub fn tx_ready(&mut self) -> bool {
        self.reclaim_tx();
        let d = desc(self.dma, TX_RING_OFF, self.tx_next);
        rd(d, 1) & OWN == 0 && (self.tx_next + 1) % TX_COUNT != self.tx_clean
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
        let i = self.tx_next;
        let d = desc(self.dma, TX_RING_OFF, i);
        let buf = unsafe { core::slice::from_raw_parts_mut(self.tx_buf(i) as *mut u8, len) };
        let r = f(buf);
        wr(d, 2, 0);
        wr(d, 1, OWN | STP | ENP | bcnt(len)); // OWN last: the NIC may start right away
        self.tx_next = (i + 1) % TX_COUNT;
        csr_write(self.io, 0, TDMD | IENA);
        self.stats.tx_packets += 1;
        self.stats.tx_bytes += len as u32;
        Some(r)
    }

    /// Queue a copy of `frame` for transmission. False if the ring is full or it's too long.
    pub fn transmit(&mut self, frame: &[u8]) -> bool {
        self.transmit_with(frame.len(), |buf| buf.copy_from_slice(frame)).is_some()
    }

    /// Collect finished TX descriptors and count errors.
    fn reclaim_tx(&mut self) {
        while self.tx_clean != self.tx_next {
            let d = desc(self.dma, TX_RING_OFF, self.tx_clean);
            let status = rd(d, 1);
            if status & OWN != 0 {
                break;
            }
            if status & ERR != 0 {
                self.stats.tx_errors += 1;
            }
            self.tx_clean = (self.tx_clean + 1) % TX_COUNT;
        }
    }

    /// Hand the next received frame (without CRC) to `f`, then recycle its buffer.
    /// Returns None if nothing was waiting.
    pub fn receive<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let mut f = Some(f); // called at most once: we return right after a good frame
        loop {
            let i = self.rx_next;
            let d = desc(self.dma, RX_RING_OFF, i);
            let status = rd(d, 1);
            if status & OWN != 0 {
                return None;
            }
            let len = (rd(d, 2) & 0x0FFF) as usize;
            let good = status & ERR == 0 && status & (STP | ENP) == (STP | ENP) && len >= 18;
            let result = if good {
                let data = unsafe { core::slice::from_raw_parts(self.rx_buf(i) as *const u8, len - 4) };
                self.stats.rx_packets += 1;
                self.stats.rx_bytes += data.len() as u32;
                Some((f.take().unwrap())(data))
            } else {
                self.stats.rx_errors += 1;
                None
            };
            wr(d, 2, 0);
            wr(d, 1, OWN | bcnt(BUF_SIZE));
            self.rx_next = (i + 1) % RX_COUNT;
            if result.is_some() {
                return result;
            }
        }
    }

    pub fn csr0(&self) -> u32 {
        csr_read(self.io, 0)
    }

    /// Statistics including counts kept by the IRQ handler.
    pub fn stats(&self, index: usize) -> Stats {
        let mut s = self.stats;
        s.interrupts = IRQ_COUNT[index].load(Ordering::Relaxed) as u32;
        s.rx_missed = MISSED[index].load(Ordering::Relaxed) as u32;
        s
    }
}

/// IRQ handler for every line that has a PCnet on it (lines may be shared).
fn handle_irq(irq: u8) {
    for i in 0..MAX_NICS {
        let io = IRQ_IO[i].load(Ordering::Relaxed);
        if io == 0 || IRQ_LINE[i].load(Ordering::Relaxed) != irq as u16 {
            continue;
        }
        // Interrupts are already off in the handler, so raw RAP/RDP access is safe.
        unsafe {
            let csr0 = csr_read_raw(io, 0);
            if csr0 & INTR == 0 {
                continue;
            }
            csr_write_raw(io, 0, (csr0 & CSR0_CAUSES) | IENA); // ack causes, keep IENA
            IRQ_COUNT[i].fetch_add(1, Ordering::Relaxed);
            if csr0 & MISS != 0 {
                MISSED[i].fetch_add(1, Ordering::Relaxed);
            }
            if csr0 & (MERR | BABL) != 0 {
                // Memory error / babble: nothing smart to do yet beyond counting via csr0.
            }
            if csr0 & (RINT | TINT) != 0 {
                PENDING.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Find and initialize all PCnet controllers. Requires interrupts enabled.
pub fn init() -> usize {
    let mut nics = NICS.lock();
    for dev in pci::devices().iter().filter(|d| d.vendor == VENDOR_AMD && d.device == DEVICE_PCNET) {
        if nics.len() == MAX_NICS {
            break;
        }
        let name = NAMES[nics.len()];
        match Nic::init(name, dev) {
            Ok(nic) => {
                let i = nics.len();
                IRQ_IO[i].store(nic.io, Ordering::Relaxed);
                if nic.irq < 16 {
                    IRQ_LINE[i].store(nic.irq as u16, Ordering::Relaxed);
                    idt::register_irq(nic.irq, handle_irq);
                    pic::unmask(nic.irq);
                }
                nics.push(nic);
            }
            Err(e) => crate::println!("{}: init failed: {}", name, e),
        }
    }
    nics.len()
}

/// Drain and drop received frames on NICs the network stack doesn't own (keeps their RX
/// rings from filling up). Called from the idle loop.
pub fn idle_poll(owned_by_stack: Option<usize>) {
    if !PENDING.swap(false, Ordering::Relaxed) {
        return;
    }
    if let Some(mut nics) = NICS.try_lock() {
        for (i, nic) in nics.iter_mut().enumerate() {
            if Some(i) != owned_by_stack {
                while nic.receive(|_| ()).is_some() {}
                nic.reclaim_tx();
            }
        }
    }
}

pub fn format_mac(mac: &[u8; 6]) -> alloc::string::String {
    alloc::format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}
