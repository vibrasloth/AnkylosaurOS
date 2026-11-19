//! AMD Élan SC520 on-chip peripherals, through the Memory-Mapped Configuration Region (MMCR)
//! at 0xFFFEF000: reset control/status, watchdog, PIO (GPIO) pins, GP timer 2.
//!
//! Register offsets/bits come from NetBSD `elan520reg.h` and FreeBSD `elan-mmcr.c`/`elan_mmcr.h`.
//! Soekris net4501 specifics (FreeBSD `CPU_SOEKRIS`): error LED on PIO9; free PIO pins
//! 5-8, 11, 12, 21, 22 (everything else is wired to something on the board).
//!
//! QEMU has no SC520, so with the `qemu` feature `PRESENT` is false and everything here is a
//! no-op (the code is still compiled and type-checked in both builds).

use crate::arch;
use crate::mm::paging;
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

pub const PRESENT: bool = !cfg!(feature = "qemu");
pub const MMCR_BASE: u32 = 0xFFFE_F000;

// Register offsets within the MMCR.
const REVID: u32 = 0x000; // u16: product id (15:8), major (7:4) / minor (3:0) stepping
const CPUCTL: u32 = 0x002; // u8: bits 1:0 CPU clock speed, bit 4 cache write-through
const GPECHO: u32 = 0xC00; // u8: GP bus echo mode (must be 0 while writing WDTMRCTL)
const PIOPFS: [u32; 2] = [0xC20, 0xC22]; // u16: pin function select (1 = interface, 0 = PIO)
const PIODIR: [u32; 2] = [0xC2A, 0xC2C]; // u16: 1 = output
const PIODATA: [u32; 2] = [0xC30, 0xC32]; // u16: pin level
const PIOSET: [u32; 2] = [0xC34, 0xC36]; // u16: write 1 to drive high
const PIOCLR: [u32; 2] = [0xC38, 0xC3A]; // u16: write 1 to drive low
const GPTMR2CTL: u32 = 0xC82;
const GPTMR2CNT: u32 = 0xC84;
const GPTMR2MAXCMPA: u32 = 0xC8E;
const WDTMRCTL: u32 = 0xCB0;
const WDTMRCNTL: u32 = 0xCB2;
const WDTMRCNTH: u32 = 0xCB4;
const PIT0MAP: u32 = 0xD20; // u8: interrupt router input for PIT channel 0
const UART1MAP: u32 = 0xD28; // u8: ... for UART1 (COM1)
const RESCFG: u32 = 0xD72; // u8
const RESSTA: u32 = 0xD74; // u8

const RESCFG_SYS_RST: u8 = 0x01;

const WDT_ENB: u16 = 0x8000;
const WDT_WRST_ENB: u16 = 0x4000; // reset the system on expiry (vs. interrupt only)
const WDT_UNLOCK: [u16; 2] = [0x3333, 0xCCCC];
const WDT_FEED: [u16; 2] = [0xAAAA, 0x5555];
/// (timeout seconds, EXP_SEL bit). Times are for the 33.333 MHz crystal (0.5 s: 508 ms).
const WDT_TIMEOUTS: [(u32, u16); 6] =
    [(1, 0x0004), (2, 0x0008), (4, 0x0010), (8, 0x0020), (16, 0x0040), (32, 0x0080)];

/// GP timer 2 free-runs at CPU_ELAN_XTAL / 4 (FreeBSD uses it as its timecounter).
pub const GP_TIMER_HZ: u32 = 33_333_333 / 4;

pub const LED_PIN: u8 = 9;
/// PIO pins that are free for user experiments on the net4501.
pub const SAFE_PINS: u32 = (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 11) | (1 << 12) | (1 << 21) | (1 << 22);

static HEARTBEAT: AtomicBool = AtomicBool::new(false);
static LED_ON: AtomicBool = AtomicBool::new(false);
/// Current watchdog control value; 0 = disabled.
static WDT_CTL: AtomicU16 = AtomicU16::new(0);

fn rd8(off: u32) -> u8 {
    unsafe { ((MMCR_BASE + off) as *const u8).read_volatile() }
}
fn rd16(off: u32) -> u16 {
    unsafe { ((MMCR_BASE + off) as *const u16).read_volatile() }
}
fn wr8(off: u32, v: u8) {
    unsafe { ((MMCR_BASE + off) as *mut u8).write_volatile(v) }
}
fn wr16(off: u32, v: u16) {
    unsafe { ((MMCR_BASE + off) as *mut u16).write_volatile(v) }
}

pub struct Info {
    pub product: u8,
    pub stepping: (u8, u8),
    pub cpu_mhz: Option<u32>,
    pub write_through: bool,
    pub reset_status: u8,
    pub pit0_map: u8,
    pub uart1_map: u8,
}

