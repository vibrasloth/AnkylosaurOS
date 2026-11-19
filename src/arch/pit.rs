//! 8254 PIT channel 0 as the system tick.

use super::port::outb;
use core::sync::atomic::{AtomicU32, Ordering};

/// PIT input clock. The Élan SC520 derives it from its 32.768 kHz crystal by PLL:
/// 32768 * 45 * 25 / 31 = 1189161.29 Hz (per FreeBSD elan-mmcr.c), instead of the
/// PC-standard 1193182 Hz. Measure it on the board with the `clocks` shell command.
#[cfg(not(feature = "qemu"))]
pub const PIT_HZ: u32 = 1_189_161;
#[cfg(feature = "qemu")]
pub const PIT_HZ: u32 = 1_193_182;

pub const TICK_HZ: u32 = 100;

static TICKS: AtomicU32 = AtomicU32::new(0);

pub const fn divisor() -> u32 {
    (PIT_HZ + TICK_HZ / 2) / TICK_HZ
}

pub fn init() {
    let divisor = divisor();
    unsafe {
        outb(0x43, 0x34); // channel 0, lobyte/hibyte, mode 2 (rate generator), binary
        outb(0x40, divisor as u8);
        outb(0x40, (divisor >> 8) as u8);
    }
    super::pic::unmask(0);
}

/// Called from the IRQ0 handler.
pub fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Ticks since boot (wraps after ~497 days at 100 Hz).
pub fn ticks() -> u32 {
    TICKS.load(Ordering::Relaxed)
}

/// Sleep for at least `ms` milliseconds (rounded up to whole ticks). Needs interrupts on.
pub fn sleep_ms(ms: u32) {
    let ticks = (ms * TICK_HZ).div_ceil(1000).max(1);
    let start = self::ticks();
    // +1: the current tick may be about to end.
    while self::ticks().wrapping_sub(start) <= ticks {
        super::enable_interrupts_and_halt();
    }
}

pub fn uptime_ms() -> u64 {
    ticks() as u64 * 1000 / TICK_HZ as u64
}
