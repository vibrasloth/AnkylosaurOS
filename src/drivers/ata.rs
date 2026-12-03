//! ATA PIO driver for the legacy primary channel (0x1F0-0x1F7, control 0x3F6).
//!
//! On the net4501 the CompactFlash socket is wired in true-IDE mode at these ports (there's no
//! PCI IDE controller); in QEMU it's the PIIX3's primary channel. Polled, interrupts disabled
//! (nIEN), LBA28, 16-bit PIO: simple and independent of IRQ14 routing.
//!
//! Writes (`write`, `flush`) are used only by `install`; the file system stays read-only.

use crate::arch::{self, pit, port};
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;
use crate::sync::Mutex;

const BASE: u16 = 0x1F0;
const CTRL: u16 = 0x3F6;

const DATA: u16 = 0;
const ERROR: u16 = 1;
const COUNT: u16 = 2;
const LBA0: u16 = 3;
const LBA1: u16 = 4;
const LBA2: u16 = 5;
const DRIVE: u16 = 6;
const STATUS: u16 = 7; // read
const COMMAND: u16 = 7; // write

const ST_BSY: u8 = 0x80;
const ST_DF: u8 = 0x20;
const ST_DRQ: u8 = 0x08;
const ST_ERR: u8 = 0x01;

const CTL_NIEN: u8 = 0x02; // no interrupts
const CTL_SRST: u8 = 0x04; // software reset

const CMD_IDENTIFY: u8 = 0xEC;
const CMD_READ_SECTORS: u8 = 0x20;
const CMD_WRITE_SECTORS: u8 = 0x30;
const CMD_FLUSH_CACHE: u8 = 0xE7;

const ERR_ABRT: u8 = 0x04; // command aborted (e.g. not supported)

pub const SECTOR: usize = 512;

#[derive(Debug, Clone, Copy)]
pub enum AtaError {
    NoDrive,
    Timeout(u8),     // status when we gave up
    Device(u8, u8),  // status, error register
    OutOfRange,
}

impl core::fmt::Display for AtaError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            AtaError::NoDrive => write!(f, "no drive"),
            AtaError::Timeout(s) => write!(f, "timeout (status {:#04x})", s),
            AtaError::Device(s, e) => write!(f, "device error (status {:#04x}, error {:#04x})", s, e),
            AtaError::OutOfRange => write!(f, "sector out of range"),
        }
    }
}

pub struct Drive {
    pub name: &'static str,
    slave: bool,
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub sectors: u32,
    pub lba48: bool,
    pub compact_flash: bool,
}

pub static DRIVES: Mutex<Vec<Drive>> = Mutex::new(Vec::new());

fn status() -> u8 {
    unsafe { port::inb(BASE + STATUS) }
}

/// ~400 ns: four reads of the alternate status register.
fn delay_400ns() {
    for _ in 0..4 {
        unsafe { port::inb(CTRL) };
    }
}

/// Wait for BSY to clear. Returns the final status.
fn wait_ready(timeout_ms: u32) -> Result<u8, AtaError> {
    let start = pit::uptime_ms();
    loop {
        let s = status();
        if s & ST_BSY == 0 {
            return Ok(s);
        }
        if pit::uptime_ms() - start > timeout_ms as u64 {
            return Err(AtaError::Timeout(s));
        }
        core::hint::spin_loop();
    }
}

/// Wait for data (DRQ) after a command, failing on ERR/DF.
fn wait_drq(timeout_ms: u32) -> Result<(), AtaError> {
    let s = wait_ready(timeout_ms)?;
    if s & (ST_ERR | ST_DF) != 0 {
        return Err(AtaError::Device(s, unsafe { port::inb(BASE + ERROR) }));
    }
    if s & ST_DRQ == 0 {
        return Err(AtaError::Timeout(s));
    }
    Ok(())
}

fn read_words(buf: &mut [u16]) {
    unsafe {
        asm!(
            "rep insw",
            in("dx") BASE + DATA,
            inout("edi") buf.as_mut_ptr() => _,
            inout("ecx") buf.len() => _,
            options(nostack, preserves_flags)
        );
    }
}

