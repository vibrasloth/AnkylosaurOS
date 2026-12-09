//! Terminals (ttys) and the console I/O of the current thread.
//!
//! tty 0 is COM1; ttys 1.. are network sessions (net/telnet.rs), each with its own shell
//! thread. Every thread is bound to a tty (`sched`, inherited by `spawn`): `print!` writes to
//! the current thread's tty and `read_byte`/`try_read` read from it. Kernel messages that
//! aren't a reply to anyone (DHCP, telnet sessions coming and going) use `log!`/`logln!`,
//! which always go to COM1, whichever thread runs them.
//!
//! Network ttys: output is queued in the tty's `out` ring (translated to telnet's CRLF) for
//! the network thread to send; the telnet service fills `inp`. Rings are locked with
//! interrupts disabled, like the UART. Fatal fault and panic reports go to COM1 only
//! (`set_fatal`): a network tty's output would never be sent.

use crate::arch;
use crate::drivers::uart;
use crate::sched::{self, WaitQueue};
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

pub const OUT_SIZE: usize = 16 * 1024;
const IN_SIZE: usize = 256;
/// tty 0, COM1.
pub const SERIAL: usize = 0;
/// COM1 plus two network sessions.
pub const TTYS: usize = 3;
/// How long an input wait sleeps without an event, in ticks: the idle work (watchdog feed,
/// thread reaping) runs at least this often. Well under the shortest watchdog (1 s).
const IDLE_TICKS: u32 = 25;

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

pub struct Tty {
    /// Output waiting for the network client (already in NVT form). Unused on COM1.
    pub out: Mutex<Ring<OUT_SIZE>>,
    /// Input from the network client (telnet commands already stripped). COM1 uses the
    /// UART's ring instead.
    pub inp: Mutex<Ring<IN_SIZE>>,
    /// The tty's reader sleeps here: woken by input, redraw requests and hangup.
    pub input: WaitQueue,
    /// Ask the line editor to redraw its prompt (after background output).
    redraw: AtomicBool,
    /// Bytes of output dropped because `out` was full (reported to the client later).
    pub dropped: AtomicU32,
    /// The client stopped taking output (a drain in `_print` timed out); don't wait on it
    /// again until `out` has emptied.
    pub stalled: AtomicBool,
    /// The client is gone or logged out: reads return `Hangup`, the shell exits.
    pub hangup: AtomicBool,
    /// A network connection uses the tty (set by telnet on attach, cleared when it's done).
    pub open: AtomicBool,
    /// A shell thread runs on the tty (cleared when it returns).
    pub shell: AtomicBool,
    /// That shell's thread id (`NO_THREAD` if none): it's replaced if it gets killed.
    pub shell_id: AtomicU32,
}

pub const NO_THREAD: u32 = u32::MAX;

impl Tty {
    const fn new() -> Self {
        Self {
            out: Mutex::new(Ring::new()),
            inp: Mutex::new(Ring::new()),
            input: WaitQueue::new(),
            redraw: AtomicBool::new(false),
            dropped: AtomicU32::new(0),
            stalled: AtomicBool::new(false),
            hangup: AtomicBool::new(false),
            open: AtomicBool::new(false),
            shell: AtomicBool::new(false),
            shell_id: AtomicU32::new(NO_THREAD),
        }
    }

    /// Free for a new network session: no connection and no shell left on it.
    pub fn is_free(&self) -> bool {
        !self.open.load(Ordering::Acquire) && !self.shell.load(Ordering::Acquire)
    }

    /// Reset for a new session.
    pub fn reset(&self) {
        arch::without_interrupts(|| {
            self.out.lock().clear();
            self.inp.lock().clear();
        });
        self.dropped.store(0, Ordering::Relaxed);
        self.stalled.store(false, Ordering::Relaxed);
        self.hangup.store(false, Ordering::Relaxed);
        self.redraw.store(false, Ordering::Relaxed);
    }

    /// End the session: the shell's next read returns `Hangup`.
    pub fn hang_up(&self) {
        self.hangup.store(true, Ordering::Release);
        self.input.wake_all();
    }

    /// Queue network input for the shell. False if the ring is full.
    pub fn push_input(&self, b: u8) -> bool {
        let ok = arch::without_interrupts(|| self.inp.lock().push(b));
        self.input.wake_all();
        ok
    }
}

static TTY: [Tty; TTYS] = [const { Tty::new() }; TTYS];
/// Set while a fatal fault or panic is reported: all output goes to COM1.
static FATAL: AtomicBool = AtomicBool::new(false);

pub fn tty(i: usize) -> &'static Tty {
    &TTY[i]
}

/// The current thread's tty.
pub fn current() -> usize {
    sched::current_tty()
}

/// Exception/panic reports: route all output to COM1 (true) or back to normal.
pub fn set_fatal(on: bool) {
    FATAL.store(on, Ordering::Relaxed);
}

/// Have the line editor on tty `t` redraw its prompt (after background output).
pub fn request_redraw(t: usize) {
    TTY[t].redraw.store(true, Ordering::Relaxed);
    TTY[t].input.wake_all();
}

/// Writes into a tty's `out` ring in telnet NVT form: LF -> CR LF, bare CR -> CR NUL.
/// (0xFF never occurs in UTF-8, so IAC needs no doubling.)
struct NetOut<'a>(&'a Tty, &'a mut Ring<OUT_SIZE>);

