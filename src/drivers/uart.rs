//! 16550 UART driver. The SC520's internal UARTs are 16550-compatible and
//! comBIOS puts COM1 at 0x3F8. 19200 8N1 matches the comBIOS console default.

use crate::arch::{self, pic, port::{inb, outb}};
use core::fmt;
use spin::Mutex;

pub const COM1: u16 = 0x3F8;
pub const COM1_IRQ: u8 = 4;
pub const BAUD: u32 = 19200;

// Register offsets
const DATA: u16 = 0; // RBR/THR (DLL when DLAB=1)
const IER: u16 = 1; // interrupt enable (DLM when DLAB=1)
const FCR: u16 = 2; // FIFO control
const LCR: u16 = 3; // line control
const MCR: u16 = 4; // modem control
const LSR: u16 = 5; // line status

const IER_RX_AVAILABLE: u8 = 1 << 0;
const MCR_DTR_RTS_OUT2: u8 = 0x0B; // OUT2 gates the UART interrupt line on PC-style UARTs

const LSR_DATA_READY: u8 = 1 << 0;
const LSR_THR_EMPTY: u8 = 1 << 5;

pub struct Uart {
    base: u16,
}

impl Uart {
    pub const fn new(base: u16) -> Self {
        Self { base }
    }

    pub fn init(&mut self, baud: u32) {
        let divisor = (115_200 / baud) as u16;
        unsafe {
            outb(self.base + IER, 0x00); // no interrupts (for now)
            outb(self.base + LCR, 0x80); // DLAB on
            outb(self.base + DATA, divisor as u8);
            outb(self.base + IER, (divisor >> 8) as u8);
            outb(self.base + LCR, 0x03); // 8N1, DLAB off
            outb(self.base + FCR, 0xC7); // enable + clear FIFOs, 14-byte threshold
            outb(self.base + MCR, MCR_DTR_RTS_OUT2);
        }
    }

    pub fn write_byte(&mut self, b: u8) {
        unsafe {
            while inb(self.base + LSR) & LSR_THR_EMPTY == 0 {
                core::hint::spin_loop();
            }
            outb(self.base + DATA, b);
        }
    }
}

impl fmt::Write for Uart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(b);
        }
        Ok(())
    }
}

pub static CONSOLE: Mutex<Uart> = Mutex::new(Uart::new(COM1));

/// Received bytes, filled by the IRQ handler. Only touched with interrupts disabled.
struct RxRing {
    buf: [u8; 256],
    head: u8, // next write
    tail: u8, // next read
}

static RX: Mutex<RxRing> = Mutex::new(RxRing { buf: [0; 256], head: 0, tail: 0 });

pub fn init() {
    CONSOLE.lock().init(BAUD);
}

/// Switch COM1 receive to interrupt-driven mode (after the IDT and PIC are set up).
pub fn enable_rx_interrupts() {
    unsafe { outb(COM1 + IER, IER_RX_AVAILABLE) };
    pic::unmask(COM1_IRQ);
}

/// IRQ4 handler: drain the UART receive FIFO into the ring buffer (drops bytes when full).
/// Reads the data port directly rather than through CONSOLE, so it can't deadlock with a
/// print in progress.
pub fn handle_irq() {
    let mut rx = RX.lock();
    unsafe {
        while inb(COM1 + LSR) & LSR_DATA_READY != 0 {
            let b = inb(COM1 + DATA);
            if rx.head.wrapping_add(1) != rx.tail {
                let i = rx.head as usize;
                rx.buf[i] = b;
                rx.head = rx.head.wrapping_add(1);
            }
        }
    }
}

/// Next received byte, if any.
pub fn try_read() -> Option<u8> {
    arch::without_interrupts(|| {
        let mut rx = RX.lock();
        if rx.head == rx.tail {
            return None;
        }
        let b = rx.buf[rx.tail as usize];
        rx.tail = rx.tail.wrapping_add(1);
        Some(b)
    })
}

/// Block until a byte arrives, sleeping the CPU (`hlt`) in between.
pub fn read_byte() -> u8 {
    loop {
        arch::disable_interrupts();
        if let Some(b) = try_read() {
            arch::enable_interrupts();
            return b;
        }
        // Nothing buffered: run idle-time work (watchdog, network), then sleep until the
        // next interrupt (UART, timer or NIC) and re-check.
        arch::enable_interrupts();
        crate::idle();
        arch::disable_interrupts();
        let pending = {
            let rx = RX.lock();
            rx.head != rx.tail
        };
        if pending {
            continue;
        }
        arch::enable_interrupts_and_halt();
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    arch::without_interrupts(|| {
        let _ = CONSOLE.lock().write_fmt(args);
    });
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::drivers::uart::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}
