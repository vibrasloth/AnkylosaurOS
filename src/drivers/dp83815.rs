//! National Semiconductor DP83815 "MacPhyter" 10/100 Ethernet: the net4501's three ports
//! (PCI 100b:0020). MAC and PHY on one chip.
//!
//! Register details follow FreeBSD's sis(4) driver (`sys/dev/sis/if_sisreg.h`, `if_sis.c`),
//! which runs on Soekris boards. QEMU doesn't emulate this chip: test changes on the board.
//!
//! - All registers are 32-bit, accessed through the I/O BAR.
//! - Descriptors are 3 words: link (physical address of the next one), cmdsts, buffer.
//!   Both rings are circular through the link words. Stored 16 bytes apart (alignment).
//! - TX: the driver sets OWN to hand a frame to the chip, which clears it when sent.
//!   RX is the other way round: a descriptor with OWN *clear* belongs to the chip; the chip
//!   sets OWN when it has filled it. The RX length includes the 4-byte CRC.
//! - The chip stops (goes idle) when it reaches a descriptor it doesn't own; writing
//!   TX_ENABLE / RX_ENABLE to CR makes it re-read that descriptor and carry on.

use super::nic::{self, BUF_SIZE, Hw, IrqStatus, Probe};
use super::pci;
use crate::arch::{pit, port};
use crate::mm::PAGE_SIZE;
use alloc::boxed::Box;
use alloc::string::String;

const VENDOR_NATSEMI: u16 = 0x100B;
const DEVICE_DP83815: u16 = 0x0020;

// Registers (I/O offsets).
const CR: u16 = 0x00;
const CFG: u16 = 0x04;
const MEAR: u16 = 0x08; // EEPROM access
const ISR: u16 = 0x10; // clear on read
const IMR: u16 = 0x14;
const IER: u16 = 0x18;
const TXDP: u16 = 0x20;
const TXCFG: u16 = 0x24;
const RXDP: u16 = 0x30;
const RXCFG: u16 = 0x34;
const CLKRUN: u16 = 0x3C;
const RFCR: u16 = 0x48;
const RFDR: u16 = 0x4C;
const SRR: u16 = 0x58; // silicon revision
// The internal PHY's MII registers, mirrored at 0x80 + 4 * reg.
const BMCR: u16 = 0x80;
const BMSR: u16 = 0x84;
const ANAR: u16 = 0x90;
const ANLPAR: u16 = 0x94;
// PHY test/DSP registers (page 1), used by the errata fixups.
const PHY_PAGE: u16 = 0xCC;
const PHY_CR: u16 = 0xE4;
const PHY_DSPCFG: u16 = 0xF4;
const PHY_SDCFG: u16 = 0xF8;
const PHY_TDATA: u16 = 0xFC;

// CR bits.
const CR_TXE: u32 = 0x0001;
const CR_TXD: u32 = 0x0002;
const CR_RXE: u32 = 0x0004;
const CR_RXD: u32 = 0x0008;
const CR_RST: u32 = 0x0100;

const CFG_EDB_MASTER_EN: u32 = 0x2000;
const CLKRUN_PMESTS: u32 = 0x8000;

// ISR/IMR bits.
const INT_RX_OK: u32 = 0x0001;
const INT_RX_ERR: u32 = 0x0004;
const INT_RX_IDLE: u32 = 0x0010;
const INT_RX_OFLOW: u32 = 0x0020;
const INT_TX_OK: u32 = 0x0040;
const INT_TX_ERR: u32 = 0x0100;
const INT_TX_IDLE: u32 = 0x0200;
const INT_TX_UFLOW: u32 = 0x0400;
const INT_SYSERR: u32 = 0x0040_0000;
const INT_MASK: u32 = INT_RX_OK
    | INT_RX_ERR
    | INT_RX_IDLE
    | INT_RX_OFLOW
    | INT_TX_OK
    | INT_TX_ERR
    | INT_TX_IDLE
    | INT_TX_UFLOW
    | INT_SYSERR;

