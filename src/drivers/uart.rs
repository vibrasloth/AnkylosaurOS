//! 16550 UART driver. The SC520's internal UARTs are 16550-compatible and
//! comBIOS puts COM1 at 0x3F8. 19200 8N1 matches the comBIOS console default.

use crate::arch::port::{inb, outb};
use core::fmt;
use spin::Mutex;

pub const COM1: u16 = 0x3F8;
pub const BAUD: u32 = 19200;

// Register offsets
const DATA: u16 = 0; // RBR/THR (DLL when DLAB=1)
const IER: u16 = 1; // interrupt enable (DLM when DLAB=1)
const FCR: u16 = 2; // FIFO control
const LCR: u16 = 3; // line control
const MCR: u16 = 4; // modem control
const LSR: u16 = 5; // line status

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
            outb(self.base + MCR, 0x03); // DTR + RTS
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

    pub fn try_read_byte(&mut self) -> Option<u8> {
        unsafe {
            if inb(self.base + LSR) & LSR_DATA_READY != 0 {
                Some(inb(self.base + DATA))
            } else {
                None
            }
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

pub fn init() {
    CONSOLE.lock().init(BAUD);
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    let _ = CONSOLE.lock().write_fmt(args);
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
