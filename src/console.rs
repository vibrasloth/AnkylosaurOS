//! The kernel console: COM1 plus, when a client is attached, the network console
//! (net/telnet.rs). There is still only one shell: both ends see the same output and either
//! can type, like two terminals on one tty.
//!
//! Output (`print!`) always goes to the UART; while a telnet client is attached it's also
//! queued in `OUT` (translated to telnet's CRLF) for the network stack to send from normal
//! context. Input merges the UART's receive ring with `IN`, which the telnet service fills.
//!
//! Neither ring is touched by interrupt handlers, but they're locked with interrupts
//! disabled anyway, like the UART, so a print is never interleaved.

use crate::arch;
use crate::drivers::uart;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

/// The shell waits here for input: woken by the UART IRQ, telnet input and redraw requests.
pub static INPUT: crate::sched::WaitQueue = crate::sched::WaitQueue::new();
/// How long an input wait sleeps without an event, in ticks: the idle work (watchdog feed,
/// thread reaping) runs at least this often. Well under the shortest watchdog (1 s).
const IDLE_TICKS: u32 = 25;

/// Have the line editor redraw its prompt (after background output).
pub fn request_redraw() {
    REDRAW.store(true, Ordering::Relaxed);
    INPUT.wake_all();
}

/// Queue telnet input for the shell. False if the ring is full.
pub fn push_input(b: u8) -> bool {
    let ok = arch::without_interrupts(|| IN.lock().push(b));
    INPUT.wake_all();
    ok
}

pub const OUT_SIZE: usize = 16 * 1024;
const IN_SIZE: usize = 256;

pub struct Ring<const N: usize> {
    buf: [u8; N],
    start: usize,
    len: usize,
}

impl<const N: usize> Ring<N> {
    const fn new() -> Self {
        Self { buf: [0; N], start: 0, len: 0 }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn free(&self) -> usize {
        N - self.len
    }

    pub fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }

    /// Append a byte; false (and nothing stored) when full.
    pub fn push(&mut self, b: u8) -> bool {
        if self.len == N {
            return false;
        }
        self.buf[(self.start + self.len) % N] = b;
        self.len += 1;
        true
    }

    pub fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        let b = self.buf[self.start];
        self.start = (self.start + 1) % N;
        self.len -= 1;
        Some(b)
    }

    /// The oldest contiguous run of bytes (may be shorter than `len` when it wraps).
    pub fn front(&self) -> &[u8] {
        let end = (self.start + self.len).min(N);
        &self.buf[self.start..end]
    }

    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        self.start = (self.start + n) % N;
        self.len -= n;
    }
}

/// Output waiting for the telnet client (already in NVT form).
pub static OUT: Mutex<Ring<OUT_SIZE>> = Mutex::new(Ring::new());
/// Input typed by the telnet client (telnet commands already stripped).
pub static IN: Mutex<Ring<IN_SIZE>> = Mutex::new(Ring::new());

/// A telnet client is attached: mirror output into `OUT`.
pub static ATTACHED: AtomicBool = AtomicBool::new(false);
/// Bytes of output dropped because `OUT` was full (reported to the client later).
pub static DROPPED: AtomicU32 = AtomicU32::new(0);
/// Ask the line editor to redraw its prompt (a client just attached mid-line).
pub static REDRAW: AtomicBool = AtomicBool::new(false);
/// The client stopped taking output (a drain in `_print` timed out); don't wait on it again
/// until `OUT` has emptied.
pub static STALLED: AtomicBool = AtomicBool::new(false);
/// Ask the telnet service to end the session (`logout`).
pub static DETACH: AtomicBool = AtomicBool::new(false);

/// Writes into `OUT` in telnet NVT form: LF -> CR LF, bare CR -> CR NUL. (0xFF never occurs
/// in UTF-8, so IAC needs no doubling.)
struct NetOut<'a>(&'a mut Ring<OUT_SIZE>);

impl fmt::Write for NetOut<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            let ok = match b {
                b'\n' => self.0.free() >= 2 && self.0.push(b'\r') && self.0.push(b'\n'),
                b'\r' => self.0.free() >= 2 && self.0.push(b'\r') && self.0.push(0),
                _ => self.0.push(b),
            };
            if !ok {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

/// When `OUT` is filling up, wait for it to drain to the client instead of dropping output.
/// Polls the stack directly when it's free (fastest); otherwise the network thread, or the
/// command holding the stack, does it while we wait. Only with interrupts on (not on an
/// exception path). Gives up after a second and marks the client stalled.
fn make_room() {
    if !ATTACHED.load(Ordering::Relaxed) || STALLED.load(Ordering::Relaxed) || !arch::interrupts_enabled() {
        return;
    }
    let free = || arch::without_interrupts(|| OUT.lock().free());
    if free() >= OUT_SIZE / 4 {
        return;
    }
    let start = arch::pit::uptime_ms();
    while free() < OUT_SIZE / 2 {
        if arch::pit::uptime_ms() - start > 1000 {
            STALLED.store(true, Ordering::Relaxed);
            return;
        }
        // try_lock first: NICS may be held further up our own call stack.
        if crate::drivers::nic::NICS.try_lock().is_some() {
            crate::net::poll();
        }
        crate::drivers::sc520::watchdog_feed();
        arch::enable_interrupts_and_halt();
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    make_room();
    arch::without_interrupts(|| {
        let _ = uart::CONSOLE.lock().write_fmt(args);
        if ATTACHED.load(Ordering::Relaxed) {
            // try_lock: a fault/panic may have interrupted a holder; never deadlock here.
            if let Some(mut out) = OUT.try_lock() {
                let _ = NetOut(&mut out).write_fmt(args);
            }
            crate::net::WAKE.wake_all(); // the network thread sends it
        }
    });
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::console::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}

/// Next input byte from either end, if any. Doesn't run the network stack: commands that
/// don't poll it only see Ctrl-C from the serial side.
pub fn try_read() -> Option<u8> {
    uart::try_read().or_else(|| arch::without_interrupts(|| IN.lock().pop()))
}

fn pending() -> bool {
    uart::rx_pending() || IN.lock().len() > 0
}

/// Block until a byte arrives (or, with `redraw`, until a redraw is requested: `None`),
/// running idle work (watchdog, network) and sleeping the CPU in between.
fn wait(redraw: bool) -> Option<u8> {
    loop {
        if redraw && REDRAW.swap(false, Ordering::Relaxed) {
            return None;
        }
        if let Some(b) = try_read() {
            return Some(b);
        }
        crate::idle();
        arch::disable_interrupts();
        if pending() || (redraw && REDRAW.load(Ordering::Relaxed)) {
            arch::enable_interrupts();
            continue;
        }
        // Sleep until input arrives (UART IRQ, telnet), a redraw is requested, or the idle
        // work is due.
        INPUT.wait(Some(IDLE_TICKS));
    }
}

/// Block until a byte arrives.
pub fn read_byte() -> u8 {
    loop {
        if let Some(b) = wait(false) {
            return b;
        }
    }
}

/// Like `read_byte`, but returns `None` when the prompt should be redrawn.
pub fn read_input() -> Option<u8> {
    wait(true)
}

/// Give queued output up to `ms` to reach the telnet client (e.g. before a reboot).
pub fn flush(ms: u64) {
    let start = arch::pit::uptime_ms();
    while ATTACHED.load(Ordering::Relaxed) && !crate::net::console_flushed() && arch::pit::uptime_ms() - start < ms {
        crate::net::poll();
        arch::enable_interrupts_and_halt();
    }
}