// TXCFG: FreeBSD's SIS_TXCFG_100 = 64-byte DMA bursts, auto-pad, fill threshold 64 bytes,
// drain threshold 1536 bytes (32-byte units). The high drain threshold means a frame is
// (nearly) all in the FIFO before it goes out: no underruns on a slow PCI bus.
const TXCFG_IGN_CARR: u32 = 0x8000_0000;
const TXCFG_IGN_HBEAT: u32 = 0x4000_0000;
const TXCFG_AUTOPAD: u32 = 0x1000_0000;
const TXCFG_MPII03D: u32 = 0x0004_0000; // "must be 1" on rev 16A+ parts
const TXCFG_DMA_64: u32 = 0x0050_0000;
const TXCFG_BASE: u32 = TXCFG_DMA_64 | TXCFG_AUTOPAD | ((64 >> 5) << 8) | (1536 >> 5);
// RXCFG: drain threshold 64 bytes (8-byte units, shifted left 1), 256- or 64-byte bursts.
const RXCFG_TXPKTS: u32 = 0x1000_0000; // accept our own frames: needed in full duplex
const RXCFG_JABBER: u32 = 0x0800_0000; // accept long (VLAN-sized) frames
const RXCFG_DRAIN_64: u32 = (64 >> 3) << 1;
const RXCFG_DMA_256: u32 = 0x0070_0000;
const RXCFG_DMA_64: u32 = 0x0050_0000;

// RFCR: receive filter.
const RFCR_ENABLE: u32 = 0x8000_0000;
const RFCR_BROADCAST: u32 = 0x4000_0000;
const RFCR_PERFECT: u32 = 0x0800_0000; // our station address
const RFCR_PAR: [u32; 3] = [0x0, 0x2, 0x4]; // perfect-match address words

// MEAR (EEPROM) bits.
const EE_DIN: u32 = 0x1;
const EE_DOUT: u32 = 0x2;
const EE_CLK: u32 = 0x4;
const EE_CSEL: u32 = 0x8;
const EE_CMD_READ: u32 = 0x180;
const EE_NODEADDR: u32 = 0x6;

// Descriptor cmdsts bits.
const OWN: u32 = 0x8000_0000;
const MORE: u32 = 0x4000_0000;
const OK: u32 = 0x0800_0000;
const SIZE_MASK: u32 = 0x0FFF;
const RX_ERRORS: u32 = 0x0400_0000 // aborted
    | 0x0200_0000 // overrun
    | 0x0040_0000 // too long
    | 0x0020_0000 // runt
    | 0x0010_0000 // symbol error
    | 0x0008_0000 // CRC
    | 0x0004_0000; // alignment

const SRR_15D: u32 = 0x0403;
const SRR_16A: u32 = 0x0505;

const RX_COUNT: usize = 16;
const TX_COUNT: usize = 8;
const MIN_FRAME: usize = 60; // without CRC

// DMA block: page 0 has both rings (16 bytes per descriptor), then the buffers.
const RX_RING_OFF: u32 = 0x000;
const TX_RING_OFF: u32 = 0x100;
const BUFS_OFF: u32 = PAGE_SIZE;
const DMA_PAGES: usize = 1 + ((RX_COUNT + TX_COUNT) * BUF_SIZE).div_ceil(PAGE_SIZE as usize);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Down,
    Up { mbps: u16, full: bool },
}

pub struct Dp83815 {
    io: u16,
    dma: u32,
    srr: u32,
    rx_next: usize,
    tx_next: usize,
    tx_clean: usize,
    link: Link,
    next_link_check: u32, // pit ticks
}

fn read(io: u16, reg: u16) -> u32 {
    unsafe { port::inl(io + reg) }
}

fn write(io: u16, reg: u16, v: u32) {
    unsafe { port::outl(io + reg, v) }
}

pub fn matches(dev: &pci::Device) -> bool {
    dev.vendor == VENDOR_NATSEMI && dev.device == DEVICE_DP83815
}

fn revision_name(srr: u32) -> &'static str {
    match srr {
        0x0302 => "DP83815C",
        0x0403 => "DP83815D",
        0x0505 => "DP83816A",
        _ => "DP83815",
    }
}

// ---- EEPROM (93C46 behind MEAR), for the MAC address -------------------------------------

/// ~300 ns: a few register reads (FreeBSD's sis_delay).
fn ee_delay(io: u16) {
    for _ in 0..10 {
        read(io, CR);
    }
}

fn ee_set(io: u16, bits: u32) {
    write(io, MEAR, read(io, MEAR) | bits);
}

fn ee_clr(io: u16, bits: u32) {
    write(io, MEAR, read(io, MEAR) & !bits);
}

fn ee_idle(io: u16) {
    ee_set(io, EE_CSEL);
    ee_delay(io);
    ee_set(io, EE_CLK);
    ee_delay(io);
    for _ in 0..25 {
        ee_clr(io, EE_CLK);
        ee_delay(io);
        ee_set(io, EE_CLK);
        ee_delay(io);
    }
    ee_clr(io, EE_CLK);
    ee_delay(io);
    ee_clr(io, EE_CSEL);
    ee_delay(io);
    write(io, MEAR, 0);
}

