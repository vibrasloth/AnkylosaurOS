//! AMD PCnet driver: the Am79C970A that QEMU emulates (and the rest of the family, which
//! shares the programming model). The net4501 itself has DP83815s (see `dp83815`); this
//! driver is what lets the network stack be developed in QEMU.
//!
//! - 32-bit I/O (DWIO) and 32-bit descriptors/init block (SWSTYLE 2).
//! - 16 RX / 8 TX descriptors with 1536-byte buffers in one uncached DMA block (`nic::alloc_dma`).
//! - Every RAP/RDP (register address/data) pair runs with interrupts disabled, since the IRQ
//!   handler uses the same ports.

use super::nic::{self, BUF_SIZE, Hw, IrqStatus, Probe};
use super::pci;
use crate::arch::{self, pit, port};
use crate::mm::PAGE_SIZE;
use alloc::boxed::Box;
use alloc::string::String;

const VENDOR_AMD: u16 = 0x1022;
const DEVICE_PCNET: u16 = 0x2000;

// I/O offsets (DWIO mode unless noted).
const APROM: u16 = 0x00;
const RDP: u16 = 0x10;
const RAP: u16 = 0x14;
const RESET: u16 = 0x18;
const BDP: u16 = 0x1C;
const RESET_WIO: u16 = 0x14; // RESET in 16-bit mode (before switching to DWIO)

// CSR0 bits.
const INIT: u32 = 1 << 0;
const STRT: u32 = 1 << 1;
const STOP: u32 = 1 << 2;
const TDMD: u32 = 1 << 3;
const IENA: u32 = 1 << 6;
const INTR: u32 = 1 << 7;
const IDON: u32 = 1 << 8;
const TINT: u32 = 1 << 9;
const RINT: u32 = 1 << 10;
const MISS: u32 = 1 << 12;
/// Interrupt cause bits (write 1 to clear).
const CSR0_CAUSES: u32 = 0x7F00;

const CSR4_APAD_XMT: u32 = 1 << 11; // pad short frames to 64 bytes

// Descriptor status bits (word 1).
const OWN: u32 = 1 << 31;
const ERR: u32 = 1 << 30;
const STP: u32 = 1 << 25;
const ENP: u32 = 1 << 24;
const ONES: u32 = 0xF000;

const RX_LOG2: u32 = 4;
const TX_LOG2: u32 = 3;
const RX_COUNT: usize = 1 << RX_LOG2;
const TX_COUNT: usize = 1 << TX_LOG2;

// Layout of the DMA block: page 0 holds the init block and both rings, then the buffers.
const INIT_OFF: u32 = 0x000;
const RX_RING_OFF: u32 = 0x100;
const TX_RING_OFF: u32 = 0x200;
const BUFS_OFF: u32 = PAGE_SIZE;
const DMA_PAGES: usize = 1 + ((RX_COUNT + TX_COUNT) * BUF_SIZE).div_ceil(PAGE_SIZE as usize);

pub struct Pcnet {
    io: u16,
    dma: u32,
    rx_next: usize,
    tx_next: usize,
    tx_clean: usize,
}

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

fn chip_name(id: u16) -> &'static str {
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

pub fn matches(dev: &pci::Device) -> bool {
    dev.vendor == VENDOR_AMD && dev.device == DEVICE_PCNET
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

impl Pcnet {
    fn rx_buf(&self, i: usize) -> u32 {
        self.dma + BUFS_OFF + (i * BUF_SIZE) as u32
    }

    fn tx_buf_addr(&self, i: usize) -> u32 {
        self.dma + BUFS_OFF + ((RX_COUNT + i) * BUF_SIZE) as u32
    }
}

/// Reset and bring up the controller at `io`. Requires interrupts enabled (sleeps on the timer).
pub fn init(io: u16) -> Result<Probe, &'static str> {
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

    let dma = nic::alloc_dma(DMA_PAGES).ok_or("out of memory for DMA rings")?;
    let p = Pcnet { io, dma, rx_next: 0, tx_next: 0, tx_clean: 0 };

    for i in 0..RX_COUNT {
        let d = desc(dma, RX_RING_OFF, i);
        wr(d, 0, p.rx_buf(i));
        wr(d, 2, 0);
        wr(d, 1, OWN | bcnt(BUF_SIZE)); // hand to the NIC
    }
    for i in 0..TX_COUNT {
        let d = desc(dma, TX_RING_OFF, i);
        wr(d, 0, p.tx_buf_addr(i));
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
    Ok(Probe { hw: Box::new(p), mac, chip: chip_name(chip_id) })
}

impl Hw for Pcnet {
    fn tx_free(&self) -> bool {
        let d = desc(self.dma, TX_RING_OFF, self.tx_next);
        rd(d, 1) & OWN == 0 && (self.tx_next + 1) % TX_COUNT != self.tx_clean
    }

    fn reclaim_tx(&mut self) -> u32 {
        let mut errors = 0;
        while self.tx_clean != self.tx_next {
            let status = rd(desc(self.dma, TX_RING_OFF, self.tx_clean), 1);
            if status & OWN != 0 {
                break;
            }
            if status & ERR != 0 {
                errors += 1;
            }
            self.tx_clean = (self.tx_clean + 1) % TX_COUNT;
        }
        errors
    }

    fn tx_buf(&mut self, len: usize) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.tx_buf_addr(self.tx_next) as *mut u8, len) }
    }

    fn tx_send(&mut self, len: usize) {
        let d = desc(self.dma, TX_RING_OFF, self.tx_next);
        wr(d, 2, 0);
        wr(d, 1, OWN | STP | ENP | bcnt(len)); // OWN last: the NIC may start right away
        self.tx_next = (self.tx_next + 1) % TX_COUNT;
        csr_write(self.io, 0, TDMD | IENA);
    }

    fn rx_peek(&mut self) -> Option<Option<&[u8]>> {
        let i = self.rx_next;
        let d = desc(self.dma, RX_RING_OFF, i);
        let status = rd(d, 1);
        if status & OWN != 0 {
            return None;
        }
        let len = (rd(d, 2) & 0x0FFF) as usize;
        let good = status & ERR == 0 && status & (STP | ENP) == (STP | ENP) && len >= 18;
        Some(good.then(|| unsafe { core::slice::from_raw_parts(self.rx_buf(i) as *const u8, len - 4) }))
    }

    fn rx_release(&mut self) {
        let d = desc(self.dma, RX_RING_OFF, self.rx_next);
        wr(d, 2, 0);
        wr(d, 1, OWN | bcnt(BUF_SIZE));
        self.rx_next = (self.rx_next + 1) % RX_COUNT;
    }

    fn describe(&mut self) -> String {
        alloc::format!("csr0 {:#06x}", csr_read(self.io, 0))
    }
}

/// Acknowledge a PCnet interrupt (interrupts are already off in the handler).
pub fn irq_ack(io: u16) -> Option<IrqStatus> {
    unsafe {
        let csr0 = csr_read_raw(io, 0);
        if csr0 & INTR == 0 {
            return None;
        }
        csr_write_raw(io, 0, (csr0 & CSR0_CAUSES) | IENA); // ack causes, keep IENA
        Some(IrqStatus { work: csr0 & (RINT | TINT) != 0, missed: csr0 & MISS != 0 })
    }
}