fn write_words(buf: &[u16]) {
    unsafe {
        // rep outsw reads from esi, which LLVM reserves on x86-32: swap it in and back out.
        asm!(
            "xchg {src}, esi",
            "rep outsw",
            "xchg {src}, esi",
            src = inout(reg) buf.as_ptr() => _,
            in("dx") BASE + DATA,
            inout("ecx") buf.len() => _,
            options(nostack, preserves_flags, readonly)
        );
    }
}

/// ATA strings are big-endian within each 16-bit word, space padded.
fn ata_string(words: &[u16]) -> String {
    let mut s = String::new();
    for w in words {
        for b in [(w >> 8) as u8, *w as u8] {
            s.push(if (0x20..0x7F).contains(&b) { b as char } else { ' ' });
        }
    }
    String::from(s.trim())
}

fn identify(slave: bool) -> Result<Drive, AtaError> {
    unsafe {
        port::outb(BASE + DRIVE, 0xA0 | (slave as u8) << 4);
        delay_400ns();
        port::outb(BASE + COUNT, 0);
        port::outb(BASE + LBA0, 0);
        port::outb(BASE + LBA1, 0);
        port::outb(BASE + LBA2, 0);
        port::outb(BASE + COMMAND, CMD_IDENTIFY);
    }
    delay_400ns();
    if status() == 0 {
        return Err(AtaError::NoDrive);
    }
    wait_ready(1000)?;
    // ATAPI/SATA devices put a signature here and abort IDENTIFY: not for us.
    if unsafe { port::inb(BASE + LBA1) != 0 || port::inb(BASE + LBA2) != 0 } {
        return Err(AtaError::NoDrive);
    }
    wait_drq(1000)?;
    let mut id = [0u16; 256];
    read_words(&mut id);

    let lba28 = (id[61] as u32) << 16 | id[60] as u32;
    Ok(Drive {
        name: if slave { "hdb" } else { "hda" },
        slave,
        model: ata_string(&id[27..47]),
        serial: ata_string(&id[10..20]),
        firmware: ata_string(&id[23..27]),
        sectors: lba28,
        lba48: id[83] & (1 << 10) != 0,
        // CF cards report 0x848A in word 0, or the CFA feature set in word 83.
        compact_flash: id[0] == 0x848A || id[83] & (1 << 2) != 0,
    })
}

/// Reset the channel and identify master/slave. Needs interrupts on (timeouts use the PIT).
pub fn init() -> usize {
    if status() == 0xFF {
        return 0; // floating bus: no controller/devices
    }
    unsafe {
        port::outb(CTRL, CTL_NIEN | CTL_SRST);
    }
    pit::sleep_ms(10);
    unsafe { port::outb(CTRL, CTL_NIEN) };
    pit::sleep_ms(10);
    if wait_ready(3000).is_err() {
        return 0;
    }

    let mut drives = DRIVES.lock();
    for slave in [false, true] {
        if let Ok(d) = identify(slave) {
            drives.push(d);
        }
    }
    drives.len()
}

impl Drive {
    /// Read `buf.len() / 512` sectors starting at `lba` (any count; split into commands).
    pub fn read(&self, lba: u32, buf: &mut [u8]) -> Result<(), AtaError> {
        let count = buf.len() / SECTOR;
        if lba as u64 + count as u64 > self.sectors as u64 || lba > 0x0FFF_FFFF {
            return Err(AtaError::OutOfRange);
        }
        let mut done = 0;
        while done < count {
            let n = (count - done).min(255);
            self.read_chunk(lba + done as u32, n as u8, &mut buf[done * SECTOR..(done + n) * SECTOR])?;
            done += n;
        }
        Ok(())
    }