fn ee_read_word(io: u16, addr: u32) -> u16 {
    ee_idle(io);
    ee_clr(io, EE_CLK);
    ee_delay(io);
    ee_set(io, EE_CSEL);
    ee_delay(io);
    // Start bit, READ opcode and 6-bit address, MSB first.
    let cmd = addr | EE_CMD_READ;
    for bit in (0..11).rev() {
        if cmd & (1 << bit) != 0 {
            ee_set(io, EE_DIN);
        } else {
            ee_clr(io, EE_DIN);
        }
        ee_delay(io);
        ee_set(io, EE_CLK);
        ee_delay(io);
        ee_clr(io, EE_CLK);
        ee_delay(io);
    }
    let mut word = 0u16;
    for bit in (0..16).rev() {
        ee_set(io, EE_CLK);
        ee_delay(io);
        if read(io, MEAR) & EE_DOUT != 0 {
            word |= 1 << bit;
        }
        ee_delay(io);
        ee_clr(io, EE_CLK);
        ee_delay(io);
    }
    ee_idle(io);
    word
}

/// The MAC address in the EEPROM is stored shifted by one bit and bit-reversed per word
/// (FreeBSD sis_attach).
fn mac_from_eeprom(io: u16) -> [u8; 6] {
    let mut w = [0u16; 4];
    for (i, word) in w.iter_mut().enumerate() {
        *word = ee_read_word(io, EE_NODEADDR + i as u32);
    }
    let a = (w[1] >> 1 | w[0] << 15).reverse_bits();
    let b = (w[2] >> 1 | w[1] << 15).reverse_bits();
    let c = (w[3] >> 1 | w[2] << 15).reverse_bits();
    let [a0, a1] = a.to_le_bytes();
    let [b0, b1] = b.to_le_bytes();
    let [c0, c1] = c.to_le_bytes();
    [a0, a1, b0, b1, c0, c1]
}

/// The address the chip is currently filtering on (loaded from the EEPROM at power-up).
fn mac_from_filter(io: u16) -> [u8; 6] {
    let mut mac = [0u8; 6];
    for (i, par) in RFCR_PAR.iter().enumerate() {
        write(io, RFCR, *par);
        let [lo, hi, ..] = read(io, RFDR).to_le_bytes();
        mac[2 * i] = lo;
        mac[2 * i + 1] = hi;
    }
    mac
}

fn valid_mac(mac: &[u8; 6]) -> bool {
    *mac != [0; 6] && *mac != [0xFF; 6] && mac[0] & 1 == 0
}

// ---- bring-up ----------------------------------------------------------------------------

