//! Breadcrumbs that survive a reset, for chasing resets that leave no other trace.
//!
//! Long-running work records what it's doing ("stress mem, pattern 2, writing page 0x2f31")
//! in the last 6 bytes of the battery-backed CMOS RAM (RTC NVRAM, ports 0x70/0x71, bytes
//! 0x7A-0x7F, which BIOSes leave unused; comBIOS keeps its settings in flash). It clears the
//! crumb when it finishes, so a crumb found at boot means the previous run died mid-way.

use crate::arch::{self, port};
use alloc::format;
use alloc::string::String;

const CMOS_INDEX: u16 = 0x70; // bit 7 clear keeps NMI enabled
const CMOS_DATA: u16 = 0x71;
const BASE: u8 = 0x7C;
const MS: u8 = 0x7A; // 2 bytes: ms since the work started (saturates at 65535)
const MAGIC: u8 = 0xA0; // high nibble of the tag byte

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    StressMemWrite = 1,
    StressMemVerify = 2,
    InstallDownload = 3,
}

fn write(reg: u8, v: u8) {
    arch::without_interrupts(|| unsafe {
        port::outb(CMOS_INDEX, reg);
        port::outb(CMOS_DATA, v);
    })
}

fn read(reg: u8) -> u8 {
    arch::without_interrupts(|| unsafe {
        port::outb(CMOS_INDEX, reg);
        port::inb(CMOS_DATA)
    })
}

/// Record the current step: `detail` is tag-specific, `addr` a physical address (stored as
/// its page number), `ms` how long the work has been running.
pub fn set(tag: Tag, detail: u8, addr: u32, ms: u64) {
    let page = (addr >> 12) as u16;
    let ms = ms.min(0xFFFF) as u16;
    write(MS, ms as u8);
    write(MS + 1, (ms >> 8) as u8);
    write(BASE + 1, detail);
    write(BASE + 2, page as u8);
    write(BASE + 3, (page >> 8) as u8);
    write(BASE, MAGIC | tag as u8);
}

pub fn clear() {
    write(BASE, 0);
}

/// The crumb left by a run that didn't finish (cleared once read), described for the boot log.
pub fn take() -> Option<String> {
    let t = read(BASE);
    if t & 0xF0 != MAGIC {
        return None;
    }
    let detail = read(BASE + 1);
    let addr = (read(BASE + 2) as u32 | (read(BASE + 3) as u32) << 8) << 12;
    let ms = read(MS) as u32 | (read(MS + 1) as u32) << 8;
    clear();
    const PATTERNS: [&str; 4] = ["address", "~address", "0x55555555", "0xaaaaaaaa"];
    let what = match t & 0x0F {
        1 | 2 => format!(
            "stress mem pass {} pattern {} {} at {:#010x}",
            detail >> 4,
            PATTERNS[(detail & 3) as usize],
            if t & 0x0F == 1 { "writing" } else { "verifying" },
            addr
        ),
        3 => format!("install download, storing into the frame at {:#010x}", addr),
        other => format!("unknown tag {} (detail {:#04x}, address {:#010x})", other, detail, addr),
    };
    Some(format!("{}, {} ms after it started", what, ms))
}