static mut BOOT_RESET_STATUS: u8 = 0;

/// Map the MMCR (uncached), capture + clear the reset status, start GP timer 2.
pub fn init() {
    if !PRESENT {
        return;
    }
    paging::map(MMCR_BASE, MMCR_BASE, paging::WRITABLE | paging::NO_CACHE | paging::WRITE_THROUGH)
        .expect("map MMCR");

    let status = rd8(RESSTA);
    unsafe { BOOT_RESET_STATUS = status };
    wr8(RESSTA, status); // detect bits are sticky; write 1s back to clear them for next boot

    wr16(GPTMR2MAXCMPA, 0); // count the full 16 bits
    wr16(GPTMR2CTL, 0xC001); // enable (+ enable-write), continuous mode

    led(false);
}

pub fn info() -> Option<Info> {
    if !PRESENT {
        return None;
    }
    let rev = rd16(REVID);
    let cpuctl = rd8(CPUCTL);
    Some(Info {
        product: (rev >> 8) as u8,
        stepping: (((rev >> 4) & 0xF) as u8, (rev & 0xF) as u8),
        cpu_mhz: match cpuctl & 0x03 {
            0b01 => Some(100),
            0b10 => Some(133),
            _ => None,
        },
        write_through: cpuctl & 0x10 != 0,
        reset_status: unsafe { BOOT_RESET_STATUS },
        pit0_map: rd8(PIT0MAP),
        uart1_map: rd8(UART1MAP),
    })
}

/// Human-readable causes from a RESSTA value.
pub fn reset_causes(status: u8) -> impl Iterator<Item = &'static str> {
    const NAMES: [&str; 7] = [
        "power-on",
        "programmable reset",
        "CPU shutdown (triple fault)",
        "watchdog",
        "AMDebug soft reset",
        "AMDebug hard reset",
        "SCP reset",
    ];
    (0..7).filter(move |b| status & (1 << b) != 0).map(|b| NAMES[b])
}

// ---- reset -------------------------------------------------------------------------------

/// Software system reset (RESCFG.SYS_RST). Returns only if the SC520 isn't present.
pub fn reset() {
    if PRESENT {
        wr8(RESCFG, RESCFG_SYS_RST);
        loop {
            core::hint::spin_loop();
        }
    }
}

// ---- error LED ---------------------------------------------------------------------------

pub fn led(on: bool) {
    if !PRESENT {
        return;
    }
    LED_ON.store(on, Ordering::Relaxed);
    set_dir_raw(LED_PIN, true);
    set_level_raw(LED_PIN, on);
}

pub fn led_is_on() -> bool {
    LED_ON.load(Ordering::Relaxed)
}

pub fn set_heartbeat(on: bool) {
    HEARTBEAT.store(on, Ordering::Relaxed);
    if !on {
        led(false);
    }
}

pub fn heartbeat_enabled() -> bool {
    HEARTBEAT.load(Ordering::Relaxed)
}

/// Called from the timer interrupt: heartbeat = short blink once a second.
pub fn on_tick(ticks: u32) {
    if PRESENT && HEARTBEAT.load(Ordering::Relaxed) {
        match ticks % 100 {
            0 => led(true),
            10 => led(false),
            _ => {}
        }
    }
}

// ---- GPIO --------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Pin {
    pub interface_fn: bool, // pin is used by an on-chip interface rather than as PIO
    pub output: bool,
    pub high: bool,
}

fn bank(pin: u8) -> (usize, u16) {
    ((pin / 16) as usize, 1 << (pin % 16))
}

pub fn pin(n: u8) -> Option<Pin> {
    if !PRESENT || n >= 32 {
        return None;
    }
    let (b, bit) = bank(n);
    Some(Pin {
        interface_fn: rd16(PIOPFS[b]) & bit != 0,
        output: rd16(PIODIR[b]) & bit != 0,
        high: rd16(PIODATA[b]) & bit != 0,
    })
}

fn set_dir_raw(n: u8, output: bool) {
    let (b, bit) = bank(n);
    arch::without_interrupts(|| {
        let v = rd16(PIODIR[b]);
        wr16(PIODIR[b], if output { v | bit } else { v & !bit });
    });
}

fn set_level_raw(n: u8, high: bool) {
    let (b, bit) = bank(n);
    wr16(if high { PIOSET[b] } else { PIOCLR[b] }, bit);
}

#[derive(Debug)]
pub enum GpioError {
    NotPresent,
    NotSafe,
}

fn check_safe(n: u8) -> Result<(), GpioError> {
    if !PRESENT {
        Err(GpioError::NotPresent)
    } else if n >= 32 || SAFE_PINS & (1 << n) == 0 {
        Err(GpioError::NotSafe)
    } else {
        Ok(())
    }
}