/// Reset and bring up the controller at `io`. Requires interrupts enabled (sleeps on the timer).
pub fn init(io: u16) -> Result<Probe, &'static str> {
    // Stop anything the boot ROM (PXE) left running before touching memory it may DMA into.
    write(io, IER, 0);
    write(io, CR, CR_TXD | CR_RXD);
    pit::sleep_ms(1);

    // MAC address: EEPROM, else what's in the filter now (a reset may clear the filter).
    let filter_mac = mac_from_filter(io);
    let eeprom_mac = mac_from_eeprom(io);
    let mac = match (valid_mac(&eeprom_mac), valid_mac(&filter_mac)) {
        (true, _) => eeprom_mac,
        (false, true) => filter_mac,
        (false, false) => return Err("no valid MAC address in EEPROM or filter"),
    };
    if valid_mac(&filter_mac) && filter_mac != eeprom_mac {
        crate::println!(
            "dp83815 @ {:#06x}: EEPROM mac {} but filter has {}; using {}",
            io,
            nic::format_mac(&eeprom_mac),
            nic::format_mac(&filter_mac),
            nic::format_mac(&mac)
        );
    }

    // Soft reset: the bit clears itself when done.
    write(io, CR, CR_RST);
    let deadline = pit::ticks() + pit::TICK_HZ / 10;
    while read(io, CR) & CR_RST != 0 {
        if pit::ticks() > deadline {
            return Err("reset never completed");
        }
    }
    pit::sleep_ms(1);
    // Clear any power-management event status left over (FreeBSD sis_reset).
    write(io, CLKRUN, CLKRUN_PMESTS);
    write(io, CLKRUN, 0);

    let srr = read(io, SRR);
    let dma = nic::alloc_dma(DMA_PAGES).ok_or("out of memory for DMA rings")?;
    let mut d = Dp83815 { io, dma, srr, rx_next: 0, tx_next: 0, tx_clean: 0, link: Link::Down, next_link_check: 0 };

    // Station address, then accept: frames to us + broadcast.
    write(io, RFCR, 0);
    for (i, par) in RFCR_PAR.iter().enumerate() {
        write(io, RFCR, *par);
        write(io, RFDR, u16::from_le_bytes([mac[2 * i], mac[2 * i + 1]]) as u32);
    }

    for i in 0..RX_COUNT {
        let p = d.rx_desc(i);
        wr(p, 0, dma + RX_RING_OFF + 16 * ((i + 1) % RX_COUNT) as u32);
        wr(p, 2, d.rx_buf(i));
        wr(p, 1, BUF_SIZE as u32); // OWN clear = the chip's
    }
    for i in 0..TX_COUNT {
        let p = d.tx_desc(i);
        wr(p, 0, dma + TX_RING_OFF + 16 * ((i + 1) % TX_COUNT) as u32);
        wr(p, 2, d.tx_buf_addr(i));
        wr(p, 1, 0); // OWN clear = ours
    }

    // Errata: short-cable receive errors (MP21.E) on 15C/15D parts (FreeBSD sis_initl).
    if srr <= SRR_15D {
        write(io, PHY_PAGE, 1);
        write(io, PHY_CR, 0x189C);
        write(io, PHY_TDATA, 0);
        write(io, PHY_DSPCFG, 0x5040);
        write(io, PHY_SDCFG, 0x008C);
        write(io, PHY_PAGE, 0);
    }

    write(io, RFCR, RFCR_ENABLE | RFCR_BROADCAST | RFCR_PERFECT);
    write(io, RXDP, dma + RX_RING_OFF);
    write(io, TXDP, dma + TX_RING_OFF);
    let rx_dma = if read(io, CFG) & CFG_EDB_MASTER_EN != 0 { RXCFG_DMA_64 } else { RXCFG_DMA_256 };
    write(io, RXCFG, RXCFG_DRAIN_64 | rx_dma | RXCFG_JABBER);
    write(io, TXCFG, TXCFG_BASE);
    d.update_link();

    read(io, ISR); // discard stale causes
    write(io, IMR, INT_MASK);
    write(io, IER, 1);
    write(io, CR, CR_RXE);
    Ok(Probe { hw: Box::new(d), mac, chip: revision_name(srr) })
}

fn wr(p: *mut u32, word: usize, v: u32) {
    unsafe { p.add(word).write_volatile(v) }
}

fn rd(p: *mut u32, word: usize) -> u32 {
    unsafe { p.add(word).read_volatile() }
}

impl Dp83815 {
    fn rx_desc(&self, i: usize) -> *mut u32 {
        (self.dma + RX_RING_OFF + 16 * i as u32) as *mut u32
    }

    fn tx_desc(&self, i: usize) -> *mut u32 {
        (self.dma + TX_RING_OFF + 16 * i as u32) as *mut u32
    }

    fn rx_buf(&self, i: usize) -> u32 {
        self.dma + BUFS_OFF + (i * BUF_SIZE) as u32
    }

    fn tx_buf_addr(&self, i: usize) -> u32 {
        self.dma + BUFS_OFF + ((RX_COUNT + i) * BUF_SIZE) as u32
    }

    /// Read the PHY's link state.
    fn read_link(&self) -> Link {
        let io = self.io;
        read(io, BMSR); // link status is latched low: the second read is current
        let bmsr = read(io, BMSR);
        if bmsr & 0x0004 == 0 {
            return Link::Down;
        }
        let bmcr = read(io, BMCR);
        if bmcr & 0x1000 != 0 {
            // Autonegotiation: the best mode both sides advertise.
            let common = read(io, ANAR) & read(io, ANLPAR);
            if common & 0x0100 != 0 {
                Link::Up { mbps: 100, full: true }
            } else if common & 0x0080 != 0 {
                Link::Up { mbps: 100, full: false }
            } else if common & 0x0040 != 0 {
                Link::Up { mbps: 10, full: true }
            } else {
                Link::Up { mbps: 10, full: false }
            }
        } else {
            Link::Up { mbps: if bmcr & 0x2000 != 0 { 100 } else { 10 }, full: bmcr & 0x0100 != 0 }
        }
    }

