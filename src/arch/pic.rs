//! 8259A PIC pair. The SC520 integrates PC-compatible master/slave PICs at the usual ports;
//! comBIOS routes the internal PIT to IRQ0 and UART1 (COM1) to IRQ4.

use super::port::{inb, outb};

const MASTER_CMD: u16 = 0x20;
const MASTER_DATA: u16 = 0x21;
const SLAVE_CMD: u16 = 0xA0;
const SLAVE_DATA: u16 = 0xA1;

pub const MASTER_VECTOR: u8 = 0x20; // IRQ0-7  -> vectors 32-39
pub const SLAVE_VECTOR: u8 = 0x28; //  IRQ8-15 -> vectors 40-47

const EOI: u8 = 0x20;
const READ_ISR: u8 = 0x0B;

/// Remap the PICs above the CPU exception vectors, leaving every IRQ masked.
pub fn init() {
    unsafe {
        outb(MASTER_CMD, 0x11); // ICW1: edge, cascade, ICW4 needed
        outb(SLAVE_CMD, 0x11);
        outb(MASTER_DATA, MASTER_VECTOR); // ICW2: vector base
        outb(SLAVE_DATA, SLAVE_VECTOR);
        outb(MASTER_DATA, 1 << 2); // ICW3: slave on IRQ2
        outb(SLAVE_DATA, 2); //        slave cascade identity
        outb(MASTER_DATA, 0x01); // ICW4: 8086 mode
        outb(SLAVE_DATA, 0x01);
        outb(MASTER_DATA, 0xFF & !(1 << 2)); // all masked except the cascade
        outb(SLAVE_DATA, 0xFF);
    }
}

pub fn unmask(irq: u8) {
    let (port, bit) = if irq < 8 { (MASTER_DATA, irq) } else { (SLAVE_DATA, irq - 8) };
    unsafe { outb(port, inb(port) & !(1 << bit)) };
}

pub fn eoi(irq: u8) {
    unsafe {
        if irq >= 8 {
            outb(SLAVE_CMD, EOI);
        }
        outb(MASTER_CMD, EOI);
    }
}

/// IRQ7/IRQ15 can fire spuriously (line dropped before the CPU acked it). The PIC's in-service
/// register tells us whether it was real. Spurious ones must not get an EOI from the PIC that
/// raised them (but a spurious IRQ15 still needs one for the master's cascade line).
pub fn is_spurious(irq: u8) -> bool {
    unsafe {
        match irq {
            7 => {
                outb(MASTER_CMD, READ_ISR);
                inb(MASTER_CMD) & 0x80 == 0
            }
            15 => {
                outb(SLAVE_CMD, READ_ISR);
                if inb(SLAVE_CMD) & 0x80 == 0 {
                    outb(MASTER_CMD, EOI);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}