/// Configure a free pin as input or output (refuses pins wired to board functions).
pub fn set_direction(n: u8, output: bool) -> Result<(), GpioError> {
    check_safe(n)?;
    set_dir_raw(n, output);
    Ok(())
}

pub fn set_level(n: u8, high: bool) -> Result<(), GpioError> {
    check_safe(n)?;
    set_level_raw(n, high);
    Ok(())
}

// ---- watchdog ----------------------------------------------------------------------------

/// Keyed write to WDTMRCTL. Works around the silicon bug where WDTMRCTL ignores writes
/// while GP echo mode is on.
fn wdt_ctl_write(keys: [u16; 2], value: Option<u16>) {
    arch::without_interrupts(|| {
        let echo = rd8(GPECHO);
        wr8(GPECHO, 0);
        wr16(WDTMRCTL, keys[0]);
        wr16(WDTMRCTL, keys[1]);
        if let Some(v) = value {
            wr16(WDTMRCTL, v);
        }
        wr8(GPECHO, echo);
    });
}

/// Enable the watchdog to reset the board after ~`secs` (rounded up to 1/2/4/8/16/32 s)
/// without a feed. Returns the timeout actually used.
pub fn watchdog_enable(secs: u32) -> Option<u32> {
    if !PRESENT {
        return None;
    }
    let &(t, exp) = WDT_TIMEOUTS.iter().find(|(t, _)| *t >= secs).unwrap_or(&WDT_TIMEOUTS[5]);
    let ctl = WDT_ENB | WDT_WRST_ENB | exp;
    wdt_ctl_write(WDT_FEED, None);
    wdt_ctl_write(WDT_UNLOCK, Some(0)); // clear ENB before changing the exponent
    wdt_ctl_write(WDT_UNLOCK, Some(ctl));
    WDT_CTL.store(ctl, Ordering::Relaxed);
    Some(t)
}

pub fn watchdog_disable() {
    if PRESENT {
        wdt_ctl_write(WDT_UNLOCK, Some(0));
        WDT_CTL.store(0, Ordering::Relaxed);
    }
}

/// Reset the countdown. Called from the idle loop, so a wedged kernel gets reset.
pub fn watchdog_feed() {
    if PRESENT && WDT_CTL.load(Ordering::Relaxed) != 0 {
        wdt_ctl_write(WDT_FEED, None);
    }
}

/// (enabled timeout in seconds, raw control register, raw 32-bit count)
pub fn watchdog_status() -> Option<(Option<u32>, u16, u32)> {
    if !PRESENT {
        return None;
    }
    let ctl = rd16(WDTMRCTL);
    let count = (rd16(WDTMRCNTH) as u32) << 16 | rd16(WDTMRCNTL) as u32;
    let secs = (ctl & WDT_ENB != 0)
        .then(|| WDT_TIMEOUTS.iter().find(|(_, e)| ctl & e != 0).map(|(t, _)| *t))
        .flatten();
    Some((secs, ctl, count))
}

// ---- GP timer 2 / clock measurement -----------------------------------------------------

pub fn gp_count() -> u16 {
    rd16(GPTMR2CNT)
}

/// GP timer 2 count, or 0 without an SC520 (for seeding).
pub fn gp_count_or_zero() -> u16 {
    if PRESENT { gp_count() } else { 0 }
}

/// Measure the PIT input clock against GP timer 2 over `pit_ticks` timer interrupts.
/// Needs interrupts enabled. Returns Hz, or None if GP timer 2 doesn't appear to be counting.
pub fn measure_pit_hz(pit_ticks: u32) -> Option<u32> {
    use crate::arch::pit;
    if !PRESENT || !arch::interrupts_enabled() {
        return None;
    }
    // Align to a tick edge.
    let t0 = pit::ticks();
    while pit::ticks() == t0 {}
    let start = pit::ticks();
    let mut last = gp_count();
    let mut total: u64 = 0;
    // GP timer 2 wraps every 65536 / 8.33 MHz = 7.9 ms; we sample far more often than that.
    while pit::ticks().wrapping_sub(start) < pit_ticks {
        let now = gp_count();
        total += now.wrapping_sub(last) as u64;
        last = now;
    }
    // Sanity: expect roughly GP_TIMER_HZ / TICK_HZ counts per tick.
    let expected = pit_ticks as u64 * GP_TIMER_HZ as u64 / pit::TICK_HZ as u64;
    if total < expected / 2 || total > expected * 2 {
        return None;
    }
    // pit_ticks PIT periods (= pit_ticks * divisor PIT clocks) took total/GP_TIMER_HZ s.
    let pit_clocks = pit_ticks as u64 * pit::divisor() as u64;
    Some((pit_clocks * GP_TIMER_HZ as u64 / total) as u32)
}