    /// Match the MAC's duplex settings to the PHY (FreeBSD sis_miibus_statchg).
    fn update_link(&mut self) {
        let link = self.read_link();
        if link == self.link {
            return;
        }
        self.link = link;
        let io = self.io;
        let Link::Up { mbps, full } = link else { return };

        let mut txcfg = TXCFG_BASE;
        let mut rxcfg = read(io, RXCFG) & !RXCFG_TXPKTS;
        if full {
            txcfg |= TXCFG_IGN_CARR | TXCFG_IGN_HBEAT;
            rxcfg |= RXCFG_TXPKTS;
        }
        if self.srr >= SRR_16A {
            txcfg |= TXCFG_MPII03D;
        }
        write(io, TXCFG, txcfg);
        write(io, RXCFG, rxcfg);

        // Errata: DSP tuning for 100BASE-TX on parts before 16A.
        if mbps == 100 && self.srr < SRR_16A {
            write(io, PHY_PAGE, 1);
            let dsp = read(io, PHY_DSPCFG) & 0xFFF;
            write(io, PHY_DSPCFG, dsp | 0x1000);
            pit::sleep_ms(1);
            let t = read(io, PHY_TDATA) & 0xFF;
            if t & 0x80 == 0 || (t > 0xD8 && t <= 0xFF) {
                write(io, PHY_TDATA, 0x00E8);
                write(io, PHY_DSPCFG, read(io, PHY_DSPCFG) | 0x20);
            }
            write(io, PHY_PAGE, 0);
        }
    }
}

impl Hw for Dp83815 {
    fn tx_free(&self) -> bool {
        rd(self.tx_desc(self.tx_next), 1) & OWN == 0 && (self.tx_next + 1) % TX_COUNT != self.tx_clean
    }

    fn reclaim_tx(&mut self) -> u32 {
        let mut errors = 0;
        while self.tx_clean != self.tx_next {
            let status = rd(self.tx_desc(self.tx_clean), 1);
            if status & OWN != 0 {
                break;
            }
            if status & OK == 0 {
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
        // Pad short frames with zeros ourselves: the chip's auto-pad uses 0xFF.
        let mut len = len;
        if len < MIN_FRAME {
            let buf = self.tx_buf(MIN_FRAME);
            buf[len..].fill(0);
            len = MIN_FRAME;
        }
        wr(self.tx_desc(self.tx_next), 1, OWN | len as u32);
        self.tx_next = (self.tx_next + 1) % TX_COUNT;
        write(self.io, CR, CR_TXE);
    }

    fn rx_peek(&mut self) -> Option<Option<&[u8]>> {
        let i = self.rx_next;
        let status = rd(self.rx_desc(i), 1);
        if status & OWN == 0 {
            return None; // still the chip's
        }
        let len = (status & SIZE_MASK) as usize;
        let good = status & OK != 0 && status & (RX_ERRORS | MORE) == 0 && len >= 18;
        Some(good.then(|| unsafe { core::slice::from_raw_parts(self.rx_buf(i) as *const u8, len - 4) }))
    }

    fn rx_release(&mut self) {
        wr(self.rx_desc(self.rx_next), 1, BUF_SIZE as u32);
        self.rx_next = (self.rx_next + 1) % RX_COUNT;
        write(self.io, CR, CR_RXE); // restart RX if it had run out of descriptors
    }

    fn describe(&mut self) -> String {
        self.update_link();
        let link = match self.link {
            Link::Down => String::from("link down"),
            Link::Up { mbps, full } => alloc::format!("link {} Mbit/s {} duplex", mbps, if full { "full" } else { "half" }),
        };
        alloc::format!("{}, srr {:#06x}", link, self.srr)
    }

    fn service(&mut self) {
        let now = pit::ticks();
        if now.wrapping_sub(self.next_link_check) < u32::MAX / 2 {
            self.next_link_check = now + pit::TICK_HZ;
            self.update_link();
        }
    }
}

/// Acknowledge a DP83815 interrupt (reading ISR clears it).
pub fn irq_ack(io: u16) -> Option<IrqStatus> {
    let isr = read(io, ISR);
    if isr & INT_MASK == 0 {
        return None;
    }
    Some(IrqStatus {
        work: isr & (INT_RX_OK | INT_RX_ERR | INT_RX_IDLE | INT_RX_OFLOW | INT_TX_OK | INT_TX_ERR | INT_TX_IDLE) != 0,
        missed: isr & (INT_RX_OFLOW | INT_RX_IDLE) != 0,
    })
}