impl fmt::Write for NetOut<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let out = &mut *self.1;
        for b in s.bytes() {
            let ok = match b {
                b'\n' => out.free() >= 2 && out.push(b'\r') && out.push(b'\n'),
                b'\r' => out.free() >= 2 && out.push(b'\r') && out.push(0),
                _ => out.push(b),
            };
            if !ok {
                self.0.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

/// When a network tty's `out` is filling up, wait for it to drain to the client instead of
/// dropping output. Polls the stack directly when it's free (fastest); otherwise the network
/// thread, or the command holding the stack, does it while we wait. Only with interrupts on
/// (not on an exception path). Gives up after a second and marks the client stalled.
fn make_room(t: &Tty) {
    if t.stalled.load(Ordering::Relaxed) || t.hangup.load(Ordering::Relaxed) || !arch::interrupts_enabled() {
        return;
    }
    let free = || arch::without_interrupts(|| t.out.lock().free());
    if free() >= OUT_SIZE / 4 {
        return;
    }
    let start = arch::pit::uptime_ms();
    while free() < OUT_SIZE / 2 && !t.hangup.load(Ordering::Relaxed) {
        if arch::pit::uptime_ms() - start > 1000 {
            t.stalled.store(true, Ordering::Relaxed);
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

fn write_serial(args: fmt::Arguments) {
    use fmt::Write;
    arch::without_interrupts(|| {
        let _ = uart::CONSOLE.lock().write_fmt(args);
    });
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    let i = current();
    if i == SERIAL || FATAL.load(Ordering::Relaxed) {
        return write_serial(args);
    }
    let t = &TTY[i];
    make_room(t);
    arch::without_interrupts(|| {
        // try_lock: a fault may have interrupted a holder; never deadlock here.
        if let Some(mut out) = t.out.try_lock() {
            let _ = NetOut(t, &mut out).write_fmt(args);
        }
    });
    crate::net::WAKE.wake_all(); // the network thread sends it
}

#[doc(hidden)]
pub fn _log(args: fmt::Arguments) {
    write_serial(args);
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

/// Print to COM1 (the system console) whatever the current thread's tty.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => ($crate::console::_log(format_args!($($arg)*)));
}

/// A line on COM1, starting on a fresh line (the shell may be sitting at its prompt); has
/// the COM1 line editor redraw its prompt below it.
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {{
        $crate::console::_log(format_args!("\n{}\n", format_args!($($arg)*)));
        $crate::console::request_redraw($crate::console::SERIAL);
    }};
}

/// Next input byte on the current tty, if any (Ctrl-C checks in long commands). After a
/// hangup it returns Ctrl-C (0x03), so the command stops and the session's shell can exit.
/// Doesn't run the network stack: commands that don't poll it see network input only as fast
/// as the network thread delivers it.
pub fn try_read() -> Option<u8> {
    let i = current();
    if TTY[i].hangup.load(Ordering::Acquire) {
        return Some(0x03);
    }
    read_tty(i)
}

fn read_tty(i: usize) -> Option<u8> {
    if i == SERIAL { uart::try_read() } else { arch::without_interrupts(|| TTY[i].inp.lock().pop()) }
}

fn pending(i: usize) -> bool {
    if i == SERIAL { uart::rx_pending() } else { TTY[i].inp.lock().len() > 0 }
}

/// The current tty was hung up (its client left or logged out).
pub fn hung_up() -> bool {
    TTY[current()].hangup.load(Ordering::Acquire)
}

pub enum Input {
    Byte(u8),
    /// The prompt should be redrawn.
    Redraw,
    /// The session is over.
    Hangup,
}

/// Block until a byte arrives on the current tty (or, with `redraw`, a redraw is requested),
/// running idle work (watchdog, reaping) and sleeping in between.
fn wait(redraw: bool) -> Input {
    let i = current();
    let t = &TTY[i];
    loop {
        if t.hangup.load(Ordering::Acquire) {
            return Input::Hangup;
        }
        if redraw && t.redraw.swap(false, Ordering::Relaxed) {
            return Input::Redraw;
        }
        if let Some(b) = read_tty(i) {
            return Input::Byte(b);
        }
        crate::idle();
        arch::disable_interrupts();
        if pending(i) || (redraw && t.redraw.load(Ordering::Relaxed)) || t.hangup.load(Ordering::Relaxed) {
            arch::enable_interrupts();
            continue;
        }
        // Sleep until input arrives, a redraw is requested, or the idle work is due.
        t.input.wait(Some(IDLE_TICKS));
    }
}

/// Block until a byte arrives. After a hangup returns Ctrl-C (0x03), so prompts cancel.
pub fn read_byte() -> u8 {
    loop {
        match wait(false) {
            Input::Byte(b) => return b,
            Input::Hangup => return 0x03,
            Input::Redraw => {}
        }
    }
}

/// The next input event for the line editor.
pub fn read_input() -> Input {
    wait(true)
}

/// Give queued output on all network ttys up to `ms` to reach the clients (e.g. before a
/// reboot).
pub fn flush(ms: u64) {
    let start = arch::pit::uptime_ms();
    while !crate::net::console_flushed() && arch::pit::uptime_ms() - start < ms {
        crate::net::poll();
        arch::enable_interrupts_and_halt();
    }
}
