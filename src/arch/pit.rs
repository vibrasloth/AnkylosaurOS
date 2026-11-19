//! 8254 PIT channel 0 as the system tick.

use super::port::outb;
use core::sync::atomic::{AtomicU32, Ordering};

/// PIT input clock. The Élan SC520 derives it from its 33 MHz crystal, giving 1.1892 MHz
/// instead of the PC-standard 1.193182 MHz (cf. Linux's old CONFIG_MELAN CLOCK_TICK_RATE).
#[cfg(not(feature = "qemu"))]
pub const PIT_HZ: u32 = 1_189_200;
#[cfg(feature = "qemu")]
pub const PIT_HZ: u32 = 1_193_182;

pub const TICK_HZ: u32 = 100;

static TICKS: AtomicU32 = AtomicU32::new(0);

pub fn init() {
    let divisor = (PIT_HZ + TICK_HZ / 2) / TICK_HZ;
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

pub fn uptime_ms() -> u64 {
    ticks() as u64 * 1000 / TICK_HZ as u64
}