    fn read_chunk(&self, lba: u32, count: u8, buf: &mut [u8]) -> Result<(), AtaError> {
        arch::without_interrupts(|| unsafe {
            port::outb(BASE + DRIVE, 0xE0 | (self.slave as u8) << 4 | ((lba >> 24) & 0x0F) as u8);
        });
        delay_400ns();
        wait_ready(1000)?;
        unsafe {
            port::outb(BASE + COUNT, count);
            port::outb(BASE + LBA0, lba as u8);
            port::outb(BASE + LBA1, (lba >> 8) as u8);
            port::outb(BASE + LBA2, (lba >> 16) as u8);
            port::outb(BASE + COMMAND, CMD_READ_SECTORS);
        }
        for i in 0..count as usize {
            delay_400ns();
            wait_drq(2000)?;
            let sector = &mut buf[i * SECTOR..(i + 1) * SECTOR];
            // SAFETY: 512 bytes = 256 u16; the slice is u16-aligned enough for rep insw (x86
            // tolerates misalignment anyway).
            let words = unsafe { core::slice::from_raw_parts_mut(sector.as_mut_ptr() as *mut u16, 256) };
            read_words(words);
        }
        Ok(())
    }

    /// Select this drive and wait for it to be ready for a command.
    fn select(&self, lba_high: u8) -> Result<(), AtaError> {
        arch::without_interrupts(|| unsafe {
            port::outb(BASE + DRIVE, 0xE0 | (self.slave as u8) << 4 | (lba_high & 0x0F));
        });
        delay_400ns();
        wait_ready(1000).map(|_| ())
    }

    /// Write `buf.len() / 512` sectors starting at `lba`.
    pub fn write(&self, lba: u32, buf: &[u8]) -> Result<(), AtaError> {
        let count = buf.len() / SECTOR;
        if lba as u64 + count as u64 > self.sectors as u64 || lba > 0x0FFF_FFFF {
            return Err(AtaError::OutOfRange);
        }
        let mut done = 0;
        while done < count {
            let n = (count - done).min(255);
            self.write_chunk(lba + done as u32, n as u8, &buf[done * SECTOR..(done + n) * SECTOR])?;
            done += n;
        }
        Ok(())
    }

    fn write_chunk(&self, lba: u32, count: u8, buf: &[u8]) -> Result<(), AtaError> {
        self.select((lba >> 24) as u8)?;
        unsafe {
            port::outb(BASE + COUNT, count);
            port::outb(BASE + LBA0, lba as u8);
            port::outb(BASE + LBA1, (lba >> 8) as u8);
            port::outb(BASE + LBA2, (lba >> 16) as u8);
            port::outb(BASE + COMMAND, CMD_WRITE_SECTORS);
        }
        for i in 0..count as usize {
            delay_400ns();
            wait_drq(2000)?;
            let sector = &buf[i * SECTOR..(i + 1) * SECTOR];
            // SAFETY: 512 bytes = 256 u16 (x86 tolerates misalignment).
            let words = unsafe { core::slice::from_raw_parts(sector.as_ptr() as *const u16, 256) };
            write_words(words);
        }
        // After the last sector the drive goes busy while it commits the data.
        delay_400ns();
        let s = wait_ready(5000)?;
        if s & (ST_ERR | ST_DF) != 0 {
            return Err(AtaError::Device(s, unsafe { port::inb(BASE + ERROR) }));
        }
        Ok(())
    }

    /// Flush the drive's write cache. Drives without the command (it's optional for CF) abort
    /// it, which counts as success: they don't cache writes.
    pub fn flush(&self) -> Result<(), AtaError> {
        self.select(0)?;
        unsafe { port::outb(BASE + COMMAND, CMD_FLUSH_CACHE) };
        delay_400ns();
        let s = wait_ready(30_000)?;
        if s & (ST_ERR | ST_DF) != 0 {
            let err = unsafe { port::inb(BASE + ERROR) };
            if err & ERR_ABRT == 0 {
                return Err(AtaError::Device(s, err));
            }
        }
        Ok(())
    }

    pub fn size_mib(&self) -> u32 {
        self.sectors / 2048
    }
}
